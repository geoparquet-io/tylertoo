//! Which property columns a conversion or export carries (#386).
//!
//! tippecanoe has `-x` / `-X` (exclude) and `-y` (include) for this; here the
//! same choice is [`PropertySelection`], resolved once against the input
//! schema into the set of root columns to read. The geometry column is never
//! a property and is always kept. Neither is the geometry's bbox covering
//! struct (#401): the writer regenerates it from the geometry, so a
//! selection never reads the input's and cannot name it. Applied at *scan*
//! time on `overview` / `tiles` (the excluded columns are not decoded, and
//! the intermediate
//! overview file only carries what was asked for) and at export time on
//! `export-pmtiles` (the overview file is unchanged; the tiles carry the
//! selection). The flags combine as tippecanoe's do: an include list is the
//! whole answer and the exclude flags are then ignored (see
//! [`PropertySelection::keeps`]).
//!
//! A column a tuning knob reads (`--sort-key`, `--filter`,
//! `--accumulate-attribute`, `--magnitude-ladder` / `--entry-zoom`,
//! `--class-rank`) must stay included: the knobs evaluate over the projected
//! batches, so excluding it would make them silently inert. That is rejected
//! with the knob's name rather than papered over.

use std::collections::BTreeSet;

use arrow_schema::Schema;
use thiserror::Error;

/// Include/exclude choice over property columns. Names are exact
/// (parquet column names are case-sensitive).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct PropertySelection {
    /// When `Some`, only these properties are kept (`-y`), and `exclude` /
    /// `exclude_all` are ignored, as in tippecanoe. An empty list keeps
    /// none — the same as [`Self::exclude_all`].
    #[serde(rename = "include_properties")]
    #[cfg_attr(feature = "cli", arg(action = clap::ArgAction::Append, long = "include-property", id = "include_properties", value_name = "NAME"))]
    #[cfg_attr(feature = "cli", arg(help = "Keep only these properties in the tiles (repeatable). The input keeps every column, and the `--feature-order` column must stay", long_help = None))]
    pub include: Option<Vec<String>>,
    /// Properties dropped (`-x`). Ignored when `include` is given.
    #[serde(
        rename = "exclude_properties",
        serialize_with = "serialize_names",
        deserialize_with = "deserialize_names"
    )]
    #[cfg_attr(
        feature = "cli",
        arg(
            long = "exclude-property",
            id = "exclude_properties",
            value_name = "NAME"
        )
    )]
    #[cfg_attr(feature = "cli", arg(help = "Drop these properties from the tiles (repeatable). `--include-property` overrides it", long_help = None))]
    pub exclude: Vec<String>,
    /// Keep no properties at all (`-X`): geometry-only output. Ignored when
    /// `include` is given.
    #[serde(rename = "exclude_all_properties")]
    #[cfg_attr(
        feature = "cli",
        arg(long = "exclude-all-properties", id = "exclude_all_properties")
    )]
    #[cfg_attr(feature = "cli", arg(help = "Drop every property, writing geometry-only tiles. `--include-property` overrides it", long_help = None))]
    pub exclude_all: bool,
}

with_setters!(PropertySelection {
    with_include => include: Option<Vec<String>>,
    with_exclude => exclude: Vec<String>,
    with_exclude_all => exclude_all: bool,
});

/// Why a selection could not be applied to a schema.
#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum PropertySelectionError {
    /// An `include` name matches no input column: asking for a column that
    /// is not there is a typo, not a preference.
    #[error("included property {name:?} is not a column of the input (columns: {available})")]
    #[non_exhaustive]
    UnknownInclude { name: String, available: String },

    /// The geometry column was named as a property.
    #[error("{name:?} is the geometry column, not a property; it is always kept")]
    #[non_exhaustive]
    GeometryColumn { name: String },

    /// The geometry's bbox covering struct was named in an include list
    /// (#401). The writer drops the input's covering and regenerates its
    /// own, so including it would change nothing.
    #[error(
        "{name:?} is the geometry's bbox covering, not a property; the writer regenerates \
         it, so it cannot be selected"
    )]
    #[non_exhaustive]
    CoveringColumn { name: String },

    /// A second geometry column was named in an include list.
    #[error("{name:?} is a second geometry column, not a property; a selection always drops it")]
    #[non_exhaustive]
    SecondGeometry { name: String },

    /// A column a tuning knob reads was excluded.
    #[error(
        "property {name:?} is excluded but {knob} reads it; keep it in the selection or \
         drop the knob"
    )]
    #[non_exhaustive]
    RequiredByKnob { name: String, knob: String },
}

/// A property left out of the tiles below a zoom, except on large features
/// (#794): `NAME:ZOOM[:SIZEpx]`, read from the right, as a name may hold
/// colons.
#[derive(Debug, Clone, PartialEq)]
pub struct PropertyMinZoom {
    pub(crate) name: String,
    /// Every feature carries the property from here on.
    pub(crate) zoom: u8,
    /// Below `zoom`, features at least this large keep it, in pixels of a
    /// tile 256 wide.
    pub(crate) min_px: Option<f64>,
}

impl PropertyMinZoom {
    /// What to say when `name` ends as a rule without its `px` would.
    pub(crate) fn px_hint(name: &str) -> &'static str {
        match name.rsplit_once(':') {
            Some((_, last)) if last.parse::<f64>().is_ok() => {
                "; a size needs its unit, as in name:14:32px"
            }
            _ => "",
        }
    }
}

impl std::str::FromStr for PropertyMinZoom {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let bad = |why: String| format!("invalid --property-min-zoom '{s}': {why}");
        let (rest, size) = match s.rsplit_once(':') {
            Some((rest, last)) if last.ends_with("px") => (rest, Some(last)),
            _ => (s, None),
        };
        let min_px = size
            .map(|size| {
                let px = size.strip_suffix("px").and_then(|px| px.parse().ok());
                px.filter(|px: &f64| px.is_finite() && *px > 0.0)
                    .ok_or_else(|| bad(format!("the size must be above 0px, not {size:?}")))
            })
            .transpose()?;
        let (name, zoom) = rest
            .rsplit_once(':')
            .filter(|(name, _)| !name.is_empty())
            .ok_or_else(|| bad("expected NAME:ZOOM or NAME:ZOOM:SIZEpx".to_string()))?;
        let max = crate::tile::MAX_ZOOM;
        let zoom = (zoom.parse().ok().filter(|z| *z <= max)).ok_or_else(|| {
            let hint = if min_px.is_none() {
                Self::px_hint(name)
            } else {
                ""
            };
            bad(format!("{zoom:?} is no zoom from 0 to {max}{hint}"))
        })?;
        Ok(Self {
            name: name.to_string(),
            zoom,
            min_px,
        })
    }
}

impl std::fmt::Display for PropertyMinZoom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.name, self.zoom)?;
        self.min_px.map_or(Ok(()), |px| write!(f, ":{px}px"))
    }
}

/// The zooms that one band of an archive ends, for [`warn_rules_cut_short`].
pub(crate) struct RuledBand<'a> {
    /// The layer, and whether the band draws cells: bands alike in both
    /// continue each other.
    pub(crate) of: (&'a str, bool),
    pub(crate) end: u8,
    pub(crate) label: String,
    /// The rules on what the band holds.
    pub(crate) rules: &'a [PropertyMinZoom],
    /// What a pre-tiled band holds, which no rule reaches.
    pub(crate) whole: Option<&'a std::collections::BTreeSet<String>>,
}

/// Warn about each rule whose property no zoom has on every feature, because
/// the last band with it ends before the rule's zoom and the archive (#794).
pub(crate) fn warn_rules_cut_short(
    bands: &[RuledBand<'_>],
    diagnostics: &crate::diagnostics::Diagnostics,
) {
    let top = bands.iter().map(|band| band.end).max();
    for band in bands.iter().filter(|band| Some(band.end) < top) {
        for rule in band.rules {
            let continues = |other: &RuledBand<'_>| {
                let has = other.rules.iter().any(|r| r.name == rule.name)
                    || other.whole.is_some_and(|names| names.contains(&rule.name));
                other.of == band.of && other.end > band.end && has
            };
            if rule.zoom > band.end && !bands.iter().any(continues) {
                diagnostics.once(crate::diagnostics::Diagnostic::PropertyMinZoomPastBand {
                    count: 1,
                    name: rule.name.clone(),
                    zoom: rule.zoom,
                    end: band.end,
                    band: band.label.clone(),
                });
            }
        }
    }
}

impl serde::Serialize for PropertyMinZoom {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        super::config::spelled::serialize(self, s)
    }
}

impl<'de> serde::Deserialize<'de> for PropertyMinZoom {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        super::config::spelled::deserialize(d)
    }
}

/// A list, written as `null` when empty (Python's default `None`).
pub(crate) fn serialize_names<S: serde::Serializer, T: serde::Serialize>(
    names: &[T],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::Serialize;
    if names.is_empty() {
        serializer.serialize_none()
    } else {
        names.serialize(serializer)
    }
}

/// A list, with `null` (Python's `None`) read as empty.
pub(crate) fn deserialize_names<'de, D: serde::Deserializer<'de>, T: serde::Deserialize<'de>>(
    deserializer: D,
) -> Result<Vec<T>, D::Error> {
    use serde::Deserialize;
    Option::<Vec<T>>::deserialize(deserializer).map(Option::unwrap_or_default)
}

impl PropertySelection {
    /// Keep every property (the default).
    pub fn all() -> Self {
        Self::default()
    }

    /// `true` when the selection changes nothing.
    pub fn is_identity(&self) -> bool {
        self.include.is_none() && self.exclude.is_empty() && !self.exclude_all
    }

    /// Whether a property named `name` survives the selection.
    ///
    /// The three fields are read the way tippecanoe reads `-y` / `-x` / `-X`
    /// (`main.cpp` sets `exclude_all` for `-y`; `serial.cpp` then keeps a
    /// key iff it is in `include`, never consulting `exclude`): an include
    /// list is the whole answer, so `-X -y foo` keeps `foo` and
    /// `-y a -y b -x b` keeps both. Without one, `-X` keeps nothing and `-x`
    /// drops what it names.
    pub fn keeps(&self, name: &str) -> bool {
        if let Some(include) = &self.include {
            return include.iter().any(|n| n == name);
        }
        if self.exclude_all {
            return false;
        }
        !self.exclude.iter().any(|n| n == name)
    }

    /// Whether the selection may keep the column an option calls `name`, before
    /// there is a schema: `--filter` ignores case, an overview has the
    /// data's `level` as `level_`, and a selection never drops the geometry.
    pub(crate) fn may_keep(&self, name: &str) -> bool {
        self.keeps(name)
            || name.to_ascii_lowercase().contains("geom")
            || (self.include.iter().flatten())
                .any(|n| (n.trim_matches('_')).eq_ignore_ascii_case(name.trim_matches('_')))
    }

    #[doc(hidden)]
    /// Resolve the selection against `schema` into the sorted root-column
    /// indices to keep: the geometry column plus every kept property.
    ///
    /// `required` lists `(column, knob)` pairs — columns a tuning knob reads
    /// and the knob's display name — which must survive the selection.
    /// Unknown `exclude` names are reported through `warn` (excluding a
    /// column that is not there is harmless); unknown `include` names are an
    /// error.
    ///
    /// # Errors
    ///
    /// Returns a [`PropertySelectionError`] if an `include` name is the
    /// geometry column or not a column of `schema`, or if the selection drops a
    /// column a knob in `required` reads.
    pub fn resolve(
        &self,
        schema: &Schema,
        geom_idx: usize,
        required: &[(String, String)],
        warn: &mut dyn FnMut(String),
    ) -> Result<Vec<usize>, PropertySelectionError> {
        let names: Vec<&str> = schema.fields().iter().map(|f| f.name().as_str()).collect();
        let geom_name = names[geom_idx];
        if self.is_identity() {
            // Every column of the data, a second geometry too. Not the
            // covering, which the writer builds from the geometry.
            let covering = crate::resolved_schema::ResolvedSchema::resolve(schema)
                .ok()
                .and_then(|s| s.covering().and_then(|c| c.xmin_path.first().cloned()));
            let fields = schema.fields().iter().enumerate();
            let data = fields.filter(|(_, f)| {
                !super::levels::is_own_column(f) && Some(f.name()) != covering.as_ref()
            });
            return Ok(data.map(|(i, _)| i).collect());
        }
        // A column the overview format added to its file is none of the data's.
        let position = |n: &str| {
            (schema.fields().iter()).position(|f| f.name() == n && !super::levels::is_own_column(f))
        };
        let has = |n: &str| position(n).is_some();
        let properties = property_indices(schema, geom_idx);
        let data_name = |n: &str| crate::resolved_schema::data_name(schema, n);
        let resolved = crate::resolved_schema::ResolvedSchema::resolve(schema).ok();
        let is_geometry = |n: &String| {
            (resolved.as_ref()).is_some_and(|r| r.geometry_columns().contains(n)) && has(n)
        };
        let is_covering = |n: &String| {
            !is_geometry(n)
                && position(n).is_some_and(|i| i != geom_idx && !properties.contains(&i))
        };

        if let Some(include) = &self.include {
            for name in include {
                if name == geom_name {
                    return Err(PropertySelectionError::GeometryColumn { name: name.clone() });
                }
                if is_geometry(name) {
                    return Err(PropertySelectionError::SecondGeometry {
                        name: data_name(name),
                    });
                }
                if is_covering(name) {
                    return Err(PropertySelectionError::CoveringColumn { name: name.clone() });
                }
                if !has(name) {
                    return Err(PropertySelectionError::UnknownInclude {
                        name: name.clone(),
                        available: properties
                            .iter()
                            .map(|&i| format!("{:?}", data_name(names[i])))
                            .collect::<Vec<_>>()
                            .join(", "),
                    });
                }
            }
        }
        for name in &self.exclude {
            if name == geom_name {
                return Err(PropertySelectionError::GeometryColumn { name: name.clone() });
            }
            if is_covering(name) {
                warn(format!(
                    "excluded property {name:?} is the geometry's bbox covering, not a \
                     property; the writer regenerates it, so it cannot be selected"
                ));
            } else if !has(name) {
                warn(format!(
                    "excluded property {:?} is not a column of the input; nothing to drop",
                    crate::input::redact_query(name)
                ));
            }
        }
        for (name, knob) in required {
            if let Some(index) = super::filter::resolve_column(schema, name) {
                let name = names[index];
                if index != geom_idx && !self.keeps(name) {
                    return Err(PropertySelectionError::RequiredByKnob {
                        name: data_name(name),
                        knob: knob.clone(),
                    });
                }
            }
        }

        // The covering is not read: the writer builds its own from the
        // geometry, so decoding the input's would only be thrown away.
        let kept: BTreeSet<usize> = std::iter::once(geom_idx)
            .chain(properties.iter().copied().filter(|&i| self.keeps(names[i])))
            .collect();
        Ok(kept.into_iter().collect())
    }
}

/// The indices of `schema`'s property columns: every column except the
/// geometry and its bbox covering struct
/// ([`super::writer::is_covering_column`], #401), in schema order.
///
/// The covering the schema's `geo` metadata declares for the geometry
/// column counts under any name, as it does on export: parquet carries the
/// file's key-value metadata into the Arrow schema.
pub(crate) fn property_indices(schema: &Schema, _geom_idx: usize) -> Vec<usize> {
    crate::resolved_schema::ResolvedSchema::resolve(schema)
        .map(|s| s.properties().to_vec())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_schema::{DataType, Field};

    fn schema() -> Schema {
        Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("confidence", DataType::Float32, true),
            Field::new("geometry", DataType::Binary, false),
            Field::new("metrics:area", DataType::Float32, true),
            Field::new("admin:country_code", DataType::Utf8, true),
        ])
    }

    fn resolve(
        sel: &PropertySelection,
        required: &[(&str, &str)],
    ) -> Result<Vec<usize>, PropertySelectionError> {
        let required: Vec<(String, String)> = required
            .iter()
            .map(|(c, k)| (c.to_string(), k.to_string()))
            .collect();
        sel.resolve(&schema(), 2, &required, &mut |_| {})
    }

    #[test]
    fn a_min_zoom_rule_is_read_from_the_right() {
        let rule = |s: &str| s.parse::<PropertyMinZoom>();
        for (s, name, zoom, min_px) in [
            ("name:14", "name", 14, None),
            ("name:14:32px", "name", 14, Some(32.0)),
            ("name:0:0.5px", "name", 0, Some(0.5)),
            ("ns:name:30", "ns:name", 30, None),
            ("kind:1:14:32px", "kind:1", 14, Some(32.0)),
            (" lead :3", " lead ", 3, None),
        ] {
            let name = name.to_string();
            assert_eq!(rule(s), Ok(PropertyMinZoom { name, zoom, min_px }));
            assert_eq!(rule(s).unwrap().to_string(), s);
        }
        for (s, part) in [
            ("name", "NAME:ZOOM"),
            (":14", "NAME:ZOOM"),
            ("14:32px", "NAME:ZOOM"),
            ("name:", "no zoom"),
            ("name:31", "from 0 to 30"),
            ("name:14:0px", "above 0px"),
            ("name:14:-1px", "above 0px"),
            ("name:14:NaNpx", "above 0px"),
            ("name:14:infpx", "above 0px"),
            ("name:14:32pxpx", "above 0px"),
            ("name:14:32", "name:14:32px"),
        ] {
            let said = rule(s).unwrap_err();
            assert!(said.contains(part) && said.contains(s), "{said}");
        }
        assert!(!rule("name:31").unwrap_err().contains("unit"));
    }

    #[test]
    fn identity_keeps_every_column() {
        let sel = PropertySelection::all();
        assert!(sel.is_identity());
        assert_eq!(resolve(&sel, &[]).unwrap(), vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn include_keeps_only_the_named_properties_plus_geometry() {
        let sel = PropertySelection {
            include: Some(vec!["confidence".into(), "metrics:area".into()]),
            ..Default::default()
        };
        assert_eq!(resolve(&sel, &[]).unwrap(), vec![1, 2, 3]);
    }

    #[test]
    fn exclude_drops_the_named_properties() {
        let sel = PropertySelection {
            exclude: vec!["id".into(), "admin:country_code".into()],
            ..Default::default()
        };
        assert_eq!(resolve(&sel, &[]).unwrap(), vec![1, 2, 3]);
    }

    /// tippecanoe `-y a -y b -x b` keeps both: `serial.cpp` consults only
    /// the include set once `-y` is given, so `-x` is ignored.
    #[test]
    fn include_wins_over_exclude() {
        let sel = PropertySelection {
            include: Some(vec!["confidence".into(), "metrics:area".into()]),
            exclude: vec!["metrics:area".into()],
            ..Default::default()
        };
        assert_eq!(resolve(&sel, &[]).unwrap(), vec![1, 2, 3]);
    }

    #[test]
    fn exclude_all_leaves_geometry_only() {
        let sel = PropertySelection {
            exclude_all: true,
            ..Default::default()
        };
        assert_eq!(resolve(&sel, &[]).unwrap(), vec![2]);
        // ... and `-x` on top changes nothing.
        let sel = PropertySelection {
            exclude_all: true,
            exclude: vec!["confidence".into()],
            ..Default::default()
        };
        assert_eq!(resolve(&sel, &[]).unwrap(), vec![2]);
    }

    /// tippecanoe `-X -y foo` keeps `foo`: `-y` itself implies `-X`, and the
    /// include set is what is consulted.
    #[test]
    fn include_wins_over_exclude_all() {
        let sel = PropertySelection {
            exclude_all: true,
            include: Some(vec!["confidence".into()]),
            ..Default::default()
        };
        assert_eq!(resolve(&sel, &[]).unwrap(), vec![1, 2]);
    }

    #[test]
    fn empty_include_list_keeps_no_properties() {
        let sel = PropertySelection {
            include: Some(vec![]),
            ..Default::default()
        };
        assert_eq!(resolve(&sel, &[]).unwrap(), vec![2]);
    }

    #[test]
    fn unknown_include_is_an_error_listing_the_columns() {
        let sel = PropertySelection {
            include: Some(vec!["confidnece".into()]),
            ..Default::default()
        };
        let err = resolve(&sel, &[]).unwrap_err();
        match &err {
            PropertySelectionError::UnknownInclude { name, available } => {
                assert_eq!(name, "confidnece");
                assert!(available.contains("\"confidence\""), "{available}");
                assert!(!available.contains("geometry"), "{available}");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn unknown_exclude_only_warns() {
        let sel = PropertySelection {
            exclude: vec!["nope".into()],
            ..Default::default()
        };
        let mut warnings = Vec::new();
        let kept = sel
            .resolve(&schema(), 2, &[], &mut |w| warnings.push(w))
            .unwrap();
        assert_eq!(kept, vec![0, 1, 2, 3, 4]);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("\"nope\""));
    }

    #[test]
    fn geometry_cannot_be_named_as_a_property() {
        let inc = PropertySelection {
            include: Some(vec!["geometry".into()]),
            ..Default::default()
        };
        assert!(matches!(
            resolve(&inc, &[]),
            Err(PropertySelectionError::GeometryColumn { .. })
        ));
        let exc = PropertySelection {
            exclude: vec!["geometry".into()],
            ..Default::default()
        };
        assert!(matches!(
            resolve(&exc, &[]),
            Err(PropertySelectionError::GeometryColumn { .. })
        ));
    }

    #[test]
    fn excluding_a_column_a_knob_reads_is_an_error_naming_the_knob() {
        let sel = PropertySelection {
            exclude: vec!["confidence".into()],
            ..Default::default()
        };
        let err = resolve(&sel, &[("confidence", "--sort-key")]).unwrap_err();
        assert_eq!(
            err,
            PropertySelectionError::RequiredByKnob {
                name: "confidence".into(),
                knob: "--sort-key".into()
            }
        );
        // A knob column that is kept is fine, and one absent from the
        // schema is the knob's own problem to report.
        assert!(resolve(&sel, &[("id", "--sort-key")]).is_ok());
        assert!(resolve(&sel, &[("missing", "--sort-key")]).is_ok());
    }

    /// A GeoParquet input carrying its `bbox` covering struct (#401).
    fn schema_with_covering() -> Schema {
        let float = |n: &str| Field::new(n, DataType::Float64, true);
        Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("geometry", DataType::Binary, false),
            Field::new(
                "bbox",
                DataType::Struct(
                    vec![float("xmin"), float("ymin"), float("xmax"), float("ymax")].into(),
                ),
                true,
            ),
        ])
    }

    /// #401: the writer regenerates the covering, so naming it in an
    /// include list would change nothing. It is not a property, the way the
    /// geometry is not, and asking for it is an error that says why.
    #[test]
    fn including_the_bbox_covering_is_an_error() {
        let sel = PropertySelection {
            include: Some(vec!["id".into(), "bbox".into()]),
            ..Default::default()
        };
        let err = sel
            .resolve(&schema_with_covering(), 1, &[], &mut |_| {})
            .unwrap_err();
        assert_eq!(
            err,
            PropertySelectionError::CoveringColumn {
                name: "bbox".into()
            }
        );
        assert!(err.to_string().contains("regenerate"), "{err}");
    }

    /// #401: excluding the covering is harmless (it never reaches the tiles
    /// as a property), so it warns rather than failing, and a selection
    /// never reads the input covering: the writer builds its own.
    #[test]
    fn the_bbox_covering_is_outside_the_selectable_set() {
        let sel = PropertySelection {
            exclude: vec!["bbox".into()],
            ..Default::default()
        };
        let mut warnings = Vec::new();
        let kept = sel
            .resolve(&schema_with_covering(), 1, &[], &mut |w| warnings.push(w))
            .unwrap();
        assert_eq!(kept, vec![0, 1]);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("\"bbox\""), "{warnings:?}");
        assert!(warnings[0].contains("regenerate"), "{warnings:?}");

        // An unknown-include error does not offer the covering as a choice.
        let sel = PropertySelection {
            include: Some(vec!["nope".into()]),
            ..Default::default()
        };
        match sel.resolve(&schema_with_covering(), 1, &[], &mut |_| {}) {
            Err(PropertySelectionError::UnknownInclude { available, .. }) => {
                assert_eq!(available, "\"id\"");
            }
            other => panic!("unexpected {other:?}"),
        }

        // A struct that merely shares the name but is not a covering stays
        // an ordinary property.
        let schema = Schema::new(vec![
            Field::new("geometry", DataType::Binary, false),
            Field::new(
                "bbox",
                DataType::Struct(vec![Field::new("label", DataType::Utf8, true)].into()),
                true,
            ),
        ]);
        let sel = PropertySelection {
            include: Some(vec!["bbox".into()]),
            ..Default::default()
        };
        assert_eq!(
            sel.resolve(&schema, 0, &[], &mut |_| {}).unwrap(),
            vec![0, 1]
        );
    }

    /// #401 review: the covering the file's `geo` metadata declares is the
    /// covering under any name and child type, as export already treats it.
    /// `extent` with integer children matches neither the default names nor
    /// the four-float rule, so only the declaration identifies it.
    #[test]
    fn the_declared_covering_is_outside_the_selectable_set() {
        let int = |n: &str| Field::new(n, DataType::Int32, true);
        let geo = r#"{"version":"1.1.0","primary_column":"geometry","columns":{"geometry":
            {"encoding":"WKB","geometry_types":[],"covering":{"bbox":{
            "xmin":["extent","xmin"],"ymin":["extent","ymin"],
            "xmax":["extent","xmax"],"ymax":["extent","ymax"]}}}}}"#;
        let fields = vec![
            Field::new("id", DataType::Int64, false),
            Field::new("geometry", DataType::Binary, false),
            Field::new(
                "extent",
                DataType::Struct(vec![int("xmin"), int("ymin"), int("xmax"), int("ymax")].into()),
                true,
            ),
        ];
        let declared = Schema::new_with_metadata(
            fields.clone(),
            [("geo".to_string(), geo.to_string())].into(),
        );
        assert_eq!(property_indices(&declared, 1), vec![0]);
        let sel = PropertySelection {
            include: Some(vec!["extent".into()]),
            ..Default::default()
        };
        assert_eq!(
            sel.resolve(&declared, 1, &[], &mut |_| {}),
            Err(PropertySelectionError::CoveringColumn {
                name: "extent".into()
            })
        );

        // Without the declaration the same struct is an ordinary property.
        let undeclared = Schema::new(fields);
        assert_eq!(property_indices(&undeclared, 1), vec![0, 2]);
    }
}
