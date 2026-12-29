//! #949: [`check_columns`] judges an overview that is not written yet. These
//! properties hold it against [`resolve_export_columns`] on the overview the
//! convert then really writes.

use std::sync::Arc;

use arrow_array::{
    Array, BinaryArray, Decimal128Array, DictionaryArray, Float64Array, Int32Array, Int64Array,
    StringArray, UInt64Array,
};
use arrow_schema::Field;
use geo::{Geometry, LineString, Point};
use proptest::{prelude::*, sample::subsequence};

use super::*;
use crate::overview::{
    convert::{convert_to_overviews, ConvertOptions, LevelPlan},
    properties::PropertySelection,
};

const ROWS: usize = 6;

/// Extra input columns: every reserved name and its case and `_` variants, and
/// one of each type an option treats differently.
const COLUMNS: [&str; 18] = [
    "level",
    "LEVEL",
    "level_",
    "input_row",
    "extent",
    "Levels",
    "point_count",
    "Point_Count",
    "point_count_",
    "coalesced_count",
    "COALESCED_COUNT",
    "coalesced_count_",
    "kind",
    "ratio",
    "blob",
    "code",
    "unsigned",
    "exact",
];

fn column(name: &str) -> (Field, Arc<dyn Array>) {
    let n = ROWS as i64;
    let array: Arc<dyn Array> = match name {
        "kind" => return labels(name),
        "ratio" => Arc::new(Float64Array::from(vec![0.5; ROWS])),
        "blob" => Arc::new(BinaryArray::from(vec![b"x".as_ref(); ROWS])),
        "code" => Arc::new(DictionaryArray::new(
            Int32Array::from(vec![0; ROWS]),
            Arc::new(Int64Array::from(vec![7])),
        )),
        "unsigned" => Arc::new(UInt64Array::from_iter_values(0..n as u64)),
        "exact" => Arc::new(
            Decimal128Array::from_iter_values(0..i128::from(n))
                .with_precision_and_scale(12, 0)
                .unwrap(),
        ),
        _ => Arc::new(Int64Array::from_iter_values(0..n)),
    };
    (Field::new(name, array.data_type().clone(), false), array)
}

fn labels(name: &str) -> (Field, Arc<dyn Array>) {
    let array = StringArray::from(vec!["a", "b", "a", "b", "a", "a"]);
    (
        Field::new(name, array.data_type().clone(), false),
        Arc::new(array),
    )
}

fn geometries(lines: bool, joined: bool) -> Vec<Option<Geometry<f64>>> {
    (0..ROWS)
        .map(|i| {
            let x = i as f64 * 0.5;
            Some(if lines {
                // End to end, or too far apart to merge.
                let y = if joined { 0.0 } else { i as f64 * 12.0 };
                Geometry::LineString(LineString::from(vec![(x, y), (x + 0.5, y)]))
            } else {
                Geometry::Point(Point::new(x, 1.0))
            })
        })
        .collect()
}

/// Every spelling worth asking for, given the overview's own columns.
fn names(schema: &Schema) -> Vec<String> {
    let mut names: Vec<String> = schema.fields().iter().map(|f| f.name().clone()).collect();
    names.extend(COLUMNS.iter().map(ToString::to_string));
    names.extend(["id", "name", "nope", "", "kind:a", "kind:zzz", "geometry"].map(String::from));
    names.sort();
    names.dedup();
    names
}

/// The export's verdict on `options`, from the written file.
fn exported(reader: &OverviewFile, options: &ExportOptions) -> Result<(), String> {
    options.check().map_err(|e| e.to_string())?;
    let band = BandRead {
        file: reader,
        budget: MemoryBudget::with_available(None),
        profile: options.profile,
    };
    let zooms = vec![0; reader.num_levels()];
    let resolved =
        resolve_export_columns((reader, band), options, &zooms).map_err(|e| e.to_string())?;
    if order_column_is_absent(reader.schema(), &resolved.published, &options.feature_order) {
        return Err("order column absent".into());
    }
    Ok(())
}

fn selection() -> impl Strategy<Value = PropertySelection> {
    let some = || {
        subsequence(
            ["id", "name", "kind", "level", "coalesced_count"].to_vec(),
            0..=3,
        )
    };
    prop_oneof![
        3 => Just(PropertySelection::default()),
        1 => some().prop_map(|n| PropertySelection {
            include: Some(n.into_iter().map(String::from).collect()),
            ..PropertySelection::default()
        }),
        1 => some().prop_map(|n| PropertySelection {
            exclude: n.into_iter().map(String::from).collect(),
            ..PropertySelection::default()
        }),
    ]
}

/// With coalescing on and no line merged, the export withholds its counter
/// and gives the name back to the input's own column (#379). The early check
/// cannot know that, so it must let the name through.
#[test]
fn a_name_the_withheld_counter_frees_is_let_through() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.parquet");
    let overview = dir.path().join("overview.parquet");
    let extra = vec![column("COALESCED_COUNT")];
    crate::overview::testutil::write_input_columns(&input, &geometries(false, false), false, extra);
    let convert = ConvertOptions {
        coalesce_lines: true,
        ..ConvertOptions::default().with_levels(LevelPlan::ZoomRange {
            min_zoom: 0,
            max_zoom: 2,
        })
    };
    convert_to_overviews(&input, &overview, &convert).unwrap();
    let reader = OverviewFile::open(&overview).unwrap();
    let options = ExportOptions {
        feature_id: Some("COALESCED_COUNT".into()),
        ..ExportOptions::default()
    };
    exported(&reader, &options).unwrap();
    let source = crate::input_set::ConvertSource::resolve_path(&input).unwrap();
    check_columns(&source, &convert, &options, AbsentOrder::Refuse)
        .unwrap()
        .unwrap();
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: std::env::var("PROPTEST_CASES").ok().and_then(|c| c.parse().ok()).unwrap_or(48),
        ..ProptestConfig::default()
    })]

    /// The early check refuses nothing the export would take, and lets
    /// through a name the export refuses only where the data decides.
    #[test]
    fn early_check_agrees_with_the_export(
        extra in subsequence(COLUMNS.to_vec(), 0..=6),
        (lines, joined, covering) in any::<(bool, bool, bool)>(),
        (cluster, coalesce) in any::<(bool, bool)>(),
        categories in proptest::option::of(0usize..6),
        kept in selection(),
        published in selection(),
    ) {
        // Counted by a column of any name, a reserved one too.
        let categories = categories.filter(|_| cluster).and_then(|i| extra.get(i).copied());
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.parquet");
        let overview = dir.path().join("overview.parquet");
        crate::overview::testutil::write_input_columns(
            &input,
            &geometries(lines, joined),
            covering,
            extra
                .iter()
                .map(|name| if categories == Some(*name) { labels(name) } else { column(name) })
                .collect(),
        );
        let convert = ConvertOptions {
            cluster,
            cluster_categories: categories.map(String::from),
            coalesce_lines: coalesce,
            properties: kept,
            ..ConvertOptions::default()
                .with_levels(LevelPlan::ZoomRange { min_zoom: 0, max_zoom: 3 })
        };
        let source = crate::input_set::ConvertSource::resolve_path(&input).unwrap();
        let check = |options: &ExportOptions| {
            options.check().map_err(|e| e.to_string())?;
            match check_columns(&source, &convert, options, AbsentOrder::Refuse) {
                Ok(verdict) => verdict.map_err(|e| e.to_string()),
                Err(e) => Err(format!("convert: {e}")),
            }
        };
        if convert_to_overviews(&input, &overview, &convert).is_err() {
            // A selection the convert refuses: the check must only not panic.
            let _ = check(&ExportOptions::default().with_string_properties(vec!["id".into()]));
            return Ok(());
        }
        let reader = OverviewFile::open(&overview).unwrap();
        let labelled = ["", "_"].map(|end| format!("{}{end}:a", categories.unwrap_or("kind")));
        for name in names(reader.schema()).into_iter().chain(labelled) {
            let base = || ExportOptions {
                properties: published.clone(),
                ..ExportOptions::default()
            };
            for options in [
                ExportOptions { feature_id: Some(name.clone()), ..base() },
                base().with_string_properties(vec![name.clone()]),
                ExportOptions {
                    property_min_zooms: vec![PropertyMinZoom {
                        name: name.clone(),
                        zoom: 2,
                        min_px: None,
                    }],
                    ..base()
                },
                ExportOptions {
                    feature_order: FeatureOrder::Column { name: name.clone(), descending: false },
                    ..base()
                },
            ] {
                let (early, late) = (check(&options), exported(&reader, &options));
                if late.is_ok() {
                    prop_assert!(early.is_ok(), "refused a working {name:?}: {early:?}\n{options:?}");
                }
                // Only the data says whether a line merged, which decides who
                // owns the counter's name, and which labels exist.
                let of_the_data = (convert.coalesce_lines
                    && (name.to_lowercase().starts_with("coalesced_count")
                        || published.include.iter().flatten().chain(&published.exclude)
                            .any(|n| n == "coalesced_count")))
                    || name.contains(':');
                if early.is_ok() && !of_the_data {
                    prop_assert!(late.is_ok(), "missed {name:?}: {late:?}\n{options:?}");
                }
            }
        }
    }
}
