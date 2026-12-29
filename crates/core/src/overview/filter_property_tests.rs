//! `--filter` against a plain evaluator, on files with any row groups.

use std::cmp::Ordering;
use std::sync::Arc;

use arrow_array::{
    Array, ArrayRef, BooleanArray, Float32Array, Float64Array, Int16Array, Int32Array, Int64Array,
    Int8Array, RecordBatch, StringArray, StructArray, TimestampMicrosecondArray,
    TimestampMillisecondArray, TimestampNanosecondArray, TimestampSecondArray, UInt16Array,
    UInt32Array, UInt64Array, UInt8Array,
};
use arrow_schema::{Field, Schema};
use proptest::prelude::*;
use tylertoo_io::test_support::{ArrowWriter, EnabledStatistics, WriterProperties};

use super::filter::{parse_filter, BoundFilter};

/// A value of a column, or the value a literal means.
#[derive(Debug, Clone, PartialEq)]
enum Value {
    Int(i128),
    Float(f64),
    Text(String),
    Bool(bool),
}

/// The order of an integer and a float by value, `None` for a NaN.
fn int_and_float(int: i128, float: f64) -> Option<Ordering> {
    if float.is_nan() {
        None
    } else if float.abs() < 2f64.powi(53) && float.fract() != 0.0 {
        let below = float.floor() as i128;
        Some(if int <= below {
            Ordering::Less
        } else {
            Ordering::Greater
        })
    } else if float.abs() > 1e30 {
        Some(if float > 0.0 {
            Ordering::Less
        } else {
            Ordering::Greater
        })
    } else {
        Some(int.cmp(&(float as i128)))
    }
}

fn order(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Int(a), Value::Int(b)) => Some(a.cmp(b)),
        (Value::Int(a), Value::Float(b)) => int_and_float(*a, *b),
        (Value::Float(a), Value::Int(b)) => int_and_float(*b, *a).map(Ordering::reverse),
        (Value::Float(a), Value::Float(b)) => a.partial_cmp(b),
        (Value::Text(a), Value::Text(b)) => Some(a.as_bytes().cmp(b.as_bytes())),
        (Value::Bool(a), Value::Bool(b)) => Some(a.cmp(b)),
        _ => panic!("{a:?} against {b:?}"),
    }
}

/// A literal: its text and what it means.
type Lit = (String, Value);

#[derive(Debug, Clone)]
enum Test {
    Compare(&'static str, Lit),
    In(bool, Vec<Lit>),
    Null(bool),
    Prefix(bool, String),
    Not(Box<Test>),
    And(Box<Test>, Box<Test>),
    Or(Box<Test>, Box<Test>),
}

impl Test {
    fn text(&self) -> String {
        match self {
            Test::Compare(op, lit) => format!("v {op} {}", lit.0),
            Test::In(negated, lits) => {
                let lits: Vec<_> = lits.iter().map(|l| l.0.as_str()).collect();
                format!(
                    "v {} ({})",
                    if *negated { "NOT IN" } else { "IN" },
                    lits.join(", ")
                )
            }
            Test::Null(negated) => format!("v IS {}NULL", if *negated { "NOT " } else { "" }),
            Test::Prefix(negated, prefix) => {
                format!("v {}LIKE '{prefix}%'", if *negated { "NOT " } else { "" })
            }
            Test::Not(a) => format!("NOT ({})", a.text()),
            Test::And(a, b) => format!("({}) AND ({})", a.text(), b.text()),
            Test::Or(a, b) => format!("({}) OR ({})", a.text(), b.text()),
        }
    }

    /// SQL's three-valued answer for one row; `None` is UNKNOWN.
    fn answer(&self, row: &Option<Value>) -> Option<bool> {
        let not = |negated: bool, answer: Option<bool>| answer.map(|a| a != negated);
        match self {
            Test::Compare(op, lit) => {
                let ord = order(row.as_ref()?, &lit.1)?;
                Some(match *op {
                    "=" => ord.is_eq(),
                    "!=" => ord.is_ne(),
                    "<" => ord.is_lt(),
                    "<=" => ord.is_le(),
                    ">" => ord.is_gt(),
                    ">=" => ord.is_ge(),
                    _ => unreachable!(),
                })
            }
            Test::In(negated, lits) => {
                let row = row.as_ref()?;
                let orders: Option<Vec<_>> = lits.iter().map(|l| order(row, &l.1)).collect();
                not(*negated, Some(orders?.contains(&Ordering::Equal)))
            }
            Test::Null(negated) => not(*negated, Some(row.is_none())),
            Test::Prefix(negated, prefix) => match row.as_ref()? {
                Value::Text(row) => not(*negated, Some(row.starts_with(prefix))),
                other => panic!("LIKE on {other:?}"),
            },
            Test::Not(a) => not(true, a.answer(row)),
            Test::And(a, b) => match (a.answer(row), b.answer(row)) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            },
            Test::Or(a, b) => match (a.answer(row), b.answer(row)) {
                (Some(true), _) | (_, Some(true)) => Some(true),
                (Some(false), Some(false)) => Some(false),
                _ => None,
            },
        }
    }
}

const KINDS: [&str; 16] = [
    "i8", "i16", "i32", "i64", "u8", "u16", "u32", "u64", "f32", "f64", "text", "bool", "s", "ms",
    "us", "ns",
];

/// Instants as a literal spells them, and in nanoseconds since 1970.
const INSTANTS: [(&str, i128); 6] = [
    ("1969-12-31T23:59:59.5Z", -500_000_000),
    ("1970-01-01", 0),
    ("1970-01-01T00:00:00.001Z", 1_000_000),
    ("1970-01-01T00:00:00.000001Z", 1_000),
    ("1970-01-01T00:00:01.000000001Z", 1_000_000_001),
    ("2024-01-01", 1_704_067_200_000_000_000),
];

const TEXTS: [&str; 9] = [
    "",
    "a",
    "ab",
    "abc",
    "b",
    "Z",
    "zz",
    "\u{e9}",
    "a\u{10ffff}",
];

/// The edges of each width, and of what a float holds.
const EDGES: [i128; 11] = [
    0,
    1 << 7,
    1 << 8,
    1 << 15,
    1 << 16,
    1 << 31,
    1 << 32,
    1 << 53,
    1 << 60,
    1 << 63,
    1 << 64,
];

/// Integers mostly beside `edge`, which a case's rows and literals share.
fn integer(edge: i128) -> BoxedStrategy<i128> {
    let near = move |(edge, d, negative)| if negative { d - edge } else { edge + d };
    let any_edge = prop::sample::select(&EDGES[..]);
    prop_oneof![
        5 => (Just(edge), -2i128..=2, prop::bool::weighted(0.2)).prop_map(near),
        2 => (any_edge, -2i128..=2, any::<bool>()).prop_map(near),
        1 => i128::from(i64::MIN)..=i128::from(u64::MAX),
    ]
    .boxed()
}

fn float(edge: i128) -> BoxedStrategy<f64> {
    prop_oneof![
        4 => integer(edge).prop_map(|i| i as f64),
        2 => (-300i32..300).prop_map(|i| f64::from(i) / 4.0),
        1 => prop::sample::select(vec![
            0.0,
            -0.0,
            0.1,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::MAX,
            f64::MIN,
        ]),
    ]
    .boxed()
}

fn units_per_second(kind: &str) -> i128 {
    match kind {
        "s" => 1,
        "ms" => 1_000,
        "us" => 1_000_000,
        _ => 1_000_000_000,
    }
}

/// A value as a column of `kind` stores it: a timestamp in its own unit.
fn stored(kind: &'static str, edge: i128) -> BoxedStrategy<Value> {
    let ints = |low: i128, high: i128| {
        let fit = move |i: i128| {
            if (low..=high).contains(&i) {
                i
            } else {
                i.rem_euclid(128)
            }
        };
        integer(edge).prop_map(move |i| Value::Int(fit(i))).boxed()
    };
    match kind {
        "i8" => ints(i8::MIN.into(), i8::MAX.into()),
        "i16" => ints(i16::MIN.into(), i16::MAX.into()),
        "i32" => ints(i32::MIN.into(), i32::MAX.into()),
        "i64" => ints(i64::MIN.into(), i64::MAX.into()),
        "u8" => ints(0, u8::MAX.into()),
        "u16" => ints(0, u16::MAX.into()),
        "u32" => ints(0, u32::MAX.into()),
        "u64" => ints(0, u64::MAX.into()),
        "f32" => float(edge)
            .prop_map(|f| Value::Float((f as f32).into()))
            .boxed(),
        "f64" => float(edge).prop_map(Value::Float).boxed(),
        "text" => prop::sample::select(&TEXTS[..])
            .prop_map(|t| Value::Text(t.into()))
            .boxed(),
        "bool" => any::<bool>().prop_map(Value::Bool).boxed(),
        _ => (prop::sample::select(&INSTANTS[..]), -1i128..=1)
            .prop_map(move |((_, nanos), d)| {
                let nanos_per_unit = 1_000_000_000 / units_per_second(kind);
                Value::Int(nanos.div_euclid(nanos_per_unit) + d)
            })
            .boxed(),
    }
}

/// What a stored value means: a timestamp in nanoseconds.
fn meaning(kind: &str, value: &Value) -> Value {
    match value {
        Value::Int(v) if matches!(kind, "s" | "ms" | "us" | "ns") => {
            Value::Int(v * (1_000_000_000 / units_per_second(kind)))
        }
        v => v.clone(),
    }
}

fn literal(kind: &'static str, edge: i128) -> BoxedStrategy<Lit> {
    let quoted = |t: &str| format!("'{t}'");
    match kind {
        "text" => prop::sample::select(&TEXTS[..])
            .prop_map(move |t| (quoted(t), Value::Text(t.into())))
            .boxed(),
        "bool" => any::<bool>()
            .prop_map(|b| (b.to_string(), Value::Bool(b)))
            .boxed(),
        "s" | "ms" | "us" | "ns" => prop::sample::select(&INSTANTS[..])
            .prop_map(move |(t, nanos)| (quoted(t), Value::Int(nanos)))
            .boxed(),
        _ => prop_oneof![
            integer(edge).prop_map(|i| (i.to_string(), Value::Int(i))),
            // `{:?}` keeps a point or an exponent.
            float(edge)
                .prop_filter("a literal is finite", |f| f.is_finite())
                .prop_map(|f| (format!("{f:?}"), Value::Float(f))),
        ]
        .boxed(),
    }
}

fn test(kind: &'static str, edge: i128) -> BoxedStrategy<Test> {
    let ops = ["=", "!=", "<", "<=", ">", ">="];
    // Booleans have no order.
    let ops = prop::sample::select(ops[..if kind == "bool" { 2 } else { 6 }].to_vec());
    let compare = (ops, literal(kind, edge)).prop_map(|(op, lit)| Test::Compare(op, lit));
    let within = (
        any::<bool>(),
        prop::collection::vec(literal(kind, edge), 1..4),
    )
        .prop_map(|(negated, lits)| Test::In(negated, lits));
    let mut leaf = prop_oneof![
        5 => compare,
        2 => within,
        1 => any::<bool>().prop_map(Test::Null),
    ]
    .boxed();
    if kind == "text" {
        let prefix = (any::<bool>(), prop::sample::select(&TEXTS[..]))
            .prop_map(|(negated, t)| Test::Prefix(negated, t.into()));
        leaf = prop_oneof![3 => leaf, 1 => prefix].boxed();
    }
    leaf.prop_recursive(2, 6, 2, |inner| {
        let pair = (inner.clone(), inner.clone());
        prop_oneof![
            inner.prop_map(|a| Test::Not(Box::new(a))),
            pair.clone()
                .prop_map(|(a, b)| Test::And(Box::new(a), Box::new(b))),
            pair.prop_map(|(a, b)| Test::Or(Box::new(a), Box::new(b))),
        ]
    })
    .boxed()
}

fn column(kind: &str, rows: &[Option<Value>]) -> ArrayRef {
    let ints = || {
        rows.iter().map(|v| match v {
            Some(Value::Int(v)) => Some(*v),
            _ => None,
        })
    };
    let floats = || {
        rows.iter().map(|v| match v {
            Some(Value::Float(v)) => Some(*v),
            _ => None,
        })
    };
    macro_rules! ints {
        ($array:ty, $native:ty) => {
            Arc::new(<$array>::from_iter(
                ints().map(|v| v.map(|v| <$native>::try_from(v).unwrap())),
            ))
        };
    }
    match kind {
        "i8" => ints!(Int8Array, i8),
        "i16" => ints!(Int16Array, i16),
        "i32" => ints!(Int32Array, i32),
        "i64" => ints!(Int64Array, i64),
        "u8" => ints!(UInt8Array, u8),
        "u16" => ints!(UInt16Array, u16),
        "u32" => ints!(UInt32Array, u32),
        "u64" => ints!(UInt64Array, u64),
        "s" => ints!(TimestampSecondArray, i64),
        "ms" => ints!(TimestampMillisecondArray, i64),
        "us" => ints!(TimestampMicrosecondArray, i64),
        "ns" => ints!(TimestampNanosecondArray, i64),
        "f32" => Arc::new(Float32Array::from_iter(
            floats().map(|v| v.map(|v| v as f32)),
        )),
        "f64" => Arc::new(Float64Array::from_iter(floats())),
        "text" => Arc::new(StringArray::from_iter(rows.iter().map(|v| match v {
            Some(Value::Text(t)) => Some(t.as_str()),
            _ => None,
        }))),
        "bool" => Arc::new(BooleanArray::from_iter(rows.iter().map(|v| match v {
            Some(Value::Bool(b)) => Some(*b),
            _ => None,
        }))),
        _ => unreachable!(),
    }
}

/// The row groups `filter` keeps of `batch`, written in row groups of the
/// lengths in `cuts`.
fn kept(
    filter: &BoundFilter,
    batch: &RecordBatch,
    cuts: &[usize],
    statistics: EnabledStatistics,
) -> Vec<usize> {
    let file = tempfile::tempfile().unwrap();
    let props = WriterProperties::builder()
        .set_statistics_enabled(statistics)
        .build();
    let out = file.try_clone().unwrap();
    let mut writer = ArrowWriter::try_new(out, batch.schema(), Some(props)).unwrap();
    let mut from = 0;
    for &len in cuts {
        writer.write(&batch.slice(from, len)).unwrap();
        writer.flush().unwrap();
        from += len;
    }
    writer.close().unwrap();
    let metadata = tylertoo_io::read_parquet_metadata(&file).unwrap();
    assert_eq!(metadata.num_row_groups(), cuts.len());
    filter.select_row_groups(&metadata)
}

type Case = (&'static str, Vec<Vec<Option<Value>>>, Test, bool);

fn case() -> impl Strategy<Value = Case> {
    let edge = prop::sample::select(&EDGES[..]);
    (prop::sample::select(&KINDS[..]), edge).prop_flat_map(|(kind, edge)| {
        let row = prop::option::weighted(0.85, stored(kind, edge));
        let groups = prop::collection::vec(prop::collection::vec(row, 1..5), 1..6);
        (Just(kind), groups, test(kind, edge), any::<bool>())
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    /// The mask is SQL's answer for each row, and no row group with a match is
    /// skipped, next to columns whose statistics describe something else: a
    /// nested `v` and a `V`.
    #[test]
    fn a_filter_keeps_the_rows_of_a_plain_evaluator(
        (kind, groups, test, decoys_first) in case(),
    ) {
        let rows: Vec<Option<Value>> = groups.iter().flatten().cloned().collect();
        let v = column(kind, &rows);
        let nested = Arc::new(Field::new("v", v.data_type().clone(), true));
        let nulls = arrow_array::new_null_array(v.data_type(), rows.len());
        let decoys: Vec<(&str, ArrayRef)> = vec![
            ("s", Arc::new(StructArray::from(vec![(nested, nulls)]))),
            ("V", Arc::new(Int64Array::from(vec![-7; rows.len()]))),
        ];
        let mut columns = vec![("v", v)];
        columns.splice(if decoys_first { 0..0 } else { 1..1 }, decoys);
        let fields: Vec<Field> = (columns.iter())
            .map(|(name, a)| Field::new(*name, a.data_type().clone(), true))
            .collect();
        let schema = Arc::new(Schema::new(fields));
        let columns = columns.into_iter().map(|(_, a)| a).collect();
        let batch = RecordBatch::try_new(schema.clone(), columns).unwrap();

        let text = test.text();
        let filter = BoundFilter::bind(&parse_filter(&text).unwrap(), &schema, &[]).unwrap();
        let wanted: Vec<Option<bool>> = (rows.iter())
            .map(|v| test.answer(&v.as_ref().map(|v| meaning(kind, v))))
            .collect();
        prop_assert_eq!(filter.eval_mask(&batch, &|c| c), wanted.clone(), "{}", text);

        let cuts: Vec<usize> = groups.iter().map(Vec::len).collect();
        let all: Vec<usize> = (0..cuts.len()).collect();
        prop_assert_eq!(kept(&filter, &batch, &cuts, EnabledStatistics::None), all);
        let kept = kept(&filter, &batch, &cuts, EnabledStatistics::Chunk);
        let mut from = 0;
        for (group, &len) in cuts.iter().enumerate() {
            let matches = wanted[from..from + len].contains(&Some(true));
            prop_assert!(!matches || kept.contains(&group), "{} skips group {}", text, group);
            from += len;
        }
    }
}

/// Unsigned statistics still skip a row group that cannot match.
#[test]
fn a_filter_skips_row_groups_of_large_unsigned_values() {
    let rows: Vec<u64> = vec![1, 1 << 63, (1 << 63) + 1, u64::MAX];
    let v: ArrayRef = Arc::new(UInt64Array::from(rows));
    let batch = RecordBatch::try_from_iter([("v", v)]).unwrap();
    for (text, wanted) in [
        ("v >= 9223372036854775809", vec![2, 3]),
        ("v = 18446744073709551615", vec![3]),
        ("v < 9223372036854775808", vec![0]),
        ("v > 9223372036854775807.0", vec![2, 3]),
    ] {
        let expr = parse_filter(text).unwrap();
        let filter = BoundFilter::bind(&expr, &batch.schema(), &[]).unwrap();
        let kept = kept(&filter, &batch, &[1; 4], EnabledStatistics::Chunk);
        assert_eq!(kept, wanted, "{text}");
    }
}
