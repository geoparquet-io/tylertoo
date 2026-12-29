//! The feature-once overview file (`geo:overviews` 0.3, #840): each row is
//! stored once, with its geometry at every level it draws at.
//!
//! **Columns.** The source's own, then [`LEVEL_COLUMN`] (the planned index of
//! the coarsest level the row draws at), [`INPUT_ROW_COLUMN`],
//! [`EXTENT_COLUMN`] (the grid cells all its geometries span) and
//! [`LEVELS_COLUMN`], a struct with one nullable binary child per level. A
//! child is null at a level coarser than the row's own, empty where the row
//! draws nothing, and otherwise a geometry packed by [`Grid`]. An attribute
//! that changes with the level (`point_count`, an accumulated property) is a
//! struct of the same children, `levels_<name>`, which readers publish as
//! `<name>`. Every one of these columns is marked by [`OWN_COLUMN_KEY`].
//!
//! **Rows.** Two layouts share the schema. The *product* also holds the
//! source's geometry and its covering, and each row group holds rows of one
//! `level`. The *working* file, written and read within one run, holds
//! neither geometry nor covering, and keeps the input's row order. Within a
//! row group `input_row` ascends in both. A reader finds a level's row groups
//! by the statistics of `level` alone.

pub(super) mod check;
pub(super) mod reader;
pub(super) mod writer;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};

use arrow_schema::{DataType, Field, Fields, Schema};
use serde::{Deserialize, Serialize};
use tylertoo_io::{ParquetMetaData, Statistics};

use super::level::{Generalization, OVERVIEWS_KEY};
use crate::world::Grid;

/// Name of the mandatory level column (§4.1).
pub(crate) const LEVEL_COLUMN: &str = "level";

/// The overview's optional `input_row` column (#768): each row's position
/// in the convert's input, counted over every part and row group in file
/// order (pruned ones too), so a shard numbers a row as the whole build
/// does. Export ranks points by it (`export::point_rank`); it is never
/// published as a property.
pub(crate) const INPUT_ROW_COLUMN: &str = "input_row";

/// Field metadata key the convert puts on its own `input_row` column.
/// Without it, a column of that name is a user property: published, and
/// never taken for a rank.
pub(super) const INPUT_ROW_MARKER: &str = "tylertoo:input_row";

/// The struct column holding a geometry per level.
pub(super) const LEVELS_COLUMN: &str = "levels";
/// The struct column holding the cells a row spans, over all its levels.
pub(super) const EXTENT_COLUMN: &str = "extent";
/// Prefix of a per-level attribute's column.
pub(super) const ATTRIBUTE_PREFIX: &str = "levels_";
/// Field-metadata key marking a column this format adds. Its value is empty,
/// or the name a per-level attribute is published under.
const OWN_COLUMN_KEY: &str = "tylertoo:overview";

/// The version this module writes.
const VERSION: &str = "0.3.0";
/// The oldest `0.x` it reads.
const MIN_MINOR: u64 = 3;

/// Whether the format added `field`: no property of the data, whoever reads
/// the file.
pub(crate) fn is_own_column(field: &Field) -> bool {
    field.metadata().contains_key(OWN_COLUMN_KEY)
}

/// Whether `field` is the convert's own `input_row` column
/// ([`INPUT_ROW_MARKER`]).
pub(crate) fn is_input_row_column(field: &Field) -> bool {
    field.name() == INPUT_ROW_COLUMN && field.metadata().contains_key(INPUT_ROW_MARKER)
}

/// Whether `field` is one of the columns an overview reserves for itself and
/// never publishes: `level` (case-insensitively, as the collision renames
/// match it) or the convert's `input_row` ([`is_input_row_column`]).
pub(crate) fn is_unpublished_column(field: &Field) -> bool {
    field.name().eq_ignore_ascii_case(LEVEL_COLUMN)
        || is_input_row_column(field)
        || is_own_column(field)
}

/// The columns of the overview `schema` that convert renamed, and their names
/// in the data. Empty for a file that is no overview.
pub(crate) fn renamed_columns(schema: &Schema) -> BTreeMap<String, String> {
    schema
        .metadata()
        .get(OVERVIEWS_KEY)
        // The one field every version of the object keeps in the same place.
        .and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok())
        .and_then(|m| serde_json::from_value(m["generalization"]["renamed_columns"].clone()).ok())
        .unwrap_or_default()
}

fn own(field: Field, publishes: &str) -> Field {
    let mut metadata = field.metadata().clone();
    metadata.insert(OWN_COLUMN_KEY.to_string(), publishes.to_string());
    field.with_metadata(metadata)
}

/// The physical column of the per-level attribute `name`.
fn attribute_column(name: &str) -> String {
    format!("{ATTRIBUTE_PREFIX}{name}")
}

/// Every column name a file with the per-level attributes `attributes` takes:
/// a source column that matches one, whatever its case, must be renamed.
pub(super) fn reserved_columns<'a>(attributes: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    [LEVEL_COLUMN, INPUT_ROW_COLUMN, EXTENT_COLUMN, LEVELS_COLUMN]
        .map(str::to_string)
        .into_iter()
        .chain(attributes.into_iter().map(attribute_column))
        .collect()
}

/// One level of the file, in the footer's coarse-to-fine list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct FileLevel {
    /// The level's index in the *planned* pyramid, which names its children
    /// and is the value `level` holds. A shard, or a file with a zoom
    /// ceiling, lists only some of the plan.
    pub(super) index: u8,
    /// Ground sample distance, metres.
    pub(super) gsd: f64,
    /// Absent when the levels were given as explicit GSDs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) zoom: Option<u8>,
    /// Rows that draw something here, which [`writer::LevelsWriter::finish`]
    /// fills in. The levels are listed before any row is seen, so one can
    /// turn out empty; an export starts at the first that is not.
    pub(super) features: u64,
}

impl FileLevel {
    fn child(&self) -> String {
        format!("l{}", self.index)
    }
}

/// The `geo:overviews` footer object. Fields it does not name are ignored
/// (spec §3.7), so a newer minor version is read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct LevelsMeta {
    version: String,
    /// `log2` of the grid's cells per world axis ([`Grid::exponent`]).
    grid_bits: u8,
    pub(super) levels: Vec<FileLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) generalization: Option<Generalization>,
}

/// Why a footer describes no file this module reads.
#[derive(Debug, thiserror::Error)]
pub(super) enum MetaError {
    #[error(
        "overview format {0} is older than this build reads (0.{MIN_MINOR}): convert the source \
         again to get a current file"
    )]
    Old(String),
    #[error("overview format {0} is not one this build reads (0.{MIN_MINOR} or a later 0.x)")]
    Unsupported(String),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Invalid(String),
}

fn invalid(message: impl Into<String>) -> MetaError {
    MetaError::Invalid(message.into())
}

/// `MAJOR.MINOR.PATCH`: three all-digit parts, as the spec allows no
/// pre-release or build suffix.
pub(crate) fn parse_version(version: &str) -> Option<[u64; 3]> {
    let number = |p: &str| {
        let digits = p.bytes().all(|b| b.is_ascii_digit());
        digits.then(|| p.parse().ok()).flatten()
    };
    let parts: Option<Vec<u64>> = version.split('.').map(number).collect();
    parts?.try_into().ok()
}

/// The version a `geo:overviews` object declares, if this module reads it.
fn check_version(version: &str) -> Result<(), MetaError> {
    match parse_version(version) {
        Some([0, minor, _]) if minor >= MIN_MINOR => Ok(()),
        Some([0, _, _]) => Err(MetaError::Old(version.to_string())),
        _ => Err(MetaError::Unsupported(version.to_string())),
    }
}

/// Why `metadata`'s file is no source: it is an overview of the older format,
/// whose rows stand for one feature at each level it draws at, or one that a
/// job of a sharded build kept, which holds a part of the features. Any other
/// of this format reads as the data it was made from.
pub(crate) fn no_source(metadata: &ParquetMetaData) -> Option<String> {
    let part = match LevelsMeta::from_json(overviews_json(metadata)?) {
        Err(e @ MetaError::Old(_)) => return Some(e.to_string()),
        Err(_) => return None,
        Ok(meta) => {
            let made = meta.generalization?;
            match made.zoom_ceiling {
                Some(z) => partial(z),
                None if made.source_subset => "the overview file is one data shard of a sharded \
                     build, so it holds only the features near its tiles"
                    .to_string(),
                None => return None,
            }
        }
    };
    Some(format!(
        "{part} and is not the whole dataset. Use the source data instead"
    ))
}

/// What a file written under a zoom ceiling of `z` lacks.
pub(super) fn partial(z: u8) -> String {
    format!(
        "the overview file is partial: it was built with a zoom ceiling of z{z} (the coarse job \
         of a sharded build), so it holds no level finer than z{z}"
    )
}

impl LevelsMeta {
    /// Whether the last level is the canonical one: a file cut at a zoom
    /// ceiling (#541) has none.
    pub(super) fn has_canonical(&self) -> bool {
        (self.generalization.as_ref()).is_none_or(|g| g.zoom_ceiling.is_none())
    }

    pub(super) fn new(
        grid: Grid,
        levels: Vec<FileLevel>,
        generalization: Option<Generalization>,
    ) -> Result<Self, MetaError> {
        let meta = Self {
            version: VERSION.to_string(),
            grid_bits: grid.exponent(),
            levels,
            generalization,
        };
        meta.validate()?;
        Ok(meta)
    }

    /// Parse and validate a footer object. The version is read first, so that
    /// an old file is refused for its version, not for the fields it lacks.
    pub(super) fn from_json(json: &str) -> Result<Self, MetaError> {
        #[derive(Deserialize)]
        struct Versioned {
            version: String,
        }
        check_version(&serde_json::from_str::<Versioned>(json)?.version)?;
        let meta: Self = serde_json::from_str(json)?;
        meta.validate()?;
        Ok(meta)
    }

    fn validate(&self) -> Result<(), MetaError> {
        if Grid::from_exponent(self.grid_bits).is_none() {
            return Err(invalid(format!("grid_bits {} is no grid", self.grid_bits)));
        }
        if self.levels.is_empty() {
            return Err(invalid("levels must be non-empty"));
        }
        if !self.levels.iter().all(|l| l.gsd.is_finite() && l.gsd > 0.0) {
            return Err(invalid("every level's gsd must be above 0"));
        }
        let zooms = self.levels.iter().filter(|l| l.zoom.is_some()).count();
        if zooms != 0 && zooms != self.levels.len() {
            return Err(invalid("zoom must be given for every level or for none"));
        }
        let ordered = self.levels.windows(2).all(|w| {
            w[0].index < w[1].index && w[0].gsd > w[1].gsd && (zooms == 0 || w[0].zoom < w[1].zoom)
        });
        if !ordered {
            return Err(invalid("levels must go from coarse to fine"));
        }
        Ok(())
    }

    /// The bytes each level's own columns take, `(uncompressed, compressed)`.
    pub(super) fn stored_bytes(&self, metadata: &ParquetMetaData) -> Vec<(i64, i64)> {
        let mut bytes = vec![(0, 0); self.levels.len()];
        for column in metadata.row_groups().iter().flat_map(|g| g.columns()) {
            let [root, child] = column.column_path().parts() else {
                continue;
            };
            if root != LEVELS_COLUMN && !root.starts_with(ATTRIBUTE_PREFIX) {
                continue;
            }
            if let Some(k) = self.levels.iter().position(|l| l.child() == *child) {
                bytes[k].0 += column.uncompressed_size();
                bytes[k].1 += column.compressed_size();
            }
        }
        bytes
    }

    /// The grid every level's geometry is on.
    pub(super) fn grid(&self) -> Grid {
        Grid::from_exponent(self.grid_bits).expect("validated")
    }

    /// The struct type of a per-level column whose children are `child`s.
    fn children(&self, child: &DataType) -> DataType {
        DataType::Struct(
            self.levels
                .iter()
                .map(|l| Field::new(l.child(), child.clone(), true))
                .collect(),
        )
    }

    /// The columns the format adds, in file order; `attributes` are the
    /// published names and types of the per-level attributes.
    fn own_fields(&self, attributes: &[Field]) -> Vec<Field> {
        let mut fields = vec![
            own(Field::new(LEVEL_COLUMN, DataType::Int32, false), ""),
            own((*super::source::input_row_field()).clone(), ""),
            own(Field::new(EXTENT_COLUMN, extent_type(), true), ""),
            own(
                Field::new(LEVELS_COLUMN, self.children(&DataType::Binary), false),
                "",
            ),
        ];
        fields.extend(attributes.iter().map(|a| {
            let column = Field::new(
                attribute_column(a.name()),
                self.children(a.data_type()),
                false,
            );
            own(column, a.name())
        }));
        fields
    }
}

/// `{xmin, ymin, xmax, ymax}`, inclusive cell indices.
fn extent_type() -> DataType {
    DataType::Struct(Fields::from_iter(
        ["xmin", "ymin", "xmax", "ymax"].map(|n| Field::new(n, DataType::Int64, false)),
    ))
}

/// What the footer says of one row group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Group {
    /// First and last `level` of its rows.
    levels: (i64, i64),
    /// First and last `input_row`.
    rows: (u64, u64),
    /// The cells its rows span; `None` when no statistics say.
    extent: Option<[i64; 4]>,
}

/// A file's footer, checked: every fact a reader or `check` needs before it
/// decodes a page.
#[derive(Debug, Clone)]
struct Footer {
    meta: LevelsMeta,
    /// File columns.
    level: usize,
    input_row: usize,
    extent: usize,
    levels: usize,
    /// Physical column and published name of each per-level attribute.
    attributes: Vec<(usize, String)>,
    /// Per row group; `None` for one without rows.
    groups: Vec<Option<Group>>,
}

/// The `geo:overviews` object of a Parquet footer.
pub(super) fn overviews_json(metadata: &ParquetMetaData) -> Option<&str> {
    metadata
        .file_metadata()
        .key_value_metadata()?
        .iter()
        .find(|kv| kv.key == OVERVIEWS_KEY)?
        .value
        .as_deref()
}

impl Footer {
    fn parse(json: &str, schema: &Schema, metadata: &ParquetMetaData) -> Result<Self, MetaError> {
        let meta = LevelsMeta::from_json(json)?;
        let column = |field: &Field| {
            let found = schema.index_of(field.name()).ok().filter(|&i| {
                let f = schema.field(i);
                f.data_type() == field.data_type()
                    && f.is_nullable() == field.is_nullable()
                    && is_own_column(f)
            });
            found.ok_or_else(|| {
                invalid(format!(
                    "column {:?} is missing, or is not the {} this format writes",
                    field.name(),
                    field.data_type()
                ))
            })
        };
        let own = meta.own_fields(&[]);
        let (level, input_row, extent, levels) = (
            column(&own[0])?,
            column(&own[1])?,
            column(&own[2])?,
            column(&own[3])?,
        );
        let mut attributes: Vec<(usize, String)> = Vec::new();
        for (i, field) in schema.fields().iter().enumerate() {
            let Some(name) = field.metadata().get(OWN_COLUMN_KEY) else {
                continue;
            };
            if name.is_empty() {
                continue;
            }
            let same_children = match field.data_type() {
                DataType::Struct(c) => c
                    .first()
                    .is_some_and(|c| *field.data_type() == meta.children(c.data_type())),
                _ => false,
            };
            if !same_children || field.is_nullable() {
                return Err(invalid(format!(
                    "column {:?} does not hold one value per level",
                    field.name()
                )));
            }
            if attributes.iter().any(|(_, n)| n == name) {
                return Err(invalid(format!("two columns publish {name:?}")));
            }
            attributes.push((i, name.clone()));
        }
        let groups = groups(&meta, schema, metadata, (level, input_row, extent))?;
        Ok(Self {
            meta,
            level,
            input_row,
            extent,
            levels,
            attributes,
            groups,
        })
    }
}

/// The per-group statistics. Those of `level` and `input_row` are required:
/// they are how a reader finds and orders a level's rows.
fn groups(
    meta: &LevelsMeta,
    schema: &Schema,
    metadata: &ParquetMetaData,
    (level, input_row, extent): (usize, usize, usize),
) -> Result<Vec<Option<Group>>, MetaError> {
    let descr = metadata.file_metadata().schema_descr();
    let mut leaves: HashMap<usize, Vec<usize>> = HashMap::new();
    for leaf in 0..descr.num_columns() {
        leaves
            .entry(descr.get_column_root_idx(leaf))
            .or_default()
            .push(leaf);
    }
    // The footer's embedded Arrow schema can disagree with its columns.
    let leaf = |root: usize, n: usize| match leaves.get(&root) {
        Some(l) if l.len() == n => Ok(l.clone()),
        _ => Err(invalid(format!(
            "column {:?} is stored in another shape than its schema says",
            schema.field(root).name()
        ))),
    };
    let (level, input_row, extent) = (leaf(level, 1)?[0], leaf(input_row, 1)?[0], leaf(extent, 4)?);
    let int32 = |s: &Statistics| match s {
        Statistics::Int32(s) => Some((i64::from(*s.min_opt()?), i64::from(*s.max_opt()?))),
        _ => None,
    };
    let int64 = |s: &Statistics| match s {
        Statistics::Int64(s) => Some((*s.min_opt()?, *s.max_opt()?)),
        _ => None,
    };
    metadata
        .row_groups()
        .iter()
        .enumerate()
        .map(|(g, group)| {
            if group.num_rows() == 0 {
                return Ok(None);
            }
            let stats = |leaf: usize| group.column(leaf).statistics();
            let missing = |column: &str| {
                invalid(format!(
                    "row group {g} has no usable statistics for {column:?}"
                ))
            };
            let levels = stats(level)
                .and_then(int32)
                .ok_or_else(|| missing(LEVEL_COLUMN))?;
            let listed = |v: i64| meta.levels.iter().any(|l| i64::from(l.index) == v);
            if !listed(levels.0) || !listed(levels.1) {
                return Err(invalid(format!(
                    "row group {g} holds levels {} to {}, which the footer does not list",
                    levels.0, levels.1
                )));
            }
            // Stored signed; a file of 2^63 rows is refused with the rest.
            let rows = stats(input_row)
                .and_then(int64)
                .and_then(|(a, b)| Some((u64::try_from(a).ok()?, u64::try_from(b).ok()?)))
                .ok_or_else(|| missing(INPUT_ROW_COLUMN))?;
            let side = |i: usize| stats(extent[i]).and_then(int64);
            let extent = (|| Some([side(0)?.0, side(1)?.0, side(2)?.1, side(3)?.1]))();
            Ok(Some(Group {
                levels,
                rows,
                extent,
            }))
        })
        .collect()
}
