//! `--feature-id <COLUMN>` (#443): a property column carried through as the
//! MVT feature `id` on every tile and zoom a feature appears in.
//!
//! Three steps, all before any tile is clipped:
//!
//! 1. [`resolve_feature_id`] finds the column (by its *published* name),
//!    gates its type, rejects the pairings that cannot work, and withholds it
//!    from the tile properties -- the id is moved, never copied.
//! 2. [`validate_feature_id_column`] checks **every row of the overview
//!    file**, level by level, in one column-projected read, so a bad value
//!    fails the export in seconds, naming its input row and level, instead of
//!    after the coarser levels have been exported.
//! 3. Pass 2 reads the already-validated column per batch through
//!    [`feature_id_values`].
//!
//! DIVERGENCE FROM TIPPECANOE: `--use-attribute-for-id` accepts any numeric
//! attribute, including integral doubles and numeric strings (fed through
//! `strtoull`), and only *warns* on a non-numeric or fractional one; a
//! leading `-` is reinterpreted as the two's-complement unsigned value
//! whenever printing it back reproduces the input (`serial.cpp`'s
//! `attribute_for_id` block), so `"-5"` silently becomes id
//! `18446744073709551611`. We accept only integer columns (`Int8`..`Int64`,
//! `UInt8`..`UInt64`) and unscaled decimals (`DECIMAL(p,0)`, a common ID
//! carrier) and make null, negative and out-of-`u64`-range values hard
//! errors, as #443 asks. String and float columns are rejected rather than
//! parsed: a string id column (Overture's GERS ids, for example) has no
//! lossless `u64` form, and a float column's integrality is a per-value
//! accident. Cast such a column to an integer first (`gpio`, or DuckDB's
//! `CAST(col AS UBIGINT)` / a hash) -- see `context/ARCHITECTURE.md`.

use std::fmt;

use arrow_array::cast::AsArray;
use arrow_array::types::{
    Decimal128Type, Decimal256Type, Int16Type, Int32Type, Int64Type, Int8Type, UInt16Type,
    UInt32Type, UInt64Type, UInt8Type,
};
use arrow_array::{Array, RecordBatch};
use arrow_schema::{DataType, Schema};

#[cfg(test)]
use crate::mvt::PropertyValue;

use super::super::level::ClusteringProvenance;
use super::super::levels::LEVEL_COLUMN;
use super::{
    file, file::OverviewFile, is_supported_scalar, read_overview, BandRead, ExportError,
    ExportOptions, PublishedNames, ReadFlow, ReadPass, BAND_READ_AHEAD_BATCHES,
};

/// Why a `--feature-id` column cannot be used at all (#443); carried by
/// [`ExportError::FeatureIdColumn`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FeatureIdColumnProblem {
    /// The overview file has no such column. `available` lists every
    /// property column (non-geometry, non-`level`, MVT-encodable type) by its
    /// published name -- including columns the property selection or the
    /// #379 heuristic suppressed, which `--feature-id` can still name.
    #[non_exhaustive]
    NotFound {
        /// Comma-separated, quoted published names.
        available: String,
    },
    /// The column's Arrow type cannot represent a `uint64` MVT feature id.
    #[non_exhaustive]
    NotInteger {
        /// The column's Arrow data type, as `Debug`-formatted text.
        data_type: String,
    },
    /// `--feature-order` names the same column: `--feature-id` removes it
    /// from the tile properties that sort reads.
    ConflictsWithFeatureOrder,
    /// `--string-property` names the same column: `--feature-id` removes it
    /// from the tile properties that option writes as text.
    ConflictsWithStringProperty,
    /// The column was aggregated across clustered points at convert time
    /// (`--accumulate-attribute`), so a cluster's value is a sum/min/max/mean
    /// of several ids -- an id of no feature.
    #[non_exhaustive]
    Accumulated {
        /// The aggregation operator recorded in the file's clustering
        /// provenance (`sum`, `min`, `max`, `mean`).
        op: String,
    },
}

impl fmt::Display for FeatureIdColumnProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound { available } => {
                write!(f, "is not a column of the data (available: {available})")
            }
            Self::NotInteger { data_type } => write!(
                f,
                "has type {data_type}, but MVT feature ids are unsigned 64-bit integers: use an \
                 integer column (Int8..Int64, UInt8..UInt64) or DECIMAL(p,0); cast a string or \
                 float id to an integer first (e.g. with gpio or DuckDB)"
            ),
            Self::ConflictsWithFeatureOrder => f.write_str(
                "is also the --feature-order column: --feature-id removes it from the tile \
                 properties --feature-order sorts by, so the two cannot share a column",
            ),
            Self::ConflictsWithStringProperty => f.write_str(
                "is also a --string-property: --feature-id removes it from the tile \
                 properties, so there is no property to write as text",
            ),
            Self::Accumulated { op } => write!(
                f,
                "was aggregated across clustered points (--accumulate-attribute {op}), so a \
                 cluster's value identifies no single feature; accumulate a different column"
            ),
        }
    }
}

/// Why one row's `--feature-id` value cannot be an MVT feature id (#443);
/// carried by [`ExportError::InvalidFeatureId`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum InvalidFeatureIdReason {
    /// The value is null: every exported feature needs an id.
    Null,
    /// The value is negative; tippecanoe would silently reinterpret it as a
    /// huge unsigned id instead.
    #[non_exhaustive]
    Negative {
        /// The value, as text.
        value: String,
    },
    /// A `DECIMAL(p,0)` value above `u64::MAX`.
    #[non_exhaustive]
    TooLarge {
        /// The value, as text.
        value: String,
    },
}

impl fmt::Display for InvalidFeatureIdReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => f.write_str("is null"),
            Self::Negative { value } => write!(f, "is negative ({value})"),
            Self::TooLarge { value } => write!(f, "exceeds the u64 maximum ({value})"),
        }
    }
}

/// The resolved `--feature-id` column: its index in the overview file's
/// schema (which every pass-2 batch shares) and its published name, for
/// error messages. Resolved once per export.
#[derive(Debug, Clone)]
pub(super) struct ResolvedFeatureId {
    pub(super) idx: usize,
    pub(super) name: String,
    /// Whether an id is past 2^53, which [`validate_feature_id_column`]
    /// finds.
    pub(super) wide: bool,
}

fn column_error(name: &str, reason: FeatureIdColumnProblem) -> ExportError {
    ExportError::FeatureIdColumn {
        column: name.to_string(),
        reason,
    }
}

/// Resolve `options.feature_id` against the overview file, or `Ok(None)`
/// when it is unset, and withhold the column from the tile properties and
/// `vector_layers` metadata.
///
/// Matched by *published* name -- the naming `--feature-order` /
/// `--include-property` / `--exclude-property` use -- and independent of
/// any suppression already recorded on `published`: an explicit
/// `--feature-id` always wins over the #379 auto-suppression heuristic and
/// over an `--include-property` / `--exclude-property` naming the same
/// column, mirroring tippecanoe, whose `attribute_for_id` block extracts the
/// id before its own `-x`/`-y`/`-X` filter is consulted (`serial.cpp`). So
/// naming the id column in either selection flag is a harmless no-op.
///
/// `clustering` is the overview's clustering provenance, which names the
/// accumulated columns.
pub(super) fn resolve_feature_id(
    schema: &Schema,
    geom_idx: usize,
    clustering: Option<&ClusteringProvenance>,
    options: &ExportOptions,
    published: &mut PublishedNames,
) -> Result<Option<ResolvedFeatureId>, ExportError> {
    let Some(name) = &options.feature_id else {
        return Ok(None);
    };
    let candidates = || {
        schema.fields().iter().enumerate().filter(|&(i, f)| {
            i != geom_idx
                && !f.name().eq_ignore_ascii_case(LEVEL_COLUMN)
                && !super::super::levels::is_input_row_column(f)
        })
    };
    let Some((idx, field)) = candidates().find(|(_, f)| published.publish(f.name()) == name) else {
        let available = candidates()
            .filter(|(_, f)| is_supported_scalar(f.data_type()))
            .map(|(_, f)| format!("{:?}", published.publish(f.name())))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(column_error(
            name,
            FeatureIdColumnProblem::NotFound { available },
        ));
    };
    if !is_feature_id_type(field.data_type()) {
        return Err(column_error(
            name,
            FeatureIdColumnProblem::NotInteger {
                data_type: format!("{:?}", field.data_type()),
            },
        ));
    }
    let accumulated = clustering.and_then(|c| {
        c.accumulated
            .iter()
            .find(|a| a.column == *field.name() || a.column == *name)
    });
    if let Some(a) = accumulated {
        return Err(column_error(
            name,
            FeatureIdColumnProblem::Accumulated { op: a.op.clone() },
        ));
    }
    published.suppress(field.name());
    Ok(Some(ResolvedFeatureId {
        idx,
        name: name.clone(),
        wide: false,
    }))
}

/// The Arrow types a `--feature-id` column may have: every integer type (a
/// signed column's negative values are rejected per row, since GeoParquet
/// integer ids are usually signed) and unscaled decimals.
fn is_feature_id_type(dt: &DataType) -> bool {
    matches!(
        dt,
        DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Decimal128(_, 0)
            | DataType::Decimal256(_, 0)
    )
}

/// One `--feature-id` column's values for a batch: the `u64` id per row, or
/// why that row has none. A column of a type [`resolve_feature_id`] rejects
/// yields `None` (unreachable once resolution has passed).
pub(super) fn feature_id_values(
    col: &dyn Array,
) -> Option<Vec<Result<u64, InvalidFeatureIdReason>>> {
    let n = col.len();
    let negative = |value: String| InvalidFeatureIdReason::Negative { value };
    macro_rules! signed {
        ($ty:ty) => {{
            let a = col.as_primitive::<$ty>();
            (0..n)
                .map(|i| {
                    if a.is_null(i) {
                        return Err(InvalidFeatureIdReason::Null);
                    }
                    let v = i64::from(a.value(i));
                    u64::try_from(v).map_err(|_| negative(v.to_string()))
                })
                .collect()
        }};
    }
    macro_rules! unsigned {
        ($ty:ty) => {{
            let a = col.as_primitive::<$ty>();
            (0..n)
                .map(|i| {
                    if a.is_null(i) {
                        Err(InvalidFeatureIdReason::Null)
                    } else {
                        Ok(u64::from(a.value(i)))
                    }
                })
                .collect()
        }};
    }
    let values = match col.data_type() {
        DataType::Int8 => signed!(Int8Type),
        DataType::Int16 => signed!(Int16Type),
        DataType::Int32 => signed!(Int32Type),
        DataType::Int64 => signed!(Int64Type),
        DataType::UInt8 => unsigned!(UInt8Type),
        DataType::UInt16 => unsigned!(UInt16Type),
        DataType::UInt32 => unsigned!(UInt32Type),
        DataType::UInt64 => unsigned!(UInt64Type),
        DataType::Decimal128(_, 0) => {
            let a = col.as_primitive::<Decimal128Type>();
            (0..n)
                .map(|i| {
                    if a.is_null(i) {
                        return Err(InvalidFeatureIdReason::Null);
                    }
                    let v = a.value(i);
                    u64::try_from(v).map_err(|_| decimal_out_of_range(v < 0, v.to_string()))
                })
                .collect()
        }
        DataType::Decimal256(_, 0) => {
            let a = col.as_primitive::<Decimal256Type>();
            (0..n)
                .map(|i| {
                    if a.is_null(i) {
                        return Err(InvalidFeatureIdReason::Null);
                    }
                    let v = a.value(i);
                    v.to_i128()
                        .and_then(|w| u64::try_from(w).ok())
                        .ok_or_else(|| decimal_out_of_range(v.is_negative(), v.to_string()))
                })
                .collect()
        }
        _ => return None,
    };
    Some(values)
}

fn decimal_out_of_range(negative: bool, value: String) -> InvalidFeatureIdReason {
    if negative {
        InvalidFeatureIdReason::Negative { value }
    } else {
        InvalidFeatureIdReason::TooLarge { value }
    }
}

/// The ids in the first column of `batch`.
fn integer_ids(
    batch: &RecordBatch,
    fid: &ResolvedFeatureId,
) -> Result<Vec<Result<u64, InvalidFeatureIdReason>>, ExportError> {
    let column = batch.column(0);
    feature_id_values(column).ok_or_else(|| {
        let data_type = format!("{:?}", column.data_type());
        column_error(&fid.name, FeatureIdColumnProblem::NotInteger { data_type })
    })
}

/// Check that every feature of every level holds a valid `--feature-id`
/// value, before any tile is clipped. The first bad value fails with its
/// input row and the level it was found at. Records on `fid` whether a
/// JavaScript client would round an id (#953).
///
/// shortcut: reads the column of every level, about twice its rows, even
/// where statistics prove it valid; prove the plain columns from their row
/// groups if a profile shows this read.
pub(super) fn validate_feature_id_column(
    (reader, band): (&OverviewFile, BandRead<'_>),
    fid: &mut ResolvedFeatureId,
    level_zooms: &[u8],
) -> Result<(), ExportError> {
    let mut wide = false;
    for (level, &zoom) in level_zooms.iter().enumerate() {
        read_overview(
            band,
            level,
            &reader.row_groups(level, None),
            Some(&[fid.idx]),
            ReadPass::Scan,
            BAND_READ_AHEAD_BATCHES,
            |batch, _| {
                let ids = integer_ids(&batch, fid)?;
                wide |= (ids.iter().flatten())
                    .any(|&id| i128::from(id) > crate::tile_format::MAX_EXACT_DOUBLE_INTEGER);
                let bad = ids
                    .into_iter()
                    .enumerate()
                    .find_map(|(i, id)| Some((i, id.err()?)));
                let Some((i, reason)) = bad else {
                    return Ok(ReadFlow::Continue);
                };
                Err(ExportError::InvalidFeatureId {
                    column: fid.name.clone(),
                    level,
                    zoom,
                    row: file::input_rows(&batch)[i],
                    reason,
                })
            },
        )?;
    }
    fid.wide = wide;
    Ok(())
}

/// Test-support: the [`super::encode_level_tiles`] reference path's id, read
/// from a feature's `(name, value)` list (it has no Arrow column). `row` is
/// the feature's index in that slice.
#[cfg(test)]
pub(super) fn feature_id_from_property(
    value: Option<&PropertyValue>,
    column: &str,
    zoom: u8,
    row: u64,
) -> Result<u64, ExportError> {
    let invalid = |reason| ExportError::InvalidFeatureId {
        column: column.to_string(),
        level: 0,
        zoom,
        row,
        reason,
    };
    match value {
        None => Err(invalid(InvalidFeatureIdReason::Null)),
        Some(PropertyValue::UInt(u)) => Ok(*u),
        Some(PropertyValue::Int(i)) => u64::try_from(*i).map_err(|_| {
            invalid(InvalidFeatureIdReason::Negative {
                value: i.to_string(),
            })
        }),
        Some(other) => Err(column_error(
            column,
            FeatureIdColumnProblem::NotInteger {
                data_type: format!("{other:?}"),
            },
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use arrow_array::{Decimal128Array, Int32Array, UInt64Array};
    use arrow_schema::Field;

    #[test]
    fn values_accept_nonnegative_integers_and_flag_null_and_negative() {
        let col = Int32Array::from(vec![Some(42), Some(0), None, Some(-5)]);
        assert_eq!(
            feature_id_values(&col).unwrap(),
            vec![
                Ok(42),
                Ok(0),
                Err(InvalidFeatureIdReason::Null),
                Err(InvalidFeatureIdReason::Negative {
                    value: "-5".to_string()
                }),
            ]
        );
        let col = UInt64Array::from(vec![Some(u64::MAX), None]);
        assert_eq!(
            feature_id_values(&col).unwrap(),
            vec![Ok(u64::MAX), Err(InvalidFeatureIdReason::Null)]
        );
    }

    /// `DECIMAL(38,0)` is a common ID carrier: its values convert exactly
    /// when they fit a `u64`, and say which way they do not.
    #[test]
    fn values_accept_unscaled_decimals_within_u64() {
        let big = i128::from(u64::MAX);
        let col = Decimal128Array::from(vec![Some(7), Some(big), Some(big + 1), Some(-1)])
            .with_precision_and_scale(38, 0)
            .unwrap();
        assert_eq!(
            feature_id_values(&col).unwrap(),
            vec![
                Ok(7),
                Ok(u64::MAX),
                Err(InvalidFeatureIdReason::TooLarge {
                    value: (big + 1).to_string()
                }),
                Err(InvalidFeatureIdReason::Negative {
                    value: "-1".to_string()
                }),
            ]
        );
    }

    #[test]
    fn id_types_are_integers_and_unscaled_decimals_only() {
        for ok in [
            DataType::Int8,
            DataType::Int64,
            DataType::UInt64,
            DataType::Decimal128(38, 0),
            DataType::Decimal256(76, 0),
        ] {
            assert!(is_feature_id_type(&ok), "{ok:?}");
        }
        for bad in [
            DataType::Utf8,
            DataType::Float64,
            DataType::Boolean,
            DataType::Decimal128(10, 2),
            DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Int64)),
        ] {
            assert!(!is_feature_id_type(&bad), "{bad:?}");
        }
    }

    fn schema() -> Schema {
        Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, false),
            Field::new("level", DataType::Int32, false),
            Field::new("geometry", DataType::Binary, true),
        ])
    }

    fn opts(name: &str) -> ExportOptions {
        ExportOptions {
            feature_id: Some(name.to_string()),
            ..Default::default()
        }
    }

    /// Resolution matches by published name, ignores suppression already
    /// recorded (an `--exclude-property` of the id column is a no-op), and
    /// suppresses the column itself.
    #[test]
    fn resolves_independent_of_suppression_and_suppresses_the_column() {
        let mut published = PublishedNames::identity();
        published.suppress("id");
        let fid = resolve_feature_id(&schema(), 3, None, &opts("id"), &mut published)
            .unwrap()
            .unwrap();
        assert_eq!((fid.idx, fid.name.as_str()), (0, "id"));
        assert!(published.is_suppressed("id"));

        let mut published = PublishedNames::identity();
        resolve_feature_id(&schema(), 3, None, &opts("id"), &mut published).unwrap();
        assert!(published.is_suppressed("id"), "the id is moved, not copied");
    }

    /// An unknown column lists every candidate, suppressed ones included,
    /// but never the geometry or `level`.
    #[test]
    fn unknown_column_lists_every_candidate_including_suppressed_ones() {
        let mut published = PublishedNames::identity();
        published.suppress("name");
        let err =
            resolve_feature_id(&schema(), 3, None, &opts("nope"), &mut published).unwrap_err();
        match err {
            ExportError::FeatureIdColumn {
                column,
                reason: FeatureIdColumnProblem::NotFound { available },
            } => {
                assert_eq!(column, "nope");
                assert_eq!(available, "\"id\", \"name\"");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn accumulated_column_is_rejected() {
        let clustering: ClusteringProvenance = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "point_count_column": "point_count",
            "accumulated": [{"column": "id", "op": "sum"}],
        }))
        .unwrap();
        let err = resolve_feature_id(
            &schema(),
            3,
            Some(&clustering),
            &opts("id"),
            &mut PublishedNames::identity(),
        )
        .unwrap_err();
        assert!(
            matches!(
                &err,
                ExportError::FeatureIdColumn {
                    reason: FeatureIdColumnProblem::Accumulated { op },
                    ..
                } if op == "sum"
            ),
            "{err:?}"
        );
        assert!(err.to_string().contains("--accumulate-attribute sum"));
    }

    #[test]
    fn unset_is_a_no_op() {
        let mut published = PublishedNames::identity();
        let r = resolve_feature_id(
            &schema(),
            3,
            None,
            &ExportOptions::default(),
            &mut published,
        )
        .unwrap();
        assert!(r.is_none());
        assert!(!published.is_suppressed("id"));
    }
}
