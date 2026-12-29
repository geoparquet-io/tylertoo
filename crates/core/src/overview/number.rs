//! A numeric column's value, whose integers stay exact past 2^53.

use std::cmp::Ordering;

/// One value of a numeric column. An `Option` of it is no larger than an
/// `Option<f64>`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Number {
    /// A float, never NaN.
    Float(f64),
    /// An integer of up to 64 signed bits.
    Int(i64),
    /// An unsigned integer.
    UInt(u64),
}

const _: () = assert!(size_of::<Option<Number>>() == size_of::<Option<f64>>());

impl Number {
    /// `value`, as the nearest float if it is past 64 bits.
    pub(crate) fn from_int(value: i128) -> Self {
        i64::try_from(value)
            .map(Self::Int)
            .or_else(|_| u64::try_from(value).map(Self::UInt))
            .unwrap_or(Self::Float(value as f64))
    }

    /// The nearest `f64`.
    pub fn as_f64(self) -> f64 {
        match self {
            Self::Float(v) => v,
            Self::Int(v) => v as f64,
            Self::UInt(v) => v as f64,
        }
    }

    /// The value of an integer variant.
    pub(crate) fn int(self) -> Option<i128> {
        match self {
            Self::Float(_) => None,
            Self::Int(v) => Some(v.into()),
            Self::UInt(v) => Some(v.into()),
        }
    }

    /// Order by value, without rounding. `-0.0` and `0.0` tie.
    pub(crate) fn compare(self, other: Self) -> Ordering {
        match (self.int(), other.int()) {
            (Some(a), Some(b)) => a.cmp(&b),
            (Some(a), None) => compare_int(a, other.as_f64()),
            (None, Some(b)) => compare_int(b, self.as_f64()).reverse(),
            (None, None) => (self.as_f64().partial_cmp(&other.as_f64())).unwrap_or(Ordering::Equal),
        }
    }
}

/// Whether the nearest `f64` to `value` is `value`.
pub(crate) fn is_exact(value: i128) -> bool {
    compare_int(value, value as f64).is_eq()
}

/// Order an integer against a float that is not NaN, without rounding.
pub(crate) fn compare_int(int: i128, float: f64) -> Ordering {
    if float >= i128::MAX as f64 {
        return Ordering::Less;
    }
    let floor = float.floor();
    int.cmp(&(floor as i128)).then(if floor < float {
        Ordering::Less
    } else {
        Ordering::Equal
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow_array::cast::AsArray;
    use arrow_array::types::{Int64Type, UInt64Type};
    use arrow_array::{ArrayRef, Int64Array, UInt64Array};
    use arrow_schema::Field;
    use geo::{Geometry, Point};
    use proptest::prelude::*;

    use super::super::assign::{AssignConfig, SortDirection};
    use super::super::convert::{convert_to_overviews, rank_keys, ConvertOptions, LevelPlan};
    use super::super::levels_support::Levels;
    use super::super::testutil::write_input_columns;
    use super::*;

    /// Values close together where an `f64` rounds, and anywhere.
    fn int() -> impl Strategy<Value = i64> {
        let edges = vec![0, 1 << 53, 1 << 60, i64::MAX - 3, -(1 << 53), i64::MIN + 3];
        let near = (prop::sample::select(edges), -3i64..=3).prop_map(|(edge, d)| edge + d);
        prop_oneof![4 => near, 1 => any::<i64>()]
    }

    fn number() -> impl Strategy<Value = Number> {
        prop_oneof![
            int().prop_map(Number::Int),
            int().prop_map(|v| Number::UInt(v.cast_unsigned())),
            int().prop_map(|v| Number::Float(v as f64)),
            (-40i32..40).prop_map(|v| Number::Float(f64::from(v) / 4.0)),
            Just(Number::Float(f64::INFINITY)),
            Just(Number::Float(-f64::MAX)),
        ]
    }

    /// Four times the value, which is an integer for all of [`number`] but the
    /// two past an `i128`.
    fn quadruple(number: Number) -> i128 {
        match number {
            Number::Float(v) if v.abs() > 1e30 => v as i128,
            Number::Float(v) => (v * 4.0) as i128,
            Number::Int(v) => i128::from(v) * 4,
            Number::UInt(v) => i128::from(v) * 4,
        }
    }

    proptest! {
        #[test]
        fn numbers_order_by_value(a in number(), b in number()) {
            prop_assert_eq!(a.compare(b), quadruple(a).cmp(&quadruple(b)));
        }

        /// Ranks order and tie as the values do; a missing or an infinite one
        /// has none; and values a float holds are their own ranks.
        #[test]
        fn sort_key_ranks_order_as_the_values(
            keys in prop::collection::vec(prop::option::of(number()), 0..20),
        ) {
            let ranks = rank_keys(keys.clone());
            let known = |k: &Option<Number>| k.filter(|&k| k != Number::Float(f64::INFINITY));
            let keys: Vec<Option<i128>> = keys.iter().map(known).map(|k| k.map(quadruple)).collect();
            prop_assert_eq!(ranks.len(), keys.len());
            for (i, a) in keys.iter().enumerate() {
                prop_assert_eq!(ranks[i].is_some(), a.is_some());
                for (j, b) in keys.iter().enumerate() {
                    if let (Some(a), Some(b)) = (a, b) {
                        prop_assert_eq!(ranks[i].partial_cmp(&ranks[j]), Some(a.cmp(b)));
                    }
                }
            }
            if keys.iter().flatten().all(|k| k.unsigned_abs() < 1 << 50) {
                let own: Vec<_> = keys.iter().map(|k| k.map(|k| k as f64 / 4.0)).collect();
                prop_assert_eq!(ranks, own);
            }
        }
    }

    /// Of points in one cell, the coarse levels keep the one with the greatest
    /// `--sort-key`, or the least, even where an `f64` makes them equal.
    #[test]
    fn a_sort_key_past_2_to_the_53_picks_the_right_point() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let points: Vec<_> = (0..4)
            .map(|i| f64::from(i) * 1e-4)
            .map(|d| Some(Geometry::Point(Point::new(10.0 + d, 50.0 + d))))
            .collect();
        let base = 1_u64 << 60;
        let offsets = [2, 0, 3, 1];
        let signed = offsets.map(|d| (base + d).cast_signed()).to_vec();
        let unsigned = offsets.map(|d| base * 12 + d).to_vec();
        let columns: Vec<(Field, ArrayRef)> = [
            ("signed", Arc::new(Int64Array::from(signed)) as ArrayRef),
            ("unsigned", Arc::new(UInt64Array::from(unsigned))),
        ]
        .map(|(name, a)| (Field::new(name, a.data_type().clone(), true), a))
        .to_vec();
        write_input_columns(&path("in"), &points, true, columns);
        for (name, base) in [("signed", base), ("unsigned", base * 12)] {
            for (sort_direction, wanted) in [(SortDirection::Desc, 3), (SortDirection::Asc, 0)] {
                let options = ConvertOptions {
                    levels: LevelPlan::ZoomRange {
                        min_zoom: 0,
                        max_zoom: 5,
                    },
                    sort_key: Some(name.into()),
                    assign: AssignConfig {
                        sort_direction,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                convert_to_overviews(path("in"), path("out"), &options).unwrap();
                let levels = Levels::open(path("out")).unwrap();
                let mut kept = Vec::new();
                for batch in levels.read_level(0, None).unwrap() {
                    let batch = batch.unwrap();
                    let keys = batch.column_by_name(name).unwrap();
                    match name {
                        "signed" => kept.extend(
                            (keys.as_primitive::<Int64Type>().values().iter())
                                .map(|k| k.cast_unsigned()),
                        ),
                        _ => kept.extend(keys.as_primitive::<UInt64Type>().values()),
                    }
                }
                assert_eq!(kept, [base + wanted], "{name} {sort_direction:?}");
            }
        }
    }
}
