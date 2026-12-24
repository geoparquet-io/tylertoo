//! Reads a feature-once overview (`geo:overviews` 0.3) level by level, from
//! the format's description alone and with none of the crate's readers, so
//! that a test of what a conversion wrote is also a test of the format.
#![allow(dead_code, reason = "each user takes what it needs")]

use std::path::Path;
use std::sync::Arc;

use arrow_array::cast::AsArray;
use arrow_array::types::UInt64Type;
use arrow_array::{Array, ArrayRef, BinaryArray, RecordBatch, UInt32Array};
use arrow_schema::{ArrowError, Field, Schema};
use geo::MapCoords;
use tylertoo_core::internal::overview::level::Generalization;
use tylertoo_core::internal::wkb::geometry_to_wkb;
use tylertoo_core::internal::world::{Grid, WORLD};

/// Half the EPSG:3857 world, metres.
const HALF_METRES: f64 = 20_037_508.342_789_244;

/// One level with rows, as the footer has it.
#[derive(Debug, serde::Deserialize)]
pub(crate) struct Level {
    pub index: u8,
    pub gsd: f64,
    pub zoom: Option<u8>,
    features: usize,
}

#[derive(Debug, serde::Deserialize)]
pub(crate) struct Meta {
    grid_bits: u8,
    /// Without the empty ones.
    pub levels: Vec<Level>,
    pub generalization: Option<Generalization>,
}

/// An overview, read whole.
pub(crate) struct Levels {
    meta: Meta,
    rows: RecordBatch,
}

impl Levels {
    pub(crate) fn open<P: AsRef<Path>>(path: P) -> Result<Self, String> {
        let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
        let file = tylertoo_io::open_parquet(file).map_err(|e| e.to_string())?;
        let keys = file.metadata().file_metadata().key_value_metadata();
        let json = keys
            .into_iter()
            .flatten()
            .find(|kv| kv.key == "geo:overviews")
            .and_then(|kv| kv.value.clone())
            .ok_or("no geo:overviews key")?;
        let mut meta: Meta = serde_json::from_str(&json).map_err(|e| e.to_string())?;
        meta.levels.retain(|l| l.features > 0);
        let schema = file.schema().clone();
        let batches: Vec<_> = file
            .build()
            .and_then(|b| b.collect::<Result<_, _>>().map_err(Into::into))
            .map_err(|e| e.to_string())?;
        let rows = tylertoo_io::concat_delivered(&schema, &batches).map_err(|e| e.to_string())?;
        Ok(Self { meta, rows })
    }

    pub(crate) fn meta(&self) -> &Meta {
        &self.meta
    }

    pub(crate) fn num_levels(&self) -> usize {
        self.meta.levels.len()
    }

    /// The rows level `level` draws, in input order, as one batch: the
    /// properties, per-level ones under their published names, `input_row`,
    /// and `geometry` as WKB in EPSG:3857 metres.
    pub(crate) fn read_level(
        &self,
        level: usize,
        _bbox: Option<[f64; 4]>,
    ) -> Result<std::iter::Once<Result<RecordBatch, ArrowError>>, ArrowError> {
        let grid = Grid::from_exponent(self.meta.grid_bits).expect("a grid");
        let child = format!("l{}", self.meta.levels[level].index);
        let at_level = |name: &str| -> ArrayRef {
            let column = self
                .rows
                .column_by_name(name)
                .expect("a column of the format");
            let column = column
                .as_struct()
                .column_by_name(&child)
                .expect("a level's child");
            column.clone()
        };
        let packed = at_level("levels");
        let packed = packed.as_binary::<i32>();
        let ids = self.rows.column_by_name("input_row").expect("input_row");
        let ids = ids.as_primitive::<UInt64Type>().values();
        let mut kept: Vec<u32> = (0..self.rows.num_rows() as u32)
            .filter(|&i| packed.is_valid(i as usize) && !packed.value(i as usize).is_empty())
            .collect();
        kept.sort_by_key(|&i| ids[i as usize]);

        let schema = self.rows.schema();
        let publishes = |f: &Field| f.metadata().get("tylertoo:overview").cloned();
        let per_level: Vec<String> = schema
            .fields()
            .iter()
            .filter_map(|f| publishes(f))
            .collect();
        let (mut fields, mut columns) = (Vec::<Field>::new(), Vec::new());
        for (field, column) in schema.fields().iter().zip(self.rows.columns()) {
            let own = publishes(field);
            let (name, column) = match (own.as_deref(), field.name().as_str()) {
                (None, "geometry" | "bbox") => continue,
                // An accumulated property is drawn as its level has it.
                (None, name) if per_level.iter().any(|p| p == name) => continue,
                (None, name) | (Some(""), name @ "input_row") => (name, column.clone()),
                (Some(""), _) => continue,
                (Some(published), name) => (published, at_level(name)),
            };
            fields.push(Field::new(name, column.data_type().clone(), true));
            columns.push(column);
        }
        let kept = UInt32Array::from(kept);
        let mut columns = columns
            .iter()
            .map(|c| arrow_select::take::take(c, &kept, None))
            .collect::<Result<Vec<_>, _>>()?;
        let metres = |v: f64| v / (WORLD / 2.0) * HALF_METRES;
        let geometry: BinaryArray = kept
            .values()
            .iter()
            .map(|&i| {
                let g = grid
                    .unpack(packed.value(i as usize))
                    .expect("a packed geometry");
                let g = g.map_coords(|c| (metres(c.x), metres(c.y)).into());
                Some(geometry_to_wkb(&g).expect("WKB"))
            })
            .collect();
        let extension = [(
            "ARROW:extension:name".to_string(),
            "geoarrow.wkb".to_string(),
        )];
        fields.push(
            Field::new("geometry", geometry.data_type().clone(), true)
                .with_metadata(extension.into()),
        );
        columns.push(Arc::new(geometry));
        let batch = RecordBatch::try_new(Arc::new(Schema::new(fields)), columns);
        Ok(std::iter::once(batch))
    }
}

/// The columns `path` publishes, by the names it publishes them under, and
/// the format's own.
pub(crate) fn published_names(path: &Path) -> Vec<String> {
    let file = tylertoo_io::open_parquet(std::fs::File::open(path).unwrap()).unwrap();
    let name = |f: &Arc<Field>| match f.metadata().get("tylertoo:overview") {
        Some(published) if !published.is_empty() => published.clone(),
        _ => f.name().clone(),
    };
    file.schema().fields().iter().map(name).collect()
}

/// Whether two geometries in metres differ by no more than their grid's
/// rounding: half a cell of the coarsest one.
pub(crate) fn near(a: &geo::Geometry<f64>, b: &geo::Geometry<f64>) -> bool {
    use geo::CoordsIter;
    let half_cell = HALF_METRES / (WORLD / 2.0) / 2.0 * 1.001;
    std::mem::discriminant(a) == std::mem::discriminant(b)
        && a.coords_count() == b.coords_count()
        && a.coords_iter()
            .zip(b.coords_iter())
            .all(|(a, b)| (a.x - b.x).abs() <= half_cell && (a.y - b.y).abs() <= half_cell)
}
