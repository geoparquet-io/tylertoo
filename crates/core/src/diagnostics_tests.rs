//! Diagnostic channel tests that build struct variants, which are
//! `#[non_exhaustive]` outside the crate.

use crate::diagnostics::{Diagnostic, Diagnostics};
use crate::overview::export::SizeValve;

#[test]
fn schema_resolution_defers_warning_logs_until_an_operation() {
    use crate::diagnostics::{CoveringWarning, CrsWarning};
    use crate::resolved_schema::ResolvedSchema;
    use arrow_schema::{DataType, Field, Schema};
    use std::sync::Mutex;

    static LINES: Mutex<Vec<(log::Level, String)>> = Mutex::new(Vec::new());
    struct Capture;
    impl log::Log for Capture {
        fn enabled(&self, _: &log::Metadata<'_>) -> bool {
            true
        }
        fn log(&self, record: &log::Record<'_>) {
            let message = record.args().to_string();
            if message.contains("GeoParquet 'geo' metadata has no 'version'")
                || message.starts_with("bbox covering fast path declined:")
            {
                LINES.lock().unwrap().push((record.level(), message));
            }
        }
        fn flush(&self) {}
    }
    // A shared `cargo test` process may already hold another logger;
    // nextest runs each test in its own process.
    if log::set_logger(&Capture).is_err() {
        return;
    }
    log::set_max_level(log::LevelFilter::Debug);

    let schema = Schema::new_with_metadata(
        vec![Field::new("geometry", DataType::Binary, true)],
        [(
            "geo".into(),
            serde_json::json!({
                "primary_column": "geometry",
                "columns": {"geometry": {"encoding": "WKB"}}
            })
            .to_string(),
        )]
        .into(),
    );
    let resolved = ResolvedSchema::resolve(&schema).unwrap();
    assert_eq!(resolved.geometry_name(), Some("geometry"));
    assert_eq!(resolved.version(), None);
    assert!(
        LINES.lock().unwrap().is_empty(),
        "resolving facts must defer warnings"
    );

    let warning = Diagnostic::CrsMetadata {
        count: 1,
        reason: CrsWarning::MissingVersion,
    };
    let operation = Diagnostics::default();
    operation.once(warning.clone());
    operation.once(warning.clone());
    assert_eq!(
        *LINES.lock().unwrap(),
        vec![(log::Level::Warn, warning.to_string())]
    );
    assert_eq!(operation.snapshot(), vec![warning]);

    // Missing an optional covering is routine; a broken declared covering
    // needs a warning. Both remain available in the operation's report.
    let routine = Diagnostic::CoveringRejected {
        count: 1,
        reason: CoveringWarning::NoCovering,
    };
    let broken = Diagnostic::CoveringRejected {
        count: 1,
        reason: CoveringWarning::MissingStatistics(7),
    };
    LINES.lock().unwrap().clear();
    operation.record(routine.clone());
    operation.record(broken.clone());
    assert_eq!(
        *LINES.lock().unwrap(),
        vec![
            (log::Level::Debug, routine.to_string()),
            (log::Level::Warn, broken.to_string()),
        ]
    );
}

#[test]
fn range_messages_require_events_and_a_denominator() {
    use crate::diagnostics::RangeContext;
    use crate::overview::level::Crs;

    for make in [
        |count, context| Diagnostic::Wrapped {
            count,
            context,
            exemplars: vec![],
        },
        |count, context| Diagnostic::OutOfRange {
            count,
            context,
            exemplars: vec![],
        },
        |count, context| Diagnostic::Unprojectable { count, context },
    ] {
        let event = |count, total| {
            make(
                count,
                Some(RangeContext {
                    total,
                    crs: Crs::Epsg4326,
                    max_abs: 1000.0,
                }),
            )
        };
        assert!(event(0, 10).to_string().is_empty());
        assert!(event(1, 0).to_string().is_empty());
        assert!(event(1, 10)
            .to_string()
            .contains("1 of 10 feature(s) (10.0%)"));
    }
}

#[test]
fn diagnostics_are_aggregated_and_isolated_between_runs() {
    let first = Diagnostics::default();
    let second = Diagnostics::default();
    rayon::scope(|scope| {
        for _ in 0..20 {
            scope.spawn(|_| first.record(Diagnostic::NonFiniteGeometry { count: 1 }));
        }
    });
    second.record(Diagnostic::NonFiniteGeometry { count: 1 });
    assert_eq!(
        first.snapshot(),
        vec![Diagnostic::NonFiniteGeometry { count: 20 }]
    );
    assert_eq!(
        second.snapshot(),
        vec![Diagnostic::NonFiniteGeometry { count: 1 }]
    );
    assert!(Diagnostics::default().snapshot().is_empty());
}

#[test]
fn diagnostics_serialize_as_typed_dictionaries() {
    let value = serde_json::to_value(Diagnostic::NonFiniteGeometry { count: 2 }).unwrap();
    assert_eq!(
        value,
        serde_json::json!({"kind": "non_finite_geometry", "count": 2})
    );
    assert!(Diagnostic::NonFiniteGeometry { count: 2 }
        .to_string()
        .contains("2"));
}

#[test]
fn out_of_range_display_preserves_excess_and_source_identity() {
    let render = |axis, value| {
        Diagnostic::OutOfRange {
            context: None,
            count: 1,
            exemplars: vec![crate::overview::convert::OutOfRangeExemplar {
                part: Some(2),
                row: 7,
                axis,
                value,
            }],
        }
        .to_string()
    };
    let mercator_edge: f64 = 20_037_508.342_789_244;
    for (axis, value) in [
        ("lon", 540.000_000_1),
        ("lat", -90.000_2),
        ("x", 3.0 * mercator_edge + 0.000_000_1),
    ] {
        let message = render(axis, value);
        assert!(message.contains(&value.to_string()), "{message}");
        assert!(message.contains("part 2, row 7"), "{message}");
    }
    let far = render("lat", -100.123_456);
    assert!(far.contains("lat -100.123 (part 2, row 7)"), "{far}");
}

#[test]
fn tile_losses_are_disjoint_and_cancelled_by_any_surviving_member() {
    use crate::diagnostics::SourceLossCause;
    let sink = Diagnostics::default();
    sink.source_loss(3, Some(4), SourceLossCause::EncodeDropped)
        .unwrap();
    sink.source_loss(3, Some(4), SourceLossCause::EncodeDropped)
        .unwrap();
    sink.source_loss(9, Some(4), SourceLossCause::ValveDropped)
        .unwrap();
    sink.source_emitted(3, 4).unwrap();
    let losses = sink.source_losses().unwrap();
    assert_eq!(losses.len(), 1);
    assert_eq!(losses.iter().next().unwrap().unwrap().id, 9);
    assert_eq!(
        losses.iter().next().unwrap().unwrap().cause,
        SourceLossCause::ValveDropped
    );
    sink.source_emitted(9, 4).unwrap();
    sink.source_loss(9, Some(4), SourceLossCause::EncodeDropped)
        .unwrap();
    assert!(sink.source_losses().unwrap().is_empty());
}

#[test]
fn child_contexts_are_preserved_independently_of_arrival_order() {
    let events = vec![
        Diagnostic::RowGroupAutoscaled {
            count: 1,
            cap: 1000,
        },
        Diagnostic::RowGroupAutoscaled {
            count: 1,
            cap: 4000,
        },
        Diagnostic::CrsAssumed {
            count: 1,
            input: "a.parquet".into(),
            root: "a.parquet".into(),
        },
        Diagnostic::CrsAssumed {
            count: 1,
            input: "b.parquet".into(),
            root: "b.parquet".into(),
        },
        Diagnostic::EmptyLevels {
            count: 1,
            levels: vec![0],
            gsd_min: 1.0,
            gsd_max: 2.0,
            input_features: 10,
            first_written_gsd: 0.5,
            first_written_zoom: Some(5),
        },
        Diagnostic::EmptyLevels {
            count: 1,
            levels: vec![1],
            gsd_min: 1.0,
            gsd_max: 2.0,
            input_features: 10,
            first_written_gsd: 0.5,
            first_written_zoom: Some(5),
        },
    ];
    let forward = Diagnostics::default();
    forward.extend(events.clone());
    let reverse = Diagnostics::default();
    reverse.extend(events.iter().rev().cloned());
    assert_eq!(forward.snapshot(), reverse.snapshot());
    assert_eq!(forward.snapshot().len(), events.len());
}

#[test]
fn counter_queries_preserve_diagnostic_subtypes() {
    use crate::diagnostics::PolygonRepairKind;
    let sink = Diagnostics::default();
    sink.record(Diagnostic::PolygonRepaired {
        count: 2,
        kind: PolygonRepairKind::CollapsedRing,
    });
    sink.record(Diagnostic::PolygonRepaired {
        count: 3,
        kind: PolygonRepairKind::PartsOverlap,
    });
    assert_eq!(
        sink.count(&Diagnostic::PolygonRepaired {
            count: 0,
            kind: PolygonRepairKind::CollapsedRing
        }),
        2
    );
}

#[test]
fn unusable_geometry_aggregates_both_losses_and_input_rows() {
    let sink = Diagnostics::default();
    sink.record(Diagnostic::UnusableGeometry {
        count: 2,
        total: 10,
    });
    sink.extend([Diagnostic::UnusableGeometry {
        count: 3,
        total: 20,
    }]);
    let events = sink.snapshot();
    assert_eq!(
        events,
        vec![Diagnostic::UnusableGeometry {
            count: 5,
            total: 30
        }]
    );
    assert_eq!(
        events[0].to_string(),
        "skipping 5 of 30 input rows with a null, empty, or non-finite geometry"
    );
}

#[test]
fn advisory_counts_are_queried_by_complete_message() {
    let sink = Diagnostics::default();
    let first = Diagnostic::Advisory {
        count: 2,
        message: "first warning".into(),
    };
    let second = Diagnostic::Advisory {
        count: 3,
        message: "second warning".into(),
    };
    sink.extend([first.clone(), second.clone()]);
    sink.once(first.clone());
    assert_eq!(sink.count(&first), 2);
    assert_eq!(sink.count(&second), 3);
    assert_eq!(
        sink.count(&Diagnostic::Advisory {
            count: 0,
            message: "absent warning".into()
        }),
        0
    );
    assert_eq!(sink.snapshot().len(), 2);
}

#[test]
fn disk_shortage_counts_are_queried_by_complete_message() {
    let sink = Diagnostics::default();
    let first = Diagnostic::DiskShortage {
        count: 2,
        message: "first volume may not fit".into(),
    };
    let second = Diagnostic::DiskShortage {
        count: 3,
        message: "second volume may not fit".into(),
    };
    sink.extend([first.clone(), second.clone()]);
    sink.once(first.clone());
    assert_eq!(sink.count(&first), 2);
    assert_eq!(sink.count(&second), 3);
    assert_eq!(sink.snapshot().len(), 2);
    assert_eq!(first.to_string(), "first volume may not fit");
}

#[test]
fn metadata_and_property_counters_preserve_the_query_key() {
    use crate::diagnostics::{CoveringWarning, CrsWarning};

    for (first, second) in [
        (
            Diagnostic::CrsMetadata {
                count: 2,
                reason: CrsWarning::MissingColumn("geometry".into()),
            },
            Diagnostic::CrsMetadata {
                count: 3,
                reason: CrsWarning::MissingColumn("shape".into()),
            },
        ),
        (
            Diagnostic::CoveringRejected {
                count: 2,
                reason: CoveringWarning::MissingStatistics(0),
            },
            Diagnostic::CoveringRejected {
                count: 3,
                reason: CoveringWarning::MissingStatistics(1),
            },
        ),
        (
            Diagnostic::PropertySkipped {
                count: 2,
                name: "population".into(),
                data_type: "List(Int64)".into(),
            },
            Diagnostic::PropertySkipped {
                count: 3,
                name: "labels".into(),
                data_type: "List(Utf8)".into(),
            },
        ),
        (
            Diagnostic::WideIntegerProperty {
                count: 2,
                name: "geoid".into(),
            },
            Diagnostic::WideIntegerProperty {
                count: 3,
                name: "h3".into(),
            },
        ),
    ] {
        let sink = Diagnostics::default();
        sink.extend([first.clone(), second.clone()]);
        assert_eq!(sink.count(&first), 2, "{first:?}");
        assert_eq!(sink.count(&second), 3, "{second:?}");
    }
}

#[test]
fn range_aggregation_preserves_crs_and_combines_only_matching_contexts() {
    use crate::diagnostics::RangeContext;
    use crate::overview::level::Crs;

    // Exercise every range diagnostic through the public sink. CRS is part
    // of its identity: degrees and metres must never share a denominator.
    for make in [
        |context| Diagnostic::OutOfRange {
            count: 1,
            context,
            exemplars: vec![],
        },
        |context| Diagnostic::Unprojectable { count: 1, context },
        |context| Diagnostic::Wrapped {
            count: 1,
            context,
            exemplars: vec![],
        },
    ] {
        let degrees = RangeContext {
            total: 10,
            crs: Crs::Epsg4326,
            max_abs: 200.0,
        };
        let metres = RangeContext {
            total: 30,
            crs: Crs::Epsg3857,
            max_abs: 30_000_000.0,
        };
        let events = [
            make(Some(degrees)),
            make(Some(metres)),
            make(Some(RangeContext {
                total: 20,
                max_abs: 250.0,
                ..degrees
            })),
            make(None),
        ];
        for reverse in [false, true] {
            let sink = Diagnostics::default();
            let mut ordered = events.clone();
            if reverse {
                ordered.reverse();
            }
            sink.extend(ordered);
            let actual = sink.snapshot();
            let mut combined = make(Some(RangeContext {
                total: 30,
                max_abs: 250.0,
                ..degrees
            }));
            match &mut combined {
                Diagnostic::OutOfRange { count, .. }
                | Diagnostic::Unprojectable { count, .. }
                | Diagnostic::Wrapped { count, .. } => *count = 2,
                _ => unreachable!(),
            }
            assert_eq!(actual.len(), 3, "{actual:?}");
            for expected in [combined, make(Some(metres)), make(None)] {
                assert!(
                    actual.contains(&expected),
                    "missing {expected:?} in {actual:?}"
                );
            }
        }
    }
}

#[test]
fn streamed_reports_preserve_the_previous_output_on_serialization_error() {
    struct Broken;
    impl serde::Serialize for Broken {
        fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("unreadable spill"))
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.json");
    std::fs::write(&path, "previous report").unwrap();
    let error = crate::diagnostics::write_report(&path, &Broken).unwrap_err();
    assert!(error.to_string().contains("unreadable spill"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "previous report");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

/// #873: over-limit tiles from several runs (bands, cell zooms) fold into
/// one diagnostic that keeps only the largest, ranked as `stats` ranks them.
#[test]
fn over_limit_tiles_merge_across_runs_and_stay_bounded() {
    use crate::stats::{LargestTile, DEFAULT_LARGEST};
    let tile = |x: u32, bytes: u64| LargestTile {
        z: 9,
        x,
        y: 0,
        bytes,
    };
    let event = |xs: std::ops::Range<u32>| Diagnostic::TilesOverLimit {
        count: xs.len(),
        merged_tiles: xs.len() / 2,
        largest: xs.map(|x| tile(x, 1_000 + u64::from(x % 4))).collect(),
    };
    let sink = Diagnostics::default();
    sink.extend([event(0..8), event(8..16)]);
    let events = sink.snapshot();
    assert_eq!(events.len(), 1);
    let Diagnostic::TilesOverLimit {
        count,
        largest,
        merged_tiles,
    } = &events[0]
    else {
        panic!("{events:?}");
    };
    assert_eq!((*count, *merged_tiles), (16, 8));
    // bytes descending, then tile id (here x) ascending.
    let expected: Vec<_> = [3, 7, 11, 15, 2, 6, 10, 14, 1, 5]
        .into_iter()
        .map(|x| tile(x, 1_000 + u64::from(x % 4)))
        .collect();
    assert_eq!(largest.len(), DEFAULT_LARGEST);
    assert_eq!(*largest, expected);
    assert!(events[0]
        .to_string()
        .contains("; 8 of them hold a single merged feature over the cap at the extent floor"));
    // Tiles with nothing merged (the drop valve's, a report from before
    // #873) get no merged-feature explanation.
    let legacy: Diagnostic =
        serde_json::from_str(r#"{"kind":"tiles_over_limit","count":1}"#).unwrap();
    assert_eq!(
        legacy.to_string(),
        "1 tile(s) still over the size limit, written as is"
    );
    let unmerged = Diagnostic::TilesOverLimit {
        count: 1,
        largest: vec![tile(0, 600)],
        merged_tiles: 0,
    };
    assert_eq!(
        unmerged.to_string(),
        "1 tile(s) still over the size limit, written as is; \
         largest: z9/0/0 (600 B compressed)"
    );
}

#[test]
fn valve_losses_and_reduced_extents_aggregate_by_zoom() {
    let sink = Diagnostics::default();
    sink.extend([
        Diagnostic::MergedDropped {
            count: 2,
            sources: 20,
        },
        Diagnostic::MergedDropped {
            count: 1,
            sources: 30,
        },
        Diagnostic::ExtentReduced {
            count: 2,
            zoom: 8,
            min_extent: 2048,
        },
        Diagnostic::ExtentReduced {
            count: 3,
            zoom: 8,
            min_extent: 512,
        },
        Diagnostic::ExtentReduced {
            count: 1,
            zoom: 9,
            min_extent: 1024,
        },
    ]);
    let events = sink.snapshot();
    assert_eq!(events.len(), 3);
    assert!(events.contains(&Diagnostic::MergedDropped {
        count: 3,
        sources: 50
    }));
    assert!(events.contains(&Diagnostic::ExtentReduced {
        count: 5,
        zoom: 8,
        min_extent: 512
    }));
    assert!(events.contains(&Diagnostic::ExtentReduced {
        count: 1,
        zoom: 9,
        min_extent: 1024
    }));
    // The grid they are drawn on: the extent a tile states may be larger.
    let said: Vec<_> = events.iter().map(ToString::to_string).collect();
    assert!(
        said.contains(&"5 tile(s) at z8 drawn on a coarser grid; coarsest 512 units a side".into()),
        "{said:?}"
    );
    let json = serde_json::to_string(&events).unwrap();
    assert_eq!(
        serde_json::from_str::<Vec<Diagnostic>>(&json).unwrap(),
        events
    );
}

/// #942: a 64-bit property past 2^53 is advice the caller is owed, so
/// Python raises it as a `UserWarning`. The message names the property and
/// the flag that fixes it.
#[test]
fn wide_integer_property_names_the_flag_and_is_a_user_warning() {
    let event = Diagnostic::WideIntegerProperty {
        count: 1,
        name: "geoid".into(),
    };
    assert!(event.is_user_warning());
    let message = event.to_string();
    assert!(message.contains("\"geoid\""), "{message}");
    assert!(message.contains("2^53"), "{message}");
    assert!(message.contains("--string-property geoid"), "{message}");
}

/// #953: an MVT id cannot be text, so the way out is a text property and
/// MapLibre's `promoteId`.
#[test]
fn wide_feature_id_names_the_promote_id_route_and_is_a_user_warning() {
    let event = Diagnostic::WideFeatureId {
        count: 1,
        name: "geoid".into(),
    };
    assert!(event.is_user_warning());
    let message = event.to_string();
    for part in [
        "2^53",
        "--feature-id",
        "--string-property geoid",
        "promoteId",
    ] {
        assert!(message.contains(part), "{message}");
    }
}

/// #953: sinks that share a log write a line they have in common once; the
/// other user warnings, and every event of each report, stay.
#[test]
fn child_sinks_log_the_same_user_warning_once() {
    let wide = |name: &str| Diagnostic::WideIntegerProperty {
        count: 1,
        name: name.into(),
    };
    let run = Diagnostics::default();
    let (a, b) = (
        Diagnostics::default().logging_with(&run),
        Diagnostics::default().logging_with(&run),
    );
    assert!(a.first_to_warn(&wide("id")));
    assert!(!b.first_to_warn(&wide("id")));
    assert!(b.first_to_warn(&wide("quadbin")));
    assert!(Diagnostics::default().first_to_warn(&wide("id")));
    a.once(wide("id"));
    b.once(wide("id"));
    assert_eq!(a.snapshot(), b.snapshot());
}

/// #949: a `--feature-order` column a layer lacks is advice the caller is
/// owed, naming the layer and what it could sort by.
#[test]
fn absent_feature_order_column_is_a_user_warning() {
    let event = Diagnostic::FeatureOrderColumnAbsent {
        count: 1,
        name: "rnak".into(),
        layer: "roads".into(),
        available: vec!["id".into(), "rank".into()],
    };
    assert!(event.is_user_warning());
    let message = event.to_string();
    for part in ["--feature-order", "\"rnak\"", "\"roads\"", "id, rank"] {
        assert!(message.contains(part), "{message}");
    }
}

/// #939: one line says how many features a build joined or left out, and
/// which options change it. A report has the counts, so a frontend need not
/// print what the log said.
#[test]
fn reduced_features_name_the_options_that_change_them() {
    let line = |valve, merged, dropped| {
        let sink = Diagnostics::default();
        for times in [3_usize, 0, 4] {
            sink.record(Diagnostic::FeaturesReduced {
                count: (merged + dropped) * times,
                valve,
                merged: merged * times,
            });
        }
        let events = sink.snapshot();
        assert_eq!(events.len(), 1);
        assert!(events[0].is_detail());
        let line = events[0].to_string();
        assert!(line.starts_with("To hold the tile size limit, "), "{line}");
        assert!(line.contains(" (each counted once in every tile that has it). "));
        assert!(line.contains("raise --max-compressed-tile-size"));
        assert!(line.contains("--property-min-zoom") && !line.contains('\n'));
        line
    };
    let both = line(SizeValve::Merge, 10, 1);
    assert!(both.contains("70 feature(s) were joined"), "{both}");
    assert!(both.contains(", and 7 feature(s) were left out"), "{both}");
    assert!(both.contains("--size-valve drop leaves"), "{both}");
    let drop = line(SizeValve::Drop, 0, 2);
    assert!(drop.contains("limit, 14 feature(s) were left"), "{drop}");
    assert!(drop.contains("--size-valve merge joins"), "{drop}");
    // A tile of points drops under either.
    let points = line(SizeValve::Merge, 0, 2);
    assert!(!points.contains("--size-valve"), "{points}");
}
