use std::path::Path;
use std::sync::Arc;

use arrow_array::cast::AsArray;
use arrow_array::types::{Int32Type, Int64Type, Int8Type, UInt64Type};
use arrow_array::{
    Array, ArrayAccessor, ArrayRef, BinaryArray, DictionaryArray, Int32Array, Int64Array,
    RecordBatch, StringArray,
};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use arrow_select::concat::concat_batches;
use proptest::prelude::*;

use super::super::convert::{convert_to_overviews_shape, ConvertOptions};
use super::super::memory::MemoryBudget;
use super::super::pass2_tests::{cases, clustered, input, zooms};
use super::super::read::{read_in_order, ReadFlow, ReadTuning};
use super::super::stream::FileShape;
use super::super::writer::RowGroupSizePolicy;
use super::super::writer::{OverviewCodec, WriterError};
use super::reader::LevelsReader;
use super::writer::{rows_at, GroupCap, Layout, LevelsBatch, LevelsWriter, LevelsWriterOptions};
use super::*;
use crate::input_set::{ConvertSource, RowGroupSelection};
use crate::MemoryProfile;

const ROWS: usize = 3000;
/// Three levels of a longer plan, as a shard writes them.
const PLANNED: [u8; 3] = [2, 3, 5];

fn grid() -> Grid {
    Grid::for_tiles(14, 4096)
}

fn levels() -> Vec<FileLevel> {
    PLANNED
        .iter()
        .map(|&index| FileLevel {
            index,
            gsd: 1000.0 / f64::from(1u32 << index),
            zoom: Some(index + 4),
            features: 0,
        })
        .collect()
}

/// Where row `i` lies: input order is not spatial order.
fn position(i: usize) -> (f64, f64) {
    ((i * 37 % 340) as f64 - 170.0, (i * 11 % 120) as f64 - 60.0)
}

fn cell(i: usize) -> (i64, i64) {
    let (x, y) = position(i);
    grid().cell(crate::world::from_lnglat(x, y))
}

/// Whether row `i` draws at each level: most enter at the finest, some skip a
/// level in between, a few draw nowhere.
fn draws(i: usize) -> [bool; 3] {
    match i % 10 {
        0 => [true, true, true],
        1 => [true, false, true],
        2 | 3 => [false, true, true],
        4 => [false, true, false],
        5 => [false; 3],
        _ => [false, false, true],
    }
}

fn blob(i: usize, level: usize) -> Vec<u8> {
    let (x, y) = position(i);
    let mut bytes = Vec::new();
    let at = grid().snap(crate::world::from_lnglat(x, y));
    // A vertex more per level, so that no level's bytes are another's.
    let line = geo::LineString::new(vec![at; level + 2]);
    grid().pack(&mut bytes, &geo::Geometry::LineString(line));
    bytes
}

fn wkb(i: usize) -> Vec<u8> {
    let (x, y) = position(i);
    let mut b = vec![1u8, 1, 0, 0, 0];
    b.extend(x.to_le_bytes());
    b.extend(y.to_le_bytes());
    b
}

fn source_schema() -> SchemaRef {
    let dictionary = DataType::Dictionary(Box::new(DataType::Int8), Box::new(DataType::Utf8));
    Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("geom_source", DataType::Utf8, true),
        Field::new("population", DataType::Int64, true),
        Field::new("geometry", DataType::Binary, true)
            .with_metadata([("ARROW:extension:name".into(), "geoarrow.wkb".into())].into()),
        Field::new("kind", dictionary, true),
    ]))
}

fn batch(rows: std::ops::Range<usize>) -> LevelsBatch {
    let column = |a: ArrayRef| a;
    let of = |f: &dyn Fn(usize) -> i64| -> ArrayRef {
        Arc::new(Int64Array::from_iter_values(rows.clone().map(f)))
    };
    let kinds: DictionaryArray<Int8Type> = rows
        .clone()
        .map(|i| Some(["a", "b", "c", "d", "e"][i / 7 % 5]))
        .collect();
    let columns = vec![
        of(&|i| i as i64),
        column(Arc::new(StringArray::from_iter_values(
            rows.clone().map(|i| format!("s{i}")),
        ))),
        of(&|i| 1000 + i as i64),
        column(Arc::new(BinaryArray::from_iter_values(
            rows.clone().map(wkb),
        ))),
        column(Arc::new(kinds)),
    ];
    LevelsBatch {
        rows: RecordBatch::try_new(source_schema(), columns).unwrap(),
        // Input rows of a filtered input have gaps.
        input_rows: rows.clone().map(|i| i as u64 * 2).collect(),
        geometry: (0..3)
            .map(|l| {
                rows.clone()
                    .map(|i| match (draws(i)[l], i % 3) {
                        (true, _) => Some(blob(i, l)),
                        // Null and empty both say "draws nothing".
                        (false, 0) => Some(Vec::new()),
                        (false, _) => None,
                    })
                    .collect()
            })
            .collect(),
        attributes: vec![
            (0..3).map(|l| of(&|i| (i * 10 + l) as i64)).collect(),
            (0..3)
                .map(|l| {
                    Arc::new(Int32Array::from_iter_values(
                        rows.clone().map(|i| (i + l) as i32),
                    )) as ArrayRef
                })
                .collect(),
        ],
        extents: rows
            .clone()
            .map(|i| {
                let (x, y) = cell(i);
                draws(i).contains(&true).then_some([x, y, x, y])
            })
            .collect(),
    }
}

fn options(layout: Layout) -> LevelsWriterOptions {
    LevelsWriterOptions {
        layout,
        grid: grid(),
        levels: levels(),
        attributes: vec![
            Field::new("population", DataType::Int64, true),
            Field::new("point_count", DataType::Int32, true),
        ],
        generalization: None,
        codec: OverviewCodec::Lz4,
        zstd_level: 3,
        full_column_stats: false,
        primary_column: Some("geometry".into()),
        other_geometries: Vec::new(),
        encode_concurrency: 2,
        row_group_size_policy: RowGroupSizePolicy::Constant,
        row_group: GroupCap {
            rows: 100,
            bytes: 1 << 20,
        },
    }
}

fn put(writer: &mut LevelsWriter, batch: LevelsBatch) -> Result<(), WriterError> {
    let rows = writer.shaper().shape(batch)?;
    writer.write(rows)
}

fn write(path: &Path, options: LevelsWriterOptions, step: usize) -> super::writer::Written {
    let mut writer = LevelsWriter::create(path, &source_schema(), options).unwrap();
    for start in (0..ROWS).step_by(step) {
        put(&mut writer, batch(start..(start + step).min(ROWS))).unwrap();
    }
    writer.finish().unwrap()
}

fn tuning(workers: usize, batch_size: usize) -> ReadTuning {
    ReadTuning {
        budget: MemoryBudget::with_available(Some(64 << 30)),
        batch_size,
        workers,
        avg_geom_bytes: None,
        footer: None,
        profile: MemoryProfile::Speed,
    }
}

fn read(
    reader: &LevelsReader,
    level: usize,
    groups: &[usize],
    projection: &[usize],
    workers: usize,
) -> Result<Vec<RecordBatch>, crate::overview::convert::ConvertError> {
    let mut out = Vec::new();
    reader.read_level(
        level,
        groups,
        projection,
        (tuning(workers, 64), None),
        |b, _| {
            out.push(b);
            Ok(ReadFlow::Continue)
        },
    )?;
    Ok(out)
}

/// #840: every level reads back as the rows that draw there, in input order
/// and with that level's geometry and attributes, whichever layout stored
/// them and however many threads read.
#[test]
fn every_level_reads_back_from_either_layout() {
    let dir = tempfile::tempdir().unwrap();
    for layout in [Layout::Working, Layout::Product] {
        let path = dir.path().join("levels.parquet");
        let written = write(&path, options(layout), 700);
        let stored = match layout {
            Layout::Working => ROWS / 10 * 9,
            Layout::Product => ROWS,
        };
        assert_eq!(written.rows, stored as u64);
        assert_eq!(written.drawn, [600, 1200, 2400]);

        let reader = LevelsReader::open(&path).unwrap();
        let names: Vec<_> = reader
            .schema()
            .fields()
            .iter()
            .map(|f| f.name().as_str())
            .collect();
        // The accumulated `population` stands where the source's did.
        assert_eq!(
            names,
            [
                "id",
                "geom_source",
                "population",
                "kind",
                "point_count",
                "input_row",
                "levels"
            ]
        );
        for level in 0..3 {
            for workers in [1, 4] {
                let groups = reader.row_groups(level, None);
                let batches = read(&reader, level, &groups, &[0, 2, 3, 4], workers).unwrap();
                let mut want = (0..ROWS).filter(|&i| draws(i)[level]);
                for b in &batches {
                    assert!(b.num_rows() <= 64);
                    let kind = arrow_cast::cast(b.column(2), &DataType::Utf8).unwrap();
                    for r in 0..b.num_rows() {
                        let i = want.next().unwrap();
                        assert_eq!(b.column(0).as_primitive::<Int64Type>().value(r), i as i64);
                        assert_eq!(
                            b.column(1).as_primitive::<Int64Type>().value(r),
                            (i * 10 + level) as i64
                        );
                        assert_eq!(
                            kind.as_string::<i32>().value(r),
                            ["a", "b", "c", "d", "e"][i / 7 % 5]
                        );
                        assert_eq!(
                            b.column(3).as_primitive::<Int32Type>().value(r),
                            (i + level) as i32
                        );
                        assert_eq!(
                            b.column(4).as_primitive::<UInt64Type>().value(r),
                            i as u64 * 2
                        );
                        assert_eq!(b.column(5).as_binary::<i32>().value(r), blob(i, level));
                    }
                }
                assert_eq!(want.next(), None);
            }
        }
    }
}

/// One read of the coarse levels gives each the rows that its own read gives.
#[test]
fn coarse_levels_share_a_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("levels.parquet");
    write(&path, options(Layout::Working), 700);
    let reader = LevelsReader::open(&path).unwrap();
    assert!(reader.is_ordered());
    let columns: Vec<usize> = (0..reader.schema().fields().len()).collect();
    for levels in 1..=3 {
        let mut shared = Vec::new();
        let groups = RowGroupSelection::from_parts(vec![reader.row_groups(levels - 1, None)]);
        read_in_order(
            &reader.coarse_source(levels).unwrap(),
            Some(&groups),
            Some(&reader.file_columns(&columns)),
            tuning(2, 64),
            |batch, _, _| {
                shared.push(batch);
                Ok(ReadFlow::Continue)
            },
        )
        .unwrap();
        let rows = shared.iter().map(RecordBatch::num_rows).sum::<usize>();
        let drawn = (0..ROWS).filter(|&i| draws(i)[..levels].contains(&true));
        assert_eq!(rows, drawn.count(), "only rows that draw are decoded");
        for level in 0..levels {
            let own = read_all(&reader, level, &columns);
            let of_shared: Vec<_> = (shared.iter())
                .map(|b| reader.drawn_at(b, level).unwrap())
                .collect();
            assert_eq!(own, concat_batches(own.schema_ref(), &of_shared).unwrap());
        }
    }
    write(&path, options(Layout::Product), 700);
    assert!(!LevelsReader::open(&path).unwrap().is_ordered());
}

fn read_all(reader: &LevelsReader, level: usize, columns: &[usize]) -> RecordBatch {
    let batches = read(reader, level, &reader.row_groups(level, None), columns, 2).unwrap();
    concat_batches(batches[0].schema_ref(), &batches).unwrap()
}

/// A row's three states are three values, and its `level` is the coarsest
/// that draws.
#[test]
fn null_empty_and_drawn_are_three_states() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("levels.parquet");
    write(&path, options(Layout::Product), 700);
    let file = tylertoo_io::open_parquet(std::fs::File::open(&path).unwrap()).unwrap();
    for b in file.build().unwrap() {
        let b = b.unwrap();
        let rows = b.column_by_name("input_row").unwrap();
        let level = b.column_by_name("level").unwrap();
        let geometry = b.column_by_name("levels").unwrap().as_struct();
        let counts = b.column_by_name("levels_point_count").unwrap().as_struct();
        let primary = b.column_by_name("geometry").unwrap().as_binary::<i32>();
        for r in 0..b.num_rows() {
            let i = rows.as_primitive::<UInt64Type>().value(r) as usize / 2;
            let entry = draws(i).iter().position(|&d| d).unwrap_or(2);
            assert_eq!(
                level.as_primitive::<Int32Type>().value(r),
                i32::from(PLANNED[entry])
            );
            assert_eq!(primary.value(r), wkb(i), "the source geometry is verbatim");
            for (l, &drawn) in draws(i).iter().enumerate() {
                let child = geometry.column(l).as_binary::<i32>();
                assert_eq!(child.is_valid(r), l >= entry);
                assert_eq!(child.value(r), if drawn { blob(i, l) } else { vec![] });
                assert_eq!(counts.column(l).is_valid(r), drawn);
            }
        }
    }
}

/// (level range, rows) of each row group.
fn groups_of(path: &Path) -> Vec<((i64, i64), i64)> {
    let reader = LevelsReader::open(path).unwrap();
    let metadata = tylertoo_io::open_parquet(std::fs::File::open(path).unwrap()).unwrap();
    metadata
        .metadata()
        .row_groups()
        .iter()
        .zip(&reader.footer().groups)
        .map(|(g, facts)| (facts.unwrap().levels, g.num_rows()))
        .collect()
}

/// A product's row groups hold one entry level each and end at the caps, and
/// neither depends on how the rows were batched.
#[test]
fn product_row_groups_are_pure_capped_and_independent_of_batches() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("levels.parquet");
    let mut seen = Vec::new();
    for step in [1, 13, 700, ROWS] {
        write(&path, options(Layout::Product), step);
        seen.push(groups_of(&path));
    }
    assert!(seen.iter().all(|s| *s == seen[0]));
    assert!(seen[0]
        .iter()
        .all(|((lo, hi), rows)| lo == hi && *rows <= 100));
    assert_eq!(seen[0].iter().filter(|(_, rows)| *rows < 100).count(), 0);

    let bytes = GroupCap {
        rows: ROWS,
        bytes: 20_000,
    };
    let small = LevelsWriterOptions {
        row_group: bytes,
        ..options(Layout::Product)
    };
    write(&path, small, 700);
    let groups = groups_of(&path);
    assert!(
        groups.len() > 10,
        "the byte cap ends groups too: {groups:?}"
    );
    write(&path, options(Layout::Working), 700);
    let working = groups_of(&path);
    assert_eq!(working.len(), ROWS / 10 * 9 / 100);
    assert!(working.iter().all(|((lo, hi), _)| lo < hi));
}

/// `zoom-scaled` doubles the rows a group holds per zoom of its level above
/// the finest one's. The working file's groups mix levels, and keep the cap.
#[test]
fn zoom_scaled_row_groups_follow_their_level() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("levels.parquet");
    let scaled = |layout| LevelsWriterOptions {
        row_group_size_policy: RowGroupSizePolicy::ZoomScaled,
        ..options(layout)
    };
    write(&path, scaled(Layout::Product), 700);
    let groups = groups_of(&path);
    let finest = levels()[2].zoom.unwrap();
    for facts in levels() {
        let of_level = |g: &&((i64, i64), i64)| g.0 .0 == i64::from(facts.index);
        let rows: i64 = groups.iter().filter(of_level).map(|g| g.1).sum();
        let largest = groups.iter().filter(of_level).map(|g| g.1).max().unwrap();
        let cap = 100 << (finest - facts.zoom.unwrap());
        assert!(rows > 100, "a level with more rows than the base cap");
        assert_eq!(largest, rows.min(cap), "level {}", facts.index);
    }
    write(&path, scaled(Layout::Working), 700);
    assert!(groups_of(&path).iter().all(|(_, rows)| *rows <= 100));
}

/// Rows that arrive a few at a time are joined while they wait, in order.
#[test]
fn a_group_built_from_single_rows_is_sound() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("levels.parquet");
    let plain = [0, 1, 2, 3];
    let schema = Arc::new(source_schema().project(&plain).unwrap());
    let mut w = LevelsWriter::create(&path, &schema, options(Layout::Product)).unwrap();
    for i in 0..1000 {
        let mut one = batch(i..i + 1);
        one.rows = one.rows.project(&plain).unwrap();
        put(&mut w, one).unwrap();
    }
    assert_eq!(w.finish().unwrap().rows, 1000);
    assert_eq!(failures(&path), []);
}

/// Row groups that lie outside the cells asked for are not read.
#[test]
fn row_groups_are_selected_by_level_and_cells() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("levels.parquet");
    write(&path, options(Layout::Product), 700);
    let reader = LevelsReader::open(&path).unwrap();
    let per_level: Vec<usize> = (0..3).map(|l| reader.row_groups(l, None).len()).collect();
    assert_eq!(per_level, [6, 15, 30]);
    let world = 1i64 << grid().exponent();
    assert_eq!(
        reader.row_groups(2, Some(&[[0, 0, world, world]])).len(),
        30
    );
    assert_eq!(reader.row_groups(2, Some(&[[0, 0, 0, world]])).len(), 0);
    // A selection that leaves groups out still reads in input order.
    let mut some = reader.row_groups(2, None);
    some.retain(|g| g % 3 != 0);
    let rows: Vec<u64> = read(&reader, 2, &some, &[], 4)
        .unwrap()
        .iter()
        .flat_map(|b| b.column(0).as_primitive::<UInt64Type>().values().to_vec())
        .collect();
    assert!(rows.len() > 1000 && rows.windows(2).all(|w| w[0] < w[1]));

    let narrow = LevelsWriterOptions {
        row_group: GroupCap {
            rows: 2,
            bytes: 1 << 20,
        },
        ..options(Layout::Working)
    };
    write(&path, narrow, 700);
    let reader = LevelsReader::open(&path).unwrap();
    let (x, y) = cell(1201);
    let kept = reader.row_groups(2, Some(&[[x, y, x, y]]));
    assert!(!kept.is_empty() && kept.len() < 700, "{}", kept.len());
    let rows: Vec<u64> = read(&reader, 2, &kept, &[], 1)
        .unwrap()
        .iter()
        .flat_map(|b| b.column(0).as_primitive::<UInt64Type>().values().to_vec())
        .collect();
    assert!(rows.contains(&2402));
}

fn json(version: &str, rest: &str) -> String {
    format!(r#"{{"version":"{version}","grid_bits":32,{rest}}}"#)
}

/// #840, spec §3.7: an older file is refused by its version, before the
/// fields it lacks; a newer minor is read and its new fields are ignored.
#[test]
fn the_version_decides_before_the_fields() {
    let levels = r#""levels":[{"index":0,"gsd":10.0,"zoom":3,"features":5}]"#;
    let old =
        r#"{"version":"0.2.0","mode":"duplicating","levels":[{"row_group_end":0,"gsd":1.0}]}"#;
    let message = LevelsMeta::from_json(old).unwrap_err().to_string();
    assert!(
        message.contains("0.2.0") && message.contains("convert the source again"),
        "{message}"
    );
    for version in ["0.3.0", "0.3.7", "0.12.0"] {
        let with = json(version, &format!(r#"{levels},"new_field":{{"a":1}}"#));
        assert_eq!(
            LevelsMeta::from_json(&with).unwrap().levels.len(),
            1,
            "{version}"
        );
    }
    for version in [
        "1.0.0",
        "2.3.0",
        "0.3",
        "",
        "0.3.0-rc1",
        "0.99999999999999999999.0",
    ] {
        let e = LevelsMeta::from_json(&json(version, levels)).unwrap_err();
        assert!(matches!(e, MetaError::Unsupported(_)), "{version}: {e}");
    }
}

#[test]
fn a_footer_that_contradicts_itself_is_refused() {
    let level = |index: u8, gsd: f64, zoom: &str| {
        format!(r#"{{"index":{index},"gsd":{gsd:?},"features":1{zoom}}}"#)
    };
    let (a, b) = (level(0, 10.0, ""), level(1, 5.0, ""));
    let list = |l: &[&String]| {
        let l: Vec<&str> = l.iter().map(|s| s.as_str()).collect();
        json("0.3.0", &format!(r#""levels":[{}]"#, l.join(",")))
    };
    assert!(LevelsMeta::from_json(&list(&[&a, &b])).is_ok());
    let zoom = |z: u8| format!(r#","zoom":{z}"#);
    for bad in [
        list(&[]),
        list(&[&b, &a]),
        list(&[&a, &a]),
        list(&[&a, &level(1, 10.0, "")]),
        list(&[&level(0, 0.0, "")]),
        list(&[&a, &level(1, 5.0, &zoom(4))]),
        list(&[&level(0, 10.0, &zoom(4)), &level(1, 5.0, &zoom(4))]),
        list(&[&a]).replace("32", "31"),
        list(&[&a]).replace("32", "49"),
    ] {
        assert!(
            matches!(LevelsMeta::from_json(&bad), Err(MetaError::Invalid(_))),
            "{bad}"
        );
    }
}

/// The error of opening `batch` stored under the footer `meta`, with no
/// statistics for `unstated`.
fn open_error(batch: &RecordBatch, meta: &str, unstated: &str) -> String {
    let path = tempfile::NamedTempFile::new().unwrap();
    raw(path.path(), &[batch], meta, unstated);
    LevelsReader::open(path.path()).unwrap_err().to_string()
}

/// #870: input rows and extents hardly repeat, and a dictionary of them
/// overflowed in every row group.
#[test]
fn numbers_that_hardly_repeat_get_no_dictionary() {
    for layout in [Layout::Working, Layout::Product] {
        let file = tempfile::NamedTempFile::new().unwrap();
        write(file.path(), options(layout), 100);
        let file = std::fs::File::open(file.path()).unwrap();
        let meta = tylertoo_io::read_parquet_metadata(&file).unwrap();
        let plain = (meta.row_group(0).columns().iter())
            .filter(|c| c.dictionary_page_offset().is_none())
            .map(|c| c.column_path().string());
        let numbers: Vec<String> = plain
            .filter(|c| c == INPUT_ROW_COLUMN || c.starts_with(EXTENT_COLUMN))
            .collect();
        assert_eq!(numbers.len(), 5, "{numbers:?}");
    }
}

/// A file with a row group per batch.
fn raw(path: &Path, groups: &[&RecordBatch], meta: &str, unstated: &str) {
    let options = tylertoo_io::OverviewWriteOptions {
        compression: tylertoo_io::OverviewCompression::Lz4,
        full_column_stats: false,
        geometry_columns: vec![],
        covering_columns: vec![],
        delta_leaves: vec![],
        blob_leaves: vec![vec![unstated.to_string()]],
    };
    let file = std::fs::File::create(path).unwrap();
    let schema = groups[0].schema();
    let mut w = tylertoo_io::overview_writer(file, schema.clone(), &schema, &options).unwrap();
    for group in groups {
        w.write(group).unwrap();
        w.flush().unwrap();
    }
    w.append_key_value_metadata(tylertoo_io::KeyValue::new(
        OVERVIEWS_KEY.to_string(),
        meta.to_string(),
    ));
    w.close().unwrap();
}

/// A working file as one batch, and its footer object.
fn whole_file() -> (RecordBatch, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("levels.parquet");
    write(&path, options(Layout::Working), ROWS);
    let file = tylertoo_io::open_parquet(std::fs::File::open(&path).unwrap()).unwrap();
    let meta = overviews_json(file.metadata()).unwrap().to_string();
    let batches: Vec<_> = file.build().unwrap().map(Result::unwrap).collect();
    let schema = batches[0].schema();
    let schema = Arc::new(Schema::new(schema.fields().clone()));
    let batches: Vec<_> = batches
        .into_iter()
        .map(|b| RecordBatch::try_new(schema.clone(), b.columns().to_vec()).unwrap())
        .collect();
    (
        arrow_select::concat::concat_batches(&schema, &batches).unwrap(),
        meta,
    )
}

fn replace(batch: &RecordBatch, name: &str, field: Field, column: ArrayRef) -> RecordBatch {
    let i = batch.schema().index_of(name).unwrap();
    let mut fields = batch.schema().fields().to_vec();
    let mut columns = batch.columns().to_vec();
    fields[i] = Arc::new(field);
    columns[i] = column;
    RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).unwrap()
}

/// The statistics a reader selects by are required, not assumed.
#[test]
fn a_file_its_reader_could_not_select_from_is_refused_at_open() {
    let (batch, meta) = whole_file();
    let ok = tempfile::NamedTempFile::new().unwrap();
    raw(ok.path(), &[&batch], &meta, "none");
    assert_eq!(
        LevelsReader::open(ok.path()).unwrap().row_groups(0, None),
        [0]
    );

    for column in ["level", "input_row"] {
        let e = open_error(&batch, &meta, column);
        assert!(
            e.contains("no usable statistics") && e.contains(column),
            "{e}"
        );
    }
    let schema = batch.schema();
    let level = schema.field_with_name("level").unwrap();
    let unlisted = Int32Array::from(vec![4; batch.num_rows()]);
    let e = open_error(
        &replace(&batch, "level", level.clone(), Arc::new(unlisted)),
        &meta,
        "",
    );
    assert!(e.contains("which the footer does not list"), "{e}");

    let unmarked = level.clone().with_metadata(Default::default());
    let column = batch.column_by_name("level").unwrap().clone();
    let e = open_error(&replace(&batch, "level", unmarked, column), &meta, "");
    assert!(e.contains("\"level\" is missing"), "{e}");

    let fewer = meta.replace(r#"{"index":2,"#, r#"{"index":1,"#);
    assert_ne!(fewer, meta);
    assert!(open_error(&batch, &fewer, "").contains("\"levels\" is missing"));
}

/// The merge trusts the footer's `input_row` ranges, so rows outside them or
/// out of order are an error, never a reordered level.
#[test]
fn rows_out_of_order_are_an_error() {
    let (batch, meta) = whole_file();
    let mut order: Vec<u32> = (0..batch.num_rows() as u32).collect();
    order.swap(700, 701);
    let swapped =
        arrow_select::take::take_record_batch(&batch, &arrow_array::UInt32Array::from(order))
            .unwrap();
    let path = tempfile::NamedTempFile::new().unwrap();
    raw(path.path(), &[&swapped], &meta, "");
    let reader = LevelsReader::open(path.path()).unwrap();
    let e = read(&reader, 2, &[0], &[], 1).unwrap_err().to_string();
    assert!(e.contains("does not ascend"), "{e}");
}

/// The rows of `batch` first shown at `level`.
fn entering(batch: &RecordBatch, level: i32) -> RecordBatch {
    let levels = batch.column_by_name("level").unwrap();
    let levels = levels.as_primitive::<Int32Type>().values();
    let rows: Vec<u32> = (0..levels.len() as u32)
        .filter(|&r| levels[r as usize] == level)
        .collect();
    arrow_select::take::take_record_batch(batch, &arrow_array::UInt32Array::from(rows)).unwrap()
}

/// Two groups whose rows interleave, below a footer that says one ends too
/// soon or begins too late.
#[test]
fn rows_outside_the_range_the_footer_states_are_an_error() {
    let (batch, meta) = whole_file();
    let (coarse, fine) = (entering(&batch, 2), entering(&batch, 5));
    let path = tempfile::NamedTempFile::new().unwrap();
    raw(path.path(), &[&coarse, &fine], &meta, "");
    let rows = fine.column_by_name("input_row").unwrap();
    let rows = rows.as_primitive::<UInt64Type>().values();
    let (first, last) = (rows[0], rows[rows.len() - 1]);
    let whole = std::fs::read(path.path()).unwrap();
    for (bound, stated) in [(last, last - 1), (first, first + 1)] {
        let mut bytes = whole.clone();
        let end = bytes.len() - 8;
        let length = u32::from_le_bytes(bytes[end..][..4].try_into().unwrap());
        let mut lies = 0;
        for at in end - length as usize..end {
            if bytes[at..][..8] == bound.to_le_bytes() {
                bytes[at..][..8].copy_from_slice(&stated.to_le_bytes());
                lies += 1;
            }
        }
        assert!(lies > 0, "the footer states {bound}");
        std::fs::write(path.path(), bytes).unwrap();
        let reader = LevelsReader::open(path.path()).unwrap();
        let e = read(&reader, 2, &[0, 1], &[], 1).err();
        assert!(
            e.as_ref()
                .is_some_and(|e| e.to_string().contains("does not ascend")),
            "{bound} stated as {stated}: {e:?}"
        );
    }
}

/// Two files put together repeat an input row in groups of different levels:
/// an error to the reader, which has no order for them, and to the check.
#[test]
fn an_input_row_in_two_groups_is_an_error() {
    let (batch, meta) = whole_file();
    let (coarse, fine) = (entering(&batch, 2), entering(&batch, 5));
    let mut rows = fine
        .column_by_name("input_row")
        .unwrap()
        .as_primitive::<UInt64Type>()
        .values()
        .to_vec();
    rows[0] = coarse
        .column_by_name("input_row")
        .unwrap()
        .as_primitive::<UInt64Type>()
        .value(1);
    assert!(rows[0] < rows[1]);
    let field = fine.schema().field_with_name("input_row").unwrap().clone();
    let fine = replace(
        &fine,
        "input_row",
        field,
        Arc::new(arrow_array::UInt64Array::from(rows)),
    );

    let path = tempfile::NamedTempFile::new().unwrap();
    raw(path.path(), &[&coarse, &fine], &meta, "");
    let reader = LevelsReader::open(path.path()).unwrap();
    let e = read(&reader, 2, &reader.row_groups(2, None), &[], 1).unwrap_err();
    assert!(e.to_string().contains("in two row groups"), "{e}");
    let failed = failures(path.path());
    assert!(
        failed
            .iter()
            .any(|(_, m)| m == "input row 2 is stored twice"),
        "{failed:?}"
    );
}

/// No row count bounds the values lists of a narrow-keyed dictionary hold, so
/// a merged batch splits where they pass its keys.
#[test]
fn merged_lists_of_narrow_dictionaries_split() {
    use arrow_array::builder::{ListBuilder, StringDictionaryBuilder};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("levels.parquet");
    let tags = |i: usize| [0, 1, 2, 3].map(|k| format!("t{}", (i * 4 + k) % 1000));
    let lists = |rows: std::ops::Range<usize>| {
        let mut b = ListBuilder::new(StringDictionaryBuilder::<Int8Type>::new());
        for i in rows {
            for tag in tags(i) {
                b.values().append_value(tag);
            }
            b.append(true);
        }
        Arc::new(b.finish()) as ArrayRef
    };
    let mut fields = source_schema().fields().to_vec();
    fields[4] = Arc::new(Field::new("tags", lists(0..1).data_type().clone(), true));
    let schema = Arc::new(Schema::new(fields));
    let mut w = LevelsWriter::create(&path, &schema, options(Layout::Product)).unwrap();
    for start in (0..ROWS).step_by(20) {
        let mut b = batch(start..start + 20);
        let mut columns = b.rows.columns().to_vec();
        columns[4] = lists(start..start + 20);
        b.rows = RecordBatch::try_new(schema.clone(), columns).unwrap();
        put(&mut w, b).unwrap();
    }
    w.finish().unwrap();
    let reader = LevelsReader::open(&path).unwrap();
    let mut want = (0..ROWS).filter(|&i| draws(i)[2]);
    for b in read(&reader, 2, &reader.row_groups(2, None), &[3], 1).unwrap() {
        for r in 0..b.num_rows() {
            let list = b.column(0).as_list::<i32>().value(r);
            let list = arrow_cast::cast(&list, &DataType::Utf8).unwrap();
            let got: Vec<_> = list.as_string::<i32>().iter().flatten().collect();
            assert_eq!(got, tags(want.next().unwrap()));
        }
    }
    assert_eq!(want.next(), None);
}

#[test]
fn the_writer_refuses_what_it_cannot_store() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("levels.parquet");
    for name in ["LEVEL", "extent", "Levels", "levels_point_count"] {
        let mut fields = source_schema().fields().to_vec();
        fields[0] = Arc::new(Field::new(name, DataType::Int64, false));
        let schema = Arc::new(Schema::new(fields));
        let Err(e) = LevelsWriter::create(&path, &schema, options(Layout::Working)) else {
            panic!("{name} was accepted")
        };
        assert!(e.to_string().contains(name), "{e}");
    }

    let started =
        || LevelsWriter::create(&path, &source_schema(), options(Layout::Product)).unwrap();
    let mut w = started();
    put(&mut w, batch(10..20)).unwrap();
    let e = put(&mut w, batch(19..30)).unwrap_err().to_string();
    assert!(e.contains("input row 38 came out of order"), "{e}");
    assert!(
        put(&mut w, batch(30..40)).is_err(),
        "a failed writer stays failed"
    );
    assert!(w.finish().is_err());

    let mut w = started();
    let mut wrong = batch(0..10);
    wrong.extents[0] = None;
    assert!(put(&mut w, wrong)
        .unwrap_err()
        .to_string()
        .contains("extent"));
    let mut w = started();
    let mut wrong = batch(0..10);
    wrong.geometry.pop();
    assert!(put(&mut w, wrong).is_err());

    // Row 5 draws nowhere.
    let mut w = started();
    put(&mut w, batch(5..6)).unwrap();
    assert!(matches!(
        w.finish(),
        Err(WriterError::AllLevelsEmpty { expected: 3 })
    ));
    assert!(!path.exists());
}

/// Bytes under a null are not the row's: they are dropped, not stored.
#[test]
fn bytes_under_a_null_are_not_written() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("levels.parquet");
    let mut b = batch(0..10);
    let (offsets, values, _) = b.geometry[2].clone().into_parts();
    let all: BinaryArray = (0..10).map(|i| Some(blob(i, 2))).collect();
    assert_ne!(all.value_data(), values.as_slice());
    let (all_offsets, all_values, _) = all.into_parts();
    b.geometry[2] = BinaryArray::new(all_offsets, all_values, b.geometry[2].nulls().cloned());
    drop(offsets);
    let mut w = LevelsWriter::create(&path, &source_schema(), options(Layout::Product)).unwrap();
    put(&mut w, b).unwrap();
    assert_eq!(w.finish().unwrap().drawn[2], 8);
    let reader = LevelsReader::open(&path).unwrap();
    let rows: usize = read(&reader, 2, &reader.row_groups(2, None), &[], 1)
        .unwrap()
        .iter()
        .map(RecordBatch::num_rows)
        .sum();
    assert_eq!(rows, 8);
}

/// A counter that is 1 wherever a row draws is found from statistics.
#[test]
fn a_constant_attribute_is_known_without_reading() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("levels.parquet");
    write(&path, options(Layout::Product), 700);
    let reader = LevelsReader::open(&path).unwrap();
    assert_eq!(reader.attribute_constant("point_count"), None);
    assert_eq!(reader.attribute_constant("id"), None);

    let mut b = batch(0..50);
    b.attributes[1] = (0..3)
        .map(|_| Arc::new(Int32Array::from(vec![1; 50])) as ArrayRef)
        .collect();
    let mut w = LevelsWriter::create(&path, &source_schema(), options(Layout::Product)).unwrap();
    put(&mut w, b).unwrap();
    w.finish().unwrap();
    let reader = LevelsReader::open(&path).unwrap();
    assert_eq!(reader.attribute_constant("point_count"), Some(1));
}

/// The names and details of the checks `path` fails.
fn failures(path: &Path) -> Vec<(String, String)> {
    crate::overview::check::validate_file(path)
        .unwrap()
        .failures()
        .map(|c| (c.name.clone(), c.message.clone()))
        .collect()
}

#[test]
fn check_passes_a_product_and_names_what_a_working_file_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("levels.parquet");
    write(&path, options(Layout::Product), 700);
    assert_eq!(failures(&path), []);
    write(&path, options(Layout::Working), 700);
    let names: Vec<_> = failures(&path).into_iter().map(|(n, _)| n).collect();
    assert_eq!(names, ["source_geometry", "entry_pure_row_groups"]);
}

/// Each rule on the rows catches the one thing wrong with a file.
#[test]
fn check_finds_each_kind_of_damaged_row() {
    let (batch, meta) = whole_file();
    let schema = batch.schema();
    let n = batch.num_rows();
    let field = |name: &str| schema.field_with_name(name).unwrap().clone();
    let children = |edit: &dyn Fn(usize, usize, Option<Vec<u8>>) -> Option<Vec<u8>>| {
        let levels = batch.column_by_name("levels").unwrap().as_struct();
        let edited = (0..3)
            .map(|l| {
                let c = levels.column(l).as_binary::<i32>();
                let child: BinaryArray = (0..n)
                    .map(|r| edit(l, r, c.is_valid(r).then(|| c.value(r).to_vec())))
                    .collect();
                Arc::new(child) as ArrayRef
            })
            .collect();
        let column = arrow_array::StructArray::new(levels.fields().clone(), edited, None);
        replace(&batch, "levels", field("levels"), Arc::new(column))
    };
    // Rows 0 and 1 draw at every level and at the first and last; row 2 from
    // the second on.
    let cases = [
        (
            replace(
                &batch,
                "level",
                field("level"),
                Arc::new(Int32Array::from(vec![2; n])),
            ),
            "input row 4: level is 2, but it first draws at 3",
        ),
        (
            children(&|l, r, c| if (l, r) == (0, 2) { Some(vec![]) } else { c }),
            "input row 4: its first level that is not null draws nothing",
        ),
        (
            children(&|l, r, c| if (l, r) == (1, 1) { None } else { c }),
            "input row 2: null at a level finer than its own",
        ),
        (
            children(&|l, r, c| if (l, r) == (1, 0) { Some(vec![250]) } else { c }),
            "input row 0: level 3: packed geometry has unknown kind 250",
        ),
        (
            children(&|l, r, c| {
                if (l, r) == (2, 0) {
                    Some(blob(1, 0))
                } else {
                    c
                }
            }),
            "input row 0: extent is not the cells its geometries span",
        ),
    ];
    for (damaged, want) in cases {
        let path = tempfile::NamedTempFile::new().unwrap();
        raw(path.path(), &[&damaged], &meta, "");
        let failed = failures(path.path());
        let (_, message) = failed
            .iter()
            .find(|(n, _)| n == "rows_match_footer")
            .unwrap();
        assert!(message.ends_with(want), "{message}\nwant {want}");
    }
    let path = tempfile::NamedTempFile::new().unwrap();
    let miscounted = meta.replace(r#""features":1200"#, r#""features":1199"#);
    raw(path.path(), &[&batch], &miscounted, "");
    let failed = failures(path.path());
    let miscounted = "level 3 says it draws 1199 feature(s), but draws 1200";
    assert!(failed.iter().any(|(_, m)| m == miscounted), "{failed:?}");
}

/// `batch` with `value` as row `r` of child `l` of its column `name`.
fn with_child<T, A>(
    batch: &RecordBatch,
    name: &str,
    (l, r): (usize, usize),
    value: Option<T>,
) -> RecordBatch
where
    A: Array + FromIterator<Option<T>> + Clone + 'static,
    for<'a> &'a A: IntoIterator<Item = Option<<&'a A as ArrayAccessor>::Item>> + ArrayAccessor,
    for<'a> <&'a A as ArrayAccessor>::Item: Into<T>,
    T: Clone,
{
    let column = batch.column_by_name(name).unwrap().as_struct();
    let mut children = column.columns().to_vec();
    let child = children[l].as_any().downcast_ref::<A>().unwrap();
    let edited = child.into_iter().enumerate();
    let edited: A = edited
        .map(|(i, v)| {
            if i == r {
                value.clone()
            } else {
                v.map(Into::into)
            }
        })
        .collect();
    children[l] = Arc::new(edited);
    let column =
        arrow_array::StructArray::new(column.fields().clone(), children, column.nulls().cloned());
    let field = batch.schema().field_with_name(name).unwrap().clone();
    replace(batch, name, field, Arc::new(column))
}

proptest! {
    // Some thirty changes a case.
    #![proptest_config(cases(8))]
    #[test]
    fn a_product_with_one_value_changed_fails_its_check(
        input in input(5..40),
        (min_zoom, more, max_row_group_size) in (0u8..3, 0u8..5, 1usize..20),
        cluster in any::<bool>(),
        at in any::<[prop::sample::Index; 3]>(),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        let mut asked = ConvertOptions { max_row_group_size, ..zooms(min_zoom, min_zoom + more) };
        if cluster {
            asked = clustered(asked);
        }
        let shape = FileShape { layout: Layout::Product, extent: 4096 };
        let source = input.write(dir.path()).whole;
        if let Err(e) = convert_to_overviews_shape(&source, &path, &asked, shape) {
            let e = e.to_string();
            let known = e.contains("no output rows") || e.contains("nothing left to tile");
            prop_assert!(known, "{}", e);
            return Ok(());
        }
        let file = tylertoo_io::open_parquet(std::fs::File::open(&path).unwrap()).unwrap();
        let meta = overviews_json(file.metadata()).unwrap().to_string();
        let groups = file.metadata().num_row_groups();
        let groups: Vec<_> = (0..groups)
            .map(|g| {
                let file = tylertoo_io::open_parquet(std::fs::File::open(&path).unwrap()).unwrap();
                let rows: Vec<_> = file.with_row_groups(vec![g]).build().unwrap().map(Result::unwrap).collect();
                let bare = Arc::new(Schema::new(rows[0].schema().fields().clone()));
                let rows = concat_batches(&rows[0].schema(), &rows).unwrap();
                RecordBatch::try_new(bare, rows.columns().to_vec()).unwrap()
            })
            .collect();
        let g = at[0].index(groups.len());
        let group = &groups[g];
        let r = at[1].index(group.num_rows());
        let failed = |group: &RecordBatch, meta: &str| {
            let mut groups: Vec<_> = groups.iter().collect();
            groups[g] = group;
            raw(&path, &groups, meta, "");
            failures(&path)
        };
        let known = failed(group, &meta);
        let field = |name: &str| group.schema().field_with_name(name).unwrap().clone();
        let mut changed = Vec::new();

        let mut levels = group.column_by_name("level").unwrap().as_primitive::<Int32Type>().values().to_vec();
        let mut level_of: serde_json::Value = serde_json::from_str(&meta).unwrap();
        for by in [-1, 1] {
            levels[r] += by;
            let edited = Arc::new(Int32Array::from(levels.clone()));
            changed.push((format!("level {by:+}"), replace(group, "level", field("level"), edited), meta.clone()));
            levels[r] -= by;
        }
        let rows_of = |b: &RecordBatch| {
            b.column_by_name("input_row").unwrap().as_primitive::<UInt64Type>().values().to_vec()
        };
        let every: Vec<u64> = groups.iter().flat_map(&rows_of).collect();
        let (mut rows, other) = (rows_of(group), every[at[2].index(every.len())]);
        if rows[r] != other {
            rows[r] = other;
            let edited = Arc::new(arrow_array::UInt64Array::from(rows));
            changed.push((format!("input row {other}"), replace(group, "input_row", field("input_row"), edited), meta.clone()));
        }
        let extent = group.column_by_name("extent").unwrap().as_struct();
        for side in (0..4).filter(|_| extent.is_valid(r)) {
            let value = extent.column(side).as_primitive::<Int64Type>().value(r) + 1;
            let edited = with_child::<i64, Int64Array>(group, "extent", (side, r), Some(value));
            changed.push((format!("extent {side}"), edited, meta.clone()));
        }
        let geometry = group.column_by_name("levels").unwrap().as_struct();
        let geometry: Vec<Option<Vec<u8>>> = geometry
            .columns()
            .iter()
            .map(|c| c.is_valid(r).then(|| c.as_binary::<i32>().value(r).to_vec()))
            .collect();
        let drawn = geometry.iter().flatten().find(|g| !g.is_empty()).cloned();
        for (l, was) in geometry.iter().enumerate() {
            let short = was.clone().map(|mut was| {
                was.pop();
                was
            });
            let some = was.as_ref().is_none_or(Vec::is_empty).then(|| drawn.clone()).flatten();
            for is in [None, Some(Vec::new()), short, some.or_else(|| was.clone())] {
                if is != *was {
                    let edited = with_child::<Vec<u8>, BinaryArray>(group, "levels", (l, r), is.clone());
                    changed.push((format!("level {l}: {was:?} to {is:?}"), edited, meta.clone()));
                }
            }
            level_of["levels"][l]["features"] = (level_of["levels"][l]["features"].as_u64().unwrap() + 1).into();
            changed.push((format!("features of {l}"), group.clone(), level_of.to_string()));
            level_of = serde_json::from_str(&meta).unwrap();
            if cluster && was.as_ref().is_some_and(|was| !was.is_empty()) {
                for is in [None, Some(0)] {
                    let edited = with_child::<i64, Int64Array>(group, "levels_point_count", (l, r), is);
                    changed.push((format!("points at {l}: {is:?}"), edited, meta.clone()));
                }
            }
        }
        for (what, group, meta) in changed {
            prop_assert!(failed(&group, &meta) != known, "row {} of group {}: {}", r, g, what);
        }
    }
}

/// Input order reads a level by decoding only the rows in at it, whatever row
/// group they are in; a product's row groups need no such cut.
#[test]
fn a_working_file_decodes_only_the_rows_in_at_a_level() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("levels.parquet");
    write(&path, options(Layout::Working), 700);
    let reader = LevelsReader::open(&path).unwrap();
    for level in 0..3 {
        let rows = reader.source(level).view_rows().unwrap();
        let picked: usize = reader
            .row_groups(level, None)
            .into_iter()
            .map(|g| rows.decoded[g].as_ref().map_or(100, |r| r.row_count()))
            .sum();
        let entered = (0..ROWS).filter(|&i| draws(i)[..=level].contains(&true));
        assert_eq!(picked, entered.count(), "level {level}");
    }
    write(&path, options(Layout::Product), 700);
    let reader = LevelsReader::open(&path).unwrap();
    assert!((0..3).all(|l| reader.source(l).view_rows().is_none()));
}

/// A level is priced by its own child, and the footer's facts reach the
/// export: the grid and its renames.
#[test]
fn a_level_costs_its_own_child_and_the_footer_is_exposed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("levels.parquet");
    write(&path, options(Layout::Product), 700);
    let reader = LevelsReader::open(&path).unwrap();
    assert_eq!(reader.meta().grid(), grid());
    let mut expected = levels();
    for (level, rows) in expected.iter_mut().zip([600, 1200, 2400]) {
        level.features = rows;
    }
    assert_eq!(reader.meta().levels, expected);
    let geometry = *reader.file_columns(&[]).last().unwrap();
    let cost: Vec<u64> = (0..3)
        .map(|l| {
            reader
                .source(l)
                .selected_column_bytes(None, geometry)
                .unwrap()
        })
        .collect();
    let whole = ConvertSource::single(crate::input::InputSource::Local(path))
        .selected_column_bytes(None, geometry)
        .unwrap();
    assert_eq!(cost.iter().sum::<u64>(), whole);
    assert!(cost[0] < cost[1] && cost[1] < cost[2], "{cost:?}");
}

/// Read as ordinary data, a kept file is its source: the columns the format
/// added are no properties, and a new overview does not carry them.
#[test]
fn a_product_converts_as_its_source_does() {
    let dir = tempfile::tempdir().unwrap();
    let (input, output) = (
        dir.path().join("in.parquet"),
        dir.path().join("out.parquet"),
    );
    write(&input, options(Layout::Product), 700);
    let resolved = ConvertSource::single(crate::input::InputSource::Local(input.clone()))
        .resolved_schema()
        .unwrap()
        .clone();
    let properties: Vec<_> = resolved
        .properties()
        .iter()
        .map(|&i| resolved.schema().field(i).name().as_str())
        .collect();
    assert_eq!(properties, ["id", "geom_source", "population", "kind"]);
    // Nor are they data in a copy that lost the footer key.
    let mut bare = resolved.schema().as_ref().clone();
    bare.metadata.remove(OVERVIEWS_KEY);
    let bare = crate::resolved_schema::ResolvedSchema::resolve(&bare).unwrap();
    let marked = |i: &usize| is_own_column(bare.schema().field(*i));
    assert!(!bare.properties().iter().any(marked));

    crate::overview::convert::convert_to_overviews(&input, &output, &Default::default()).unwrap();
    let out = tylertoo_io::open_parquet(std::fs::File::open(&output).unwrap()).unwrap();
    let names: Vec<_> = out
        .schema()
        .fields()
        .iter()
        .filter(|f| !is_own_column(f))
        .map(|f| f.name().as_str())
        .collect();
    let source = [
        "id",
        "geom_source",
        "population",
        "geometry",
        "kind",
        "bbox",
    ];
    assert_eq!(names, source, "what the input's own overview added is gone");
}

/// A source column renamed to make room is published under its own name.
#[test]
fn renames_are_read_from_the_footer() {
    let json = r#"{"version":"0.3.0","grid_bits":32,"levels":[{"index":0,"gsd":1.0,"features":1}],
        "generalization":{"renamed_columns":{"extent_":"extent"}}}"#
        .to_string();
    let schema = Schema::new(vec![Field::new("extent_", DataType::Utf8, true)])
        .with_metadata([(OVERVIEWS_KEY.to_string(), json)].into());
    let resolved = crate::resolved_schema::ResolvedSchema::resolve(&schema).unwrap();
    assert_eq!(resolved.renames()["extent_"], "extent");
}

/// What a row has at a level.
#[derive(Clone, Copy, Debug)]
enum Has {
    Null,
    Nothing,
    /// A line from here, this many cells long each way.
    Line(i64, i64, i64),
}

impl Has {
    fn draws(self) -> bool {
        matches!(self, Self::Line(..))
    }

    /// The cells it covers.
    fn cells(self) -> Option<[i64; 4]> {
        match self {
            Self::Line(x, y, long) => Some([x, y, x + long, y + long]),
            _ => None,
        }
    }

    fn blob(self) -> Option<Vec<u8>> {
        match self {
            Self::Null => None,
            Self::Nothing => Some(vec![]),
            Self::Line(x, y, long) => {
                let ends = vec![grid().centre((x, y)), grid().centre((x + long, y + long))];
                let mut bytes = Vec::new();
                grid().pack(&mut bytes, &geo::LineString::new(ends).into());
                Some(bytes)
            }
        }
    }
}

/// A file to write and a way to read it. `rows` holds each row's distance from
/// the input row before it and what it has at each level.
#[derive(Clone, Debug)]
struct Case {
    layout: Layout,
    levels: usize,
    rows: Vec<(u64, Vec<Has>)>,
    /// Rows per written batch, over and over.
    steps: Vec<usize>,
    cap: (usize, u64),
    workers: usize,
    batch_rows: usize,
    cells: Option<[i64; 4]>,
}

/// Coordinates lie on a line 100 cells long, so that boxes and rows meet.
const NEAR: i64 = 1 << 20;

fn any_case() -> impl Strategy<Value = Case> {
    let at = || NEAR..NEAR + 100;
    let has = prop_oneof![
        1 => Just(Has::Null),
        1 => Just(Has::Nothing),
        3 => (at(), at(), 0..8i64).prop_map(|(x, y, long)| Has::Line(x, y, long)),
    ];
    let cells = (at(), at(), 0..40i64, 0..40i64).prop_map(|(x, y, w, h)| [x, y, x + w, y + h]);
    (1..5usize).prop_flat_map(move |levels| {
        let row = (1..5u64, prop::collection::vec(has.clone(), levels));
        (
            prop::sample::select(vec![Layout::Working, Layout::Product]),
            Just(levels),
            prop::collection::vec(row, 0..120),
            prop::collection::vec(1..40usize, 1..5),
            (1..30usize, prop::sample::select(vec![500, 5_000, 1 << 20])),
            1..5usize,
            1..40usize,
            prop::option::of(cells.clone()),
        )
            .prop_map(
                |(layout, levels, rows, steps, cap, workers, batch_rows, cells)| Case {
                    layout,
                    levels,
                    rows,
                    steps,
                    cap,
                    workers,
                    batch_rows,
                    cells,
                },
            )
    })
}

/// Write the case's rows, then hold every level read back against a filter of
/// those rows in memory.
fn check_case(case: &Case) {
    let levels: Vec<FileLevel> = (0..case.levels as u8)
        .map(|i| FileLevel {
            index: 2 * i,
            gsd: 1000.0 / f64::from(1u32 << i),
            zoom: Some(i),
            features: 0,
        })
        .collect();
    let mut input_row = 0;
    let rows: Vec<(u64, &[Has])> = case
        .rows
        .iter()
        .map(|(gap, has)| {
            input_row += gap;
            (input_row, has.as_slice())
        })
        .collect();
    let hull = |has: &[Has]| {
        let join = |a: [i64; 4], b: [i64; 4]| {
            [
                a[0].min(b[0]),
                a[1].min(b[1]),
                a[2].max(b[2]),
                a[3].max(b[3]),
            ]
        };
        has.iter().filter_map(|h| h.cells()).reduce(join)
    };

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("levels.parquet");
    let options = LevelsWriterOptions {
        levels: levels.clone(),
        attributes: vec![Field::new("population", DataType::Int64, true)],
        row_group: GroupCap {
            rows: case.cap.0,
            bytes: case.cap.1,
        },
        ..options(case.layout)
    };
    let mut w = LevelsWriter::create(&path, &source_schema(), options).unwrap();
    let mut start = 0;
    for step in case.steps.iter().cycle() {
        if start == rows.len() {
            break;
        }
        let range = start..(start + step).min(rows.len());
        start = range.end;
        let these = &rows[range.clone()];
        put(
            &mut w,
            LevelsBatch {
                input_rows: these.iter().map(|r| r.0).collect(),
                geometry: (0..case.levels)
                    .map(|l| these.iter().map(|r| r.1[l].blob()).collect())
                    .collect(),
                attributes: vec![(0..case.levels)
                    .map(|l| {
                        let values = these.iter().map(|r| r.0 as i64 * 10 + l as i64);
                        Arc::new(Int64Array::from_iter_values(values)) as ArrayRef
                    })
                    .collect()],
                extents: these.iter().map(|r| hull(r.1)).collect(),
                ..batch(range)
            },
        )
        .unwrap();
    }
    let drawn: Vec<u64> = (0..case.levels)
        .map(|l| rows.iter().filter(|r| r.1[l].draws()).count() as u64)
        .collect();
    let written = w.finish();
    if drawn.iter().all(|&n| n == 0) {
        assert!(matches!(written, Err(WriterError::AllLevelsEmpty { .. })));
        return;
    }
    let written = written.unwrap();
    assert_eq!(written.drawn, drawn);
    let stored = rows
        .iter()
        .filter(|r| case.layout == Layout::Product || hull(r.1).is_some());
    assert_eq!(written.rows, stored.count() as u64);
    if case.layout == Layout::Product {
        assert_eq!(failures(&path), []);
    }

    let reader = LevelsReader::open(&path).unwrap();
    for level in 0..case.levels {
        let boxes = case.cells.map(|b| [b]);
        let groups = reader.row_groups(level, boxes.as_ref().map(|b| b.as_slice()));
        let mut got = Vec::new();
        reader
            .read_level(
                level,
                &groups,
                &[0, 2, 3],
                (tuning(case.workers, case.batch_rows), None),
                |b, _| {
                    assert!((1..=case.batch_rows).contains(&b.num_rows()));
                    let kind = arrow_cast::cast(b.column(2), &DataType::Utf8).unwrap();
                    for r in 0..b.num_rows() {
                        got.push((
                            b.column(3).as_primitive::<UInt64Type>().value(r),
                            b.column(4).as_binary::<i32>().value(r).to_vec(),
                            b.column(0).as_primitive::<Int64Type>().value(r),
                            b.column(1).as_primitive::<Int64Type>().value(r),
                            kind.as_string::<i32>().value(r).to_string(),
                        ));
                    }
                    Ok(ReadFlow::Continue)
                },
            )
            .unwrap();
        let kept: std::collections::HashSet<u64> = got.iter().map(|r| r.0).collect();
        let want: Vec<_> = rows
            .iter()
            .enumerate()
            .filter(|(_, r)| r.1[level].draws())
            // Pruning drops whole groups: a row outside the box may come too,
            // one that touches it must.
            .filter(|(_, r)| match case.cells {
                None => true,
                Some(b) => {
                    let e = hull(r.1).unwrap();
                    let touches = b[0] <= e[2] && e[0] <= b[2] && b[1] <= e[3] && e[1] <= b[3];
                    touches || kept.contains(&r.0)
                }
            })
            .map(|(i, r)| {
                let kind = ["a", "b", "c", "d", "e"][i / 7 % 5].to_string();
                let population = r.0 as i64 * 10 + level as i64;
                (r.0, r.1[level].blob().unwrap(), i as i64, population, kind)
            })
            .collect();
        assert_eq!(got, want, "level {level}");
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// #840: whatever is written, in whatever batches and row groups, a level
    /// reads back as the rows that draw there, in input order.
    #[test]
    fn a_level_reads_back_as_a_filter_of_the_rows(case in any_case()) {
        check_case(&case);
    }
}

/// Each batch a merge builds ahead is held decoded and built.
#[test]
fn a_merge_builds_ahead_only_as_wide_as_its_read() {
    let ahead = |workers, profile| {
        super::reader::build_ahead(&ReadTuning {
            profile,
            ..tuning(workers, 10)
        })
    };
    assert_eq!(ahead(16, MemoryProfile::Bounded), 1);
    assert_eq!(ahead(1, MemoryProfile::Auto), 1);
    assert_eq!(ahead(3, MemoryProfile::Speed), 3);
    assert_eq!(ahead(16, MemoryProfile::Speed), 8);
}

/// #426: a panic inside a detached row group encode is the writer's error, not
/// an abort of the process. The writer is then unusable, even for groups that
/// would encode, and nothing is published.
#[test]
fn a_panic_in_an_encode_surfaces_and_poisons_the_writer() {
    for layout in [Layout::Working, Layout::Product] {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        std::fs::write(&out, b"an earlier run's").unwrap();
        let mut writer = LevelsWriter::create(&out, &source_schema(), options(layout)).unwrap();
        writer.panic_in_encode = true;
        let shaper = writer.shaper();
        let mut results = (0..ROWS).map(|i| writer.write(shaper.shape(batch(i..i + 1)).unwrap()));
        let err = results.find_map(Result::err).expect("a panic").to_string();
        assert!(
            err.contains("overview row group 0 encode") && err.contains("injected encode panic"),
            "{err}"
        );
        let next = results.next().expect("rows are left").unwrap_err();
        assert!(next.to_string().contains("writer is poisoned"), "{next}");
        drop(results);
        let end = writer.finish().unwrap_err();
        assert!(end.to_string().contains("writer is poisoned"), "{end}");
        let kept = std::fs::read(&out).unwrap();
        assert_eq!(kept, b"an earlier run's", "nothing published");
        let left = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(left, 1, "no temporary file stays");
    }
}

/// The paths of the columns that carry statistics in every row group.
fn with_statistics(path: &Path) -> Vec<String> {
    let file = tylertoo_io::open_parquet(std::fs::File::open(path).unwrap()).unwrap();
    let groups = file.metadata().row_groups();
    let stated = |g: &tylertoo_io::RowGroupMetaData, c: usize| {
        let s = g.column(c).statistics();
        s.is_some_and(|s| s.min_bytes_opt().is_some())
    };
    (0..groups[0].num_columns())
        .filter(|&c| groups.iter().all(|g| stated(g, c)))
        .map(|c| groups[0].column(c).column_path().string())
        .collect()
}

/// H1: text and geometry state no statistics, which nothing reads and which
/// swell the footer, unless `full_column_stats` asks for them.
#[test]
fn text_and_geometry_state_no_statistics_unless_asked() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("levels.parquet");
    write(&path, options(Layout::Product), 700);
    let stated = with_statistics(&path);
    for column in ["id", "level", "input_row", "bbox.xmin", "extent.ymax"] {
        assert!(stated.iter().any(|c| c == column), "{column}: {stated:?}");
    }
    for column in ["geom_source", "geometry"] {
        assert!(!stated.iter().any(|c| c == column), "{column}: {stated:?}");
    }
    let full = LevelsWriterOptions {
        full_column_stats: true,
        ..options(Layout::Product)
    };
    write(&path, full, 700);
    let stated = with_statistics(&path);
    for column in ["id", "geom_source", "geometry", "bbox.xmin"] {
        assert!(stated.iter().any(|c| c == column), "{column}: {stated:?}");
    }
}

/// A covering the source brings is dropped for one computed from the
/// geometry, so a stale one cannot reach a reader's pruning.
#[test]
fn a_stale_source_covering_is_replaced() {
    let sides = ["xmin", "ymin", "xmax", "ymax"];
    let fields: Fields = sides
        .map(|n| Field::new(n, DataType::Float64, false))
        .to_vec()
        .into();
    let mut batch = batch(0..50);
    let stale = [-999.0, -999.0, 999.0, 999.0]
        .map(|v| Arc::new(arrow_array::Float64Array::from(vec![v; 50])) as ArrayRef)
        .to_vec();
    let mut columns = batch.rows.columns().to_vec();
    columns.push(Arc::new(arrow_array::StructArray::new(
        fields.clone(),
        stale,
        None,
    )));
    let mut all = batch.rows.schema().fields().to_vec();
    all.push(Arc::new(Field::new(
        "bbox",
        DataType::Struct(fields),
        false,
    )));
    let schema: SchemaRef = Arc::new(Schema::new(all));
    batch.rows = RecordBatch::try_new(schema.clone(), columns).unwrap();

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("levels.parquet");
    let mut writer = LevelsWriter::create(&path, &schema, options(Layout::Product)).unwrap();
    let shaped = writer.shaper().shape(batch).unwrap();
    writer.write(shaped).unwrap();
    writer.finish().unwrap();

    let file = tylertoo_io::open_parquet(std::fs::File::open(&path).unwrap()).unwrap();
    for group in file.metadata().row_groups() {
        for side in sides {
            let path = format!("bbox.{side}");
            let columns = group.columns().iter();
            let found: Vec<_> = columns
                .filter(|c| c.column_path().string() == path)
                .collect();
            let [column] = found[..] else {
                panic!("{} columns {path}", found.len());
            };
            let Some(Statistics::Double(s)) = column.statistics() else {
                panic!("{path} states no bounds");
            };
            let (min, max) = (*s.min_opt().unwrap(), *s.max_opt().unwrap());
            assert!(min >= -170.0 && max <= 170.0, "{path}: {min} {max}");
        }
    }
}

/// Copy the overview `path`, its footer keys changed by `edit`.
fn with_footer(
    path: &Path,
    edit: impl Fn(&str, &mut serde_json::Value),
) -> tempfile::NamedTempFile {
    use tylertoo_io::test_support::ArrowWriter;
    let open = || tylertoo_io::open_parquet(std::fs::File::open(path).unwrap()).unwrap();
    let file = open();
    let keys = file.metadata().file_metadata().key_value_metadata();
    let keys = keys.unwrap().clone();
    let schema = Arc::new(Schema::new(file.schema().fields().clone()));
    let out = tempfile::NamedTempFile::new().unwrap();
    let mut writer = ArrowWriter::try_new(out.reopen().unwrap(), schema.clone(), None).unwrap();
    for group in 0..file.metadata().num_row_groups() {
        for batch in open().with_row_groups(vec![group]).build().unwrap() {
            let columns = batch.unwrap().columns().to_vec();
            let batch = RecordBatch::try_new(schema.clone(), columns).unwrap();
            writer.write(&batch).unwrap();
        }
        writer.flush().unwrap();
    }
    for kv in keys.into_iter().filter(|kv| kv.key != "ARROW:schema") {
        let mut value = serde_json::from_str(kv.value.as_deref().unwrap()).unwrap();
        edit(&kv.key, &mut value);
        writer.append_key_value_metadata(tylertoo_io::KeyValue::new(kv.key, value.to_string()));
    }
    writer.close().unwrap();
    out
}

/// `check` refuses a rename of a column the file lacks; two of one source
/// name, or onto a published one, are allowed.
#[test]
fn rename_provenance_is_checked() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("levels.parquet");
    write(&path, options(Layout::Product), 700);
    let cases = [
        (serde_json::json!({"absent": "level"}), false),
        (serde_json::json!({"id": "id"}), false),
        (serde_json::json!({"id": "level"}), true),
        (serde_json::json!({"id": "level", "kind": "level"}), true),
        (serde_json::json!({"id": "kind"}), true),
    ];
    for (renames, sound) in cases {
        let copy = with_footer(&path, |key, value| {
            if key == OVERVIEWS_KEY {
                value["generalization"] = serde_json::json!({
                    "engine": "test", "levels": [], "renamed_columns": renames
                });
            }
        });
        let report = crate::overview::check::validate_file(copy.path()).unwrap();
        let passed = report.check_passed("renamed_columns");
        assert_eq!(passed, Some(sound), "{renames}: {report:?}");
    }
}

/// #708: a `geo` version that is no string is not a version.
#[test]
fn check_fails_a_geo_version_that_is_a_number() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("levels.parquet");
    write(&path, options(Layout::Product), 700);
    let copy = |version: serde_json::Value| {
        with_footer(&path, move |key, value| {
            if key == "geo" {
                value["version"] = version.clone();
            }
        })
    };
    assert_eq!(failures(copy("1.1.0".into()).path()), []);
    let failed = failures(copy(1.1.into()).path());
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(failed[0].0, "source_geometry");
}

/// A covering is one column, of one geometry.
#[test]
fn check_refuses_a_covering_that_is_not_one_column() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("levels.parquet");
    write(&path, options(Layout::Product), 700);
    let shared = with_footer(&path, |key, value| {
        if key == "geo" {
            value["columns"]["kind"] = value["columns"]["geometry"].clone();
        }
    });
    let absent = with_footer(&path, |key, value| {
        if key == "geo" {
            let mut entry = value["columns"]["geometry"].clone();
            for path in entry["covering"]["bbox"]
                .as_object_mut()
                .unwrap()
                .values_mut()
            {
                path[0] = "gone".into();
            }
            value["columns"]["kind"] = entry;
        }
    });
    for (file, why) in [(shared, "two geometries"), (absent, "0 columns")] {
        let failed = failures(file.path());
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert_eq!(failed[0].0, "source_geometry");
        assert!(failed[0].1.contains(why), "{failed:?}");
    }
}

/// The export leaves out a level of no features: it must have none.
#[test]
fn a_level_that_wrongly_counts_no_feature_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("levels.parquet");
    write(&path, options(Layout::Product), 700);
    let edited = with_footer(&path, |key, value| {
        if key == "geo:overviews" {
            value["levels"][1]["features"] = 0.into();
        }
    });
    let out = dir.path().join("out.pmtiles");
    let export = |from: &Path| {
        crate::overview::export::export_pmtiles(from, &out, &Default::default())
            .map(|_| ())
            .map_err(|e| e.to_string())
    };
    export(&path).unwrap();
    let error = export(edited.path()).unwrap_err();
    assert!(
        error.contains("says it draws no feature, but draws some"),
        "{error}"
    );
}

/// A row group mostly ends inside a batch. A long run of rows on either side
/// keeps the batch's buffers. A short one, such as a coarse level's in the
/// product, is copied, or it would hold the whole batch until its row group
/// fills; so are scattered rows.
#[test]
fn a_run_of_rows_is_not_copied() {
    let rows = batch(0..100).rows;
    let shares = |taken: Vec<u32>| {
        let out = rows_at(&rows, taken).unwrap();
        let ids = |b: &RecordBatch| {
            b.column(0)
                .as_primitive::<Int64Type>()
                .values()
                .inner()
                .as_ptr_range()
        };
        (ids(&rows).contains(&ids(&out).start), out)
    };
    for (from, to, share) in [
        (0, 100, true),
        (0, 25, true),
        (40, 100, true),
        (0, 24, false),
        (99, 100, false),
    ] {
        let (shared, out) = shares((from..to).collect());
        assert_eq!(shared, share, "{from}..{to}");
        assert_eq!(out, rows.slice(from as usize, (to - from) as usize));
    }
    let taken = vec![1, 2, 4];
    let (shared, out) = shares(taken.clone());
    assert!(!shared);
    let want = arrow_select::take::take_record_batch(&rows, &arrow_array::UInt32Array::from(taken))
        .unwrap();
    assert_eq!(out, want);
}

/// Pass 2 shapes a window's batches side by side: the file depends only on
/// the order they are written in, and that order is still checked.
#[test]
fn batches_shaped_out_of_order_make_the_same_file() {
    let dir = tempfile::tempdir().unwrap();
    for layout in [Layout::Working, Layout::Product] {
        let (one, two) = (dir.path().join("one"), dir.path().join("two"));
        let want = write(&one, options(layout), 30);
        let mut w = LevelsWriter::create(&two, &source_schema(), options(layout)).unwrap();
        let shaper = w.shaper();
        let starts: Vec<usize> = (0..ROWS).step_by(30).collect();
        let shaped: Vec<_> = (starts.iter().rev())
            .map(|&s| shaper.shape(batch(s..(s + 30).min(ROWS))).unwrap())
            .collect();
        for rows in shaped.into_iter().rev() {
            w.write(rows).unwrap();
        }
        assert_eq!(w.finish().unwrap(), want);
        assert!(std::fs::read(&one).unwrap() == std::fs::read(&two).unwrap());
    }
}

/// A conversion of clustered points, joined lines and small polygons, as one
/// batch in input order, and its footer object.
fn counted_file() -> (RecordBatch, String) {
    use super::super::pass2_tests::{clustered, fixture, write, zooms};
    let dir = tempfile::tempdir().unwrap();
    let (input, out) = (dir.path().join("in"), dir.path().join("out"));
    write(&input, &fixture());
    let options = clustered(crate::ConvertOptions {
        coalesce_lines: true,
        ..zooms(2, 5)
    });
    let shape = super::super::stream::FileShape {
        layout: Layout::Working,
        extent: 4096,
    };
    super::super::convert::convert_to_overviews_shape(&input, &out, &options, shape).unwrap();
    let file = tylertoo_io::open_parquet(std::fs::File::open(&out).unwrap()).unwrap();
    let meta = overviews_json(file.metadata()).unwrap().to_string();
    let schema = file.schema().clone();
    let batches: Vec<_> = file.build().unwrap().map(Result::unwrap).collect();
    (concat_batches(&schema, &batches).unwrap(), meta)
}

/// What the check `rule` says of [`counted_file`] with `edit` made to child
/// `level` of the count `column`; its footer has `meta.0` replaced by `meta.1`.
fn of_counts(
    rule: &str,
    (column, level): (&str, usize),
    edit: impl Fn(usize, Option<i64>) -> Option<i64>,
    meta: (&str, &str),
) -> Option<(bool, String)> {
    let (batch, footer) = counted_file();
    assert!(footer.contains(meta.0), "{footer}");
    let schema = batch.schema();
    let counts = batch.column_by_name(column).unwrap().as_struct();
    let mut children = counts.columns().to_vec();
    let own = children[level].data_type().clone();
    let wide = arrow_cast::cast(&children[level], &DataType::Int64).unwrap();
    let wide = wide.as_primitive::<Int64Type>();
    let edited: Int64Array = (0..batch.num_rows())
        .map(|r| edit(r, wide.is_valid(r).then(|| wide.value(r))))
        .collect();
    children[level] = arrow_cast::cast(&edited, &own).unwrap();
    let field = schema.field_with_name(column).unwrap().clone();
    let edited = arrow_array::StructArray::new(counts.fields().clone(), children, None);
    let batch = replace(&batch, column, field, Arc::new(edited));
    let path = tempfile::NamedTempFile::new().unwrap();
    raw(path.path(), &[&batch], &footer.replace(meta.0, meta.1), "");
    let report = crate::overview::check::validate_file(path.path()).unwrap();
    let rows = report.check_passed("rows_match_footer");
    assert_eq!(rows, Some(true), "{:?}", report.checks);
    let check = report.checks.into_iter().find(|c| c.name == rule);
    check.map(|c| (c.passed, c.message))
}

const POINTS: &str = "levels_point_count";
const LINES: &str = "levels_coalesced_count";

fn fails(found: Option<(bool, String)>, want: &str) {
    let (passed, message) = found.expect("the check ran");
    assert!(!passed && message.contains(want), "{message}\nwant {want}");
}

#[test]
fn check_wants_a_count_of_at_least_one_where_a_row_draws() {
    let zero = |_: usize, n: Option<i64>| n.map(|_| 0);
    let of = |rule, at| of_counts(rule, at, zero, ("", ""));
    let points = of("cluster_point_count_values", (POINTS, 0));
    fails(points, "point_count is 0, below 1");
    let lines = of("coalesce_count_values", (LINES, 0));
    fails(lines, "coalesced_count is 0, below 1");
    let none = of_counts("coalesce_count_values", (LINES, 1), |_, _| None, ("", ""));
    fails(none, "no coalesced_count");
}

/// A file cut by a zoom ceiling ends at a level of clusters and chains.
#[test]
fn check_wants_a_count_of_one_at_a_whole_files_finest_level() {
    let two = |_: usize, n: Option<i64>| n.map(|_| 2);
    let rules = [
        ("cluster_point_count_values", POINTS),
        ("coalesce_count_values", LINES),
    ];
    for (rule, column) in rules {
        let whole = of_counts(rule, (column, 3), two, ("", ""));
        fails(whole, "is 2, but the finest level");
        let cut = (r#""engine":"#, r#""zoom_ceiling":5,"engine":"#);
        let (passed, message) = of_counts(rule, (column, 3), two, cut).unwrap();
        assert!(passed, "{message}");
    }
}

/// A shard's clusters can have members in another, so its levels differ.
#[test]
fn check_wants_every_level_to_stand_for_the_same_points() {
    let rule = "cluster_sum_invariant";
    let more = |_: usize, n: Option<i64>| n.map(|n| n + 1);
    fails(
        of_counts(rule, (POINTS, 1), more, ("", "")),
        "level 1 stands for",
    );
    let huge = |_: usize, n: Option<i64>| n.map(|_| i64::MAX);
    fails(of_counts(rule, (POINTS, 1), huge, ("", "")), "overflow");
    let shard = (r#""engine":"#, r#""source_subset":true,"engine":"#);
    let (passed, message) = of_counts(rule, (POINTS, 1), more, shard).unwrap();
    assert!(passed, "{message}");
    let cut = (r#""engine":"#, r#""zoom_ceiling":5,"engine":"#);
    assert_eq!(of_counts(rule, (POINTS, 1), more, cut), None);
}

#[test]
fn check_wants_categories_that_sum_to_their_count() {
    let rule = "cluster_category_counts";
    let of = |edit: &dyn Fn(usize, Option<i64>) -> Option<i64>| {
        of_counts(rule, ("levels_kind:a", 0), edit, ("", ""))
    };
    fails(of(&|_, n| n.map(|n| n + 1)), "its categories sum to");
    fails(of(&|_, n| n.map(|_| -1)), "\"kind:a\" is -1, below 0");
}

#[test]
fn check_wants_the_count_columns_its_footer_names() {
    let same = |_: usize, n: Option<i64>| n;
    let named = [
        (
            "cluster_point_count_column",
            r#""point_count_column":"point_count""#,
        ),
        (
            "coalesce_count_column",
            r#""coalesced_count_column":"coalesced_count""#,
        ),
    ];
    for (rule, name) in named {
        let other = name
            .replace(r#"count""#, r#"count_""#)
            .replace("column_", "column");
        fails(
            of_counts(rule, (POINTS, 0), same, (name, &other)),
            "no column holds",
        );
    }
    let values = (r#""values":["#, r#""values":["z","#);
    let categories = of_counts("cluster_category_counts", (POINTS, 0), same, values);
    fails(categories, "\"kind:z\"");
}

/// A run that fails, before or in `finish`, leaves the file that was there
/// and nothing of its own.
#[test]
fn a_failed_write_leaves_the_file_that_was_there() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("levels.parquet");
    write(&path, options(Layout::Product), 700);
    let before = std::fs::read(&path).unwrap();
    let started = |rows| {
        let mut writer =
            LevelsWriter::create(&path, &source_schema(), options(Layout::Product)).unwrap();
        put(&mut writer, batch(rows)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before, "while it is written");
        writer
    };
    drop(started(0..1_000));
    // Row 5 draws nowhere, so every level is empty.
    assert!(started(5..6).finish().is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}
