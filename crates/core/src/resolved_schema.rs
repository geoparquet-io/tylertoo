//! The single owner of input schema interpretation.
//!
//! Only this module constructs `ResolvedSchema`.
use crate::covering::{CoveringSpec, RowGroupBounds};
use crate::diagnostics::{CoveringWarning, CrsWarning, Diagnostic, Diagnostics};
use crate::overview::level::Crs;
use crate::overview::levels::renamed_columns;
use crate::quality::{is_wgs84_projjson, CrsInfo};
use crate::{GeoParquetReadError, Result};
use arrow_array::cast::AsArray;
use arrow_array::{Array, GenericListArray, OffsetSizeTrait};
use arrow_schema::{DataType, Field, FieldRef, Schema, SchemaRef};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use tylertoo_io::LogicalType;
use tylertoo_io::ParquetMetaData;

/// Canonical name for newly created geometry columns and the legacy name fallback.
pub const DEFAULT_GEOMETRY_COLUMN: &str = "geometry";

const EXTENSION_NAME: &str = "ARROW:extension:name";

#[derive(Debug, Clone)]
struct SchemaFacts {
    geometry_index: Option<usize>,
    geometry_name: Option<String>,
    primary_column: Option<String>,
    geometry_columns: Vec<String>,
    crs: CrsInfo,
    version: Option<String>,
    properties: Vec<usize>,
    renames: BTreeMap<String, String>,
    covering: Option<CoveringSpec>,
    geo_json: Option<String>,
}

/// Resolved, immutable interpretation of one input part.
///
/// Fields are private; callers cannot fabricate a descriptor, including through
/// serde deserialization.
///
/// ```compile_fail
/// use tylertoo_core::internal::resolved_schema::ResolvedSchema;
/// fn replace_facts(schema: &mut ResolvedSchema) { schema.facts = unreachable!(); }
/// ```
///
/// ```compile_fail
/// use tylertoo_core::internal::resolved_schema::ResolvedSchema;
/// let _: ResolvedSchema = serde_json::from_str("{}").unwrap();
/// ```
#[derive(Debug, Clone)]
pub struct ResolvedSchema {
    facts: SchemaFacts,
    schema: SchemaRef,
    bounds: Vec<Option<RowGroupBounds>>,
    diagnostics: Vec<Diagnostic>,
    auto_zoom_covering: std::result::Result<(usize, [String; 4]), CoveringWarning>,
    /// Reprojection to lon/lat (#670): of a CRS other than EPSG:4326/3857, or
    /// of EPSG:3857 in a set that mixes it with lon/lat parts.
    to_lonlat: Option<Arc<crate::reproject::ToLonLat>>,
}

impl ResolvedSchema {
    /// Resolve an Arrow schema (for generated data without a Parquet footer).
    ///
    /// # Errors
    /// Returns an error for malformed GeoParquet metadata.
    pub fn resolve(schema: &Schema) -> Result<Self> {
        Self::resolve_with(schema, None)
    }

    /// Carry resolved footer facts through an order-preserving rename or
    /// property projection. In particular, native Parquet CRS declarations
    /// must not be re-inferred from the transformed Arrow schema alone.
    pub(crate) fn transformed(&self, schema: SchemaRef, renames: &[(String, String)]) -> Self {
        let mut result = self.clone();
        let name = |old: &str| {
            renames
                .iter()
                .find(|(from, _)| from == old)
                .map_or_else(|| old.to_owned(), |(_, to)| to.clone())
        };
        result.facts.geometry_name = self.geometry_name().map(name);
        result.facts.geometry_index = result.geometry_name().and_then(|n| schema.index_of(n).ok());
        result.facts.primary_column = self.primary_column().map(name);
        result.facts.geometry_columns = self
            .geometry_columns()
            .iter()
            .map(|n| name(n))
            .filter(|n| schema.index_of(n).is_ok())
            .collect();
        result.facts.properties = self
            .properties()
            .iter()
            .filter_map(|&i| schema.index_of(&name(self.schema.field(i).name())).ok())
            .collect();
        // A column an earlier convert renamed keeps its first name (#840).
        result.facts.renames = (renames.iter())
            .map(|(from, to)| (to.clone(), from.clone()))
            .collect();
        for (output, source) in self.renames() {
            let taken = self
                .schema
                .fields()
                .iter()
                .any(|f| f.name() == source && !crate::overview::levels::is_own_column(f));
            let output = name(output);
            if !taken && schema.index_of(&output).is_ok() {
                result.facts.renames.insert(output, source.clone());
            }
        }
        if let Some(geo) = schema.metadata().get("geo") {
            result.facts.geo_json = Some(geo.clone());
        }
        result.schema = schema;
        result
    }

    fn resolve_with(schema: &Schema, metadata: Option<&ParquetMetaData>) -> Result<Self> {
        let diagnostics = &Diagnostics::silent();
        let geo_json = schema
            .metadata()
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("geo"))
            .map(|(_, v)| v.clone());
        let geo = geo_json.as_deref().map(parse_geo_json).transpose()?;
        let fields: Vec<String> = schema.fields().iter().map(|f| f.name().clone()).collect();
        let primary_column = geo.as_ref().and_then(primary_name).map(str::to_owned);
        let geometry_columns = geometry_columns(schema, geo.as_ref(), metadata);
        let refs: Vec<&str> = fields.iter().map(String::as_str).collect();
        let selected = geometry_choice(&refs, primary_column.as_deref(), &geometry_columns);
        let geometry_index = selected.and_then(|n| fields.iter().position(|f| f == n));
        let geometry_name = selected.map(str::to_owned);
        let native = metadata.and_then(|md| find_native_geometry_leaf_column(md, selected?));
        if let Some(geo) = &geo {
            warn_geo_version(geo, native.is_some(), diagnostics);
        }
        let crs = resolve_crs(
            geo.as_ref(),
            selected.or(primary_column.as_deref()),
            native.as_ref().map(|(_, lt)| lt),
            diagnostics,
        );
        let version = geo
            .as_ref()
            .and_then(|g| g.get("version"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| native.as_ref().map(|_| "2.0.0".to_owned()));
        let covering = geo_json
            .as_deref()
            .map(|g| parse_covering_metadata(g, selected))
            .transpose()?
            .flatten();
        let properties =
            property_indices(schema, geometry_index, &geometry_columns, covering.as_ref());
        let schema = with_declared_encoding(schema, geo.as_ref(), geometry_index)?;
        let mut result = Self {
            facts: SchemaFacts {
                geometry_index,
                geometry_name,
                primary_column,
                geometry_columns,
                crs,
                version,
                properties,
                renames: renamed_columns(&schema),
                covering,
                geo_json,
            },
            schema: Arc::new(schema),
            bounds: Vec::new(),
            diagnostics: diagnostics.snapshot(),
            auto_zoom_covering: Err(CoveringWarning::NoFooterStatistics),
            to_lonlat: None,
        };
        if crate::quality::classify_crs_info(&result.facts.crs) == crate::quality::CrsKind::Unknown
        {
            result.to_lonlat = crate::reproject::ToLonLat::for_crs(&result.facts.crs).map(Arc::new);
        }
        result.auto_zoom_covering = result.validate_auto_zoom_covering(metadata);
        if let Some(md) = metadata {
            result.bounds = result.read_bounds(md);
        }
        Ok(result)
    }

    /// Resolve one Parquet part.
    ///
    /// # Errors
    /// Returns an error for a malformed schema or geo metadata.
    pub fn from_metadata(metadata: &ParquetMetaData) -> Result<Self> {
        let reader = tylertoo_io::reader_metadata(Arc::new(metadata.clone())).map_err(|e| {
            GeoParquetReadError::Schema {
                message: e.to_string(),
            }
        })?;
        Self::from_parquet(reader.schema(), metadata)
    }

    /// Resolve against an already decoded schema without constructing a reader.
    ///
    /// # Errors
    /// Returns an error for malformed geo metadata.
    pub(crate) fn from_parquet(schema: &Schema, metadata: &ParquetMetaData) -> Result<Self> {
        Self::resolve_with(schema, Some(metadata))
    }

    /// Replay immutable schema warnings once into the current operation.
    pub(crate) fn record_diagnostics(&self, sink: &Diagnostics) {
        for event in &self.diagnostics {
            sink.once(event.clone());
        }
    }

    /// WKB geometry fields whose byte values need structural validation before encoding.
    pub(crate) fn wkb_columns(&self) -> Vec<(usize, String)> {
        self.schema
            .fields()
            .iter()
            .enumerate()
            .filter(|(_, f)| {
                f.metadata()
                    .get("ARROW:extension:name")
                    .is_some_and(|n| n == "geoarrow.wkb")
            })
            .map(|(i, f)| (i, f.name().clone()))
            .collect()
    }

    /// Primary geometry column index in the full schema.
    pub fn geometry_index(&self) -> Option<usize> {
        self.facts.geometry_index
    }
    /// Primary geometry column name, also valid in projected batches.
    pub fn geometry_name(&self) -> Option<&str> {
        self.facts.geometry_name.as_deref()
    }
    /// Explicit primary-column declaration, if any.
    pub fn primary_column(&self) -> Option<&str> {
        self.facts.primary_column.as_deref()
    }
    /// The primary geometry column's declared `geometry_types` from the
    /// `geo` footer key, or `None` when the footer declares none (#928).
    pub(crate) fn declared_geometry_types(&self) -> Option<Vec<String>> {
        let geo: Value = serde_json::from_str(self.facts.geo_json.as_deref()?).ok()?;
        let types = geo["columns"][self.geometry_name()?]["geometry_types"].as_array()?;
        types
            .iter()
            .map(|t| t.as_str().map(str::to_owned))
            .collect()
    }
    /// Every geometry field, in schema order.
    pub fn geometry_columns(&self) -> &[String] {
        &self.facts.geometry_columns
    }
    /// CRS declaration and whether WGS84 was assumed.
    pub fn crs_info(&self) -> &CrsInfo {
        &self.facts.crs
    }
    /// The coordinate system the part's batches arrive in: EPSG:4326 for a
    /// CRS the reader reprojects (#670), `None` for one it cannot.
    pub fn crs(&self) -> Option<Crs> {
        if self.to_lonlat.is_some() {
            return Some(Crs::Epsg4326);
        }
        match crate::quality::classify_crs_info(self.crs_info()) {
            crate::quality::CrsKind::Wgs84 => Some(Crs::Epsg4326),
            crate::quality::CrsKind::WebMercator => Some(Crs::Epsg3857),
            crate::quality::CrsKind::Unknown => None,
        }
    }
    /// Whether this part's batches are reprojected to EPSG:4326 as they are
    /// read, so its declared CRS and covering no longer describe them.
    pub(crate) fn reprojects(&self) -> bool {
        self.to_lonlat.is_some()
    }
    /// This EPSG:3857 part, read in EPSG:4326 instead: for a set whose other
    /// parts are lon/lat (#670). Pruning bounds are recomputed in degrees.
    pub(crate) fn web_mercator_as_lonlat(&self, metadata: &ParquetMetaData) -> Self {
        let mut out = self.clone();
        out.to_lonlat = crate::reproject::ToLonLat::for_code(3857).map(Arc::new);
        out.auto_zoom_covering = out.validate_auto_zoom_covering(Some(metadata));
        out.bounds = out.read_bounds(metadata);
        out
    }
    /// `batch` as this part's file holds it, with the fields of
    /// [`Self::schema`] and its geometry in [`Self::crs`]: reprojected when
    /// the part declares another CRS.
    pub(crate) fn as_resolved(
        &self,
        batch: arrow_array::RecordBatch,
    ) -> std::result::Result<arrow_array::RecordBatch, arrow_schema::ArrowError> {
        let batch = self.mark_encoding(batch)?;
        self.refuse_nulls_inside(&batch)?;
        match (&self.to_lonlat, self.geometry_name()) {
            (Some(t), Some(name)) => t.batch(batch, name),
            _ => Ok(batch),
        }
    }
    /// A decoder reads the buffer under a null vertex, which holds zeros or
    /// the vertex before it.
    fn refuse_nulls_inside(
        &self,
        batch: &arrow_array::RecordBatch,
    ) -> std::result::Result<(), arrow_schema::ArrowError> {
        match self.geometry_name() {
            Some(name) if batch.column_by_name(name).is_some_and(|c| null_inside(c)) => {
                Err(arrow_schema::ArrowError::InvalidArgumentError(format!(
                    "column {name:?} has a null inside a geometry: a point, ring, part or \
                     coordinate. Remove the null, or the feature that holds it"
                )))
            }
            _ => Ok(()),
        }
    }
    /// `batch` with the extension name [`with_declared_encoding`] added.
    fn mark_encoding(
        &self,
        batch: arrow_array::RecordBatch,
    ) -> std::result::Result<arrow_array::RecordBatch, arrow_schema::ArrowError> {
        let Some(marked) = self.geometry_index().map(|i| &self.schema.fields()[i]) else {
            return Ok(batch);
        };
        let schema = batch.schema();
        match schema.column_with_name(marked.name()) {
            Some((i, field)) if is_geoarrow(marked) && !is_geoarrow(field) => {
                batch.with_schema(Arc::new(with_field(&schema, i, marked.clone())))
            }
            _ => Ok(batch),
        }
    }
    /// GeoParquet version, including native 2.0 without a geo key. `None`
    /// when the `geo` metadata declares none or declares a non-string.
    pub fn version(&self) -> Option<&str> {
        self.facts.version.as_deref()
    }

    /// The version the report classifies: [`Self::version`], except that a
    /// non-string `geo.version` is kept (as `"non-string <json>"`, which
    /// classifies unknown) instead of vanishing (#708).
    pub(crate) fn declared_version(&self) -> Option<String> {
        let geo = self
            .facts
            .geo_json
            .as_deref()
            .and_then(|j| parse_geo_json(j).ok());
        geo.as_ref()
            .and_then(declared_version)
            .or_else(|| self.facts.version.clone())
    }
    /// Schema indices of data properties, excluding all geometry and covering fields.
    pub fn properties(&self) -> &[usize] {
        &self.facts.properties
    }
    /// Output name to source name provenance.
    pub fn renames(&self) -> &BTreeMap<String, String> {
        &self.facts.renames
    }
    /// The name the column `name` has in the data, for a message.
    pub(crate) fn data_name(&self, name: &str) -> String {
        self.renames().get(name).cloned().unwrap_or(name.into())
    }
    /// Covering of the primary geometry, never another column's.
    pub fn covering(&self) -> Option<&CoveringSpec> {
        self.facts.covering.as_ref()
    }
    /// Conservative per-row-group bounds from covering or native statistics.
    pub fn bounds(&self) -> &[Option<RowGroupBounds>] {
        &self.bounds
    }
    /// Full Arrow schema used to resolve this descriptor.
    pub fn schema(&self) -> &Schema {
        &self.schema
    }
    /// [`Self::schema`], to share.
    pub(crate) fn schema_ref(&self) -> &SchemaRef {
        &self.schema
    }

    /// Auto-zoom additionally requires finite footer extrema within the CRS's
    /// drawable range (including longitude wrap) in every nonempty row group.
    /// Eligibility is cached from the actual footer. In-range stale values remain undetectable by this guard.
    pub(crate) fn auto_zoom_covering<'a>(
        parts: impl IntoIterator<Item = &'a Self>,
        sink: &Diagnostics,
    ) -> Option<(usize, [String; 4])> {
        let mut covering = None;
        let mut rejected = false;
        for part in parts {
            match &part.auto_zoom_covering {
                Ok(candidate) if covering.as_ref().is_none_or(|c| c == candidate) => {
                    covering = Some(candidate.clone());
                }
                result => {
                    let reason = result
                        .as_ref()
                        .err()
                        .cloned()
                        .unwrap_or(CoveringWarning::InconsistentPartitions);
                    sink.once(Diagnostic::CoveringRejected { count: 1, reason });
                    rejected = true;
                }
            }
        }
        covering.filter(|_| !rejected)
    }

    /// A bit-exact f64 bbox covering for the geometry column (#693): the root
    /// (schema) index of the covering struct column and its four child-field
    /// names, in `xmin, ymin, xmax, ymax` order as spelled in the file's own
    /// schema. An error, and the caller then reads the geometry itself, unless
    /// ALL of:
    ///
    /// - the schema carries "geo" metadata whose covering belongs to the geometry
    ///   column the conversion reads ([`parse_covering_metadata`] enforces the
    ///   per-column ownership, #519);
    /// - every covering path is `[struct, field]` on one shared top-level struct
    ///   (the only shape the GeoParquet 1.1 spec describes);
    /// - all four fields are `Float64`. The spec allows `FLOAT` too (Overture
    ///   writes f32), but an f32 bound is rounded to the nearest float32, NOT
    ///   bit-identical to the f64 bbox the geometry scalars yield: centers and
    ///   diagonals would shift and could move a marginal zoom. gpio (the
    ///   documented input contract) writes f64, so the fast path covers it; an
    ///   f32 covering simply keeps the exact geometry path;
    /// - all four paths select distinct leaves.
    ///
    /// Names match exactly, as in
    /// [`crate::covering::find_bbox_column_indices`] on the pruning side.
    fn f64_covering_shape(&self) -> std::result::Result<(usize, [String; 4]), CoveringWarning> {
        if self.to_lonlat.is_some() {
            return Err(CoveringWarning::Reprojected);
        }
        let spec = self.covering().ok_or(CoveringWarning::NoCovering)?;
        let schema = self.schema();
        let paths = [
            &spec.xmin_path,
            &spec.ymin_path,
            &spec.xmax_path,
            &spec.ymax_path,
        ];
        if paths.iter().any(|p| p.len() != 2) {
            return Err(CoveringWarning::UnsupportedPath);
        }
        let root = &paths[0][0];
        if paths.iter().any(|p| p[0] != *root) {
            return Err(CoveringWarning::UnsupportedPath);
        }
        let (idx, field) = schema
            .fields()
            .iter()
            .enumerate()
            .find(|(_, f)| f.name() == root)
            .ok_or(CoveringWarning::MissingColumn)?;
        let DataType::Struct(children) = field.data_type() else {
            return Err(CoveringWarning::UnsupportedPath);
        };
        let mut names: [String; 4] = Default::default();
        for (slot, p) in names.iter_mut().zip(paths) {
            let child = children
                .iter()
                .find(|c| *c.name() == p[1])
                .ok_or(CoveringWarning::MissingColumn)?;
            if *child.data_type() != DataType::Float64 {
                return Err(CoveringWarning::NotFloat64);
            }
            *slot = child.name().clone();
        }
        if names.iter().collect::<HashSet<_>>().len() != 4 {
            return Err(CoveringWarning::DuplicateColumns);
        }
        Ok((idx, names))
    }

    fn validate_auto_zoom_covering(
        &self,
        metadata: Option<&ParquetMetaData>,
    ) -> std::result::Result<(usize, [String; 4]), CoveringWarning> {
        let covering = self.f64_covering_shape()?;
        let spec = self.covering().ok_or(CoveringWarning::NoCovering)?;
        let md = metadata.ok_or(CoveringWarning::NoFooterStatistics)?;
        let indices = crate::covering::find_bbox_column_indices(md, spec)
            .ok_or(CoveringWarning::MissingColumn)?;
        for (rg_idx, rg) in md.row_groups().iter().enumerate() {
            if !self.validate_covering_row_group(rg_idx, rg, indices)? {
                return Err(CoveringWarning::MissingStatistics(rg_idx));
            }
        }
        Ok(covering)
    }

    /// The shared trust decision for sampling and spatial pruning. Pruning
    /// keeps a rejected group for geometry decoding, including when another
    /// group's covering is usable. FLOAT coverings can still prune; sampling
    /// separately requires f64 to preserve its bit-exact geometry oracle.
    /// Returns whether all statistics are finite: ordered infinities (including
    /// the conventional empty envelope) can prune but cannot supply a sample.
    pub(crate) fn validate_covering_row_group(
        &self,
        rg_idx: usize,
        rg: &tylertoo_io::RowGroupMetaData,
        indices: crate::covering::BboxColumnIndices,
    ) -> std::result::Result<bool, CoveringWarning> {
        let crs = self.crs().ok_or(CoveringWarning::UnknownCrs)?;
        let range = crate::overview::convert::crs_coordinate_range(crs);
        if [indices.xmin, indices.ymin, indices.xmax, indices.ymax]
            .into_iter()
            .collect::<HashSet<_>>()
            .len()
            != 4
        {
            return Err(CoveringWarning::DuplicateColumns);
        }
        if rg.num_rows() == 0 {
            return Ok(true);
        }
        let mut finite = true;
        // Check both extrema of all four leaves: inverted/dateline boxes
        // can otherwise hide an out-of-range endpoint in the inner stats.
        for (col, is_x) in [
            (indices.xmin, true),
            (indices.ymin, false),
            (indices.xmax, true),
            (indices.ymax, false),
        ] {
            for min in [true, false] {
                let value = crate::covering::extract_stat_value(rg, col, min)
                    .ok_or(CoveringWarning::MissingStatistics(rg_idx))?;
                if !value.is_finite() {
                    finite = false;
                } else if self.to_lonlat.is_none()
                    && value.abs() > if is_x { 3.0 * range.max_x } else { range.max_y }
                {
                    return Err(CoveringWarning::OutOfCrsRange(rg_idx));
                }
            }
        }
        Ok(finite)
    }

    /// Check output → source rename provenance against the physical fields.
    /// The source name may be absent: it is one the file reserves only when it
    /// needs the column.
    pub(crate) fn validate_renames(&self) -> std::result::Result<(), String> {
        let mut problems = Vec::new();
        for (output, source) in self.renames() {
            if self.schema().column_with_name(output).is_none() {
                problems.push(format!("output column {output:?} is absent"));
            }
            if output.eq_ignore_ascii_case(source) {
                problems.push(format!("{output:?} maps to itself"));
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join("; "))
        }
    }

    /// Whether each covering the `geo` key declares names one column of the
    /// file, and no two the same one.
    pub(crate) fn validate_coverings(&self) -> std::result::Result<(), String> {
        let mut seen = std::collections::BTreeSet::new();
        for geometry in self.geometry_columns() {
            let geo = self.facts.geo_json.as_deref().unwrap_or("{}");
            let covering = parse_covering_metadata(geo, Some(geometry));
            let Some(covering) = covering.map_err(|e| e.to_string())? else {
                continue;
            };
            let Some(name) = covering.xmin_path.first() else {
                continue;
            };
            let columns = self.schema.fields().iter().filter(|f| f.name() == name);
            match columns.count() {
                1 if seen.insert(name.clone()) => {}
                1 => return Err(format!("{name:?} is the covering of two geometries")),
                n => return Err(format!("{n} columns are named {name:?}, a covering")),
            }
        }
        Ok(())
    }

    /// Select the groups that reach any of `boxes` (Web Mercator meters),
    /// keeping groups without usable statistics.
    pub(crate) fn select_row_groups(&self, boxes: &[[f64; 4]]) -> Vec<usize> {
        let filters: Vec<crate::tile::TileBounds> = boxes
            .iter()
            .map(|b| crate::tile::TileBounds {
                lng_min: b[0],
                lat_min: b[1],
                lng_max: b[2],
                lat_max: b[3],
            })
            .collect();
        (0..self.bounds.len())
            .filter(|&i| match self.mercator_bounds(i) {
                None => true,
                Some(b) => {
                    let tested = if b.xmin > b.xmax {
                        &filters[..filters.len().min(1)]
                    } else {
                        &filters[..]
                    };
                    tested.iter().any(|f| b.intersects(f))
                }
            })
            .collect()
    }

    /// Row group `rg`'s [`Self::bounds`], in Web Mercator meters.
    pub(crate) fn mercator_bounds(&self, rg: usize) -> Option<RowGroupBounds> {
        let b = self.bounds.get(rg)?.as_ref()?;
        let [xmin, ymin, xmax, ymax] = self
            .crs()?
            .bbox_to_mercator([b.xmin, b.ymin, b.xmax, b.ymax]);
        Some(RowGroupBounds {
            xmin,
            ymin,
            xmax,
            ymax,
            ..b.clone()
        })
    }

    fn read_bounds(&self, md: &ParquetMetaData) -> Vec<Option<RowGroupBounds>> {
        let tier1 = crate::covering::bounds_from_resolved(md, self);
        if let Some(t) = &self.to_lonlat {
            // Covering statistics are in the source CRS; the native ones are
            // skipped below, as their CRS is not the session's.
            return tier1
                .into_iter()
                .map(|b| {
                    let b = b?;
                    let [xmin, ymin, xmax, ymax] = t.bbox([b.xmin, b.ymin, b.xmax, b.ymax])?;
                    Some(RowGroupBounds {
                        xmin,
                        ymin,
                        xmax,
                        ymax,
                        ..b
                    })
                })
                .collect();
        }
        let native = self
            .geometry_name()
            .and_then(|n| find_native_geometry_leaf_column(md, n))
            .filter(|(_, lt)| {
                self.crs()
                    .is_some_and(|crs| native_geo_crs_matches(lt, crs))
            })
            .map(|(i, _)| crate::covering::geo_statistics_bounds(md, i));
        match native {
            None => tier1,
            Some(native) => tier1
                .into_iter()
                .zip(native)
                .map(|(covering, native)| covering.or(native))
                .collect(),
        }
    }
}

fn geometry_choice<'a>(
    names: &[&'a str],
    primary: Option<&'a str>,
    columns: &'a [String],
) -> Option<&'a str> {
    primary
        .filter(|n| names.contains(n))
        .or_else(|| geometry_column_by_name(names))
        .or_else(|| columns.first().map(String::as_str))
}

fn geometry_columns(
    schema: &Schema,
    geo: Option<&Value>,
    metadata: Option<&ParquetMetaData>,
) -> Vec<String> {
    schema
        .fields()
        .iter()
        .filter(|f| {
            is_geoarrow(f)
                || geo
                    .and_then(|g| g.get("columns"))
                    .and_then(|c| c.get(f.name()))
                    .is_some()
                || metadata
                    .is_some_and(|md| find_native_geometry_leaf_column(md, f.name()).is_some())
        })
        .map(|f| f.name().clone())
        .collect()
}

/// Whether `field` says itself which geometry encoding it holds.
pub(crate) fn is_geoarrow(field: &Field) -> bool {
    let name = field.metadata().get(EXTENSION_NAME);
    name.is_some_and(|n| n.starts_with("geoarrow"))
}

/// `schema` with the `GeoArrow` extension name on column `primary` when only
/// the `geo` key gives it a native encoding of GeoParquet 1.1: a reader of the
/// column's type alone cannot tell a line from a `MultiPoint`.
///
/// # Errors
/// The column is not stored as declared. WKB and WKT of any length are let
/// through: they say themselves what they hold.
fn with_declared_encoding(
    schema: &Schema,
    geo: Option<&Value>,
    primary: Option<usize>,
) -> Result<Schema> {
    let unmarked = || Ok(schema.clone());
    let Some(index) = primary else {
        return unmarked();
    };
    let field = schema.field(index);
    let encoding = geo.and_then(|g| g["columns"][field.name()]["encoding"].as_str());
    let Some(encoding) = encoding else {
        return unmarked();
    };
    let bytes = matches!(field.data_type(), DataType::FixedSizeBinary(_));
    if !(bytes || field.data_type().is_nested()) || is_geoarrow(field) {
        return unmarked();
    }
    let lists = match encoding {
        "point" => Some(0),
        "linestring" | "multipoint" => Some(1),
        "polygon" | "multilinestring" => Some(2),
        "multipolygon" => Some(3),
        _ => None,
    };
    if !lists.is_some_and(|lists| holds_coordinates(field.data_type(), lists)) {
        return Err(GeoParquetReadError::UnsupportedGeometryType {
            data_type: format!(
                "the geo metadata gives column {:?} the encoding {encoding:?}, but the file \
                 stores it as {}. Rewrite the file with `gpio convert`",
                field.name(),
                field.data_type()
            ),
        }
        .into());
    }
    let mut metadata = field.metadata().clone();
    metadata.insert(EXTENSION_NAME.into(), format!("geoarrow.{encoding}"));
    let marked = field.clone().with_metadata(metadata);
    Ok(with_field(schema, index, Arc::new(marked)))
}

fn with_field(schema: &Schema, index: usize, field: FieldRef) -> Schema {
    let mut fields: Vec<FieldRef> = schema.fields().iter().cloned().collect();
    fields[index] = field;
    Schema::new_with_metadata(fields, schema.metadata().clone())
}

/// Whether a value of the native geometry column `array` that is not null
/// itself holds a null: a part, or a coordinate on the map (not `z` or `m`).
fn null_inside(array: &dyn Array) -> bool {
    fn in_list<O: OffsetSizeTrait>(list: &GenericListArray<O>) -> bool {
        let (first, last) = (list.value_offsets()[0], list.value_offsets()[list.len()]);
        let values = list
            .values()
            .slice(first.as_usize(), (last - first).as_usize());
        values.null_count() > 0 || null_inside(&values)
    }
    match array.data_type() {
        DataType::List(_) => in_list(array.as_list::<i32>()),
        DataType::LargeList(_) => in_list(array.as_list::<i64>()),
        // The axes of a null point are null too.
        DataType::Struct(_) => array.as_struct().columns().iter().take(2).any(|axis| {
            axis.null_count() > 0 && (0..array.len()).any(|i| array.is_valid(i) && axis.is_null(i))
        }),
        DataType::FixedSizeList(_, _) => {
            let points = array.as_fixed_size_list();
            points.values().null_count() > 0
                && points
                    .iter()
                    .flatten()
                    .any(|point| point.slice(0, point.len().min(2)).null_count() > 0)
        }
        _ => false,
    }
}

/// Whether `data_type` is `lists` lists deep around the coordinates of
/// GeoParquet 1.1: a struct of doubles that starts with `x` and `y`.
fn holds_coordinates(data_type: &DataType, lists: usize) -> bool {
    match data_type {
        DataType::List(f) | DataType::LargeList(f) if lists > 0 => {
            holds_coordinates(f.data_type(), lists - 1)
        }
        DataType::Struct(axes) => {
            let names: Vec<&str> = axes.iter().map(|f| f.name().as_str()).collect();
            lists == 0
                && matches!(
                    names[..],
                    ["x", "y"] | ["x", "y", "z" | "m"] | ["x", "y", "z", "m"]
                )
                && axes.iter().all(|f| *f.data_type() == DataType::Float64)
        }
        _ => false,
    }
}

fn property_indices(
    schema: &Schema,
    geometry_index: Option<usize>,
    geometry_columns: &[String],
    covering: Option<&CoveringSpec>,
) -> Vec<usize> {
    let geometry = geometry_index.map(|i| schema.field(i).name().as_str());
    schema
        .fields()
        .iter()
        .enumerate()
        .filter(|(i, f)| {
            Some(*i) != geometry_index
                && !geometry_columns.contains(f.name())
                && !crate::overview::levels::is_own_column(f)
                && (!schema
                    .metadata()
                    .contains_key(crate::overview::level::OVERVIEWS_KEY)
                    || !crate::overview::levels::is_unpublished_column(f))
                && !crate::overview::writer::is_covering_column(
                    f,
                    geometry,
                    covering
                        .and_then(|c| c.xmin_path.first())
                        .map(String::as_str),
                )
        })
        .map(|(i, _)| i)
        .collect()
}

fn resolve_crs(
    geo: Option<&Value>,
    selected: Option<&str>,
    native: Option<&LogicalType>,
    diagnostics: &Diagnostics,
) -> CrsInfo {
    if let Some(col) = geo
        .and_then(|g| g.get("columns"))
        .and_then(|c| c.get(selected?))
    {
        crs_from_column(col, diagnostics)
    } else if let Some(lt) = native {
        let id = match lt {
            LogicalType::Geometry(g) => g.crs.as_deref(),
            LogicalType::Geography(g) => g.crs.as_deref(),
            _ => None,
        };
        match id {
            None => CrsInfo::wgs84(),
            Some(id) => CrsInfo::from_identifier(id),
        }
    } else {
        let reason = match geo {
            None => CrsWarning::NoGeoMetadata,
            Some(g) if !g.get("columns").is_some_and(Value::is_object) => CrsWarning::NoColumns,
            Some(_) => {
                CrsWarning::MissingColumn(selected.unwrap_or(DEFAULT_GEOMETRY_COLUMN).to_owned())
            }
        };
        diagnostics.once(Diagnostic::CrsMetadata { count: 1, reason });
        CrsInfo::wgs84_assumed()
    }
}

/// The columns of the overview `schema` an earlier convert renamed, with the
/// name each publishes under: its first, where no other column has that.
pub(crate) fn first_names(schema: &Schema) -> HashMap<String, String> {
    publication_names(schema, &renamed_columns(schema), &HashSet::new())
}

/// The name the overview `schema` has for the column that is `name` in its
/// data; `None` if that is `name` itself, or no column of it.
pub(crate) fn exact_file_name(schema: &Schema, name: &str) -> Option<String> {
    if has_data_column(schema, |n| n == name) {
        return None;
    }
    (renamed_columns(schema).into_iter())
        .find(|(file, source)| source == name && schema.index_of(file).is_ok())
        .map(|(file, _)| file)
}

/// [`exact_file_name`], else the one that differs only in case.
pub(crate) fn file_name(schema: &Schema, name: &str) -> Option<String> {
    exact_file_name(schema, name).or_else(|| {
        if has_data_column(schema, |n| n.eq_ignore_ascii_case(name)) {
            return None;
        }
        let mut found = (renamed_columns(schema).into_iter()).filter(|(file, source)| {
            source.eq_ignore_ascii_case(name) && schema.index_of(file).is_ok()
        });
        let (file, _) = found.next()?;
        found.next().is_none().then_some(file)
    })
}

/// The name the column `file` of the overview `schema` has in its data, for a
/// message.
pub(crate) fn data_name(schema: &Schema, file: &str) -> String {
    let source = renamed_columns(schema).remove(file);
    source.unwrap_or_else(|| file.to_owned())
}

/// The columns `name` may mean, by the names they have in the data of
/// `schema`, if none has that name and more than one differs from it only in
/// case.
pub(crate) fn ambiguous_columns(schema: &Schema, name: &str) -> Option<Vec<String>> {
    let renames = renamed_columns(schema);
    let mut found = Vec::new();
    for field in schema.fields() {
        let source = renames.get(field.name()).unwrap_or(field.name());
        if crate::overview::levels::is_own_column(field) {
            continue;
        } else if source == name || field.name() == name {
            return None;
        } else if source.eq_ignore_ascii_case(name) {
            found.push(source.clone());
        }
    }
    (found.len() > 1).then_some(found)
}

fn has_data_column(schema: &Schema, is: impl Fn(&str) -> bool) -> bool {
    (schema.fields().iter()).any(|f| is(f.name()) && !crate::overview::levels::is_own_column(f))
}

fn primary_name(geo: &Value) -> Option<&str> {
    geo.get("primary_column").and_then(Value::as_str)
}

fn geometry_column_by_name<'a>(names: &[&'a str]) -> Option<&'a str> {
    names
        .iter()
        .find(|n| **n == DEFAULT_GEOMETRY_COLUMN)
        .or_else(|| names.iter().find(|n| n.contains("geom")))
        .copied()
}

/// Internal structures for parsing GeoParquet JSON metadata.
#[derive(Debug, Deserialize)]
struct GeoMetadata {
    columns: HashMap<String, ColumnMetadata>,
    #[serde(default)]
    primary_column: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ColumnMetadata {
    #[serde(default)]
    covering: Option<CoveringMetadata>,
}

#[derive(Debug, Deserialize)]
struct CoveringMetadata {
    bbox: Option<BboxCovering>,
}

#[derive(Debug, Deserialize)]
struct BboxCovering {
    xmin: Vec<String>,
    ymin: Vec<String>,
    xmax: Vec<String>,
    ymax: Vec<String>,
}

/// Parse the covering specification from GeoParquet geo metadata JSON, for
/// ONE named geometry column.
///
/// # Arguments
///
/// * `geo_json` - The JSON string from the "geo" key-value metadata
/// * `geom_column` - the column whose covering is wanted: for pruning, the
///   column the rest of the pipeline will actually read
///   (`ResolvedSchema::geometry_name`). `None` means the caller has no
///   column in hand, and then the spec-REQUIRED `primary_column` is the only
///   thing consulted.
///
/// There is deliberately **no** "first column that happens to declare a
/// covering" fallback (#519). A file with a `centroid` covering beside a
/// `geom_shape` the pipeline reads got pruned on the centroid's envelope —
/// silent data loss — and, with two covered columns, the fallback scanned a
/// `HashMap`'s values, so *which* wrong column won varied run to run. A
/// column with no covering of its own simply has no tier-1 bounds; the row
/// group is then read, which is always correct.
///
/// # Returns
///
/// `Ok(Some(CoveringSpec))` if that column declares a valid covering,
/// `Ok(None)` if it does not (or is absent from the metadata),
/// `Err` if the JSON is malformed.
///
/// # Errors
///
/// Returns [`Error::GeoParquetRead`] if `geo_json` is not valid geo metadata
/// JSON.
pub(crate) fn parse_covering_metadata(
    geo_json: &str,
    geom_column: Option<&str>,
) -> Result<Option<CoveringSpec>> {
    let metadata: GeoMetadata =
        serde_json::from_str(geo_json).map_err(GeoParquetReadError::GeoMetadataJson)?;

    let name = geom_column.or(metadata.primary_column.as_deref());
    let Some(column) = name.and_then(|n| metadata.columns.get(n)) else {
        return Ok(None);
    };

    let Some(covering) = &column.covering else {
        return Ok(None);
    };

    let Some(bbox) = &covering.bbox else {
        return Ok(None);
    };

    Ok(Some(CoveringSpec::new(
        bbox.xmin.clone(),
        bbox.ymin.clone(),
        bbox.xmax.clone(),
        bbox.ymax.clone(),
    )))
}

/// What a `geo` metadata `version` field says about how safely this reader
/// can interpret the rest of the metadata (#451).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GeoVersionDisposition {
    /// A GeoParquet spec this reader knows: major 1 (1.0/1.1) or major 2
    /// (parquet-native geometry types, which the Parquet `LogicalType`
    /// readers handle — see #518).
    Known,
    /// The spec-required `version` field is absent.
    Missing,
    /// A major this reader does not know (a future 3.x, a pre-1.0 beta), or
    /// a string that is not a version at all. The metadata is still read
    /// best-effort, but fields may be misread.
    Unknown,
}

/// Classify a `geo` metadata `version` string (#451).
///
/// The major is everything before the first `.` or `-`, so pre-release
/// suffixes ("1.0.0-beta.1") classify by their major like releases do.
pub(crate) fn geo_version_disposition(version: Option<&str>) -> GeoVersionDisposition {
    let Some(version) = version else {
        return GeoVersionDisposition::Missing;
    };
    let major = version.trim().split(['.', '-']).next().unwrap_or("");
    match major.parse::<u32>() {
        Ok(1 | 2) => GeoVersionDisposition::Known,
        _ => GeoVersionDisposition::Unknown,
    }
}

/// The GeoParquet version verdict of a whole input (#708).
///
/// Carried by the report and serialized as `{"status": "missing" | "known" | "unknown" |
/// "mixed", "version": ...}`: `version` is the version string for `known`
/// and `unknown`, the sorted distinct versions (`null` for a part with
/// none) for `mixed`, and absent for `missing`. `known` means every part
/// resolves to the same version, and its major is one this reader knows
/// (1, 2). A part resolves to its `geo.version`, or to "2.0.0" when it has no
/// such field but a native Parquet geometry column (native input implies 2.0).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
#[serde(tag = "status", content = "version", rename_all = "snake_case")]
pub enum GeoVersion {
    /// No part declares a version.
    Missing,
    /// All parts declare this one version, of a known major.
    Known(String),
    /// All parts declare this one version, of a major this reader does not know.
    Unknown(String),
    /// The parts disagree (including some declaring none).
    Mixed(Vec<Option<String>>),
}

impl GeoVersion {
    /// Fold the per-part versions (one item per part, in any order).
    pub(crate) fn of_parts<S: AsRef<str>>(parts: impl IntoIterator<Item = Option<S>>) -> Self {
        let owned: Vec<Option<String>> = parts
            .into_iter()
            .map(|v| v.map(|s| s.as_ref().to_owned()))
            .collect();
        let distinct: std::collections::BTreeSet<Option<&str>> =
            owned.iter().map(Option::as_deref).collect();
        match distinct.iter().next().copied() {
            Some(first) if distinct.len() == 1 => match first {
                None => Self::Missing,
                Some(v) if geo_version_disposition(Some(v)) == GeoVersionDisposition::Known => {
                    Self::Known(v.to_owned())
                }
                Some(v) => Self::Unknown(v.to_owned()),
            },
            _ => Self::Mixed(distinct.iter().map(|v| v.map(str::to_owned)).collect()),
        }
    }
}

/// The `geo` metadata's declared `version`, the one source for both the
/// warning and the report. A non-string value (`1.1`, `true`, `null`) is
/// present but not a version string: it is kept as `"non-string <json>"`,
/// which classifies as unknown, never as missing (#708).
fn declared_version(geo_json: &Value) -> Option<String> {
    match geo_json.get("version")? {
        Value::String(s) => Some(s.clone()),
        other => Some(format!("non-string {other}")),
    }
}

/// Warn (once per run) when a `geo` metadata `version` is missing or
/// names a spec this reader does not know (#451). A warning, never an error:
/// the fields read from the metadata (`primary_column`, `crs`, `bbox`,
/// `covering`) are read best-effort and a future spec most likely still
/// carries them, so rejecting the file outright would refuse inputs that
/// parse fine — matching the issue's "hard-warn on unknown majors" ask.
///
/// A native geometry column implies GeoParquet 2.0, so a `geo` key without a
/// `version` is not worth a warning there (the report says "2.0.0" too).
fn warn_geo_version(
    geo_json: &Value,
    native_implies_2: bool,
    diagnostics: &crate::diagnostics::Diagnostics,
) {
    // A non-string `version` (`1.1`, `true`, an object) is present but not a
    // version: unknown, not "missing" (#708).
    let version = declared_version(geo_json);
    match geo_version_disposition(version.as_deref()) {
        GeoVersionDisposition::Known => {}
        GeoVersionDisposition::Missing if native_implies_2 => {}
        GeoVersionDisposition::Missing => {
            diagnostics.once(crate::diagnostics::Diagnostic::CrsMetadata {
                count: 1,
                reason: crate::diagnostics::CrsWarning::MissingVersion,
            });
        }
        GeoVersionDisposition::Unknown => {
            // The version is untrusted input headed for a log line;
            // {:?} escapes it and the cap keeps a pathological value short.
            let shown: String = version.unwrap_or_default().chars().take(64).collect();
            diagnostics.once(crate::diagnostics::Diagnostic::CrsMetadata {
                count: 1,
                reason: crate::diagnostics::CrsWarning::UnknownVersion(shown),
            });
        }
    }
}

/// Parse a `geo` key's JSON. Invalid JSON and valid JSON that is not an
/// object (`[]`, `null`, `42`) are the same hard error (#708).
pub(crate) fn parse_geo_json(json: &str) -> Result<Value> {
    let v: Value = serde_json::from_str(json).map_err(GeoParquetReadError::GeoMetadataJson)?;
    if !v.is_object() {
        return Err(GeoParquetReadError::GeoMetadataNotObject.into());
    }
    Ok(v)
}

/// Extract CRS information from already-parsed parquet key-value metadata.
///
/// The metadata-only core of [`extract_crs`], shared with input paths that
/// have a parsed footer in hand already (e.g. remote inputs, #210, where the
/// footer was range-fetched once and re-opening the file would cost another
/// round trip).
///
/// # Errors
///
/// Returns [`Error::GeoParquetRead`] if the geo metadata JSON is malformed.
pub(crate) fn crs_info_from_kv_metadata(
    kv_metadata: Option<&Vec<tylertoo_io::KeyValue>>,
    diagnostics: &Diagnostics,
) -> Result<CrsInfo> {
    // Look for the "geo" key in key-value metadata
    let Some(kv_metadata) = kv_metadata else {
        // No metadata at all - assume WGS84 with warning
        diagnostics.once(Diagnostic::CrsMetadata {
            count: 1,
            reason: CrsWarning::NoKeyValueMetadata,
        });
        return Ok(CrsInfo::wgs84_assumed());
    };

    let geo_value = kv_metadata
        .iter()
        .find(|kv| kv.key.to_lowercase() == "geo")
        .and_then(|kv| kv.value.as_ref());

    let Some(geo_json_str) = geo_value else {
        // No geo metadata - assume WGS84 with warning
        diagnostics.once(Diagnostic::CrsMetadata {
            count: 1,
            reason: CrsWarning::NoGeoMetadata,
        });
        return Ok(CrsInfo::wgs84_assumed());
    };

    // Parse the geo metadata JSON
    let geo_json = parse_geo_json(geo_json_str)?;

    // #451: flag a `geo.version` from a spec this reader does not know
    // before interpreting any of its fields.
    warn_geo_version(&geo_json, false, diagnostics);

    let primary_column = primary_name(&geo_json).unwrap_or(DEFAULT_GEOMETRY_COLUMN);

    // Get the columns object
    let Some(columns) = geo_json.get("columns").and_then(Value::as_object) else {
        diagnostics.once(Diagnostic::CrsMetadata {
            count: 1,
            reason: CrsWarning::NoColumns,
        });
        return Ok(CrsInfo::wgs84_assumed());
    };

    // Get the primary column's metadata
    let Some(column_meta) = columns.get(primary_column) else {
        diagnostics.once(Diagnostic::CrsMetadata {
            count: 1,
            reason: CrsWarning::MissingColumn(primary_column.to_owned()),
        });
        return Ok(CrsInfo::wgs84_assumed());
    };

    Ok(crs_from_column(column_meta, diagnostics))
}

fn crs_from_column(column_meta: &Value, diagnostics: &Diagnostics) -> CrsInfo {
    // Extract CRS - can be a string identifier or PROJJSON object
    let crs = column_meta.get("crs");

    match crs {
        None => {
            // No CRS specified - GeoParquet spec says this means WGS84
            CrsInfo::wgs84()
        }
        Some(Value::Null) => {
            // Explicit null means "no CRS assigned" (spec-distinct from an
            // omitted key = OGC:CRS84), but real-world writers (Spark/Sedona,
            // e.g. the FTW predictions collection) emit it on lon/lat data.
            // Assume CRS84 unless the declared bbox proves the coordinates
            // can't be degrees.
            let bbox_plausible_degrees = column_meta
                .get("bbox")
                .and_then(Value::as_array)
                .and_then(|b| {
                    let v: Vec<f64> = b.iter().filter_map(Value::as_f64).collect();
                    // GeoParquet orders a 2D bbox [xmin, ymin, xmax, ymax]
                    // and a 3D one [xmin, ymin, zmin, xmax, ymax, zmax], so
                    // the x/y maxima move. Reading a 6-element bbox with the
                    // 2D offsets compares a *z* minimum against +-180 and an
                    // x maximum against +-90, which rejects any lon/lat file
                    // east of 90E -- e.g. a Sedona-written Tokyo extract
                    // with "crs": null and bbox
                    // [139.6, 35.6, 0.0, 139.8, 35.8, 50.0].
                    let idx: Option<[usize; 4]> = match v.len() {
                        4 => Some([0, 1, 2, 3]),
                        6 => Some([0, 1, 3, 4]),
                        // Any other length is not a bbox we understand;
                        // treat it as absent rather than guessing offsets.
                        _ => None,
                    };
                    idx.map(|[xmin, ymin, xmax, ymax]| {
                        v[xmin] >= -180.0 && v[xmax] <= 180.0 && v[ymin] >= -90.0 && v[ymax] <= 90.0
                    })
                })
                // No (or malformed) bbox: nothing to check against — match
                // the missing-geo-metadata precedent and assume.
                .unwrap_or(true);
            if bbox_plausible_degrees {
                diagnostics.once(Diagnostic::CrsMetadata {
                    count: 1,
                    reason: CrsWarning::NullCrsDegrees,
                });
                CrsInfo::wgs84_assumed()
            } else {
                diagnostics.once(Diagnostic::CrsMetadata {
                    count: 1,
                    reason: CrsWarning::NullCrsUnknown,
                });
                CrsInfo::unknown()
            }
        }
        Some(Value::String(crs_str)) => {
            // Simple CRS identifier (e.g., "EPSG:4326")
            CrsInfo::from_identifier(crs_str)
        }
        Some(crs_obj @ Value::Object(_)) => {
            // PROJJSON object
            let is_wgs84 = is_wgs84_projjson(crs_obj);
            let name = crs_obj.get("name").and_then(Value::as_str);
            let id_str = crs_obj.get("id").map(|id| {
                let authority = id.get("authority").and_then(Value::as_str).unwrap_or("");
                let code = id
                    .get("code")
                    .map(|c| {
                        c.as_str()
                            .map(|s| s.to_string())
                            .or_else(|| c.as_i64().map(|n| n.to_string()))
                            .unwrap_or_default()
                    })
                    .unwrap_or_default();
                format!("{}:{}", authority, code)
            });

            CrsInfo {
                identifier: id_str.or_else(|| name.map(|n| n.to_string())),
                is_wgs84,
                name: name.map(|s| s.to_string()),
                assumed_wgs84: false,
            }
        }
        Some(other) => {
            diagnostics.once(Diagnostic::CrsMetadata {
                count: 1,
                reason: CrsWarning::UnexpectedFormat(format!("{other:?}")),
            });
            CrsInfo::unknown()
        }
    }
}

pub(crate) fn publication_names(
    schema: &Schema,
    renames: &BTreeMap<String, String>,
    suppressed: &HashSet<String>,
) -> HashMap<String, String> {
    // Names already spoken for by a column that will publish under its own
    // schema name. `level` and `input_row` are excluded because the export
    // drops them, which is precisely what frees the name for restoration; a
    // suppressed counter is excluded for the same reason.
    let occupied: HashSet<String> = schema
        .fields()
        .iter()
        .filter(|f| {
            !crate::overview::levels::is_unpublished_column(f) && !suppressed.contains(f.name())
        })
        .map(|f| f.name().to_ascii_lowercase())
        .collect();

    // Fold rather than filter: each accepted restoration *takes* its source
    // name, so the next one sees it. Two columns can be renamed away from
    // one source name — `resolve_reserved_column_collisions` iterates
    // fields, not distinct names, so an input carrying two columns both
    // called `level` yields `{"level_": "level", "level__": "level"}` —
    // and restoring both would put the same key on a feature twice, which
    // is worse than the renamed name and worse than what `main` produces
    // for that input. `HashSet::insert` returning false covers the
    // already-a-column case and the already-restored case in one check.
    // `renames` is a `BTreeMap`, so which of the two wins is deterministic.
    let mut occupied = occupied;
    let mut restored: HashMap<String, String> = HashMap::new();
    for (renamed, source) in renames {
        // Only touch columns this file actually has.
        if schema.column_with_name(renamed).is_none() {
            continue;
        }
        if !occupied.insert(source.to_ascii_lowercase()) {
            continue;
        }
        restored.insert(renamed.clone(), source.clone());
    }

    restored
}

#[cfg(test)]
mod tests;

/// Parquet leaf-column index of `geom_column`'s GeoParquet 2.0 geometry
/// annotation (`LogicalType::Geometry` / `Geography`) — no "geo" JSON
/// required, which is exactly the shape of a pure GeoParquet 2.0 file.
///
/// The leaf MUST belong to `geom_column` (matched on the schema path's root
/// component): a file with several annotated columns — say a `centroid`
/// alongside the real `geom_shape` — otherwise prunes on whichever envelope
/// happens to come first in schema order while the pipeline reads a
/// different column, silently dropping every matching feature (#518). No
/// match means no tier-2 pruning, never a guess.
pub(crate) fn find_native_geometry_leaf_column(
    metadata: &ParquetMetaData,
    geom_column: &str,
) -> Option<(usize, LogicalType)> {
    let schema = metadata.file_metadata().schema_descr();

    (0..schema.num_columns()).find_map(|col_idx| {
        let col = schema.column(col_idx);
        let lt = col.logical_type_ref()?;
        if !matches!(lt, LogicalType::Geometry(_) | LogicalType::Geography(_)) {
            return None;
        }
        // `parts()[0]` is the root field: the leaf itself for a top-level
        // primitive column, the enclosing field for a nested one.
        if col.path().parts().first().map(String::as_str) != Some(geom_column) {
            return None;
        }
        Some((col_idx, lt.clone()))
    })
}

/// CRS classification for `LogicalType::Geometry(crs)` / `Geography(crs)`
/// annotations, mapped onto the two CRSs [`crate::overview::level::Crs`]
/// supports. `None` means "unresolvable" and
/// [`native_geo_crs_matches`] turns that into "never guess" — tier-2
/// pruning is skipped entirely.
///
/// Delegates to [`crate::quality::classify_crs_identifier`], the single
/// classifier shared with the legacy "geo" JSON path (#518).
fn crs_identifier_kind(id: &str) -> Option<Crs> {
    match crate::quality::classify_crs_identifier(id) {
        crate::quality::CrsKind::Wgs84 => Some(Crs::Epsg4326),
        crate::quality::CrsKind::WebMercator => Some(Crs::Epsg3857),
        crate::quality::CrsKind::Unknown => None,
    }
}

/// Whether a native geometry column's declared CRS is consistent with
/// `session_crs` — the CRS the rest of the conversion has already committed
/// to via [`crate::overview::convert::detect_crs_from_kv`]. Tier-2 pruning
/// is only safe when this holds; the caller must fall through to tier 3
/// (read everything) rather than guess (#497).
///
/// DIVERGENCE FROM TIPPECANOE (N/A — no tippecanoe equivalent; this is a
/// GeoParquet 2.0 concern): a `Geography` column is excluded
/// unconditionally. Its edges interpolate along the sphere (non-planar), so
/// a corner-only AABB test does not necessarily bound the true shape the
/// way it does for a planar `Geometry` column — a great-circle arc can bulge
/// outside the box its endpoints describe. Conservative: never prune it.
pub(crate) fn native_geo_crs_matches(logical_type: &LogicalType, session_crs: Crs) -> bool {
    let LogicalType::Geometry(g) = logical_type else {
        return false;
    };
    let resolved = match &g.crs {
        None => Some(Crs::Epsg4326), // unset ⇒ OGC:CRS84 per the Parquet spec
        Some(s) => crs_identifier_kind(s),
    };
    resolved == Some(session_crs)
}
