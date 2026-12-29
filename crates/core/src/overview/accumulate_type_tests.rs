//! The type and range of an `--accumulate-attribute` column (#974).

use std::path::Path;

use arrow_array::cast::AsArray;
use arrow_array::types::{Int64Type, UInt64Type};
use arrow_array::{Array, ArrayRef, Int64Array, UInt64Array};
use arrow_cast::cast;
use arrow_schema::{DataType, Field};
use geo::{Geometry, Point};
use proptest::prelude::*;

use super::cluster::{AccumulateOp, AccumulateSpec, ClusterTable};
use super::convert::{
    convert_to_overviews, write_convert_plan, ConvertError, ConvertOptions, LevelPlan,
};
use super::levels_support::Levels;
use super::number::Number;
use super::plan_state::ConvertPlan;
use crate::error::{Classify, ErrorKind};

/// Points close enough to be one cluster at every zoom of [`options`] but the
/// finest, which draws each.
fn write(path: &Path, columns: Vec<(&str, ArrayRef)>) {
    let points: Vec<_> = (0..columns[0].1.len())
        .map(|i| {
            let d = i as f64 * 1e-4;
            Some(Geometry::Point(Point::new(10.0 + d, 50.0 + d)))
        })
        .collect();
    let columns = columns
        .into_iter()
        .map(|(name, a)| (Field::new(name, a.data_type().clone(), true), a))
        .collect();
    super::testutil::write_input_columns(path, &points, true, columns);
}

fn options(specs: &[(&str, AccumulateOp)]) -> ConvertOptions {
    ConvertOptions {
        levels: LevelPlan::ZoomRange {
            min_zoom: 0,
            max_zoom: 5,
        },
        cluster: true,
        accumulate: specs
            .iter()
            .map(|&(column, op)| AccumulateSpec::new(column, op))
            .collect(),
        ..Default::default()
    }
}

/// `values` as a column of type `kind`.
fn column(kind: &DataType, values: &[Option<i64>]) -> ArrayRef {
    let wide: ArrayRef = std::sync::Arc::new(Int64Array::from(values.to_vec()));
    let narrow = cast(&wide, kind).unwrap();
    assert_eq!(
        narrow.null_count(),
        wide.null_count(),
        "a value left {kind}"
    );
    narrow
}

/// `name` at each level, coarse to fine: its type and values.
fn published(path: &Path, name: &str) -> Vec<(DataType, Vec<Option<i128>>)> {
    let levels = Levels::open(path).unwrap();
    (0..levels.num_levels())
        .map(|level| {
            let (mut kind, mut values) = (DataType::Null, Vec::new());
            for batch in levels.read_level(level, None).unwrap() {
                let batch = batch.unwrap();
                let a = batch.column_by_name(name).unwrap();
                kind = a.data_type().clone();
                values.extend(if kind == DataType::UInt64 {
                    let a = a.as_primitive::<UInt64Type>();
                    a.iter().map(|v| v.map(i128::from)).collect::<Vec<_>>()
                } else {
                    let a = cast(a, &DataType::Int64).unwrap();
                    let a = a.as_primitive::<Int64Type>();
                    a.iter().map(|v| v.map(i128::from)).collect()
                });
            }
            (kind, values)
        })
        .collect()
}

fn summed(kind: &DataType) -> DataType {
    if kind.is_unsigned_integer() {
        DataType::UInt64
    } else {
        DataType::Int64
    }
}

/// The table of #974: four rows, each column summing past its own type.
#[test]
fn a_sum_past_the_column_type_is_written_whole() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let cases = [
        ("n8", DataType::Int8, 100_i64),
        ("m8", DataType::Int8, -100),
        ("u8", DataType::UInt8, 200),
        ("n16", DataType::Int16, 20_000),
        ("u16", DataType::UInt16, 60_000),
        ("n32", DataType::Int32, 1_000_000_000),
        ("u32", DataType::UInt32, 4_000_000_000),
        ("n64", DataType::Int64, 1_000_000_000),
        ("u64", DataType::UInt64, 1_000_000_000),
    ];
    write(
        &path("in"),
        cases
            .iter()
            .map(|(name, kind, v)| (*name, column(kind, &[Some(*v); 4])))
            .collect(),
    );
    let specs: Vec<_> = cases.iter().map(|c| (c.0, AccumulateOp::Sum)).collect();
    convert_to_overviews(path("in"), path("out"), &options(&specs)).unwrap();
    for (name, kind, v) in &cases {
        let levels = published(&path("out"), name);
        let (finest, coarse) = levels.split_last().unwrap();
        for (found, values) in coarse {
            assert_eq!(*found, summed(kind), "{name}");
            assert_eq!(values, &[Some(i128::from(*v) * 4)], "{name}");
        }
        assert_eq!(finest.0, summed(kind), "{name}");
        assert_eq!(finest.1, [Some(i128::from(*v)); 4], "{name}");
    }

    // The source column is as it was.
    let file = std::fs::File::open(path("out")).unwrap();
    let file = tylertoo_io::open_parquet(file).unwrap();
    for (name, kind, _) in cases {
        let field = file.schema().field_with_name(name).unwrap();
        assert_eq!(*field.data_type(), kind, "{name}");
    }
}

/// Of several specs on a column the last is written, so it sets the type.
#[test]
fn the_last_spec_on_a_column_sets_its_type() {
    use AccumulateOp::{Mean, Sum};
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let values = column(&DataType::Int8, &[Some(100); 4]);
    write(&path("in"), vec![("n", values)]);
    for (specs, kind, value) in [
        ([("n", Sum), ("n", Mean)], DataType::Int8, 100),
        ([("n", Mean), ("n", Sum)], DataType::Int64, 400),
    ] {
        convert_to_overviews(path("in"), path("out"), &options(&specs)).unwrap();
        let levels = published(&path("out"), "n");
        assert_eq!(levels[0], (kind.clone(), vec![Some(value)]));
        assert!(levels.iter().all(|(found, _)| *found == kind));
    }
}

/// 64 bits are the most a sum has: past them, by as little as one, the run is
/// refused, before it saves a plan or writes a level.
#[test]
fn a_sum_past_64_bits_is_refused() {
    use AccumulateOp::{Max, Mean, Min, Sum};
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let signed = |v: [i64; 3]| -> ArrayRef { std::sync::Arc::new(Int64Array::from(v.to_vec())) };
    let unsigned: ArrayRef = std::sync::Arc::new(UInt64Array::from(vec![u64::MAX, 1, 0]));
    write(
        &path("in"),
        vec![
            ("high", signed([i64::MAX, 1, 0])),
            ("low", signed([i64::MIN, -1, 0])),
            ("unsigned", unsigned),
            // Renamed in the file; the error names the input's column.
            ("level", signed([i64::MAX; 3])),
        ],
    );
    for name in ["high", "low", "unsigned", "level"] {
        let refused = |err: ConvertError| {
            assert_eq!(err.kind(), ErrorKind::Input, "{err}");
            assert!(
                matches!(&err, ConvertError::AccumulateSumOverflow { name: n, .. } if n == name),
                "{err:?}"
            );
        };
        let sum = options(&[(name, Sum)]);
        refused(convert_to_overviews(path("in"), path("out"), &sum).unwrap_err());
        let save = ConvertOptions {
            save_plan: Some(path("plan")),
            ..sum
        };
        refused(write_convert_plan(path("in"), &save).unwrap_err());
        assert!(!path("plan").exists(), "{name}");

        // These stay in the type, and the last of two on a column is written.
        for specs in [
            vec![(name, Max)],
            vec![(name, Min)],
            vec![(name, Mean)],
            vec![(name, Sum), (name, Mean)],
        ] {
            convert_to_overviews(path("in"), path("out"), &options(&specs)).unwrap();
        }
    }
    let extreme = |name: &str| published(&path("out"), name)[0].1.clone();
    let all = options(&[("high", Max), ("low", Min), ("unsigned", Max)]);
    convert_to_overviews(path("in"), path("out"), &all).unwrap();
    assert_eq!(extreme("high"), [Some(i128::from(i64::MAX))]);
    assert_eq!(extreme("low"), [Some(i128::from(i64::MIN))]);
    assert_eq!(extreme("unsigned"), [Some(i128::from(u64::MAX))]);
}

/// Values are read by row and summed by feature: a row without a geometry
/// leaves the two apart (#980).
#[test]
fn a_skipped_row_does_not_shift_the_sums() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let at = |d: f64| Some(Geometry::Point(Point::new(10.0 + d, 50.0 + d)));
    let points = [at(0.0), None, at(1e-4), at(2e-4)];
    let values = column(&DataType::Int64, &[1, 10, 100, 1000].map(Some));
    let field = Field::new("n", DataType::Int64, true);
    super::testutil::write_input_columns(&path("in"), &points, true, vec![(field, values)]);
    let sum = options(&[("n", AccumulateOp::Sum)]);
    convert_to_overviews(path("in"), path("out"), &sum).unwrap();
    assert_eq!(published(&path("out"), "n")[0].1, [Some(1101)]);
}

/// A plan may hold a sum that no check has seen.
#[test]
fn a_plan_with_a_sum_past_64_bits_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let values = column(&DataType::Int64, &[Some(1); 3]);
    write(&path("in"), vec![("n", values)]);
    let sum = options(&[("n", AccumulateOp::Sum)]);
    let save = ConvertOptions {
        save_plan: Some(path("plan")),
        ..sum.clone()
    };
    write_convert_plan(path("in"), &save).unwrap();
    let mut plan = ConvertPlan::load(&path("plan")).unwrap();
    for table in plan.cluster_tables.iter_mut().flatten() {
        let mut past = ClusterTable::default();
        for (row, e) in table.iter() {
            past.push(
                row,
                e.point_count,
                [Some(Number::Float(i64::MAX as f64))],
                e.categories,
            );
        }
        *table = past;
    }
    plan.save(&path("plan")).unwrap();
    let replay = ConvertOptions {
        plan: Some(path("plan")),
        ..sum
    };
    let err = convert_to_overviews(path("in"), path("out"), &replay).unwrap_err();
    assert!(
        matches!(&err, ConvertError::AccumulateSumOverflow { name, .. } if name == "n"),
        "{err:?}"
    );
}

/// An integer type, and nullable values of it: over all its range, or of 64
/// bits over a part whose sums mostly fit.
fn integers() -> impl Strategy<Value = (DataType, Vec<Option<i128>>)> {
    prop_oneof![
        Just((DataType::Int8, i128::from(i8::MIN), i128::from(i8::MAX))),
        Just((DataType::UInt8, 0, u8::MAX.into())),
        Just((DataType::Int16, i16::MIN.into(), i16::MAX.into())),
        Just((DataType::UInt16, 0, u16::MAX.into())),
        Just((DataType::Int32, i32::MIN.into(), i32::MAX.into())),
        Just((DataType::UInt32, 0, u32::MAX.into())),
        Just((DataType::Int64, -(1 << 58), 1 << 58)),
        Just((DataType::UInt64, 0, 1 << 59)),
        Just((DataType::Int64, i64::MIN.into(), i64::MAX.into())),
        Just((DataType::UInt64, 0, u64::MAX.into())),
    ]
    .prop_flat_map(|(kind, low, high)| {
        let value = prop_oneof![
            1 => Just(None),
            4 => (low..=high).prop_map(Some),
            2 => Just(Some(high)),
        ];
        (Just(kind), prop::collection::vec(value, 2..40))
    })
}

/// [`column`] of values past an `i64`.
fn wide_column(kind: &DataType, values: &[Option<i128>]) -> ArrayRef {
    if *kind == DataType::UInt64 {
        let values = values.iter().map(|v| v.map(|v| u64::try_from(v).unwrap()));
        return std::sync::Arc::new(UInt64Array::from_iter(values));
    }
    let narrow = |v: Option<i128>| v.map(|v| i64::try_from(v).unwrap());
    column(
        kind,
        &values.iter().copied().map(narrow).collect::<Vec<_>>(),
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    /// Any integer column: each level's value is the exact aggregate of the
    /// source values, in one type at every level, directly and through a plan.
    /// A sum that leaves the type is refused. A mean is an `f64`.
    #[test]
    fn integer_aggregates_are_exact_at_every_level(
        (kind, source) in integers(),
        through_plan in any::<bool>(),
    ) {
        use AccumulateOp::{Max, Mean, Min, Sum};
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let some: Vec<i128> = source.iter().flatten().copied().collect();
        let total: i128 = some.iter().sum();
        let aggregate = |op| (!some.is_empty()).then(|| match op {
            Sum => total,
            Max => *some.iter().max().unwrap(),
            Min => *some.iter().min().unwrap(),
            _ => unreachable!("a mean is compared on its own"),
        });
        let mut ops = vec![("sum", Sum), ("max", Max), ("min", Min), ("mean", Mean)];
        let columns = ops.iter().map(|(name, _)| (*name, wide_column(&kind, &source)));
        write(&path("in"), columns.collect());
        let convert = |ops: &[_]| {
            let mut options = options(ops);
            if through_plan {
                options.save_plan = Some(path("plan"));
                write_convert_plan(path("in"), &options)?;
                (options.plan, options.save_plan) = (options.save_plan, None);
            }
            convert_to_overviews(path("in"), path("out"), &options).map(drop)
        };
        let fits = match summed(&kind) {
            DataType::Int64 => i64::try_from(total).is_ok(),
            _ => u64::try_from(total).is_ok(),
        };
        if !fits {
            let err = convert(&ops).unwrap_err();
            prop_assert!(matches!(err, ConvertError::AccumulateSumOverflow { .. }), "{err}");
            ops.remove(0);
        }
        convert(&ops).unwrap();

        let counts = published(&path("out"), "point_count");
        prop_assert_eq!(&counts[0].1, &[Some(source.len() as i128)], "one cluster");
        for (name, op) in ops {
            let expected = if op == Sum { summed(&kind) } else { kind.clone() };
            let levels = published(&path("out"), name);
            let (finest, coarse) = levels.split_last().unwrap();
            for (found, drawn) in coarse {
                prop_assert_eq!(found, &expected, "{}", name);
                if op != Mean {
                    prop_assert_eq!(drawn, &[aggregate(op)], "{}", name);
                    continue;
                }
                prop_assert_eq!(drawn.len(), 1);
                prop_assert_eq!(drawn[0].is_some(), !some.is_empty());
                if let Some(mean) = drawn[0] {
                    // Half a unit, and what each of the additions rounds off.
                    let n = some.len() as i128;
                    let size: i128 = some.iter().map(|v| v.abs()).sum();
                    let off = (mean * n - total).abs();
                    prop_assert!(off * 2 <= n + 2 * n * (size >> 52), "{mean}, {total}/{n}");
                }
            }
            prop_assert_eq!(&finest.0, &expected, "{}", name);
            let (mut drawn, mut source) = (finest.1.clone(), source.clone());
            drawn.sort();
            source.sort();
            prop_assert_eq!(drawn, source, "{}", name);
        }
    }
}
