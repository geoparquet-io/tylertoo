//! Row groups skipped by their covering, against each row's own box.

use std::sync::Arc;

use arrow_array::{Array, ArrayRef, BinaryArray, Float64Array, RecordBatch, StructArray};
use arrow_buffer::NullBuffer;
use arrow_cast::cast;
use arrow_schema::{DataType, Field, Fields};
use proptest::prelude::*;
use tylertoo_io::test_support::{ArrowWriter, KeyValue, WriterProperties};

use crate::overview::convert::BboxQuery;
use crate::resolved_schema::ResolvedSchema;

/// West, south, east and north; west of a box that crosses the antimeridian
/// is past its east.
type Box4 = [f64; 4];

#[derive(Debug, Clone, Copy)]
enum Row {
    /// A geometry and its covering.
    Covered(Box4),
    /// A geometry without one.
    Bare(Box4),
    /// Neither.
    Empty,
}

fn covering(boxes: &[Option<Box4>], float: &DataType) -> ArrayRef {
    let leaf = |i: usize| {
        let values: ArrayRef = Arc::new(Float64Array::from_iter(
            boxes.iter().map(|b| b.map(|b| b[i])),
        ));
        cast(&values, float).unwrap()
    };
    let names = ["xmin", "ymin", "xmax", "ymax"];
    let fields: Fields = names
        .map(|n| Field::new(n, float.clone(), true))
        .to_vec()
        .into();
    let nulls = NullBuffer::from_iter(boxes.iter().map(Option::is_some));
    Arc::new(StructArray::new(
        fields,
        (0..4).map(leaf).collect(),
        Some(nulls),
    ))
}

/// The row groups kept for `query`, of a file with one for each of `groups`.
/// `bbox` is the covering; `BBOX` and `other.bbox` are other data.
fn kept(
    groups: &[Vec<Row>],
    (float, types): (&DataType, &[&str]),
    decoys_first: bool,
    query: &Box4,
) -> Vec<usize> {
    let rows: Vec<Row> = groups.concat();
    let geometry = BinaryArray::from_iter(rows.iter().map(|r| match r {
        Row::Empty => None,
        _ => Some(b"wkb"),
    }));
    let boxes = |r: &Row| match r {
        Row::Covered(b) => Some(*b),
        _ => None,
    };
    let elsewhere = vec![Some([1.0, 1.0, 2.0, 2.0]); rows.len()];
    let inner = covering(&elsewhere, &DataType::Float64);
    let field = Arc::new(Field::new("bbox", inner.data_type().clone(), true));
    let mut columns: Vec<(&str, ArrayRef)> = vec![(
        "bbox",
        covering(&rows.iter().map(boxes).collect::<Vec<_>>(), float),
    )];
    let decoys: [(&str, ArrayRef); 2] = [
        ("BBOX", inner.clone()),
        ("other", Arc::new(StructArray::from(vec![(field, inner)]))),
    ];
    columns.splice(if decoys_first { 0..0 } else { 1..1 }, decoys);
    columns.push(("geometry", Arc::new(geometry)));
    let batch = RecordBatch::try_from_iter_with_nullable(
        columns.into_iter().map(|(name, a)| (name, a, true)),
    )
    .unwrap();

    let at = |leaf: &str| serde_json::json!(["bbox", leaf]);
    let geo = serde_json::json!({
        "version": "1.1.0",
        "primary_column": "geometry",
        "columns": {"geometry": {
            "encoding": "WKB",
            "geometry_types": types,
            "covering": {"bbox": {
                "xmin": at("xmin"), "ymin": at("ymin"), "xmax": at("xmax"), "ymax": at("ymax"),
            }},
        }},
    });
    let props = WriterProperties::builder()
        .set_key_value_metadata(Some(vec![KeyValue::new("geo".into(), geo.to_string())]))
        .build();
    let file = tempfile::tempfile().unwrap();
    let out = file.try_clone().unwrap();
    let mut writer = ArrowWriter::try_new(out, batch.schema(), Some(props)).unwrap();
    let mut from = 0;
    for group in groups {
        writer.write(&batch.slice(from, group.len())).unwrap();
        writer.flush().unwrap();
        from += group.len();
    }
    writer.close().unwrap();
    let metadata = tylertoo_io::read_parquet_metadata(&file).unwrap();
    let resolved = ResolvedSchema::from_metadata(&metadata).unwrap();
    resolved.select_row_groups(BboxQuery::new(query).boxes())
}

/// Whether two boxes meet; `b` does not cross.
fn meet(a: &Box4, b: &Box4) -> bool {
    let lobes = if a[0] <= a[2] {
        vec![(a[0], a[2])]
    } else {
        vec![(a[0], 180.0), (-180.0, a[2])]
    };
    a[1] <= b[3] && a[3] >= b[1] && lobes.iter().any(|l| l.0 <= b[2] && l.1 >= b[0])
}

/// Decimals, most of which an `f32` rounds.
fn degrees(low: i32, high: i32) -> impl Strategy<Value = f64> {
    (low * 10..=high * 10).prop_map(|v| f64::from(v) / 10.0)
}

fn ordinary() -> impl Strategy<Value = Box4> {
    let size = || prop_oneof![3 => degrees(0, 3), 1 => degrees(0, 60)];
    let west = prop_oneof![
        4 => degrees(-180, 180),
        1 => degrees(-180, -179),
        1 => degrees(178, 180),
    ];
    (west, degrees(-80, 80), size(), size())
        .prop_map(|(x, y, w, h)| [x, y, (x + w).min(180.0), (y + h).min(80.0)])
}

/// A box over the antimeridian and at most three quarters of the world.
fn crossing() -> impl Strategy<Value = Box4> {
    let reach = || prop_oneof![3 => degrees(0, 5), 1 => degrees(0, 135)];
    (reach(), degrees(-80, 80), reach(), degrees(0, 10))
        .prop_map(|(w, y, e, h)| [180.0 - w, y, e - 180.0, (y + h).min(80.0)])
}

fn groups() -> impl Strategy<Value = Vec<Vec<Row>>> {
    let covered = |b: BoxedStrategy<Box4>| b.prop_map(Row::Covered).boxed();
    let plain = prop::collection::vec(covered(ordinary().boxed()), 1..5);
    let mixed = prop::collection::vec(
        prop_oneof![
            5 => covered(ordinary().boxed()),
            4 => covered(crossing().boxed()),
            1 => ordinary().prop_map(Row::Bare),
            1 => Just(Row::Empty),
        ],
        1..5,
    );
    prop::collection::vec(prop_oneof![plain, mixed], 1..5)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    /// No row group with a row in the box is skipped, whichever of its rows
    /// cross the antimeridian or have no covering, whatever other columns are
    /// named like the covering, and however an `f32` rounds it. One of
    /// ordinary rows is still skipped when the box around them all misses.
    #[test]
    fn a_skipped_row_group_has_no_row_in_the_box(
        groups in groups(),
        f32 in any::<bool>(),
        decoys_first in any::<bool>(),
        query in ordinary(),
        edge in prop::option::of((any::<prop::sample::Index>(), 0..3)),
    ) {
        let rows: Vec<Row> = groups.concat();
        let mut query = query;
        // A box that only touches one of the rows.
        if let Some((row, side)) = edge {
            if let Row::Covered(b) | Row::Bare(b) = rows[row.index(rows.len())] {
                let (x, far) = match side {
                    0 => (b[0], (b[0] - 5.0).max(-180.0)),
                    1 => (b[2], (b[2] + 5.0).min(180.0)),
                    _ => (180.0, 180.0),
                };
                query = [x.min(far), b[1], x.max(far), b[3]];
            }
        }
        let float = if f32 { DataType::Float32 } else { DataType::Float64 };
        let kept = kept(&groups, (&float, &[]), decoys_first, &query);
        for (i, group) in groups.iter().enumerate() {
            let wanted = group.iter().any(|r| match r {
                Row::Covered(b) | Row::Bare(b) => meet(b, &query),
                Row::Empty => false,
            });
            prop_assert!(!wanted || kept.contains(&i), "group {} skipped", i);

            let hull = group.iter().try_fold([180.0f64, 90.0, -180.0, -90.0], |h, r| match r {
                Row::Covered(b) if b[0] <= b[2] => {
                    Some([h[0].min(b[0]), h[1].min(b[1]), h[2].max(b[2]), h[3].max(b[3])])
                }
                _ => None,
            });
            if let Some(hull) = hull.filter(|h| h[2] - h[0] <= 90.0 && !f32) {
                // A box at the edge of the world also reaches the other edge.
                let turns = [-360.0, 0.0, 360.0];
                let near = turns.iter().any(|t| {
                    hull[0] + t <= query[2] + 1e-6 && hull[2] + t >= query[0] - 1e-6
                });
                let near = near && hull[1] <= query[3] + 1e-6 && hull[3] >= query[1] - 1e-6;
                prop_assert!(near || !kept.contains(&i), "group {} read", i);
            }
        }
    }
}

/// A row over more than three quarters of the world, beside one within it.
#[test]
fn a_row_across_most_of_the_world_keeps_its_group() {
    let rows = [[30.0, 0.0, -30.0, 1.0], [0.0, 0.0, 5.0, 1.0]].map(Row::Covered);
    let query = [100.0, 0.0, 101.0, 1.0];
    let kept = kept(&[rows.to_vec()], (&DataType::Float64, &[]), false, &query);
    assert_eq!(kept, [0]);
}

/// Points cannot cross, so a wide group of them is still skipped; what may be
/// lines or polygons is read.
#[test]
fn a_wide_group_of_points_is_skipped() {
    let rows = [-100.0, 60.0].map(|x| Row::Covered([x, 0.0, x, 0.0]));
    let kept = |types: &[&str]| {
        let query = [70.0, -1.0, 80.0, 1.0];
        kept(&[rows.to_vec()], (&DataType::Float64, types), false, &query)
    };
    for types in [&["Point"][..], &["Point", "Point Z"]] {
        assert!(kept(types).is_empty(), "{types:?}");
    }
    for types in [&[][..], &["Point", "MultiPoint"], &["Polygon"]] {
        assert_eq!(kept(types), [0], "{types:?}");
    }
}
