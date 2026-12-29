//! `tiles --layer-column` (#821): one input, one MVT layer per value of a
//! column. This is tippecanoe's per-feature `tippecanoe.layer`, and what
//! geoparquet-io's `--layer-by-column` sets on each feature.
//!
//! It is a thin layer over pyramid composition (#385/#392). The input is
//! read once and its rows are split by value into per-layer staged
//! GeoParquet files. Each file then runs the ordinary `tiles` chain with the
//! caller's options, and [`crate::pyramid::merge_bands_with_options`]
//! concatenates the layers tile by tile. So each layer has its own ladder:
//! the density budget, thinning and coalescing run per layer, as for
//! separate tippecanoe inputs. Oversized joined tiles run one joint size valve. Each layer is generalized
//! independently, so the overview spec's one-dataset-per-file rule holds.
//!
//! - A null value, or one that is blank after trimming, goes to
//!   [`UNKNOWN_LAYER`]. Any other value is trimmed and used as the layer name.
//!   This matches gpio's tippecanoe pipeline.
//! - The column decides the layer and is not written as a property;
//!   tippecanoe does not write `tippecanoe.layer` either.
//! - The size caps apply to the combined tile. Only oversized joins reread
//!   retained overviews and run the size valve across all layers.
//! - DIVERGENCE FROM TIPPECANOE: density gaps are taken from the layer's
//!   previous member in the tile rather than one global stream across layers.
//! - At most [`MAX_LAYERS`] layers.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow_array::{Array, RecordBatch, StringArray, UInt32Array};
use arrow_schema::{DataType, SchemaRef};
use serde::Serialize;

use super::convert::{ConvertError, PlanReport};
use super::read::{read_staged, ReadFlow};
use super::tiles::{TilesError, TilesInput, TilesOptions, TilesOutcome, TilesReport};
use crate::atomic_output::{PendingOutput, Reserved};
use crate::input::InputError;
use crate::input_set::{ConvertSource, ReadPlan};
use crate::pyramid::{Band, BandMergeOptions};
use crate::tile::TileBounds;

mod plan_dir;
pub(super) use plan_dir::{is_ours as is_plan_entry, remove};

/// The layer a null or blank value goes to.
pub const UNKNOWN_LAYER: &str = "_unknown";

/// The most layers one `--layer-column` run builds.
///
/// Each layer is a full convert and export with its own temporary overview
/// and archive, and the split holds one open writer per layer. Even a fine
/// categorical split (land-cover classes, admin levels, years) stays well
/// under 64. A column with more values than that is probably an id or a
/// free-text field, and building thousands of layers would take hours
/// before anything failed. Subset the input with `--filter`, or route by a
/// coarser column.
pub const MAX_LAYERS: usize = 64;

/// Why a `--layer-column` split could not run.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum LayerColumnError {
    /// The column is not in the input.
    #[error("--layer-column {name:?} is not a column of the input (columns: {available})")]
    #[non_exhaustive]
    MissingColumn {
        /// The requested column.
        name: String,
        /// The input's columns, comma-separated.
        available: String,
    },
    /// The column's type cannot name a layer.
    #[error(
        "--layer-column {name:?} is {data_type}; a layer column must hold strings, integers \
         or booleans"
    )]
    #[non_exhaustive]
    UnsupportedType {
        /// The column.
        name: String,
        /// Its Arrow type.
        data_type: String,
    },
    /// The column has more distinct values than [`MAX_LAYERS`].
    #[error(
        "--layer-column {name:?} has more than {limit} distinct values; each value becomes a \
         layer with its own convert and export. Route by a coarser column, or subset the \
         input with --filter"
    )]
    #[non_exhaustive]
    TooManyLayers {
        /// The column.
        name: String,
        /// [`MAX_LAYERS`].
        limit: usize,
    },
    /// Reading the input failed.
    #[error(transparent)]
    Input(#[from] InputError),
    /// Writing a staged layer file failed.
    #[error(
        "failed to stage the rows of layer {layer:?} in {}: {message}",
        crate::input::redact_path(dir)
    )]
    #[non_exhaustive]
    Stage {
        /// The layer being written.
        layer: String,
        /// Where the staged files go.
        dir: std::path::PathBuf,
        /// The underlying error.
        message: String,
    },
}

impl crate::error::Classify for LayerColumnError {
    fn kind(&self) -> crate::error::ErrorKind {
        match self {
            Self::MissingColumn { .. }
            | Self::UnsupportedType { .. }
            | Self::TooManyLayers { .. } => crate::error::ErrorKind::Input,
            Self::Input(e) => e.kind(),
            Self::Stage { .. } => crate::error::ErrorKind::Runtime,
        }
    }
}

/// One layer of a `--layer-column` run: its name, how many input rows it
/// took, and its own convert and export reports. Row numbers in those
/// reports count that layer's rows, in input order.
#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct LayerReport {
    /// The MVT layer name.
    pub layer: String,
    /// Input rows routed to this layer, after `--filter`, `--bbox` and `--mask`.
    pub input_rows: u64,
    /// The layer's convert and export.
    #[serde(flatten)]
    pub report: TilesReport,
}

/// One layer of a layered plan ([`PlanReport::layers`]).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct LayerPlanReport {
    /// The MVT layer name.
    pub layer: String,
    /// The layer's own plan.
    #[serde(flatten)]
    pub plan: PlanReport,
}

/// What a `--layer-column` run produced: one report per layer, in layer
/// name order, and the merged archive's totals.
#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct LayeredReport {
    /// The column the layers were routed by.
    pub layer_column: String,
    /// Every layer that produced tiles.
    pub layers: Vec<LayerReport>,
    /// Layers whose features all generalized or filtered away, with no
    /// tiles to merge.
    pub empty_layers: Vec<String>,
    /// Input rows `--filter`, `--bbox` or `--mask` dropped before the split, in no
    /// layer.
    pub filtered_rows: u64,
    /// Distinct tiles in the merged archive.
    pub total_tiles: usize,
    /// The last zoom each layer that had rows has a level for.
    #[serde(skip)]
    pub(crate) last_zooms: BTreeMap<String, u8>,
    /// A multipart input's schema warnings (each layer reads a copy of the
    /// first part's footer), those of each layer in `empty_layers`, then the
    /// merge's own.
    pub diagnostics: Vec<crate::diagnostics::Diagnostic>,
}

/// The layer `value` routes to: [`UNKNOWN_LAYER`] for null or blank, else
/// the trimmed value.
fn layer_name(value: Option<&str>) -> &str {
    match value.map(str::trim) {
        Some(v) if !v.is_empty() => v,
        _ => UNKNOWN_LAYER,
    }
}

/// Whether a column of type `dt` can name layers.
fn routable(dt: &DataType) -> bool {
    match dt {
        // An all-null column (Arrow `Null`) routes every row to `_unknown`.
        DataType::Null
        | DataType::Utf8
        | DataType::LargeUtf8
        | DataType::Utf8View
        | DataType::Boolean => true,
        DataType::Dictionary(_, value) => routable(value),
        dt => dt.is_integer(),
    }
}

/// Narrow `source` to the columns a layer can use, and return the layers'
/// property selection: the caller's, without the routing column.
///
/// The default selection stages every column. Otherwise only the kept
/// properties are staged, with the geometry, its covering, the routing
/// column and what `filter` reads, and each layer includes exactly the
/// properties the caller kept.
fn stage_columns(
    source: &ConvertSource,
    convert: &super::convert::ConvertOptions,
    routing: usize,
    filter: Option<&super::filter::BoundFilter>,
) -> Result<super::properties::PropertySelection, ConvertError> {
    let convert = &super::convert::with_file_names(source, convert)?;
    let selection = &convert.properties;
    let schema = source.file_schema()?;
    let column = schema.field(routing).name();
    // Refused here, before the split, not by every layer after it.
    let geom = source.resolved_schema()?.geometry_index().ok_or_else(|| {
        ConvertError::NoGeometryColumn {
            input: source.display_name(),
        }
    })?;
    let mut layer = selection.clone();
    if selection.is_identity() {
        layer.exclude.push(column.clone());
        return Ok(layer);
    }
    // A knob reading an excluded property is refused here, before anything
    // is staged, as convert refuses it. The filter is not one: it runs
    // before the split, on the columns it reads.
    let required = super::convert::knob_columns(convert, &schema);
    let kept = selection.resolve(&schema, geom, &required, &mut |m| log::warn!("[tiles] {m}"))?;
    let properties = super::properties::property_indices(&schema, geom);
    let mut keep: Vec<usize> = (0..schema.fields().len())
        .filter(|i| kept.contains(i) || !properties.contains(i))
        .chain(std::iter::once(routing))
        .chain(filter.map_or(&[][..], |f| f.columns()).iter().copied())
        .collect();
    keep.sort_unstable();
    keep.dedup();
    source.restrict_columns(keep)?;
    let first = crate::resolved_schema::first_names(&schema);
    layer.include = Some(
        kept.iter()
            .filter(|&&i| i != geom && i != routing)
            .map(|&i| schema.field(i).name())
            // What the export options may name it by.
            .map(|name| first.get(name).unwrap_or(name).clone())
            .collect(),
    );
    layer.exclude.clear();
    layer.exclude_all = false;
    Ok(layer)
}

/// Refuse a knob that reads the routing column, which no layer keeps.
pub(super) fn check_knobs(
    convert: &super::convert::ConvertOptions,
    export: &super::export::ExportOptions,
    column: &str,
    schema: Option<&arrow_schema::Schema>,
) -> Result<(), super::config::ConfigError> {
    let mut knobs = schema.map_or_else(
        || super::convert::named_columns(convert),
        |s| super::convert::knob_columns(convert, s),
    );
    if let super::export::FeatureOrder::Column { name, .. } = &export.feature_order {
        knobs.push((name.clone(), "--feature-order".to_string()));
    }
    if let Some(name) = &export.feature_id {
        knobs.push((name.clone(), "--feature-id".to_string()));
    }
    for name in &export.string_properties {
        knobs.push((name.clone(), "--string-property".to_string()));
    }
    for rule in &export.property_min_zooms {
        knobs.push((rule.name.clone(), "--property-min-zoom".to_string()));
    }
    match knobs.into_iter().find(|(name, _)| name == column) {
        Some((name, knob)) => Err(super::config::ConfigError::LayerColumnReadByKnob { name, knob }),
        None => Ok(()),
    }
}

/// A layer's staged GeoParquet file while the split writes it.
struct StagedWriter {
    path: Reserved,
    pending: PendingOutput,
    writer: tylertoo_io::BatchWriter<std::fs::File>,
    rows: u64,
    /// Rows in the row group in progress.
    unflushed: usize,
}

impl StagedWriter {
    fn flush(&mut self) -> Result<(), tylertoo_io::ParquetError> {
        self.unflushed = 0;
        self.writer.flush()
    }
}

/// A layer's finished staged file.
struct Staged {
    name: String,
    path: PathBuf,
    rows: u64,
    /// Whether the layer draws at any zoom, as far as the run knows.
    planned: bool,
    /// Removes a split that is not kept.
    temp: Option<Reserved>,
}

/// What decides, before the split, which input rows reach a layer.
pub(crate) struct Gates {
    /// What the input's geometry is stored in.
    crs: super::level::Crs,
    pub(super) filter: Option<super::filter::BoundFilter>,
    pub(super) bbox: Option<super::convert::BboxQuery>,
    /// `--mask` (#826), tested per row as conversion tests it.
    pub(super) mask: Option<super::mask::MaskIndex>,
    /// The row groups whose footer statistics let the gates through.
    pub(super) row_groups: Option<crate::input_set::RowGroupSelection>,
}

impl Gates {
    /// `--filter`, `--bbox` and `--mask`, bound to the staged `schema`. They run once,
    /// before the split, so the filter may read the routing column and the
    /// layer limit counts only the rows they keep. The layers keep the bbox,
    /// which then passes every row.
    pub(super) fn new(
        source: &ConvertSource,
        schema: &arrow_schema::Schema,
        options: &super::convert::ConvertOptions,
    ) -> Result<Self, ConvertError> {
        let filter = super::convert::bind_attribute_filter(options, schema, &[])?;
        // An unsupported CRS is refused here, from the footer, not by every
        // layer after the split. The layers log the input's CRS warnings.
        let (crs, _) = super::convert::crs_from_resolved(
            source.resolved_schema()?,
            &source.display_name(),
            &crate::diagnostics::Diagnostics::silent(),
        )?;
        let bbox = options.bbox.map(|b| super::convert::BboxQuery::new(&b));
        let mask = options
            .mask
            .as_ref()
            .map(|m| {
                super::mask::load_projected(m, crs, &crate::diagnostics::Diagnostics::silent())
            })
            .transpose()?;
        let mask_query = super::mask::mask_query(mask.as_ref());
        let row_groups = super::stream::select_row_groups_streaming(
            source,
            bbox.as_ref(),
            mask_query.as_ref(),
            filter.as_ref(),
            None,
        )?;
        Ok(Self {
            crs,
            filter,
            bbox,
            mask: mask.map(|m| super::mask::MaskIndex::new(&m)),
            row_groups,
        })
    }
}

/// The input's GeoParquet version verdict over all its parts, and a
/// multipart input's schema warnings. A staged file carries the first
/// part's footer, so its layers would report that part's alone.
fn provenance(
    source: &ConvertSource,
) -> Result<
    (
        crate::resolved_schema::GeoVersion,
        Vec<crate::diagnostics::Diagnostic>,
    ),
    InputError,
> {
    let diagnostics = crate::diagnostics::Diagnostics::default();
    source.record_diagnostics(&diagnostics);
    let version = crate::resolved_schema::GeoVersion::of_parts(
        source
            .resolved_schemas()?
            .iter()
            .map(|r| r.declared_version()),
    );
    Ok((version, diagnostics.snapshot()))
}

/// Read `source` once and write each layer's rows that the filter and the
/// bbox keep, every column included, to its own GeoParquet file in `dir`.
/// Layers come back in name order, with the number of rows the two dropped.
/// A row whose geometry has no envelope (null, empty) is kept, for its
/// layer to account for.
///
/// Every writer's buffered row group counts against the run's memory
/// allowance under `convert.profile`; past it, the largest buffer is
/// flushed as a row group.
fn split(
    source: &ConvertSource,
    schema: &SchemaRef,
    idx: usize,
    gates: &Gates,
    dir: &Path,
    convert: &super::convert::ConvertOptions,
    row_group_rows: usize,
) -> Result<(Vec<Staged>, u64), TilesError> {
    let field = schema.field(idx);
    let column = field.name().as_str();
    let input = |e: InputError| TilesError::from(LayerColumnError::Input(e));
    let metadata = staged_metadata(source).map_err(input)?;
    // The writers buffer while the next window stages, so they get what the
    // staging leaves.
    let mut memory = super::memory::MemoryBudget::probe();
    let row_groups = gates.row_groups.as_ref();
    super::convert::prepare_staging(source, row_groups, convert);
    super::stream::reserve_rolling_stage(source, row_groups, None, &mut memory, convert.profile)
        .map_err(input)?;
    let budget = usize::try_from(memory.allowance(convert.profile)).unwrap_or(usize::MAX);
    let stage_err = |layer: &str, e: &dyn std::fmt::Display| LayerColumnError::Stage {
        layer: layer.to_string(),
        dir: dir.to_path_buf(),
        message: e.to_string(),
    };

    // A reprojected input's covering holds source-CRS boxes, and the
    // staged file declares none (see `staged_metadata`): a dedicated
    // covering column is not staged. One that is also a property stays.
    let resolved = source.resolved_schema().map_err(input)?;
    let reprojected = reprojects(source).map_err(input)?;
    let covering = resolved
        .covering()
        .filter(|_| reprojected)
        .and_then(|c| c.xmin_path.first())
        .filter(|root| {
            resolved
                .schema()
                .index_of(root)
                .is_ok_and(|i| !resolved.properties().contains(&i))
        })
        .and_then(|root| schema.index_of(root).ok());
    let kept: Vec<usize> = (0..schema.fields().len())
        .filter(|&i| Some(i) != covering)
        .collect();
    let staged_schema = Arc::new(
        schema
            .project(&kept)
            .map_err(|e| stage_err(field.name(), &e))?,
    );

    let (filter, bbox, mask) = (
        gates.filter.as_ref(),
        gates.bbox.as_ref(),
        gates.mask.as_ref(),
    );
    // The geometry column the bbox and mask test, restated in the staged schema.
    let geom = match (bbox, mask) {
        (None, None) => None,
        _ => source
            .resolved_schema()
            .map_err(input)?
            .geometry_name()
            .and_then(|name| schema.index_of(name).ok()),
    };
    let mut layers: BTreeMap<String, StagedWriter> = BTreeMap::new();
    // The rows of the row groups the gates prune count as dropped too.
    let count = |groups| source.selected_row_count(groups).map_err(input);
    let pruned = count(None)? - count(row_groups)?;
    let mut filtered = u64::try_from(pruned).unwrap_or(0);
    let plan = ReadPlan {
        batch_size: convert.read_batch_size,
        projection: None,
        row_groups,
    };
    let mut route = |batch: RecordBatch| -> Result<(), LayerColumnError> {
        // A multi-part source's parts may differ in nullability; write
        // every part under the union schema the source validated.
        let batch = RecordBatch::try_new(Arc::clone(schema), batch.columns().to_vec())
            .map_err(|e| stage_err(column, &e))?;
        let keep = filter.map(|f| f.eval_mask(&batch, &|i| i));
        let outside = match geom {
            Some(g) => outside_gates(&batch, (g, gates.crs), bbox, mask)
                .map_err(|e| stage_err(column, &e))?,
            None => Vec::new(),
        };
        let values = arrow_cast::cast(batch.column(idx), &DataType::Utf8)
            .map_err(|e| stage_err(column, &e))?;
        let values = values
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("cast to Utf8 yields a StringArray");
        let mut rows: BTreeMap<&str, Vec<u32>> = BTreeMap::new();
        for i in 0..values.len() {
            // SQL semantics: a row the filter cannot decide is dropped.
            if keep.as_ref().is_some_and(|k| k[i] != Some(true)) || outside.get(i) == Some(&true) {
                filtered += 1;
                continue;
            }
            let value = values.is_valid(i).then(|| values.value(i));
            rows.entry(layer_name(value)).or_default().push(i as u32);
        }
        for (name, take) in rows {
            if !layers.contains_key(name) {
                if layers.len() == MAX_LAYERS {
                    return Err(LayerColumnError::TooManyLayers {
                        name: field.name().clone(),
                        limit: MAX_LAYERS,
                    });
                }
                let staged =
                    open_staged(dir, &staged_schema, &metadata, convert.save_plan.is_some())
                        .map_err(|e| stage_err(name, &e))?;
                layers.insert(name.to_string(), staged);
            }
            let staged = layers.get_mut(name).expect("inserted above");
            let part = arrow_select::take::take_record_batch(&batch, &UInt32Array::from(take))
                .and_then(|p| p.project(&kept))
                .map_err(|e| stage_err(name, &e))?;
            staged.rows += part.num_rows() as u64;
            staged.unflushed += part.num_rows();
            staged
                .writer
                .write(&part)
                .map_err(|e| stage_err(name, &e))?;
            if staged.unflushed >= row_group_rows {
                staged.flush().map_err(|e| stage_err(name, &e))?;
            }
        }
        flush_over_budget(&mut layers, budget).map_err(|(name, e)| stage_err(&name, &e))?;
        Ok(())
    };
    let mut failed = None;
    read_staged(
        source,
        &plan,
        (memory, convert.profile),
        "--layer-column split",
        |batch| {
            Ok(match route(batch) {
                Ok(()) => ReadFlow::Continue,
                Err(e) => {
                    failed = Some(e);
                    ReadFlow::Stop
                }
            })
        },
    )
    .map_err(TilesError::Convert)?;
    if let Some(e) = failed {
        return Err(e.into());
    }

    let staged = layers
        .into_iter()
        .map(|(name, staged)| {
            staged.writer.close().map_err(|e| stage_err(&name, &e))?;
            staged.pending.publish().map_err(|e| stage_err(&name, &e))?;
            Ok(Staged {
                name,
                path: staged.path.to_path_buf(),
                rows: staged.rows,
                planned: true,
                temp: Some(staged.path),
            })
        })
        .collect::<Result<Vec<_>, LayerColumnError>>()?;
    Ok((staged, filtered))
}

/// The index of the routing column in `schema`, refusing a missing column or
/// one whose values cannot name a layer.
fn routing_column(schema: &arrow_schema::Schema, column: &str) -> Result<usize, LayerColumnError> {
    let moved = crate::resolved_schema::file_name(schema, column);
    let idx = super::filter::resolve_column(schema, moved.as_deref().unwrap_or(column))
        .ok_or_else(|| LayerColumnError::MissingColumn {
            name: column.to_string(),
            available: super::filter::data_column_names(schema),
        })?;
    let field = schema.field(idx);
    if !routable(field.data_type()) {
        return Err(LayerColumnError::UnsupportedType {
            name: crate::resolved_schema::data_name(schema, field.name()),
            data_type: field.data_type().to_string(),
        });
    }
    Ok(idx)
}

/// Per row of `batch`, whether its geometry (column `geom`, in `crs`) is one convert
/// drops as outside `--bbox` (its envelope misses `bbox`) or `--mask` (it
/// misses `mask`). A null or empty geometry is left for convert to count.
pub(super) fn outside_gates(
    batch: &RecordBatch,
    (geom, crs): (usize, super::level::Crs),
    bbox: Option<&super::convert::BboxQuery>,
    mask: Option<&super::mask::MaskIndex>,
) -> crate::Result<Vec<bool>> {
    let rows: Vec<usize> = (0..batch.num_rows()).collect();
    let field = batch.schema_ref().field(geom).clone();
    let array = geoarrow::array::from_arrow_array(batch.column(geom).as_ref(), &field)
        .map_err(|e| crate::GeoParquetReadError::decode("--layer-column bbox", e))?;
    let envelopes = |mask| {
        crate::batch_processor::visit_geoarrow_array(
            array.as_ref(),
            super::auto_zoom::SampledBboxes {
                rows: &rows,
                crs,
                mask,
            },
        )
    };
    let all = envelopes(None)?;
    // With a mask, a row it misses reads `None` where `all` reads `Some`.
    let kept = mask.map(|m| envelopes(Some(m))).transpose()?;
    Ok(all
        .iter()
        .enumerate()
        .map(|(i, b)| {
            b.is_some_and(|b| {
                bbox.is_some_and(|q| !q.intersects(&b))
                    || kept.as_ref().is_some_and(|k| k[i].is_none())
            })
        })
        .collect())
}

/// The footer metadata of every staged file, so that it reads like the
/// input: the input's own (the `geo` block above all), less the writer's
/// Arrow schema and the input's schema descriptor, which a property
/// selection makes stale (the reader derives one when it is absent).
///
/// A CRS that only a native `GEOMETRY` type declares (no `geo` key, or one
/// without the geometry column) is restated in the `geo` block, since the
/// staging writer cannot emit that type. Its identifier is copied verbatim:
/// the reader parses a `geo` string `crs` the way it parses the native one,
/// so the layers resolve, or refuse, the same CRS.
fn staged_metadata(source: &ConvertSource) -> Result<Vec<tylertoo_io::KeyValue>, InputError> {
    use serde_json::{json, Value};

    let mut metadata: Vec<_> = source
        .key_value_metadata()?
        .unwrap_or_default()
        .into_iter()
        .filter(|kv| kv.key != "ARROW:schema")
        .collect();
    let resolved = source.resolved_schema()?;
    let crs = resolved.crs_info();
    let Some(name) = resolved.geometry_name().filter(|_| !crs.assumed_wgs84) else {
        return Ok(metadata);
    };
    // #670: the staged rows are already lon/lat; the covering's boxes are
    // still in the source CRS, so the staged file declares none.
    let reprojected = reprojects(source)?;
    let at = metadata
        .iter()
        .position(|kv| kv.key.eq_ignore_ascii_case("geo"));
    let mut geo = match at.map(|i| metadata[i].value.as_deref().map(serde_json::from_str)) {
        None => json!({ "version": "1.1.0" }),
        Some(Some(Ok(geo @ Value::Object(_)))) => geo,
        // Unreadable: the input's own read settled what it means.
        Some(_) => return Ok(metadata),
    };
    if let Some(Value::Object(column)) = geo.get_mut("columns").and_then(|c| c.get_mut(name)) {
        if !reprojected {
            return Ok(metadata);
        }
        for key in ["crs", "covering", "bbox"] {
            column.remove(key);
        }
    } else {
        if !geo.get("columns").is_some_and(Value::is_object) {
            geo["columns"] = json!({});
        }
        let mut column = json!({ "encoding": "WKB", "geometry_types": [] });
        if let Some(id) = crs.identifier.as_ref().filter(|_| !reprojected) {
            column["crs"] = id.as_str().into();
        }
        geo["columns"][name] = column;
    }
    if geo.get("primary_column").is_none() {
        geo["primary_column"] = name.into();
    }
    let geo = tylertoo_io::KeyValue::new("geo".to_string(), geo.to_string());
    match at {
        Some(i) => metadata[i] = geo,
        None => metadata.push(geo),
    }
    Ok(metadata)
}

/// Whether any part of `source` is reprojected as it is read (#670).
fn reprojects(source: &ConvertSource) -> Result<bool, InputError> {
    Ok(source.resolved_schemas()?.iter().any(|r| r.reprojects()))
}

/// Create one layer's staged file under `dir`.
// shortcut: it gets no `bbox` covering when the input has none, so a data
// shard prunes it no better than the input. Generate one if shards read too much.
fn open_staged(
    dir: &Path,
    schema: &SchemaRef,
    metadata: &[tylertoo_io::KeyValue],
    kept: bool,
) -> Result<StagedWriter, Box<dyn std::error::Error>> {
    let path = crate::atomic_output::reserve_path(".tylertoo-layer-", ".parquet", Some(dir))?;
    let (file, pending) = crate::atomic_output::create(&path)?;
    let mut writer = tylertoo_io::batch_writer(file, Arc::clone(schema), kept)?;
    for kv in metadata {
        writer.append_key_value_metadata(kv.clone());
    }
    Ok(StagedWriter {
        path,
        pending,
        writer,
        rows: 0,
        unflushed: 0,
    })
}

/// Flush the largest buffered row groups until all of them fit `budget`.
fn flush_over_budget(
    layers: &mut BTreeMap<String, StagedWriter>,
    budget: usize,
) -> Result<(), (String, tylertoo_io::ParquetError)> {
    loop {
        let total: usize = layers.values().map(|s| s.writer.in_progress_size()).sum();
        if total <= budget {
            return Ok(());
        }
        let Some((name, staged)) = layers
            .iter_mut()
            .max_by_key(|(_, s)| s.writer.in_progress_size())
        else {
            return Ok(());
        };
        if staged.writer.in_progress_size() == 0 {
            return Ok(());
        }
        staged.flush().map_err(|e| (name.clone(), e))?;
    }
}

/// A `--layer-column` input split into its layers, with what each layer runs.
pub(super) struct Layers {
    /// The routing column, as the schema spells it.
    column: String,
    staged: Vec<Staged>,
    filtered_rows: u64,
    /// The layers' own convert options: the gates and the routing column are
    /// behind them.
    convert: super::convert::ConvertOptions,
    /// Where the run's temporary files go.
    dir: PathBuf,
    plan: Option<(plan_dir::PlanDir, super::plan_state::Fingerprint)>,
    geo_version: crate::resolved_schema::GeoVersion,
    diagnostics: Vec<crate::diagnostics::Diagnostic>,
}

impl Layers {
    /// Split `source`, or take the split that `--plan` holds. `options` has its
    /// columns under their first names.
    fn of(
        source: &ConvertSource,
        options: &TilesOptions,
        output: &Path,
    ) -> Result<Self, TilesError> {
        let (whole, convert, column) = Self::check(source, options)?;
        let (geo_version, diagnostics) =
            provenance(source).map_err(|e| TilesError::Convert(e.into()))?;
        let column = column.as_str();
        let mut plan = plan_dir::PlanDir::of(&whole)
            .map(|dir| plan_dir::fingerprint(source, &whole, column, &dir).map(|run| (dir, run)))
            .transpose()?;

        let dir = super::tiles::intermediate_dir(options, output);
        let (staged, filtered_rows) = match &mut plan {
            Some((plan_dir::PlanDir::Load(from), run)) => plan_dir::load(from, run)?,
            Some((save, _)) => {
                let plan_dir::PlanDir::Save(to) = &*save else {
                    unreachable!("a run starts from the plan option");
                };
                let work = plan_dir::prepare(to, source)?;
                let at = work.path();
                let (mut staged, filtered) = stage(source, column, (options, &whole), output, at)?;
                plan_dir::keep(at, &mut staged)?;
                *save = plan_dir::PlanDir::Saving(to.clone(), work);
                (staged, filtered)
            }
            None => stage(source, column, (options, &whole), output, &dir)?,
        };
        log::info!(
            "[tiles] --layer-column {column:?}: {} layer(s): {}",
            staged.len(),
            staged
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        Ok(Self {
            column: column.to_string(),
            staged,
            filtered_rows,
            convert,
            dir,
            plan,
            geo_version,
            diagnostics,
        })
    }

    /// The run's own convert options, the layers', and the routing column, or
    /// what no layer could honour. It reads no row.
    pub(super) fn check(
        source: &ConvertSource,
        options: &TilesOptions,
    ) -> Result<
        (
            super::convert::ConvertOptions,
            super::convert::ConvertOptions,
            String,
        ),
        TilesError,
    > {
        let asked = options.layer_column.as_deref().unwrap_or_default();
        let mut convert = options.convert.clone();
        if let Some(job) = &options.shard {
            job.apply_selection(&mut convert);
        }
        // One zoom range for every layer: `--max-zoom auto` is estimated over
        // the whole input, as tippecanoe's `-zg` is.
        let whole = super::tiles::resolve_on_source(
            source,
            options.shard.as_ref(),
            std::borrow::Cow::Owned(convert),
        )?
        .into_owned();
        let file_schema = source
            .file_schema()
            .map_err(|e| TilesError::Convert(e.into()))?;
        let idx = routing_column(&file_schema, asked)?;
        // The schema's own spelling: the property selection matches names exactly.
        let column = file_schema.field(idx).name().as_str();
        // The filter runs once, here, so it may read the routing column and the
        // layer limit counts only the rows it keeps; the layers skip it.
        let filter = super::convert::bind_attribute_filter(&whole, &file_schema, &[])
            .map_err(TilesError::Convert)?;
        let mut convert = whole.clone();
        convert.filter = None;
        for name in [column, asked] {
            check_knobs(&convert, &options.export, name, Some(&file_schema))?;
        }
        convert.properties =
            stage_columns(source, &convert, idx, filter.as_ref()).map_err(TilesError::Convert)?;
        super::tiles::check_export_columns(source, &convert, &options.export)?;
        let column = column.to_string();
        Ok((whole, convert, column))
    }

    /// The ordinary `tiles` run of layer `i`.
    fn options(&self, i: usize, options: &TilesOptions) -> TilesOptions {
        let mut convert = self.convert.clone();
        if let Some((dir, _)) = &self.plan {
            dir.plan_layer(i, &mut convert);
        }
        TilesOptions {
            convert,
            export: super::export::ExportOptions {
                // The merged archive's metadata is set once, by the merge.
                metadata: crate::pmtiles_metadata::TilesetMetadata::default(),
                ..options.export.clone()
            },
            layer_name: Some(self.staged[i].name.clone()),
            layer_column: None,
            // The shard plan is for the original input, which it was checked on.
            shard: options.shard.clone().map(|job| super::tiles::TilesShard {
                binding: None,
                ..job
            }),
            ..options.clone()
        }
    }

    /// Finish a plan directory being written, now that every layer has run.
    fn finish_plan(&mut self) -> Result<(), TilesError> {
        match self.plan.take() {
            Some((plan_dir::PlanDir::Saving(dir, work), run)) => {
                let rows = self.filtered_rows;
                plan_dir::finish(&dir, work.path(), run, &mut self.staged, rows)
            }
            _ => Ok(()),
        }
    }
}

/// [`split`] `source` by `column` into `to`, once the volume is checked.
fn stage(
    source: &ConvertSource,
    column: &str,
    (options, convert): (&TilesOptions, &super::convert::ConvertOptions),
    output: &Path,
    to: &Path,
) -> Result<(Vec<Staged>, u64), TilesError> {
    let schema = source.schema().map_err(|e| TilesError::Convert(e.into()))?;
    let idx = schema
        .index_of(column)
        .expect("the routing column is staged");
    // Every row, whatever the shard: only `--plan` runs a data shard.
    let gates = Gates::new(source, &schema, convert).map_err(TilesError::Convert)?;
    // Warned before the split, which is the first thing to fill the volume.
    if let Some(msg) = super::tiles::space_preflight(
        source,
        gates.row_groups.as_ref(),
        output,
        options,
        super::tiles::CLI_REMEDIES,
    ) {
        log::warn!("{msg}");
    }
    let row_group_rows = if convert.save_plan.is_some() {
        plan_dir::ROW_GROUP_ROWS
    } else {
        usize::MAX
    };
    split(source, &schema, idx, &gates, to, convert, row_group_rows)
}

fn in_layer(layer: &str, source: TilesError) -> TilesError {
    TilesError::Layer {
        layer: layer.to_string(),
        source: Box::new(source),
    }
}

/// `--plan-only` under `--layer-column`: split the input and plan each layer.
pub(super) fn write_plans(
    source: &ConvertSource,
    options: &TilesOptions,
) -> Result<PlanReport, TilesError> {
    let dir = options
        .convert
        .save_plan
        .clone()
        .expect("checked by TilesOptions::validate_for");
    let start = std::time::Instant::now();
    let mut layers = Layers::of(source, options, &dir)?;
    let mut plans = Vec::new();
    for i in 0..layers.staged.len() {
        let layer = layers.staged[i].name.clone();
        let staged = ConvertSource::staged(&layers.staged[i].path);
        let convert = layers.options(i, options).convert;
        match super::convert::write_convert_plan_sources(&staged, &convert) {
            Ok(plan) => plans.push(LayerPlanReport { layer, plan }),
            Err(e) if super::tiles::convert_produced_nothing(&e) => {
                layers.staged[i].planned = false;
            }
            Err(e) => return Err(in_layer(&layer, TilesError::Convert(e))),
        }
    }
    let mut report =
        PlanReport::of_layers(plans).ok_or(TilesError::Convert(ConvertError::NoData))?;
    layers.finish_plan()?;
    for of_layer in &mut report.layers {
        let staged = layers.staged.iter().find(|l| l.name == of_layer.layer);
        of_layer.plan.path = staged
            .expect("each plan has its layer")
            .path
            .with_extension("plan");
    }
    report.path = dir;
    report.duration_secs = start.elapsed().as_secs_f64();
    Ok(report)
}

/// The `--layer-column` run of [`super::tiles::convert_to_pmtiles_observed`]:
/// split, tile each layer, merge. `options` has been validated.
///
/// The layers' intermediate overviews are not reported to an observer: they
/// are temporary per layer, and `--keep-overview` is refused here.
pub(super) fn convert_by_layer(
    input: &TilesInput,
    output: &Path,
    options: &TilesOptions,
) -> Result<TilesOutcome, TilesError> {
    crate::atomic_output::check_writable(output)?;
    let source = input.source().map_err(TilesError::Convert)?;
    let options = &*super::tiles::with_first_names(&source, options)?;
    let mut layers = Layers::of(&source, options, output)?;
    drop(source);
    let tiled = tile_layers(&mut layers, options)?;
    if !layers.staged.iter().any(|l| l.planned) {
        return Err(TilesError::Convert(ConvertError::NoData));
    }
    layers.finish_plan()?;
    if tiled.archives.is_empty() {
        // A shard that no layer reaches is as legal as one that no row does.
        let job = options.shard.as_ref();
        let job = job.ok_or(TilesError::Convert(ConvertError::NoData))?;
        return empty_job(job, &tiled, &layers, output, options);
    }
    let bands: Vec<Band> = (tiled.archives.iter())
        .map(|(band, _)| band.clone())
        .collect();
    let merged = crate::pyramid::merge_bands_with_sources(
        &bands,
        output,
        &BandMergeOptions {
            allow_missing_zooms: false,
            profile: options.convert.profile,
            metadata: options.export.metadata.clone(),
            // The layers' archives are spooled there already.
            spill_dir: Some(layers.dir.clone()),
        },
        &super::export::ExportOptions {
            profile: options.convert.profile,
            ..options.export.clone()
        },
        &tiled.joint_sources,
        tiled.shared_zooms,
        tiled.undrawn,
    )
    .map_err(TilesError::Merge)?;
    drop(tiled.overviews);
    Ok(TilesOutcome::Layered(Box::new(LayeredReport {
        layer_column: layers.column,
        layers: tiled.reports,
        empty_layers: tiled.empty_layers,
        filtered_rows: layers.filtered_rows,
        total_tiles: merged.total_tiles,
        last_zooms: tiled.last_zooms,
        diagnostics: layers
            .diagnostics
            .into_iter()
            .chain(merged.diagnostics)
            .collect(),
    })))
}

/// The archive and outcome of a shard job in which every layer came out empty.
fn empty_job(
    job: &super::tiles::TilesShard,
    tiled: &Tiled,
    layers: &Layers,
    output: &Path,
    options: &TilesOptions,
) -> Result<TilesOutcome, TilesError> {
    let (min, max) = match layers.convert.levels {
        super::convert::LevelPlan::ZoomRange { min_zoom, max_zoom } => (min_zoom, max_zoom),
        super::convert::LevelPlan::Gsds(_) => (job.pivot_zoom, job.pivot_zoom),
    };
    let coarse = job.range.is_none();
    let empty = super::tiles::EmptyArchive {
        total_tiles: 0,
        total_tile_features: 0,
        input_rows: tiled.input_rows,
        // Each layer numbers its own rows.
        source_row_ranges: Vec::new(),
        diagnostics: layers.diagnostics.clone(),
        source_losses: crate::diagnostics::SourceLosses::default(),
        role: job.role,
        pivot_zoom: job.pivot_zoom,
        min_zoom: if coarse { min } else { job.pivot_zoom },
        max_zoom: if coarse {
            job.pivot_zoom.saturating_sub(1)
        } else {
            max
        },
        why: "no layer draws a tile here".into(),
        last_zooms: tiled.last_zooms.clone(),
    };
    super::export::write_undrawn_archive(
        output,
        &layers.staged[0].name,
        (empty.min_zoom, empty.max_zoom),
        &options.export.metadata,
        options.export.tile_format,
        tiled.undrawn.as_ref(),
    )
    .map_err(if coarse {
        TilesError::EmptyCoarseArchive
    } else {
        TilesError::EmptyShardArchive
    })?;
    Ok(if coarse {
        TilesOutcome::EmptyCoarse(empty)
    } else {
        TilesOutcome::EmptyShard(empty)
    })
}

/// What [`tile_layers`] hands the join.
struct Tiled {
    archives: Vec<(Band, Reserved)>,
    reports: Vec<LayerReport>,
    empty_layers: Vec<String>,
    /// The extent of the rows in the empty layers that had some.
    undrawn: Option<TileBounds>,
    /// The last zoom each layer that had rows has a level for.
    last_zooms: BTreeMap<String, u8>,
    /// Rows the layers read.
    input_rows: u64,
    joint_sources: Vec<Vec<super::export::JointSource>>,
    /// Keeps `joint_sources` readable.
    overviews: Vec<Reserved>,
    shared_zooms: &'static [u8],
}

/// Run each layer's own convert and export.
fn tile_layers(layers: &mut Layers, options: &TilesOptions) -> Result<Tiled, TilesError> {
    const ZOOMS: [u8; crate::tile::MAX_ZOOM as usize + 1] = {
        let mut zooms = [0; crate::tile::MAX_ZOOM as usize + 1];
        let mut z = 0;
        while z < zooms.len() {
            zooms[z] = z as u8;
            z += 1;
        }
        zooms
    };
    let retain_overviews = layers.staged.len() > 1 && options.export.has_tile_size_cap();
    let mut tiled = Tiled {
        archives: Vec::new(),
        reports: Vec::new(),
        empty_layers: Vec::new(),
        undrawn: None,
        last_zooms: BTreeMap::new(),
        input_rows: 0,
        joint_sources: Vec::new(),
        overviews: Vec::new(),
        shared_zooms: if retain_overviews { &ZOOMS } else { &[] },
    };
    // The layers log a warning they have in common once (#953).
    let run = crate::diagnostics::Diagnostics::default();
    let reserve = |prefix, suffix| {
        crate::atomic_output::reserve_path(prefix, suffix, Some(&layers.dir)).map_err(|source| {
            TilesError::IntermediateCreate {
                dir: layers.dir.clone(),
                source,
            }
        })
    };
    let mut unplanned = Vec::new();
    // What the layers without a report of their own have to say.
    let mut unreported = Vec::new();
    // Each staged copy goes once its layer is tiled: together they are as
    // large as the input.
    let copies: Vec<_> = layers.staged.iter_mut().map(|l| l.temp.take()).collect();
    for ((i, layer), _copy) in layers.staged.iter().enumerate().zip(copies) {
        if !layer.planned {
            tiled.empty_layers.push(layer.name.clone());
            continue;
        }
        let archive = reserve(".tylertoo-layer-", ".pmtiles")?;
        let overview = reserve(".tylertoo-layer-overview-", ".parquet")?;
        let layer_options = layers.options(i, options);
        let config = layer_options.validate()?;
        let in_layer = |e| in_layer(&layer.name, e);
        let mut retained_export = None;
        let mut report = match super::tiles::convert_to_pmtiles_retaining_overview(
            &TilesInput::Path(layer.path.clone()),
            || Ok(ConvertSource::staged(&layer.path)),
            &archive,
            &config,
            &mut (),
            retain_overviews.then_some((&overview, &mut retained_export, tiled.shared_zooms)),
            (super::export::AbsentOrder::Warn, &run),
        ) {
            Ok(TilesOutcome::Converted(report)) => report,
            Ok(TilesOutcome::EmptyShard(empty) | TilesOutcome::EmptyCoarse(empty)) => {
                tiled.empty_layers.push(layer.name.clone());
                tiled.input_rows += empty.input_rows;
                unreported.extend(empty.diagnostics);
                continue;
            }
            Err(TilesError::Convert(e)) if super::tiles::convert_produced_nothing(&e) => {
                log::warn!(
                    "[tiles] layer {:?} has nothing to draw ({e}); left out",
                    layer.name
                );
                unplanned.push(i);
                tiled.empty_layers.push(layer.name.clone());
                continue;
            }
            Ok(other) => {
                return Err(in_layer(TilesError::Convert(ConvertError::Io(
                    std::io::Error::other(format!("unexpected outcome {other:?}")),
                ))))
            }
            Err(e) => return Err(in_layer(e)),
        };
        tiled.input_rows += report.convert.input_rows as u64;
        let last = report.export.max_zoom;
        tiled.last_zooms.insert(layer.name.clone(), last);
        if report.export.total_tiles == 0 {
            if options.shard.is_none() {
                log::warn!("[tiles] layer {:?} wrote no tiles; left out", layer.name);
            }
            tiled.empty_layers.push(layer.name.clone());
            let extent = crate::archive_index::ArchiveIndex::open(&archive)
                .map_err(|e| in_layer(TilesError::Merge(crate::pyramid::PyramidError::from(e))))?
                .bounds();
            if let Some(extent) = extent {
                tiled.undrawn.get_or_insert(extent).expand(&extent);
            }
            unreported.extend(report.convert.diagnostics);
            unreported.extend(report.export.diagnostics);
            continue;
        }
        tiled.joint_sources.push(if retain_overviews {
            vec![retained_export.expect("an exported layer has a retained source")]
        } else {
            Vec::new()
        });
        if retain_overviews {
            tiled.overviews.push(overview);
        }
        tiled.archives.push((
            Band::new(
                archive.to_path_buf(),
                layer.name.clone(),
                report.export.min_zoom,
                report.export.max_zoom,
            ),
            archive,
        ));
        report.convert.geo_version = layers.geo_version.clone();
        // Every layer's report is kept until the end: close its loss ledgers'
        // files, or 64 layers x 17 zooms of them exhaust the descriptor limit.
        for losses in [&report.convert.source_losses, &report.export.source_losses] {
            losses
                .seal()
                .map_err(|e| in_layer(TilesError::Convert(e.into())))?;
        }
        tiled.reports.push(LayerReport {
            layer: layer.name.clone(),
            input_rows: layer.rows,
            report: *report,
        });
    }
    layers.diagnostics.append(&mut unreported);
    for i in unplanned {
        layers.staged[i].planned = false;
    }
    Ok(tiled)
}

#[cfg(test)]
pub(super) mod shard_tests;

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    use prost::Message;

    use super::*;
    use crate::archive_index::ArchiveIndex;
    use crate::compression::{self, Compression};
    use crate::overview::convert::LevelPlan;
    use crate::overview::export::{SizeValve, TileFormat};
    use crate::overview::testutil::{write_multi_rg_attr_input, AttrRow};
    use crate::overview::tiles::convert_to_pmtiles;

    /// Per layer, the features of every tile at `zoom`, each as its tag keys.
    fn layers_at(path: &Path, zoom: u8) -> BTreeMap<String, Vec<Vec<String>>> {
        let index = ArchiveIndex::open(path).unwrap();
        let mut out: BTreeMap<String, Vec<Vec<String>>> = BTreeMap::new();
        for tile in index.tiles() {
            let tile = tile.unwrap();
            if tile.z != zoom {
                continue;
            }
            let raw = index.read_range(tile.range).unwrap();
            let plain = compression::decompress_capped(&raw, Compression::Gzip, 1 << 26).unwrap();
            for layer in crate::vector_tile::Tile::decode(plain.as_slice())
                .unwrap()
                .layers
            {
                let features = layer
                    .features
                    .iter()
                    .map(|f| {
                        f.tags
                            .chunks(2)
                            .map(|kv| layer.keys[kv[0] as usize].clone())
                            .collect()
                    })
                    .collect::<Vec<Vec<String>>>();
                out.entry(layer.name).or_default().extend(features);
            }
        }
        out
    }

    fn rows() -> Vec<AttrRow> {
        vec![
            ((10.0, 10.0), Some(0.5), Some("soy")),
            ((-20.0, 5.0), Some(0.5), Some("corn")),
            ((30.0, -15.0), Some(0.5), None),
            ((40.0, 20.0), Some(0.5), Some("   ")),
            ((-50.0, -30.0), Some(0.5), Some(" soy ")),
            ((60.0, 45.0), Some(0.5), Some("a:b")),
        ]
    }

    fn options(column: &str) -> TilesOptions {
        TilesOptions {
            convert: crate::overview::convert::ConvertOptions {
                levels: LevelPlan::ZoomRange {
                    min_zoom: 0,
                    max_zoom: 3,
                },
                ..crate::overview::convert::ConvertOptions::default()
            },
            layer_column: Some(column.to_string()),
            ..TilesOptions::default()
        }
    }

    /// #821: each value lands in its own layer, null and blank in
    /// `_unknown`, the routing column is not a property, and the metadata
    /// lists every layer.
    #[test]
    fn routes_each_value_to_its_own_layer() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("crops.parquet");
        write_multi_rg_attr_input(&input, &rows());
        let out = dir.path().join("crops.pmtiles");

        let outcome = convert_to_pmtiles(&TilesInput::Path(input), &out, &options("crop")).unwrap();
        let TilesOutcome::Layered(report) = outcome else {
            panic!("expected a layered outcome, got {outcome:?}");
        };
        let names: Vec<&str> = report.layers.iter().map(|l| l.layer.as_str()).collect();
        assert_eq!(names, ["_unknown", "a:b", "corn", "soy"]);
        // #922: each layer's scan, taken in pass 2 and checked there.
        let taken = crate::overview::export::TALLIED_SCANS.with(std::cell::Cell::get);
        assert_eq!(taken, 4);
        let rows: Vec<u64> = report.layers.iter().map(|l| l.input_rows).collect();
        assert_eq!(rows, [2, 1, 1, 2]);

        let layers = layers_at(&out, 3);
        let counts: BTreeMap<&str, usize> =
            layers.iter().map(|(k, v)| (k.as_str(), v.len())).collect();
        assert_eq!(
            counts,
            BTreeMap::from([("_unknown", 2), ("a:b", 1), ("corn", 1), ("soy", 2)])
        );
        for features in layers.values() {
            for keys in features {
                assert!(
                    !keys.iter().any(|k| k == "crop"),
                    "routing column emitted: {keys:?}"
                );
                assert!(
                    keys.iter().any(|k| k == "confidence"),
                    "properties kept: {keys:?}"
                );
            }
        }

        let meta = ArchiveIndex::open(&out).unwrap().metadata_json().unwrap();
        let ids: BTreeSet<&str> = meta["vector_layers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, BTreeSet::from(["_unknown", "a:b", "corn", "soy"]));
        for layer in meta["vector_layers"].as_array().unwrap() {
            assert!(layer["fields"].get("crop").is_none(), "{layer}");
            assert_eq!(layer["maxzoom"], 3, "{layer}");
        }
        let stats: BTreeSet<&str> = meta["tilestats"]["layers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["layer"].as_str().unwrap())
            .collect();
        assert_eq!(stats, ids);
        assert_eq!(meta["tilestats"]["layerCount"], 4);

        // The staged inputs, overviews and per-layer archives are gone.
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left.len(), 2, "left behind: {left:?}");
    }

    fn refusal(mut options: TilesOptions, edit: impl FnOnce(&mut TilesOptions)) -> String {
        edit(&mut options);
        options.validate().unwrap_err().to_string()
    }

    #[test]
    fn refuses_options_a_layer_run_cannot_honour() {
        let base = options("crop");
        type Edit = Box<dyn FnOnce(&mut TilesOptions)>;
        let cases: [(&str, Edit); 4] = [
            (
                "--layer-name",
                Box::new(|o| o.layer_name = Some("x".into())),
            ),
            (
                "--keep-overview",
                Box::new(|o| o.keep_overview = Some("k.parquet".into())),
            ),
            (
                "--generate-variable-depth-tile-pyramid",
                Box::new(|o| o.export.variable_depth = true),
            ),
            (
                "--feature-id",
                Box::new(|o| o.export.feature_id = Some("crop".into())),
            ),
        ];
        for (flag, edit) in cases {
            let message = refusal(base.clone(), edit);
            assert!(message.contains("--layer-column"), "{flag}: {message}");
            assert!(message.contains(flag), "{flag}: {message}");
        }
    }

    /// The filter runs once, before the split: it may read the routing
    /// column, and the column's case-insensitive spelling still keeps it out
    /// of the properties.
    #[test]
    fn filters_before_the_split_and_resolves_the_column_once() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("crops.parquet");
        write_multi_rg_attr_input(&input, &rows());
        let out = dir.path().join("o.pmtiles");
        let mut options = options("CROP");
        options.convert.filter = Some("crop != 'corn'".into());
        let outcome = convert_to_pmtiles(&TilesInput::Path(input), &out, &options).unwrap();
        let TilesOutcome::Layered(report) = outcome else {
            panic!("expected a layered outcome, got {outcome:?}");
        };
        assert_eq!(report.layer_column, "crop");
        // The null row is neither kept nor dropped by `!=`: SQL drops it.
        let rows: Vec<(&str, u64)> = report
            .layers
            .iter()
            .map(|l| (l.layer.as_str(), l.input_rows))
            .collect();
        assert_eq!(rows, [("_unknown", 1), ("a:b", 1), ("soy", 2)]);
        assert_eq!(report.filtered_rows, 2);
        for features in layers_at(&out, 3).values() {
            for keys in features {
                assert!(!keys.iter().any(|k| k == "crop"), "{keys:?}");
            }
        }
    }

    /// Under rolling staging the split reads a remote input in windows and
    /// frees each one, and routes the same rows as a local read.
    #[cfg(feature = "remote")]
    #[test]
    fn the_split_rolls_its_staging() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("crops.parquet");
        write_multi_rg_attr_input(&input, &rows());
        let bytes = std::fs::read(&input).unwrap();
        let (source, _) = crate::input::test_memory_multi_source(vec![
            ("a.parquet", bytes.clone()),
            ("b.parquet", bytes),
        ]);
        let schema = source.schema().unwrap();
        let mut convert = options("crop").convert;
        convert.remote_staging = super::super::convert::RemoteStaging::Rolling;
        super::super::convert::TEST_ROLLING_WINDOW.set(Some(1));
        let gates = Gates::new(&source, &schema, &convert).unwrap();
        let idx = schema.index_of("crop").unwrap();
        let _serial = super::super::read::ROLLING_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let windows = &super::super::read::ROLLING_WINDOWS_READ;
        windows.store(0, std::sync::atomic::Ordering::Relaxed);
        let (staged, dropped) = split(
            &source,
            &schema,
            idx,
            &gates,
            dir.path(),
            &convert,
            usize::MAX,
        )
        .unwrap();
        super::super::convert::TEST_ROLLING_WINDOW.set(None);
        assert_eq!(windows.load(std::sync::atomic::Ordering::Relaxed), 2);
        let total: u64 = staged.iter().map(|s| s.rows).sum();
        assert_eq!(total + dropped, 2 * rows().len() as u64);
        assert!(source.parts().iter().all(|p| p.spill_bytes() == 0));
    }

    #[test]
    fn refuses_a_missing_or_unroutable_column() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("crops.parquet");
        write_multi_rg_attr_input(&input, &rows());
        let out = dir.path().join("o.pmtiles");
        let input = TilesInput::Path(input);

        let err = convert_to_pmtiles(&input, &out, &options("nope")).unwrap_err();
        assert!(
            err.to_string().contains("\"nope\" is not a column"),
            "{err}"
        );
        assert_eq!(
            crate::error::Classify::kind(&err),
            crate::error::ErrorKind::Input
        );

        let err = convert_to_pmtiles(&input, &out, &options("confidence")).unwrap_err();
        assert!(
            err.to_string().contains("strings, integers or booleans"),
            "{err}"
        );
    }

    #[test]
    fn refuses_more_layers_than_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("many.parquet");
        let names: Vec<&'static str> = (0..=MAX_LAYERS)
            .map(|i| &*Box::leak(format!("v{i}").into_boxed_str()))
            .collect();
        let rows: Vec<AttrRow> = names
            .iter()
            .enumerate()
            .map(|(i, n)| ((i as f64 - 30.0, 0.0), None, Some(*n)))
            .collect();
        write_multi_rg_attr_input(&input, &rows);
        let input = TilesInput::Path(input);
        let err = convert_to_pmtiles(&input, &dir.path().join("o.pmtiles"), &options("crop"))
            .unwrap_err();
        assert!(
            err.to_string().contains(&format!("more than {MAX_LAYERS}")),
            "{err}"
        );

        // The limit counts the layers the filter keeps.
        let mut options = options("crop");
        options.convert.filter = Some("crop = 'v3'".into());
        let outcome = convert_to_pmtiles(&input, &dir.path().join("o.pmtiles"), &options).unwrap();
        let TilesOutcome::Layered(report) = outcome else {
            panic!("expected a layered outcome, got {outcome:?}");
        };
        assert_eq!(report.layers.len(), 1);
        assert_eq!(report.filtered_rows, MAX_LAYERS as u64);

        // And the layers `--bbox` keeps: v0..v4 lie at x = -30..-26.
        let mut boxed = super::tests::options("crop");
        boxed.convert.bbox = Some([-30.5, -1.0, -25.5, 1.0]);
        let outcome = convert_to_pmtiles(&input, &dir.path().join("o.pmtiles"), &boxed).unwrap();
        let TilesOutcome::Layered(report) = outcome else {
            panic!("expected a layered outcome, got {outcome:?}");
        };
        let names: Vec<&str> = report.layers.iter().map(|l| l.layer.as_str()).collect();
        assert_eq!(names, ["v0", "v1", "v2", "v3", "v4"]);
        assert_eq!(report.filtered_rows, MAX_LAYERS as u64 + 1 - 5);

        // And the layers `--mask` keeps (#826): v0..v2 lie at x = -30..-28.
        let mask = geo::Rect::new((-30.5, -1.0), (-27.5, 1.0)).to_polygon();
        let mut masked = super::tests::options("crop");
        masked.convert.mask = Some(super::super::mask::MaskSource::Wkb(
            crate::wkb::geometry_to_wkb(&mask.into()).unwrap(),
        ));
        let outcome = convert_to_pmtiles(&input, &dir.path().join("o.pmtiles"), &masked).unwrap();
        let TilesOutcome::Layered(report) = outcome else {
            panic!("expected a layered outcome, got {outcome:?}");
        };
        let names: Vec<&str> = report.layers.iter().map(|l| l.layer.as_str()).collect();
        assert_eq!(names, ["v0", "v1", "v2"]);
        assert_eq!(report.filtered_rows, MAX_LAYERS as u64 + 1 - 3);
    }

    /// A property selection stages only what a layer can use: a filter may
    /// read an excluded column, which no layer then writes.
    #[test]
    fn stages_the_selection_and_what_the_filter_reads() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("crops.parquet");
        write_multi_rg_attr_input(&input, &rows());
        let out = dir.path().join("o.pmtiles");
        let mut options = options("crop");
        options.convert.properties.exclude = vec!["confidence".into()];
        options.convert.filter = Some("confidence > 0.4 AND crop = 'soy'".into());
        let outcome = convert_to_pmtiles(&TilesInput::Path(input), &out, &options).unwrap();
        let TilesOutcome::Layered(report) = outcome else {
            panic!("expected a layered outcome, got {outcome:?}");
        };
        let rows: Vec<(&str, u64)> = report
            .layers
            .iter()
            .map(|l| (l.layer.as_str(), l.input_rows))
            .collect();
        assert_eq!(rows, [("soy", 1)]);
        for features in layers_at(&out, 3).values() {
            for keys in features {
                assert_eq!(keys, &["id"], "only the kept property");
            }
        }
    }

    /// A GeoParquet 2.0 input: a native `GEOMETRY(crs)` column and the
    /// footer entries `metadata` (none: no `geo` key).
    /// Hand-assembled, since this workspace's `ArrowWriter` cannot emit the
    /// native type.
    fn write_native_input(
        path: &Path,
        crs: &str,
        rows: &[(f64, f64, &str)],
        metadata: &[(&str, String)],
    ) {
        use arrow_array::{BinaryArray, RecordBatch, StringArray};
        use arrow_schema::{Field, Schema};
        use tylertoo_io::test_support::{Type, WriterProperties};
        use tylertoo_io::{compute_leaves, ArrowRowGroupWriterFactory, LogicalType, PhysicalType};

        let wkb = rows.iter().map(|&(x, y, _)| {
            [
                &[1u8][..],
                &1u32.to_le_bytes(),
                &x.to_le_bytes(),
                &y.to_le_bytes(),
            ]
            .concat()
        });
        let schema = Arc::new(Schema::new(vec![
            Field::new("geometry", DataType::Binary, true),
            Field::new("crop", DataType::Utf8, true),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(BinaryArray::from_iter_values(wkb)),
                Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.2))),
            ],
        )
        .unwrap();
        let column = |name, physical, logical| {
            Arc::new(
                Type::primitive_type_builder(name, physical)
                    .with_logical_type(Some(logical))
                    .build()
                    .unwrap(),
            )
        };
        let parquet = Type::group_type_builder("schema")
            .with_fields(vec![
                column(
                    "geometry",
                    PhysicalType::BYTE_ARRAY,
                    LogicalType::geometry(Some(crs.to_string())),
                ),
                column("crop", PhysicalType::BYTE_ARRAY, LogicalType::String),
            ])
            .build()
            .unwrap();
        let file = std::fs::File::create(path).unwrap();
        let mut writer = tylertoo_io::SerializedFileWriter::new(
            file,
            Arc::new(parquet),
            Arc::new(WriterProperties::default()),
        )
        .unwrap();
        let mut columns = ArrowRowGroupWriterFactory::new(&writer, Arc::clone(&schema))
            .create_column_writers(0)
            .unwrap();
        for ((array, field), column) in batch
            .columns()
            .iter()
            .zip(schema.fields())
            .zip(&mut columns)
        {
            for leaf in compute_leaves(field, array).unwrap() {
                column.write(&leaf).unwrap();
            }
        }
        let mut row_group = writer.next_row_group().unwrap();
        for column in columns {
            column
                .close()
                .unwrap()
                .append_to_row_group(&mut row_group)
                .unwrap();
        }
        row_group.close().unwrap();
        for (key, value) in metadata {
            writer.append_key_value_metadata(tylertoo_io::KeyValue::new(
                key.to_string(),
                value.clone(),
            ));
        }
        writer.close().unwrap();
    }

    /// A staged layer reads like its input: a CRS only the native type
    /// declares survives staging, whether the input has no `geo` key or one
    /// without that column, and the input's schema descriptor, which a
    /// property selection makes stale, is not copied.
    #[test]
    fn staged_layers_keep_a_native_crs_and_drop_the_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("native-3857.parquet");
        // EPSG:3857 metres for (10E, 10N) and (20W, 5N).
        let rows = [
            (1_113_194.9, 1_118_890.0, "soy"),
            (-2_226_389.8, 557_305.3, "corn"),
        ];
        let no_column = r#"{"version":"2.0.0","columns":{}}"#.to_string();
        for geo in [None, Some(no_column)] {
            let geo: Vec<(&str, String)> = geo.into_iter().map(|g| ("geo", g)).collect();
            write_native_input(&input, "EPSG:3857", &rows, &geo);

            let out = dir.path().join("o.pmtiles");
            let mut options = options("crop");
            options.convert.properties.exclude_all = true;
            let outcome =
                convert_to_pmtiles(&TilesInput::Path(input.clone()), &out, &options).unwrap();
            let TilesOutcome::Layered(report) = outcome else {
                panic!("expected a layered outcome, got {outcome:?}");
            };
            assert!(report.empty_layers.is_empty(), "{geo:?}: {report:?}");
            for layer in &report.layers {
                assert!(
                    !layer.report.convert.crs_assumed_wgs84,
                    "{geo:?}, {}: CRS assumed, not read",
                    layer.layer
                );
            }
            let at_z3 = layers_at(&out, 3);
            assert_eq!(at_z3.keys().collect::<Vec<_>>(), ["corn", "soy"]);
            // In metres read as degrees, both points would be off the map.
            assert!(
                at_z3.values().all(|features| features.len() == 1),
                "{geo:?}: {at_z3:?}"
            );
        }
    }

    /// Staged files carry the first part's footer, so a multipart input's
    /// version verdict and schema warnings are taken from every part.
    #[test]
    fn a_multipart_input_keeps_every_part_s_version() {
        use crate::diagnostics::{CrsWarning, Diagnostic};
        use crate::resolved_schema::GeoVersion;

        let dir = tempfile::tempdir().unwrap();
        let parts = dir.path().join("parts");
        std::fs::create_dir(&parts).unwrap();
        for (file, version, crop) in [
            ("a.parquet", "1.1.0", "soy"),
            ("b.parquet", "3.0.0", "corn"),
        ] {
            let geo = format!(
                r#"{{"version":"{version}","primary_column":"geometry","columns":{{"geometry":{{"encoding":"WKB","geometry_types":[]}}}}}}"#
            );
            write_native_input(
                &parts.join(file),
                "OGC:CRS84",
                &[(10.0, 10.0, crop)],
                &[("geo", geo)],
            );
        }
        let outcome = convert_to_pmtiles(
            &TilesInput::Path(parts),
            &dir.path().join("o.pmtiles"),
            &options("crop"),
        )
        .unwrap();
        let TilesOutcome::Layered(report) = outcome else {
            panic!("expected a layered outcome, got {outcome:?}");
        };
        let mixed = GeoVersion::Mixed(vec![Some("1.1.0".into()), Some("3.0.0".into())]);
        for layer in &report.layers {
            assert_eq!(layer.report.convert.geo_version, mixed, "{}", layer.layer);
        }
        assert!(
            report.diagnostics.iter().any(|d| matches!(
                d,
                Diagnostic::CrsMetadata { reason: CrsWarning::UnknownVersion(v), .. } if v == "3.0.0"
            )),
            "{:?}",
            report.diagnostics
        );
    }

    /// `--string-property` on the routing column is refused before any I/O,
    /// like the other knobs: no layer keeps that column (#942).
    #[test]
    fn a_string_property_on_the_routing_column_is_refused() {
        let mut options = options("crop");
        options.export.string_properties = vec!["crop".into()];
        let err = options.validate().map(|_| ()).unwrap_err();
        assert!(
            matches!(
                &err,
                TilesError::Config(
                    crate::overview::config::ConfigError::LayerColumnReadByKnob { name, knob }
                ) if name == "crop" && knob == "--string-property"
            ),
            "{err:?}"
        );
    }

    /// A knob that reads an excluded property is refused by the selection,
    /// before the input is read and staged.
    #[test]
    fn a_knob_on_an_excluded_property_is_refused_before_staging() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("crops.parquet");
        write_multi_rg_attr_input(&input, &rows());
        let mut options = options("crop");
        options.convert.properties.exclude = vec!["confidence".into()];
        options.convert.sort_key = Some("confidence".into());
        let err = convert_to_pmtiles(
            &TilesInput::Path(input),
            &dir.path().join("o.pmtiles"),
            &options,
        )
        .unwrap_err();
        assert!(
            matches!(
                err,
                TilesError::Convert(ConvertError::Properties(
                    super::super::properties::PropertySelectionError::RequiredByKnob { .. }
                ))
            ),
            "{err:?}"
        );
    }

    /// An input without a geometry column is refused before the split.
    #[test]
    fn an_input_without_geometry_is_refused_before_staging() {
        use arrow_array::{RecordBatch, StringArray};
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("plain.parquet");
        let batch = RecordBatch::try_from_iter([(
            "crop",
            Arc::new(StringArray::from(vec!["soy", "corn"])) as _,
        )])
        .unwrap();
        let file = std::fs::File::create(&input).unwrap();
        let mut writer =
            tylertoo_io::test_support::ArrowWriter::try_new(file, batch.schema(), None).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        let err = convert_to_pmtiles(
            &TilesInput::Path(input),
            &dir.path().join("o.pmtiles"),
            &options("crop"),
        )
        .unwrap_err();
        assert!(
            matches!(
                err,
                TilesError::Convert(ConvertError::NoGeometryColumn { .. })
            ),
            "{err:?}"
        );
    }

    /// #670: projected input is staged in lon/lat, once. Each layer reads
    /// its staged file as EPSG:4326 and does not reproject it again, and
    /// `--bbox` gates in degrees.
    #[test]
    fn projected_input_is_staged_in_lon_lat() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("utm.parquet");
        // EPSG:32633: (15E, 49.65N) and (15E, 9.04S).
        let rows = [
            (500_000.0, 5_500_000.0, "soy"),
            (500_000.0, -1_000_000.0, "corn"),
        ];
        let geo = r#"{"version":"1.1.0","primary_column":"geometry","columns":{"geometry":{"encoding":"WKB","geometry_types":[],"crs":"EPSG:32633"}}}"#;
        write_native_input(&input, "EPSG:32633", &rows, &[("geo", geo.to_string())]);
        let out = dir.path().join("o.pmtiles");
        let mut options = options("crop");
        options.convert.bbox = Some([10.0, 40.0, 20.0, 55.0]);
        let outcome = convert_to_pmtiles(&TilesInput::Path(input), &out, &options).unwrap();
        let TilesOutcome::Layered(report) = outcome else {
            panic!("expected a layered outcome, got {outcome:?}");
        };
        assert_eq!(report.filtered_rows, 1, "--bbox drops corn in degrees");
        // z3 tile (4, 2) holds 15E 49.65N; reprojected twice it would land
        // near the equator, in (4, 3).
        let index = ArchiveIndex::open(&out).unwrap();
        let tiles: Vec<(u32, u32)> = index
            .tiles()
            .map(|t| t.unwrap())
            .filter(|t| t.z == 3)
            .map(|t| (t.x, t.y))
            .collect();
        assert_eq!(tiles, [(4, 2)]);
    }

    /// #670: a reprojected input's covering, under any name, holds
    /// source-CRS boxes; a dedicated covering struct is not staged, so no
    /// layer exports it. A struct that also holds other data stays a
    /// property, and a malformed covering path is no crash.
    #[test]
    fn a_reprojected_input_s_covering_is_not_staged() {
        use arrow_array::{
            ArrayRef, BinaryArray, Int32Array, RecordBatch, StringArray, StructArray,
        };
        use arrow_schema::{Field, Fields, Schema};

        let dir = tempfile::tempdir().unwrap();
        let (x, y) = (500_000.0_f64, 5_500_000.0_f64);
        let wkb = [
            &[1u8][..],
            &1u32.to_le_bytes(),
            &x.to_le_bytes(),
            &y.to_le_bytes(),
        ]
        .concat();
        // The z3 tag keys of the one feature, for an `extent` struct of
        // `members` under a covering whose xmin path is `xmin`.
        let keys = |members: &[&str], xmin: &str| -> Vec<String> {
            let fields: Fields = members
                .iter()
                .map(|n| Field::new(*n, DataType::Int32, false))
                .collect::<Vec<_>>()
                .into();
            let values: Vec<ArrayRef> = [x, y, x, y, 7.0][..members.len()]
                .iter()
                .map(|&v| Arc::new(Int32Array::from(vec![v as i32])) as ArrayRef)
                .collect();
            let geo = format!(
                r#"{{"version":"1.1.0","primary_column":"geometry","columns":{{"geometry":
                {{"encoding":"WKB","geometry_types":[],"crs":"EPSG:32633","covering":{{"bbox":{{
                "xmin":{xmin},"ymin":["extent","ymin"],
                "xmax":["extent","xmax"],"ymax":["extent","ymax"]}}}}}}}}}}"#
            );
            let schema = Arc::new(Schema::new_with_metadata(
                vec![
                    Field::new("geometry", DataType::Binary, false),
                    Field::new("crop", DataType::Utf8, false),
                    Field::new("extent", DataType::Struct(fields.clone()), false),
                ],
                [("geo".to_string(), geo)].into(),
            ));
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(BinaryArray::from_iter_values([wkb.clone()])),
                    Arc::new(StringArray::from(vec!["soy"])),
                    Arc::new(StructArray::new(fields, values, None)),
                ],
            )
            .unwrap();
            let input = dir.path().join("utm.parquet");
            let mut writer = tylertoo_io::test_support::ArrowWriter::try_new(
                std::fs::File::create(&input).unwrap(),
                schema,
                None,
            )
            .unwrap();
            writer.write(&batch).unwrap();
            writer.close().unwrap();
            let out = dir.path().join("o.pmtiles");
            convert_to_pmtiles(&TilesInput::Path(input), &out, &options("crop")).unwrap();
            let mut at_z3 = layers_at(&out, 3);
            assert_eq!(at_z3["soy"].len(), 1, "{at_z3:?}");
            at_z3.remove("soy").unwrap().remove(0)
        };
        let corners = ["xmin", "ymin", "xmax", "ymax"];
        let path = r#"["extent","xmin"]"#;
        assert!(!keys(&corners, path).contains(&"extent".to_string()));
        let shared = ["xmin", "ymin", "xmax", "ymax", "source_id"];
        assert!(keys(&shared, path).contains(&"extent".to_string()));
        keys(&corners, "[]");
    }

    /// An unsupported CRS is refused from the footer, before the split.
    #[test]
    fn an_unsupported_crs_is_refused_before_staging() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("custom.parquet");
        write_native_input(&input, "EPSG:999999", &[(500_000.0, 0.0, "soy")], &[]);
        let err = convert_to_pmtiles(
            &TilesInput::Path(input),
            &dir.path().join("o.pmtiles"),
            &options("crop"),
        )
        .unwrap_err();
        assert!(
            matches!(
                err,
                TilesError::Convert(ConvertError::UnsupportedCrs { .. })
            ),
            "{err:?}"
        );
    }

    /// `n` small squares spread over the world, labelled `a` and `b` in turn,
    /// so both layers crowd the one z0 tile.
    fn two_kinds(n: usize) -> (Vec<Option<geo::Geometry<f64>>>, Vec<&'static str>) {
        let geoms = (0..n)
            .map(|i| {
                let (x, y) = ((i % 40) as f64 * 8.0 - 160.0, (i / 40) as f64 * 6.0 - 70.0);
                Some(
                    geo::Rect::new((x, y), (x + 3.0, y + 2.0))
                        .to_polygon()
                        .into(),
                )
            })
            .collect();
        let kinds = (0..n).map(|i| if i % 2 == 0 { "a" } else { "b" }).collect();
        (geoms, kinds)
    }

    /// The raw bytes of `layer` in tile 0/0/0 of `path` (its encoded layer
    /// message), or of the whole tile when `layer` is `None`.
    fn z0_raw_bytes(path: &Path, layer: Option<&str>) -> usize {
        let index = ArchiveIndex::open(path).unwrap();
        let tile = index
            .tiles()
            .map(Result::unwrap)
            .find(|t| t.z == 0)
            .unwrap();
        let raw = index.read_range(tile.range).unwrap();
        let plain = compression::decompress_capped(&raw, Compression::Gzip, 1 << 26).unwrap();
        match layer {
            None => plain.len(),
            Some(name) => crate::vector_tile::Tile::decode(plain.as_slice())
                .unwrap()
                .layers
                .into_iter()
                .find(|l| l.name == name)
                .map_or(0, |l| l.encoded_len()),
        }
    }

    /// The raw cap that each of `free`'s z0 layers fits alone but their join
    /// does not: three quarters of the two layers' bytes.
    fn cap_between(free: &Path) -> usize {
        let (a, b) = (z0_raw_bytes(free, Some("a")), z0_raw_bytes(free, Some("b")));
        let cap = (a + b) * 3 / 4;
        assert!(a < cap && b < cap, "each layer alone fits: {a} {b} {cap}");
        cap
    }

    fn assert_fits(capped: &Path, cap: usize) {
        let joined = z0_raw_bytes(capped, None);
        assert!(
            joined <= cap,
            "merged tile is {joined} raw bytes, over the {cap}-byte cap"
        );
    }

    /// #838: `--layer-column` applies the size cap to the merged tile, as
    /// tippecanoe does. Each layer alone fits the cap, so each layer's valve
    /// leaves it be; joined, the tile is over the cap.
    #[test]
    fn layer_column_caps_the_merged_tile() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("kinds.parquet");
        let (geoms, kinds) = two_kinds(800);
        crate::overview::testutil::write_input_with_column(
            &input,
            &geoms,
            "kind",
            Arc::new(StringArray::from(kinds)),
            None,
        );
        let run = |cap: Option<usize>| {
            let out = dir.path().join(format!("o-{cap:?}.pmtiles"));
            let mut o = options("kind");
            o.convert.levels = LevelPlan::ZoomRange {
                min_zoom: 0,
                max_zoom: 0,
            };
            o.export.tile_size_limit = cap;
            o.export.compressed_tile_size_limit = None;
            let TilesOutcome::Layered(report) =
                convert_to_pmtiles(&TilesInput::Path(input.clone()), &out, &o).unwrap()
            else {
                panic!("layered report")
            };
            if cap.is_some() {
                assert!(
                    report
                        .layers
                        .iter()
                        .all(|l| l.report.export.valve_dropped_features == 0
                            && l.report.export.merged_features == 0),
                    "each layer alone fits"
                );
                assert!(report.diagnostics.iter().any(|d| matches!(d,
                    crate::diagnostics::Diagnostic::ValveDropped { count } | crate::diagnostics::Diagnostic::Merged { count } if *count > 0
                )), "loss in the joint valve must be reported");
            }
            out
        };
        let cap = cap_between(&run(None));
        assert_fits(&run(Some(cap)), cap);
        // The compressed cap is measured on the whole join as well.
        let free = run(None);
        let index = ArchiveIndex::open(&free).unwrap();
        let tile = index.tiles().next().unwrap().unwrap();
        let gzip_cap = tile.range.len() * 3 / 4;
        let out = dir.path().join("gzip.pmtiles");
        let mut o = options("kind");
        o.convert.levels = LevelPlan::ZoomRange {
            min_zoom: 0,
            max_zoom: 0,
        };
        o.export.tile_size_limit = None;
        o.export.compressed_tile_size_limit = Some(gzip_cap);
        convert_to_pmtiles(&TilesInput::Path(input), &out, &o).unwrap();
        let index = ArchiveIndex::open(&out).unwrap();
        assert!(index.tiles().next().unwrap().unwrap().range.len() <= gzip_cap);
    }

    /// #838: `pyramid` bands of two layers that share a zoom get the cap on
    /// the merged tile, as `--layer-column` does.
    #[test]
    fn pyramid_shared_zoom_caps_the_merged_tile() {
        let dir = tempfile::tempdir().unwrap();
        let (geoms, kinds) = two_kinds(800);
        let bands: Vec<Band> = ["a", "b"]
            .into_iter()
            .map(|kind| {
                let path = dir.path().join(format!("{kind}.parquet"));
                let (g, k): (Vec<_>, Vec<_>) = geoms
                    .iter()
                    .zip(&kinds)
                    .filter(|(_, k)| **k == kind)
                    .map(|(g, k)| (g.clone(), *k))
                    .unzip();
                crate::overview::testutil::write_input_with_column(
                    &path,
                    &g,
                    "kind",
                    Arc::new(StringArray::from(k)),
                    None,
                );
                Band::new(path, kind.to_string(), 0, 0)
            })
            .collect();
        let run = |cap: Option<usize>| {
            let out = dir.path().join(format!("p-{cap:?}.pmtiles"));
            let mut opts = crate::pyramid::PyramidOptions {
                work_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            };
            opts.export.tile_size_limit = cap;
            crate::pyramid::build_pyramid(&bands, &out, &opts).unwrap();
            out
        };
        let cap = cap_between(&run(None));
        assert_fits(&run(Some(cap)), cap);
    }

    #[test]
    #[cfg(feature = "mlt")]
    fn joined_mlt_fit_converts_layers_and_fits() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("kinds.parquet");
        let geoms = (0..200)
            .map(|i| {
                Some(geo::Geometry::Point(geo::Point::new(
                    -150.0 + (i % 40) as f64 * 7.0,
                    -50.0 + (i / 40) as f64 * 20.0,
                )))
            })
            .collect::<Vec<_>>();
        let kinds = (0..200)
            .map(|i| if i % 2 == 0 { "a" } else { "b" })
            .collect::<Vec<_>>();
        crate::overview::testutil::write_input_with_column(
            &input,
            &geoms,
            "kind",
            Arc::new(StringArray::from(kinds)),
            None,
        );
        let run = |cap| {
            let output = dir.path().join(format!("mlt-{cap:?}.pmtiles"));
            let mut opts = options("kind");
            opts.convert.levels = LevelPlan::ZoomRange {
                min_zoom: 0,
                max_zoom: 0,
            };
            opts.convert = opts.convert.verbatim();
            opts.export.tile_format = crate::tile_format::TileFormat::Mlt;
            opts.export.size_valve = super::super::export::SizeValve::Drop;
            opts.export.tile_size_limit = cap;
            opts.export.compressed_tile_size_limit = None;
            convert_to_pmtiles(&TilesInput::Path(input.clone()), &output, &opts).unwrap();
            let index = ArchiveIndex::open(&output).unwrap();
            assert_eq!(
                index.header().tile_type,
                crate::pmtiles_writer::TileType::Mlt
            );
            let tile = index.tiles().next().unwrap().unwrap();
            let raw =
                compression::decompress(&index.read_range(tile.range).unwrap(), Compression::Gzip)
                    .unwrap();
            let mvt = crate::tile_format::mlt_to_mvt(&raw).unwrap();
            (
                raw.len(),
                crate::vector_tile::Tile::decode(mvt.as_slice()).unwrap(),
            )
        };
        let (free_bytes, free) = run(None);
        let cap = free_bytes * 3 / 4;
        crate::overview::export::joined_tile_probe::reset();
        let (bytes, fitted) = run(Some(cap));
        assert!(
            crate::overview::export::joined_tile_probe::counts().1 > 0,
            "must reach joint fitter"
        );
        assert!(bytes <= cap, "{bytes} > {cap}");
        assert_eq!(
            fitted.layers.iter().map(|l| &*l.name).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert!(
            fitted
                .layers
                .iter()
                .map(|l| l.features.len())
                .sum::<usize>()
                < free.layers.iter().map(|l| l.features.len()).sum::<usize>()
        );
    }

    #[test]
    fn joined_retry_fits_several_tiles_at_one_and_two_zooms() {
        let dir = tempfile::tempdir().unwrap();
        let mut geoms = Vec::new();
        let mut kinds = Vec::new();
        for (x, y) in [
            (-100.0, -30.0),
            (-100.0, 30.0),
            (100.0, -30.0),
            (100.0, 30.0),
        ] {
            for i in 0..200 {
                geoms.push(Some(geo::Geometry::Point(geo::Point::new(
                    x + (i % 20) as f64 * 0.1,
                    y + (i / 20) as f64 * 0.1,
                ))));
                kinds.push(if i % 2 == 0 { "a" } else { "b" });
            }
        }
        let input = dir.path().join("clusters.parquet");
        crate::overview::testutil::write_input_with_column(
            &input,
            &geoms,
            "kind",
            Arc::new(StringArray::from(kinds)),
            None,
        );
        for max_zoom in [2, 3] {
            let run = |cap| {
                let output = dir.path().join(format!("batch-{max_zoom}-{cap:?}.pmtiles"));
                let mut opts = options("kind");
                opts.convert.levels = LevelPlan::ZoomRange {
                    min_zoom: 2,
                    max_zoom,
                };
                opts.convert = opts.convert.verbatim();
                opts.convert.profile = crate::overview::level::MemoryProfile::Bounded;
                opts.export.tile_size_limit = cap;
                opts.export.compressed_tile_size_limit = None;
                // Exercise several waves as well as parallel tiles within a wave.
                opts.export.partition_wave = 2;
                convert_to_pmtiles(&TilesInput::Path(input.clone()), &output, &opts).unwrap();
                let index = ArchiveIndex::open(&output).unwrap();
                index
                    .tiles()
                    .map(|tile| {
                        let tile = tile.unwrap();
                        let data = index.read_range(tile.range).unwrap();
                        let raw = compression::decompress(&data, Compression::Gzip).unwrap();
                        let decoded = crate::vector_tile::Tile::decode(raw.as_slice()).unwrap();
                        (
                            tile.id,
                            (
                                raw.len(),
                                decoded
                                    .layers
                                    .iter()
                                    .map(|l| l.features.len())
                                    .sum::<usize>(),
                            ),
                        )
                    })
                    .collect::<std::collections::BTreeMap<_, _>>()
            };
            let free = run(None);
            assert_eq!(free.len(), 4 * usize::from(max_zoom - 1));
            let cap = free.values().map(|(bytes, _)| bytes).min().unwrap() * 3 / 4;
            crate::overview::export::joined_tile_probe::reset();
            let fitted = run(Some(cap));
            assert_eq!(
                crate::overview::export::joined_tile_probe::profile(),
                Some(crate::overview::level::MemoryProfile::Bounded),
                "the joint valve must use the run's conversion profile"
            );
            assert_eq!(
                crate::overview::export::joined_tile_probe::counts(),
                (0, 2),
                "only one wave's two fitted replacements may be live"
            );
            assert_eq!(
                fitted.keys().collect::<Vec<_>>(),
                free.keys().collect::<Vec<_>>()
            );
            for (id, (bytes, features)) in fitted {
                assert!(bytes <= cap, "tile {id}: {bytes} > {cap}");
                assert!(features < free[&id].1, "tile {id} was not fitted");
            }
        }
    }

    #[test]
    fn joined_reports_count_output_tiles_and_valve_once() {
        use crate::diagnostics::Diagnostic;
        let dir = tempfile::tempdir().unwrap();
        let (geoms, kinds) = two_kinds(800);
        let input = dir.path().join("kinds.parquet");
        crate::overview::testutil::write_input_with_column(
            &input,
            &geoms,
            "kind",
            Arc::new(StringArray::from(kinds)),
            None,
        );
        let bands: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|name| {
                let path = dir.path().join(format!("{name}.parquet"));
                crate::overview::testutil::write_input_with_column(
                    &path,
                    &geoms[..400],
                    "kind",
                    Arc::new(StringArray::from(vec![name; 400])),
                    None,
                );
                Band::new(path, name, 0, 0)
            })
            .collect();
        for pyramid in [false, true] {
            for cap in [1, 2000] {
                let output = dir.path().join(format!("report-{pyramid}-{cap}.pmtiles"));
                let mut opts = options("kind");
                opts.convert.levels = LevelPlan::ZoomRange {
                    min_zoom: 0,
                    max_zoom: 0,
                };
                opts.export.tile_size_limit = Some(cap);
                opts.export.compressed_tile_size_limit = None;
                opts.export.size_valve = super::super::export::SizeValve::Drop;
                let mut source_dropped = 0;
                let events = if pyramid {
                    // Standalone bands price only their original export valve.
                    for (i, band) in bands.iter().enumerate() {
                        let baseline = crate::pyramid::build_pyramid(
                            std::slice::from_ref(band),
                            &dir.path().join(format!("baseline-{cap}-{i}.pmtiles")),
                            &crate::pyramid::PyramidOptions {
                                convert: opts.convert.clone(),
                                export: opts.export.clone(),
                                ..Default::default()
                            },
                        )
                        .unwrap();
                        source_dropped += baseline
                            .diagnostics
                            .iter()
                            .filter_map(|d| match d {
                                Diagnostic::ValveDropped { count } => Some(count),
                                _ => None,
                            })
                            .sum::<usize>();
                    }
                    crate::pyramid::build_pyramid(
                        &bands,
                        &output,
                        &crate::pyramid::PyramidOptions {
                            convert: opts.convert.clone(),
                            export: opts.export.clone(),
                            ..Default::default()
                        },
                    )
                    .unwrap()
                    .diagnostics
                } else {
                    let TilesOutcome::Layered(report) =
                        convert_to_pmtiles(&TilesInput::Path(input.clone()), &output, &opts)
                            .unwrap()
                    else {
                        panic!("layered report")
                    };
                    source_dropped = report
                        .layers
                        .iter()
                        .map(|l| l.report.export.valve_dropped_features)
                        .sum();
                    report
                        .diagnostics
                        .into_iter()
                        .chain(
                            report
                                .layers
                                .into_iter()
                                .flat_map(|l| l.report.export.diagnostics),
                        )
                        .collect()
                };
                let index = ArchiveIndex::open(&output).unwrap();
                let mut over = 0;
                let mut remaining = 0;
                for tile in index.tiles() {
                    let tile = tile.unwrap();
                    let bytes = index.read_range(tile.range).unwrap();
                    let raw =
                        compression::decompress_capped(&bytes, Compression::Gzip, 1 << 26).unwrap();
                    over += usize::from(raw.len() > cap);
                    remaining += crate::vector_tile::Tile::decode(raw.as_slice())
                        .unwrap()
                        .layers
                        .iter()
                        .map(|l| l.features.len())
                        .sum::<usize>();
                }
                assert_eq!(
                    events
                        .iter()
                        .filter_map(|d| if let Diagnostic::TilesOverLimit { count, .. } = d {
                            Some(count)
                        } else {
                            None
                        })
                        .sum::<usize>(),
                    over,
                    "pyramid={pyramid}, cap={cap}"
                );
                if cap == 1 {
                    assert_eq!(
                        events
                            .iter()
                            .filter_map(|d| match d {
                                Diagnostic::TilesOverLimit { merged_tiles, .. } =>
                                    Some(merged_tiles),
                                _ => None,
                            })
                            .sum::<usize>(),
                        0,
                        "the fitted drop survivor is not a merge"
                    );
                }
                assert_eq!(
                    events
                        .iter()
                        .filter_map(|d| if let Diagnostic::ValveDropped { count } = d {
                            Some(count)
                        } else {
                            None
                        })
                        .sum::<usize>(),
                    // A joined tile starts over from its sources' features, so
                    // what their own valves dropped of it does not add up.
                    800 - remaining,
                    "pyramid={pyramid}, cap={cap}"
                );
                assert!(
                    remaining < 800 - source_dropped,
                    "the joint retry also drops features"
                );
            }
        }
    }

    /// Points that two layers share out in every tile, past a cap that each
    /// layer's own valve and the joint one must cut: `tilestats` counts what
    /// is left, whoever joins the layers.
    #[test]
    fn tilestats_count_the_features_a_refit_leaves() {
        use crate::overview::once_shard_tests::assert_tilestats;
        use crate::pyramid::{build_pyramid, PyramidOptions};
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        let geoms: Vec<_> = (0..400u32)
            .map(|i| {
                let (x, y) = (
                    f64::from(i * 7 % 400) / 200.0,
                    f64::from(i * 37 % 400) / 200.0,
                );
                Some(geo::Point::new(9.0 + x, 40.0 + y).into())
            })
            .collect();
        let write = |name: &str, kinds: Vec<&str>| {
            let kinds = Arc::new(StringArray::from(kinds));
            let path = at(name);
            crate::overview::testutil::write_input_with_column(&path, &geoms, "kind", kinds, None);
            path
        };
        let both = write("both", (0..400).map(|i| ["a", "b"][i % 2]).collect());
        let bands = ["a", "b"].map(|name| Band::new(write(name, vec!["x"; 400]), name, 0, 3));
        for format in [TileFormat::Mvt, TileFormat::Mlt] {
            for valve in [SizeValve::Drop, SizeValve::Merge] {
                let mut opts = options("kind");
                opts.export.tile_size_limit = Some(1000);
                opts.export.size_valve = valve;
                opts.export.tile_format = format;
                let layered = at("layered.pmtiles");
                convert_to_pmtiles(&TilesInput::Path(both.clone()), &layered, &opts).unwrap();
                assert_tilestats(&layered);

                let pyramid = PyramidOptions {
                    export: opts.export.clone(),
                    ..PyramidOptions::default()
                };
                let sources = at("sources.pmtiles");
                build_pyramid(&bands, &sources, &pyramid).unwrap();
                assert_tilestats(&sources);

                // Archives have no overview to refit from.
                let archives = bands.clone().map(|band| {
                    let archive = at(&format!("{}.pmtiles", band.layer));
                    let layer = band.layer.clone();
                    build_pyramid(&[band], &archive, &pyramid).unwrap();
                    Band::new(archive, layer, 0, 3)
                });
                let joined = at("joined.pmtiles");
                build_pyramid(&archives, &joined, &pyramid).unwrap();
                assert_tilestats(&joined);
            }
        }
    }

    #[test]
    fn joined_archive_caps_warn_and_fitting_tiles_are_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let (geoms, _) = two_kinds(8);
        let bands: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|name| {
                let input = dir.path().join(format!("{name}.parquet"));
                crate::overview::testutil::write_input_with_column(
                    &input,
                    &geoms,
                    "kind",
                    Arc::new(StringArray::from(vec![name; 8])),
                    None,
                );
                let archive = dir.path().join(format!("{name}.pmtiles"));
                let mut opts = options("kind");
                opts.layer_column = None;
                opts.layer_name = Some(name.into());
                opts.convert.levels = LevelPlan::ZoomRange {
                    min_zoom: 0,
                    max_zoom: 0,
                };
                opts.export.tile_size_limit = None;
                opts.export.compressed_tile_size_limit = None;
                convert_to_pmtiles(&TilesInput::Path(input), &archive, &opts).unwrap();
                Band::new(archive, name, 0, 0)
            })
            .collect();
        let free = dir.path().join("free.pmtiles");
        crate::pyramid::merge_bands(&bands, &free).unwrap();
        let mut opts = crate::pyramid::PyramidOptions::default();
        opts.export.tile_size_limit = Some(1);
        let over = dir.path().join("over.pmtiles");
        let report = crate::pyramid::build_pyramid(&bands, &over, &opts).unwrap();
        assert!(report.diagnostics.iter().any(|d| matches!(d,
            crate::diagnostics::Diagnostic::TilesOverLimit { count: 1, largest, .. }
                if largest.len() == 1 && largest[0].z == 0
        )));
        assert_ne!(std::fs::read(&free).unwrap(), std::fs::read(&over).unwrap());
        assert!(report.diagnostics.iter().any(|d| matches!(
            d,
            crate::diagnostics::Diagnostic::ValveDropped { count: 15 }
        )));

        opts.export.tile_size_limit = Some(1 << 20);
        opts.export.compressed_tile_size_limit = Some(1 << 20);
        // A fitting join must never try to open these missing overviews.
        let sources: Vec<_> = bands
            .iter()
            .map(|b| {
                vec![super::super::export::JointSource {
                    members: Default::default(),
                    path: dir.path().join("must-not-be-opened.parquet"),
                    options: super::super::export::ExportOptions {
                        layer_name: b.layer.clone(),
                        ..opts.export.clone()
                    },
                    min_zoom: 0,
                    max_zoom: 0,
                }]
            })
            .collect();
        let fitting = dir.path().join("fitting.pmtiles");
        let report = crate::pyramid::merge_bands_with_sources(
            &bands,
            &fitting,
            &BandMergeOptions::default(),
            &opts.export,
            &sources,
            &[],
            None,
        )
        .unwrap();
        assert!(!report
            .diagnostics
            .iter()
            .any(|d| matches!(d, crate::diagnostics::Diagnostic::TilesOverLimit { .. })));
        assert_eq!(
            std::fs::read(&free).unwrap(),
            std::fs::read(&fitting).unwrap()
        );
    }

    #[test]
    fn layer_names_trim_and_bucket_blanks() {
        assert!(
            routable(&DataType::Null),
            "an all-null column routes to _unknown"
        );
        assert_eq!(layer_name(None), UNKNOWN_LAYER);
        assert_eq!(layer_name(Some("")), UNKNOWN_LAYER);
        assert_eq!(layer_name(Some(" \t")), UNKNOWN_LAYER);
        assert_eq!(layer_name(Some(" soy ")), "soy");
    }
}
