//! The overview file an export reads: level-banded (0.2), or feature-once
//! (0.3, #840), where every row holds the geometry it draws at each level.

use super::super::level::Level;
use super::super::levels::{self, reader::LevelsReader};
use super::super::read::FooterPrice;
use super::super::writer::is_input_row_column;
use arrow_schema::SchemaRef;

use super::*;
use crate::resolved_schema::ResolvedSchema;

pub(super) enum OverviewFile {
    Bands(Box<OverviewReader>),
    Once(Box<FeatureOnce>),
}

pub(super) struct FeatureOnce {
    path: PathBuf,
    reader: LevelsReader,
    /// The file's levels that draw something: the export's levels.
    levels: Vec<usize>,
    /// The footer as the level-banded format would state it. Its row group
    /// ends mean nothing.
    meta: OverviewsMeta,
}

/// A row group, and the first and last row it may hold.
#[derive(Clone, Copy, Debug)]
pub(super) struct GroupRows {
    pub(super) row_group: usize,
    pub(super) first: u64,
    pub(super) last: u64,
    /// The last row that it or any group before it may hold.
    pub(super) reach: u64,
}

impl FeatureOnce {
    fn open(path: &Path) -> Result<Self, ReaderError> {
        let reader = LevelsReader::open(path)?;
        let file = reader.meta();
        let levels: Vec<usize> = (0..file.levels.len())
            .filter(|&k| file.levels[k].features > 0)
            .collect();
        if levels.is_empty() {
            return Err(ReaderError::Conformance(format!(
                "{}: no level draws anything",
                path.display()
            )));
        }
        // One entry a level, as a level-banded footer has.
        let mut generalization = file.generalization.clone();
        if let Some(g) = &mut generalization {
            if g.levels.len() == file.levels.len() {
                g.levels = levels.iter().map(|&k| g.levels[k].clone()).collect();
            }
        }
        let meta = OverviewsMeta {
            version: String::new(),
            mode: Some(Mode::Duplicating),
            canonical_level: Some(levels.len() as i64 - 1),
            levels: levels
                .iter()
                .map(|&k| Level {
                    row_group_end: 0,
                    gsd: file.levels[k].gsd,
                    zoom: file.levels[k].zoom,
                })
                .collect(),
            generalization,
        };
        Ok(Self {
            path: path.to_path_buf(),
            reader,
            levels,
            meta,
        })
    }

    /// The columns before `input_row` and the geometry.
    fn properties(&self) -> std::ops::Range<usize> {
        0..self.reader.schema().fields().len() - 2
    }
}

impl OverviewFile {
    pub(super) fn open(path: impl AsRef<Path>) -> Result<Self, ReaderError> {
        let path = path.as_ref();
        // Read again below by the format's own reader, which reports what is
        // wrong with a file.
        let once = std::fs::File::open(path)
            .ok()
            .and_then(|f| tylertoo_io::open_parquet(f).ok())
            .is_some_and(|f| {
                levels::overviews_json(f.metadata()).is_some_and(levels::is_feature_once)
            });
        Ok(if once {
            Self::Once(Box::new(FeatureOnce::open(path)?))
        } else {
            Self::Bands(Box::new(OverviewReader::open(path)?))
        })
    }

    pub(super) fn path(&self) -> &Path {
        match self {
            Self::Bands(r) => r.path(),
            Self::Once(f) => &f.path,
        }
    }

    pub(super) fn meta(&self) -> &OverviewsMeta {
        match self {
            Self::Bands(r) => r.meta(),
            Self::Once(f) => &f.meta,
        }
    }

    pub(super) fn mode(&self) -> Mode {
        match self {
            Self::Bands(r) => r.mode(),
            Self::Once(_) => Mode::Duplicating,
        }
    }

    pub(super) fn num_levels(&self) -> usize {
        self.meta().levels.len()
    }

    /// The columns a read can ask for.
    pub(super) fn schema(&self) -> &SchemaRef {
        match self {
            Self::Bands(r) => r.schema(),
            Self::Once(f) => f.reader.schema(),
        }
    }

    pub(super) fn resolved_schema(&self) -> &ResolvedSchema {
        match self {
            Self::Bands(r) => r.resolved_schema(),
            Self::Once(f) => f.reader.resolved_schema(),
        }
    }

    pub(super) fn geometry_index(&self) -> Option<usize> {
        match self {
            Self::Bands(r) => r.resolved_schema().geometry_index(),
            Self::Once(f) => Some(f.properties().end + 1),
        }
    }

    pub(super) fn geometry_name(&self) -> Option<&str> {
        let schema = self.schema();
        self.geometry_index()
            .map(|i| schema.field(i).name().as_str())
    }

    /// The columns that may be published, and the bbox covering's.
    pub(super) fn property_columns(&self) -> (HashSet<usize>, Option<String>) {
        match self {
            Self::Bands(r) => {
                let resolved = r.resolved_schema();
                let covering = resolved.covering();
                (
                    resolved.properties().iter().copied().collect(),
                    covering.and_then(|c| c.xmin_path.first().cloned()),
                )
            }
            Self::Once(f) => (f.properties().collect(), None),
        }
    }

    /// Where the scan reads each feature's box.
    pub(super) fn bbox_source(&self) -> ScanBboxSource {
        match self {
            Self::Bands(r) => ScanBboxSource::for_reader(r),
            Self::Once(_) => ScanBboxSource::Packed,
        }
    }

    /// The `geo` key that says what the levels draw. A feature-once file's
    /// tells of its source geometry alone.
    pub(super) fn geo_metadata_json(&self) -> Option<&str> {
        match self {
            Self::Bands(r) => r.geo_metadata_json(),
            Self::Once(_) => None,
        }
    }

    /// Whether the integer column `name` is 1 on every row.
    pub(super) fn is_one_everywhere(&self, name: &str) -> bool {
        let value = match self {
            Self::Bands(r) => r.int_column_max(name),
            Self::Once(f) => f.reader.attribute_constant(name),
        };
        value == Some(1)
    }

    /// The plane the export works in. `finest_zoom` is the zoom of the
    /// file's last level.
    pub(super) fn plane(
        &self,
        finest_zoom: u8,
        opts: &ExportOptions,
        diagnostics: &crate::diagnostics::Diagnostics,
    ) -> Result<FilePlane, ExportError> {
        match self {
            Self::Bands(r) => {
                let crs = crs_from_descriptor(r.resolved_schema(), r.path(), diagnostics)?;
                Ok(FilePlane::new(crs, finest_zoom, opts))
            }
            Self::Once(f) => {
                let grid = f.reader.meta().grid();
                if Grid::for_tiles(finest_zoom, opts.extent).exponent() > grid.exponent() {
                    return Err(ReaderError::Conformance(format!(
                        "{}: an extent of {} is finer than the grid this file's coordinates are \
                         on; make the tiles from the source, with `tiles`, or export at a smaller one",
                        f.path.display(),
                        opts.extent
                    ))
                    .into());
                }
                Ok(FilePlane { crs: None, grid })
            }
        }
    }

    /// The row groups to read for `level`: those that may touch `boxes`, on
    /// the export's plane, or all of them.
    pub(super) fn row_groups(
        &self,
        level: usize,
        boxes: Option<(&[TileBounds], FilePlane)>,
    ) -> Result<Vec<usize>, ReaderError> {
        match self {
            // Without the `input_row` column a row is known by its place in
            // the level, so none may be skipped.
            Self::Bands(r) if r.schema().fields().iter().any(|f| is_input_row_column(f)) => {
                let boxes: Option<Vec<[f64; 4]>> =
                    boxes.map(|(boxes, plane)| boxes.iter().map(|b| plane.file_box(b)).collect());
                r.selected_row_groups_any(level, boxes.as_deref())
            }
            Self::Bands(r) => r.row_groups_for_level(level),
            Self::Once(f) => {
                let cells: Option<Vec<[i64; 4]>> =
                    boxes.map(|(boxes, plane)| boxes.iter().map(|b| plane.cells(b)).collect());
                Ok(f.reader.row_groups(f.levels[level], cells.as_deref()))
            }
        }
    }

    /// The row groups that belong to `level` alone.
    pub(super) fn band(&self, level: usize) -> Result<Vec<usize>, ReaderError> {
        match self {
            Self::Bands(r) => r.band(level),
            Self::Once(f) => Ok(f.reader.row_groups(f.levels[level], None)),
        }
    }

    /// The place in the file of the first row a read of `row_groups` gives:
    /// what a row goes by when the file has no `input_row` column.
    pub(super) fn first_row(&self, row_groups: &[usize]) -> u64 {
        match (self, row_groups.first()) {
            (Self::Bands(r), Some(&first)) => {
                let groups = &r.parquet_metadata().row_groups()[..first];
                groups.iter().map(|g| g.num_rows().max(0) as u64).sum()
            }
            _ => 0,
        }
    }

    /// Mean stored bytes per row of the finest level.
    pub(super) fn finest_level_mean_row_bytes(&self) -> Option<u64> {
        match self {
            Self::Bands(r) => r.finest_level_mean_row_bytes(),
            Self::Once(f) => {
                let finest = *f.levels.last()?;
                let source = f.reader.source(finest);
                let groups = RowGroupSelection::from_parts(vec![f.reader.row_groups(finest, None)]);
                let every: Vec<usize> = f.properties().collect();
                let mut bytes = 0u64;
                for column in f.reader.file_columns(&every) {
                    let column = source.selected_column_bytes(Some(&groups), column).ok()?;
                    bytes = bytes.saturating_add(column);
                }
                let rows = source.selected_row_count(Some(&groups)).ok()?;
                bytes.checked_div(rows as u64)
            }
        }
    }

    /// The price of reading `row_groups` of `level` ([`Self::read`]).
    pub(super) fn price(
        &self,
        level: usize,
        row_groups: &[usize],
        columns: Option<&[usize]>,
    ) -> Result<Option<FooterPrice>, ConvertError> {
        let selection = RowGroupSelection::from_parts(vec![row_groups.to_vec()]);
        let every: Vec<usize>;
        let columns = match columns {
            Some(columns) => columns,
            None => {
                every = (0..self.schema().fields().len()).collect();
                &every
            }
        };
        match self {
            Self::Bands(r) => footer_price(r.source(), Some(&selection), columns.iter().copied()),
            Self::Once(f) => footer_price(
                f.reader.source(f.levels[level]),
                Some(&selection),
                f.reader.file_columns(columns),
            ),
        }
    }

    /// Read `row_groups` ([`Self::row_groups`]) of `level`, in input order,
    /// with `columns` of [`Self::schema`] (`None`: all). A feature-once file
    /// adds its `input_row` and geometry to any of them.
    pub(super) fn read(
        &self,
        level: usize,
        row_groups: &[usize],
        columns: Option<&[usize]>,
        (tuning, ahead): (ReadTuning, usize),
        mut on_batch: impl FnMut(RecordBatch, Duration) -> Result<ReadFlow, ConvertError>,
    ) -> Result<(), ConvertError> {
        match self {
            Self::Bands(r) => read_in_order_capped(
                r.source(),
                Some(&RowGroupSelection::from_parts(vec![row_groups.to_vec()])),
                columns,
                (tuning, Some(ahead)),
                |batch, _, read| on_batch(batch, read),
            ),
            Self::Once(f) => {
                let every: Vec<usize> = f.properties().collect();
                f.reader.read_level(
                    f.levels[level],
                    row_groups,
                    columns.unwrap_or(&every),
                    (tuning, Some(ahead)),
                    on_batch,
                )
            }
        }
    }

    /// Whether [`Self::read_coarse`] saves reads: every level's read decodes
    /// most of such a file.
    pub(super) fn shares_reads(&self) -> bool {
        matches!(self, Self::Once(f) if f.reader.is_ordered())
    }

    /// Read once, in input order, the rows of the first `levels` levels, each
    /// of which [`Self::drawn_at`] picks its own from. `tuning` is asked for
    /// how to read at a price.
    pub(super) fn read_coarse(
        &self,
        levels: usize,
        tuning: impl FnOnce(Option<FooterPrice>) -> ReadTuning,
        ahead: usize,
        mut on_batch: impl FnMut(RecordBatch, Duration) -> Result<ReadFlow, ConvertError>,
    ) -> Result<(), ConvertError> {
        let Self::Once(f) = self else {
            unreachable!("a level-banded file shares no reads");
        };
        let last = f.levels[levels - 1];
        let source = f.reader.coarse_source(last + 1)?;
        let groups = RowGroupSelection::from_parts(vec![f.reader.row_groups(last, None)]);
        let every: Vec<usize> = (0..self.schema().fields().len()).collect();
        let columns = f.reader.file_columns(&every);
        let price = footer_price(&source, Some(&groups), columns.iter().copied())?;
        read_in_order_capped(
            &source,
            Some(&groups),
            Some(&columns),
            (tuning(price), Some(ahead)),
            |batch, _, read| on_batch(batch, read),
        )
    }

    /// The rows of a [`Self::read_coarse`] batch that draw at `level`.
    pub(super) fn drawn_at(
        &self,
        batch: &RecordBatch,
        level: usize,
    ) -> Result<RecordBatch, arrow_schema::ArrowError> {
        match self {
            Self::Bands(_) => unreachable!("a level-banded file shares no reads"),
            Self::Once(f) => f.reader.drawn_at(batch, f.levels[level]),
        }
    }

    /// Whether a row goes by its input row, or, in a level-banded file, by
    /// its place in its band.
    pub(super) fn rows_by_input(&self) -> bool {
        matches!(self, Self::Once(_))
    }

    /// The row groups of `level` alone and the rows each may hold
    /// ([`Self::rows_by_input`]), by their first.
    pub(super) fn rows_of_groups(&self, level: usize) -> Result<Vec<GroupRows>, ReaderError> {
        let groups = self.band(level)?;
        let mut reach = 0;
        let mut group = |row_group, (first, last): (u64, u64)| {
            reach = last.max(reach);
            GroupRows {
                row_group,
                first,
                last,
                reach,
            }
        };
        Ok(match self {
            Self::Bands(r) => {
                let mut next = 0;
                let rows = |g| r.parquet_metadata().row_group(g).num_rows().max(0) as u64;
                groups
                    .into_iter()
                    .filter(|&g| rows(g) > 0)
                    .map(|row_group| {
                        let first = next;
                        next += rows(row_group);
                        group(row_group, (first, next - 1))
                    })
                    .collect()
            }
            Self::Once(f) => groups
                .into_iter()
                .filter_map(|g| Some(group(g, f.reader.group_rows(g)?)))
                .collect(),
        })
    }

    /// Read `groups` of `level` on this thread, with `columns` as
    /// [`Self::read`] takes them, and each batch's rows by name
    /// ([`Self::rows_by_input`]), ascending. For the valve predictor's
    /// samples, which many pool threads read at once.
    pub(super) fn read_rows(
        &self,
        level: usize,
        groups: &[GroupRows],
        columns: Option<&[usize]>,
        mut on_batch: impl FnMut(&RecordBatch, &[u64]) -> Result<ReadFlow, ExportError>,
    ) -> Result<(), ExportError> {
        match self {
            Self::Bands(r) => {
                for g in groups {
                    let selection = RowGroupSelection::from_parts(vec![vec![g.row_group]]);
                    let plan = crate::input_set::ReadPlan {
                        batch_size: tylertoo_io::DEFAULT_BATCH_ROWS,
                        projection: columns,
                        row_groups: Some(&selection),
                    };
                    let stream = r.source().open_stream(&plan);
                    let mut next = g.first;
                    for batch in stream.map_err(|e| read_error(e.into()))? {
                        let batch = batch.map_err(|e| read_error(e.into()))?;
                        let ids: Vec<u64> = (next..next + batch.num_rows() as u64).collect();
                        next += ids.len() as u64;
                        if matches!(on_batch(&batch, &ids)?, ReadFlow::Stop) {
                            return Ok(());
                        }
                    }
                }
                Ok(())
            }
            Self::Once(_) => {
                let tuning = ReadTuning {
                    budget: MemoryBudget::with_available(None),
                    batch_size: tylertoo_io::DEFAULT_BATCH_ROWS,
                    workers: 1,
                    avg_geom_bytes: None,
                    footer: None,
                    profile: MemoryProfile::Bounded,
                };
                let row_groups: Vec<usize> = groups.iter().map(|g| g.row_group).collect();
                let mut failed = None;
                self.read(level, &row_groups, columns, (tuning, 1), |batch, _| {
                    let input_row = input_row_column(&batch.schema()).expect("always read");
                    let ids = batch
                        .column(input_row)
                        .as_primitive::<UInt64Type>()
                        .values();
                    on_batch(&batch, ids).or_else(|e| {
                        failed = Some(e);
                        Ok(ReadFlow::Stop)
                    })
                })
                .map_err(read_error)?;
                failed.map_or(Ok(()), Err)
            }
        }
    }

    /// Of `group`, the rows of `wanted` by level, ascending
    /// ([`Self::rows_by_input`]), with every column, and their names.
    pub(super) fn read_wanted(
        &self,
        group: &GroupRows,
        wanted: &BTreeMap<usize, Vec<u64>>,
        mut on_batch: impl FnMut(usize, &RecordBatch, &[u64]) -> Result<(), ExportError>,
    ) -> Result<(), ExportError> {
        if let Self::Once(f) = self {
            let at: BTreeMap<usize, usize> = f.levels.iter().copied().zip(0..).collect();
            let wanted = wanted
                .iter()
                .map(|(&level, rows)| (f.levels[level], rows.clone()))
                .collect();
            let mut failed = None;
            f.reader
                .read_rows(group.row_group, &wanted, |level, batch, ids| {
                    let done = on_batch(at[&level], batch, ids);
                    failed = done.err();
                    Ok(if failed.is_some() {
                        ReadFlow::Stop
                    } else {
                        ReadFlow::Continue
                    })
                })
                .map_err(read_error)?;
            return failed.map_or(Ok(()), Err);
        }
        for (&level, rows) in wanted {
            let last = rows.last().copied().unwrap_or(0);
            self.read_rows(level, std::slice::from_ref(group), None, |batch, ids| {
                let (names, places): (Vec<u64>, Vec<u32>) = rows
                    .iter()
                    .filter_map(|r| Some((r, ids.binary_search(r).ok()? as u32)))
                    .unzip();
                if !names.is_empty() {
                    let places = arrow_array::UInt32Array::from(places);
                    let taken = arrow_select::take::take_record_batch(batch, &places)?;
                    on_batch(level, &taken, &names)?;
                }
                Ok(if ids.last().is_some_and(|&id| id >= last) {
                    ReadFlow::Stop
                } else {
                    ReadFlow::Continue
                })
            })?;
        }
        Ok(())
    }

    /// The level-banded reader, for tests of that format.
    #[cfg(test)]
    pub(super) fn bands(&self) -> &OverviewReader {
        match self {
            Self::Bands(r) => r,
            Self::Once(_) => panic!("a feature-once file"),
        }
    }
}

/// The geometries of rows `range` of a feature-once level, on the plane.
pub(super) fn unpack(
    column: &dyn arrow_array::Array,
    range: std::ops::Range<usize>,
    plane: FilePlane,
) -> Result<Vec<Geometry<f64>>, ExportError> {
    let packed = column.as_binary::<i32>();
    range.map(|i| unpack_one(packed.value(i), plane)).collect()
}

fn unpack_one(bytes: &[u8], plane: FilePlane) -> Result<Geometry<f64>, ExportError> {
    let mut g = plane.grid.unpack(bytes).map_err(damaged)?;
    plane.place_geometry(&mut g);
    Ok(g)
}

/// The box of a packed geometry, over every vertex, and whether
/// [`FilePlane::place_geometry`] may have a vertex to drop from it.
fn packed_box(bytes: &[u8], plane: FilePlane) -> Result<Option<(TileBounds, bool)>, ExportError> {
    let (cells, repeats) = plane.grid.walk(bytes).map_err(damaged)?;
    Ok(cells.map(|[x0, y0, x1, y1]| {
        // Cells grow south, the plane north.
        let (min, max) = (plane.grid.centre((x0, y1)), plane.grid.centre((x1, y0)));
        (TileBounds::new(min.x, min.y, max.x, max.y), repeats)
    }))
}

/// [`shared_tile_members`] of the packed geometry `bytes`, and its gap box.
/// PERF (#840): where every tile it reaches holds it whole, as nine in ten
/// shapes are, the members share the file's own bytes, and nothing is
/// unpacked, clipped or packed.
pub(super) fn packed_tile_members(
    bytes: &[u8],
    finest: Finest<'_>,
    zoom: u8,
    (plane, opts): (FilePlane, &ExportOptions),
    window: (u64, u64),
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<(GapBox, TileMembers), ExportError> {
    let Some((bbox, repeats)) = packed_box(bytes, plane)? else {
        return Ok((GapBox::NONE, Vec::new()));
    };
    let gap = GapBox::of_box(&bbox);
    let simplified = finest.is_some()
        && match bytes[0] {
            2 | 5 => finest_factor(true, opts) > 0.0,
            3 | 6 => finest_factor(false, opts) > 0.0,
            _ => false,
        };
    let mut whole =
        (!repeats && !simplified).then(|| MemberGeom::of_packed(plane.grid, bytes, &bbox));
    if let Some(geom) = &whole {
        if let Some(keys) = tiles_if_whole(&bbox, zoom, opts, window) {
            return Ok((gap, keys.into_iter().map(|k| (k, geom.clone())).collect()));
        }
    }
    let members = shared_tile_members(
        (&unpack_one(bytes, plane)?, &mut whole),
        finest,
        zoom,
        (plane.grid, opts),
        window,
        diagnostics,
    );
    Ok((gap, members))
}

/// Each row's box, over every vertex as a covering's is.
pub(super) fn packed_boxes(
    column: &dyn arrow_array::Array,
    plane: FilePlane,
) -> Result<Vec<Option<TileBounds>>, ExportError> {
    let packed = column.as_binary::<i32>();
    (0..packed.len())
        .into_par_iter()
        .with_min_len(256)
        .map(|i| Ok(packed_box(packed.value(i), plane)?.map(|(bbox, _)| bbox)))
        .collect()
}

/// [`packed_boxes`] of row `i` alone.
pub(super) fn packed_box_at(
    column: &dyn arrow_array::Array,
    i: usize,
    plane: FilePlane,
) -> Result<Option<TileBounds>, ExportError> {
    Ok(packed_box(column.as_binary::<i32>().value(i), plane)?.map(|(bbox, _)| bbox))
}

/// Which rows are a point or multipoint. Their bytes are checked by
/// [`packed_boxes`].
pub(super) fn packed_points(column: &dyn arrow_array::Array) -> Vec<bool> {
    let packed = column.as_binary::<i32>();
    (0..packed.len())
        .map(|i| crate::world::is_packed_point(packed.value(i)))
        .collect()
}

fn damaged(e: crate::world::GridError) -> ExportError {
    crate::GeoParquetReadError::decode("packed geometry", e).into()
}
