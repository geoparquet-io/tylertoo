//! The conformance rules of a kept feature-once file (spec §6.2).

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs::File;

use arrow_array::cast::AsArray;
use arrow_array::types::{Int32Type, Int64Type, UInt64Type};
use arrow_array::{Array, BinaryArray, RecordBatch, StructArray};
use tylertoo_io::ReaderMetadata;

use super::super::check::ValidationReport;
use super::{Footer, Group, EXTENT_COLUMN, INPUT_ROW_COLUMN, LEVELS_COLUMN, LEVEL_COLUMN};
use crate::resolved_schema::ResolvedSchema;

/// Check `file`, whose footer is `metadata` and holds the overview object
/// `json`: the footer's rules, then every row against them.
pub(in crate::overview) fn validate(
    file: File,
    metadata: &ReaderMetadata,
    json: &str,
    resolved: &ResolvedSchema,
) -> ValidationReport {
    let mut report = ValidationReport::default();
    let footer = match Footer::parse(json, metadata.schema(), metadata.metadata()) {
        Ok(footer) => footer,
        Err(e) => {
            report.fail("geo_overviews_valid", e.to_string());
            return report;
        }
    };
    let levels = footer.meta.levels.len();
    report.pass(
        "geo_overviews_valid",
        format!(
            "version {}, {levels} level(s), 2^{} grid",
            footer.meta.version, footer.meta.grid_bits
        ),
    );
    match resolved.primary_column() {
        Some(_) if resolved.version().is_none() => {
            report.fail("source_geometry", "the 'geo' footer key names no version");
        }
        Some(name) if resolved.covering().is_some() => match resolved.validate_coverings() {
            Ok(()) => report.pass(
                "source_geometry",
                format!("source geometry {name:?} with its bbox covering"),
            ),
            Err(message) => report.fail("source_geometry", message),
        },
        Some(name) => report.fail("source_geometry", format!("{name:?} has no bbox covering")),
        None => report.fail(
            "source_geometry",
            "no 'geo' footer key names the source geometry",
        ),
    }
    if !resolved.renames().is_empty() {
        match resolved.validate_renames() {
            Ok(()) => report.pass(
                "renamed_columns",
                "every rename maps real output and source columns",
            ),
            Err(message) => report.fail("renamed_columns", message),
        }
    }
    let mixed = footer
        .groups
        .iter()
        .position(|g| g.is_some_and(|g| g.levels.0 != g.levels.1));
    match mixed {
        None => report.pass("entry_pure_row_groups", "each row group holds one level"),
        Some(g) => report.fail(
            "entry_pure_row_groups",
            format!("row group {g} holds rows of more than one level"),
        ),
    }
    report.check_complete(footer.meta.generalization.as_ref());
    let checked = rows(&file, metadata, &footer).and_then(|(n, drawn)| {
        stored_once(&file, metadata, &footer)?;
        counted(&drawn, &footer).map(|()| n)
    });
    match checked {
        Ok(rows) => report.pass(
            "rows_match_footer",
            format!("{rows} row(s) ascend, agree with their level and decode"),
        ),
        Err(e) => report.fail("rows_match_footer", e),
    }
    report
}

/// Rows checked and features drawn per level, or what is wrong with the first that breaks a rule.
fn rows(
    file: &File,
    metadata: &ReaderMetadata,
    footer: &Footer,
) -> Result<(u64, Vec<u64>), String> {
    let columns = [footer.level, footer.input_row, footer.extent, footer.levels];
    let mut checked = 0;
    // Last input row of each level's groups so far.
    let mut last: Vec<Option<u64>> = vec![None; footer.meta.levels.len()];
    let mut drawn = vec![0; footer.meta.levels.len()];
    for (g, group) in footer.groups.iter().enumerate() {
        let Some(group) = group else { continue };
        let file = file.try_clone().map_err(|e| e.to_string())?;
        let read = tylertoo_io::open_parquet_with_metadata(file, metadata.clone())
            .with_projection_roots(columns)
            .with_row_groups(vec![g])
            .build()
            .map_err(|e| e.to_string())?;
        let band = footer
            .meta
            .levels
            .iter()
            .position(|l| i64::from(l.index) == group.levels.0)
            .expect("a footer lists its groups' levels");
        for batch in read {
            let batch = batch.map_err(|e| e.to_string())?;
            batch_rows(&batch, footer, &mut last[band], &mut drawn)
                .map_err(|e| format!("row group {g}: {e}"))?;
            checked += batch.num_rows() as u64;
        }
    }
    Ok((checked, drawn))
}

/// Whether the footer counts each level's features right.
fn counted(drawn: &[u64], footer: &Footer) -> Result<(), String> {
    match (footer.meta.levels.iter().zip(drawn)).find(|(l, &n)| l.features != n) {
        None => Ok(()),
        Some((level, drawn)) => Err(format!(
            "level {} says it draws {} feature(s), but draws {drawn}",
            level.index, level.features
        )),
    }
}

/// Whether no input row is in the groups of two levels. Each level's rows
/// ascend ([`rows`]), so a merge of them meets equal ones together.
fn stored_once(file: &File, metadata: &ReaderMetadata, footer: &Footer) -> Result<(), String> {
    let mut levels = Vec::new();
    for level in &footer.meta.levels {
        let of_level = |g: &Group| g.levels.0 == i64::from(level.index);
        let groups = (0..footer.groups.len())
            .filter(|&g| footer.groups[g].as_ref().is_some_and(of_level))
            .collect();
        let file = file.try_clone().map_err(|e| e.to_string())?;
        let read = tylertoo_io::open_parquet_with_metadata(file, metadata.clone())
            .with_projection_roots([footer.input_row])
            .with_row_groups(groups)
            .build()
            .map_err(|e| e.to_string())?;
        levels.push(read.flat_map(|batch| {
            match batch {
                Ok(b) => b
                    .column(0)
                    .as_primitive::<UInt64Type>()
                    .values()
                    .iter()
                    .map(|&r| Ok(r))
                    .collect(),
                Err(e) => vec![Err(e.to_string())],
            }
        }));
    }
    let mut heads = BinaryHeap::new();
    for (level, rows) in levels.iter_mut().enumerate() {
        if let Some(row) = rows.next() {
            heads.push(Reverse((row?, level)));
        }
    }
    let mut last = None;
    while let Some(Reverse((row, level))) = heads.pop() {
        if last == Some(row) {
            return Err(format!("input row {row} is stored twice"));
        }
        last = Some(row);
        if let Some(next) = levels[level].next() {
            heads.push(Reverse((next?, level)));
        }
    }
    Ok(())
}

fn batch_rows(
    batch: &RecordBatch,
    footer: &Footer,
    last: &mut Option<u64>,
    drawn: &mut [u64],
) -> Result<(), String> {
    let column = |name: &str| batch.column_by_name(name).expect("projected");
    let level = column(LEVEL_COLUMN).as_primitive::<Int32Type>();
    let input_row = column(INPUT_ROW_COLUMN).as_primitive::<UInt64Type>();
    let extent = column(EXTENT_COLUMN).as_struct();
    let levels = column(LEVELS_COLUMN).as_struct();
    let children: Vec<&BinaryArray> = levels.columns().iter().map(|c| c.as_binary()).collect();
    for r in 0..batch.num_rows() {
        let row = input_row.value(r);
        let fail = |what: String| Err(format!("input row {row}: {what}"));
        if last.is_some_and(|last| last >= row) {
            return fail("input_row does not ascend".to_string());
        }
        *last = Some(row);
        let draws = |c: &&BinaryArray| c.is_valid(r) && c.value_length(r) > 0;
        for (total, child) in drawn.iter_mut().zip(&children) {
            *total += u64::from(draws(child));
        }
        let stored = children.iter().position(|c| c.is_valid(r));
        let entry = children
            .iter()
            .position(draws)
            .or(children.len().checked_sub(1));
        let (Some(entry), true) = (entry, stored == entry) else {
            return fail("its first level that is not null draws nothing".to_string());
        };
        let index = footer.meta.levels[entry].index;
        if level.value(r) != i32::from(index) {
            return fail(format!(
                "level is {}, but it first draws at {index}",
                level.value(r)
            ));
        }
        if children[entry..].iter().any(|c| c.is_null(r)) {
            return fail("null at a level finer than its own".to_string());
        }
        let spans = spans(footer, &children, r).or_else(|e| fail(e).map(|()| None))?;
        if spans != stored_extent(extent, r) {
            return fail(format!(
                "{EXTENT_COLUMN} is not the cells its geometries span"
            ));
        }
    }
    Ok(())
}

/// The cells row `r`'s geometries span over all its levels.
fn spans(footer: &Footer, children: &[&BinaryArray], r: usize) -> Result<Option<[i64; 4]>, String> {
    let grid = footer.meta.grid();
    let mut spans: Option<[i64; 4]> = None;
    for (child, level) in children.iter().zip(&footer.meta.levels) {
        if child.is_null(r) || child.value_length(r) == 0 {
            continue;
        }
        let cells = grid
            .span(child.value(r))
            .map_err(|e| format!("level {}: {e}", level.index))?;
        if let Some([x0, y0, x1, y1]) = cells {
            let s = spans.unwrap_or([x0, y0, x1, y1]);
            spans = Some([s[0].min(x0), s[1].min(y0), s[2].max(x1), s[3].max(y1)]);
        }
    }
    Ok(spans)
}

fn stored_extent(extent: &StructArray, r: usize) -> Option<[i64; 4]> {
    let side = |i: usize| extent.column(i).as_primitive::<Int64Type>().value(r);
    extent
        .is_valid(r)
        .then(|| [side(0), side(1), side(2), side(3)])
}
