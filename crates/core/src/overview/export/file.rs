//! The overview file an export reads (`geo:overviews` 0.3, #840): every row
//! holds the geometry it draws at each level.

use super::super::levels::{reader::LevelsReader, LevelsMeta};
use super::super::read::FooterPrice;
use arrow_schema::SchemaRef;

use super::*;
use crate::resolved_schema::ResolvedSchema;

pub(super) struct OverviewFile {
    path: PathBuf,
    reader: LevelsReader,
    /// The file's levels that draw something: the export's levels.
    levels: Vec<usize>,
    /// The footer, of those levels alone.
    meta: LevelsMeta,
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

impl OverviewFile {
    pub(super) fn open(path: impl AsRef<Path>) -> Result<Self, ExportError> {
        let path = path.as_ref();
        let reader = LevelsReader::open(path)?;
        let file = reader.meta();
        let (levels, empty): (Vec<usize>, Vec<usize>) =
            (0..file.levels.len()).partition(|&k| file.levels[k].features > 0);
        // A level of no features has no tiles, so its count must be right.
        for k in empty {
            if reader.draws_any(k).map_err(super::collect::read_error)? {
                return Err(ReaderError::Conformance(format!(
                    "{}: level {} says it draws no feature, but draws some",
                    crate::input::redact_path(path),
                    file.levels[k].index
                ))
                .into());
            }
        }
        if levels.is_empty() {
            return Err(ReaderError::Conformance(format!(
                "{}: no level draws anything",
                crate::input::redact_path(path)
            ))
            .into());
        }
        let mut meta = file.clone();
        if let Some(g) = &mut meta.generalization {
            if g.levels.len() == file.levels.len() {
                g.levels = levels.iter().map(|&k| g.levels[k].clone()).collect();
            }
        }
        meta.levels.retain(|l| l.features > 0);
        Ok(Self {
            path: path.to_path_buf(),
            reader,
            levels,
            meta,
        })
    }

    pub(super) fn meta(&self) -> &LevelsMeta {
        &self.meta
    }

    pub(super) fn num_levels(&self) -> usize {
        self.levels.len()
    }

    /// The columns a read can ask for: the ones that may be published, then
    /// `input_row` and the geometry.
    pub(super) fn schema(&self) -> &SchemaRef {
        self.reader.schema()
    }

    pub(super) fn resolved_schema(&self) -> &ResolvedSchema {
        self.reader.resolved_schema()
    }

    /// The columns that may be published.
    pub(super) fn properties(&self) -> std::ops::Range<usize> {
        0..self.schema().fields().len() - 2
    }

    pub(super) fn geometry_index(&self) -> usize {
        self.properties().end + 1
    }

    pub(super) fn geometry_name(&self) -> &str {
        self.schema().field(self.geometry_index()).name()
    }

    /// Whether the integer column `name` is 1 on every row.
    pub(super) fn is_one_everywhere(&self, name: &str) -> bool {
        self.reader.attribute_constant(name) == Some(1)
    }

    /// The plane the export works in: the file's own. `finest_zoom` is the
    /// zoom of its last level. Only the zooms the export draws need its grid:
    /// finer levels are read in whole cells, whatever the extent.
    pub(super) fn plane(
        &self,
        finest_zoom: u8,
        opts: &ExportOptions,
    ) -> Result<FilePlane, ExportError> {
        let grid = self.meta.grid();
        let drawn = under_ceiling(opts, finest_zoom);
        if Grid::for_tiles(drawn, opts.extent).exponent() > grid.exponent() {
            return Err(ReaderError::Conformance(format!(
                "{}: an extent of {} is finer than the grid this file's coordinates are \
                 on; make the tiles from the source, with `tiles`, or export at a smaller one",
                crate::input::redact_path(&self.path),
                opts.extent
            ))
            .into());
        }
        Ok(FilePlane { grid })
    }

    /// The row groups to read for `level`: those that may touch `boxes`, on
    /// the export's plane, or all of them.
    pub(super) fn row_groups(
        &self,
        level: usize,
        boxes: Option<(&[TileBounds], FilePlane)>,
    ) -> Vec<usize> {
        let cells: Option<Vec<[i64; 4]>> =
            boxes.map(|(boxes, plane)| boxes.iter().map(|b| plane.cells(b)).collect());
        self.reader.row_groups(self.levels[level], cells.as_deref())
    }

    /// Mean stored bytes per row of the finest level.
    pub(super) fn finest_level_mean_row_bytes(&self) -> Option<u64> {
        let finest = *self.levels.last()?;
        let source = self.reader.source(finest);
        let groups = RowGroupSelection::from_parts(vec![self.reader.row_groups(finest, None)]);
        let every: Vec<usize> = self.properties().collect();
        let mut bytes = 0u64;
        for column in self.reader.file_columns(&every) {
            let column = source.selected_column_bytes(Some(&groups), column).ok()?;
            bytes = bytes.saturating_add(column);
        }
        let rows = source.selected_row_count(Some(&groups)).ok()?;
        bytes.checked_div(rows as u64)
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
        footer_price(
            self.reader.source(self.levels[level]),
            Some(&selection),
            self.reader.file_columns(columns),
        )
    }

    /// Read `row_groups` ([`Self::row_groups`]) of `level`, in input order,
    /// with `columns` of [`Self::schema`] (`None`: all), and with `input_row`
    /// and the geometry whatever they are.
    pub(super) fn read(
        &self,
        level: usize,
        row_groups: &[usize],
        columns: Option<&[usize]>,
        (tuning, ahead): (ReadTuning, usize),
        on_batch: impl FnMut(RecordBatch, Duration) -> Result<ReadFlow, ConvertError>,
    ) -> Result<(), ConvertError> {
        let every: Vec<usize> = self.properties().collect();
        self.reader.read_level(
            self.levels[level],
            row_groups,
            columns.unwrap_or(&every),
            (tuning, Some(ahead)),
            on_batch,
        )
    }

    /// Bytes a read of the finest level decodes, but for the row groups that
    /// touch none of `boxes`.
    pub(super) fn decoded_bytes(
        &self,
        boxes: (&[TileBounds], FilePlane),
    ) -> Result<u64, ConvertError> {
        let finest = self.num_levels() - 1;
        let groups = self.row_groups(finest, Some(boxes));
        let price = self.price(finest, &groups, None)?;
        let groups = RowGroupSelection::from_parts(vec![groups]);
        let source = self.reader.source(self.levels[finest]);
        let rows = u64::try_from(source.selected_row_count(Some(&groups))?).unwrap_or(0);
        Ok(price.map_or(0, |p| p.row_bytes.saturating_mul(rows)))
    }

    /// Whether [`Self::read_coarse`] saves reads: every level's read decodes
    /// most of such a file.
    pub(super) fn shares_reads(&self) -> bool {
        self.reader.is_ordered()
    }

    /// Read once, in input order, the rows of the first `levels` levels, each
    /// of which [`Self::drawn_at`] picks its own from, but for the row groups
    /// that touch none of `boxes`. `tuning` is asked for how to read at a
    /// price.
    pub(super) fn read_coarse(
        &self,
        levels: usize,
        boxes: (&[TileBounds], FilePlane),
        tuning: impl FnOnce(Option<FooterPrice>) -> ReadTuning,
        ahead: usize,
        mut on_batch: impl FnMut(RecordBatch, Duration) -> Result<ReadFlow, ConvertError>,
    ) -> Result<(), ConvertError> {
        let last = self.levels[levels - 1];
        let source = self.reader.coarse_source(last + 1)?;
        let groups = RowGroupSelection::from_parts(vec![self.row_groups(levels - 1, Some(boxes))]);
        let every: Vec<usize> = (0..self.schema().fields().len()).collect();
        let columns = self.reader.file_columns(&every);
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
        self.reader.drawn_at(batch, self.levels[level])
    }

    /// The row groups of `level` and the input rows each may hold, by their
    /// first.
    pub(super) fn rows_of_groups(&self, level: usize) -> Vec<GroupRows> {
        let mut reach = 0;
        let groups = self.row_groups(level, None).into_iter();
        groups
            .filter_map(|row_group| {
                let (first, last) = self.reader.group_rows(row_group)?;
                reach = last.max(reach);
                Some(GroupRows {
                    row_group,
                    first,
                    last,
                    reach,
                })
            })
            .collect()
    }

    /// Read `groups` of `level` on this thread, with `columns` as
    /// [`Self::read`] takes them, and each batch's input rows. For the valve
    /// predictor's samples, which many pool threads read at once.
    pub(super) fn read_rows(
        &self,
        level: usize,
        groups: &[GroupRows],
        columns: Option<&[usize]>,
        mut on_batch: impl FnMut(&RecordBatch, &[u64]) -> Result<ReadFlow, ExportError>,
    ) -> Result<(), ExportError> {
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
            on_batch(&batch, input_rows(&batch)).or_else(|e| {
                failed = Some(e);
                Ok(ReadFlow::Stop)
            })
        })
        .map_err(read_error)?;
        failed.map_or(Ok(()), Err)
    }

    /// Of `group`, the input rows of `wanted` by level, ascending, with every
    /// column, and their numbers.
    pub(super) fn read_wanted(
        &self,
        group: &GroupRows,
        wanted: &BTreeMap<usize, Vec<u64>>,
        mut on_batch: impl FnMut(usize, &RecordBatch, &[u64]) -> Result<(), ExportError>,
    ) -> Result<(), ExportError> {
        let at: BTreeMap<usize, usize> = self.levels.iter().copied().zip(0..).collect();
        let wanted = wanted
            .iter()
            .map(|(&level, rows)| (self.levels[level], rows.clone()))
            .collect();
        let mut failed = None;
        self.reader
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
        failed.map_or(Ok(()), Err)
    }
}

/// The input rows of a batch any read here gives.
pub(super) fn input_rows(batch: &RecordBatch) -> &[u64] {
    let i = input_row_column(&batch.schema()).expect("always read");
    batch.column(i).as_primitive::<UInt64Type>().values()
}

/// The geometries of rows `range` of a level, on the plane.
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
    plane.join_repeats(&mut g);
    Ok(g)
}

/// The box of a packed geometry, over every vertex, and whether
/// [`FilePlane::join_repeats`] may have a vertex to drop from it.
fn packed_box(bytes: &[u8], plane: FilePlane) -> Result<Option<(TileBounds, bool)>, ExportError> {
    let (cells, repeats) = plane.grid.walk(bytes).map_err(damaged)?;
    Ok(cells.map(|cells| (plane.cells_box(cells), repeats)))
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
    let mut whole = (!repeats && !simplified).then(|| MemberGeom::of_row(bytes, &bbox));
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

/// Rows of a batch one task of [`packed_boxes`] walks.
const BOX_ROWS: usize = 1024;

/// Each row's box, over every vertex as a covering's is, of `columns` one
/// after the other, written over `out`: to be sized at the zoom or coarser.
pub(super) fn packed_boxes(
    columns: &[&dyn arrow_array::Array],
    at_zoom: (FilePlane, u8),
    out: &mut Vec<Option<RowBox>>,
) -> Result<(), ExportError> {
    let rows = columns.iter().map(|c| c.len()).sum();
    out.clear();
    out.resize(rows, None);
    let mut rest = out.as_mut_slice();
    let mut tasks = Vec::new();
    for column in columns {
        let (of_column, after) = rest.split_at_mut(column.len());
        rest = after;
        let packed = column.as_binary::<i32>();
        let chunks = of_column.chunks_mut(BOX_ROWS).enumerate();
        tasks.extend(chunks.map(|(n, boxes)| (packed, n * BOX_ROWS, boxes)));
    }
    tasks.into_par_iter().try_for_each(|(packed, at, boxes)| {
        for (i, bbox) in (at..).zip(boxes) {
            *bbox = row_box(packed.value(i), at_zoom)?;
        }
        Ok(())
    })
}

/// [`packed_boxes`] of row `i` alone.
pub(super) fn packed_box_at(
    column: &dyn arrow_array::Array,
    i: usize,
    at_zoom: (FilePlane, u8),
) -> Result<Option<RowBox>, ExportError> {
    row_box(column.as_binary::<i32>().value(i), at_zoom)
}

/// The box of a packed geometry to be sized at `zoom` or coarser.
fn row_box(bytes: &[u8], (plane, zoom): (FilePlane, u8)) -> Result<Option<RowBox>, ExportError> {
    let Some((all, _)) = packed_box(bytes, plane)? else {
        return Ok(None);
    };
    let row = RowBox::of_packed(bytes, all, (plane, zoom));
    row.map(Some).map_err(damaged)
}

/// Which rows are a point or multipoint. Their bytes are checked by
/// [`packed_boxes`].
pub(super) fn packed_points(column: &dyn arrow_array::Array) -> Vec<bool> {
    let packed = column.as_binary::<i32>();
    (0..packed.len())
        .map(|i| crate::world::is_packed_point(packed.value(i)))
        .collect()
}

pub(super) fn damaged(e: crate::world::GridError) -> ExportError {
    crate::GeoParquetReadError::decode("packed geometry", e).into()
}
