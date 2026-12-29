//! Python bindings for tylertoo
//!
//! This module exposes the tylertoo-core functionality to Python via pyo3.
//!
//! Keywords deserialize into core option structs. Core owns defaults and
//! validation; Python surfaces option refusals as `tylertoo.ConfigError`.
//! `build.rs` generates runtime signatures from core defaults, and stubtest
//! checks the full typed signatures against that runtime surface.

/// Global allocator for the extension's own Rust allocations (#739, #788).
///
/// Unconditional on musl (musllinux wheels), for #480's reason: musl's
/// `mallocng` fails small allocations under heavy multi-threaded
/// fragmentation. Elsewhere it is the `mimalloc` Cargo feature, on by
/// default (#792), as in the CLI. Python's allocator is untouched: a Rust `#[global_allocator]`
/// serves only this module's Rust code, and nothing allocated here is freed
/// by the interpreter (results cross into Python as copies). Excluded under
/// `dhat-heap`, whose allocator tylertoo-core installs.
#[cfg(all(
    any(target_env = "musl", feature = "mimalloc"),
    not(feature = "dhat-heap")
))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use pyo3::exceptions::{PyMemoryError, PyRuntimeError, PyTypeError, PyUserWarning, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList, PyString};
use std::ffi::CString;
use std::path::{Path, PathBuf};
use tylertoo_core::internal::archive_index::ArchiveIndex;
use tylertoo_core::internal::decode::{decode_pmtiles, DecodeError, DecodeOptions};
use tylertoo_core::internal::error::{Classify, ErrorKind};
use tylertoo_core::internal::input_set::ConvertSource;
use tylertoo_core::internal::overview::check::validate_file;
use tylertoo_core::internal::overview::config::keywords as config_keywords;
use tylertoo_core::internal::overview::convert::{
    convert_to_overviews, convert_to_overviews_sources, ConvertError, ConvertOptions,
};
use tylertoo_core::internal::overview::export::{
    export_pmtiles as export_pmtiles_core, ExportError, ExportOptions,
};
use tylertoo_core::internal::overview::tiles::{
    convert_to_pmtiles, intermediate_space_preflight, sharded, SpaceRemedies, TilesError,
    TilesInput, TilesOptions, TilesOutcome,
};
use tylertoo_core::internal::pyramid::{build_pyramid, parse_bands, PyramidError};
use tylertoo_core::internal::stats::compute_stats;

pyo3::create_exception!(
    _tylertoo,
    ConfigError,
    PyValueError,
    "An option value or combination refused before any input is read. The \
     rules are the core library's, the same ones the CLI enforces."
);

/// The log bridge's cache handle (#445), set by the first binding call:
/// `None` when another logger already owned the process (the CLI's, after
/// [`_run_cli`]). A `PyOnceLock`: a second thread waits for the first's
/// install detached, where a `OnceLock` would hold the GIL and deadlock.
static LOG_RESET: pyo3::sync::PyOnceLock<Option<pyo3_log::ResetHandle>> =
    pyo3::sync::PyOnceLock::new();

/// Drop pyo3-log's cached Python loggers and levels, so a `logging`
/// configuration change made since the last call (`basicConfig`,
/// `setLevel`, pytest's `caplog`) applies to this one.
///
/// The cache is what lets a filtered-out record on a worker thread skip the
/// GIL entirely; resetting it once per call keeps that, at the cost of one
/// atomic store. Every entry point calls this before work ([`enter`]). The
/// first call installs the bridge: not at import, so `python -m tylertoo` can
/// give the CLI its own stderr logger (#819).
fn refresh_log_levels(py: Python<'_>) {
    let handle = LOG_RESET.get_or_init(py, || {
        let logger = pyo3_log::Logger::new(py, pyo3_log::Caching::LoggersAndLevels).ok()?;
        let handle = logger.reset_handle();
        log::set_boxed_logger(Box::new(Bridge(logger))).ok()?;
        // pyo3-log's own default; Python's logging filters below it.
        log::set_max_level(log::LevelFilter::Debug);
        Some(handle)
    });
    if let Some(handle) = handle {
        handle.reset();
    }
}

/// Core's user-warning records (`tylertoo_core::USER_WARNING_LOG_TARGET`:
/// unsorted input, a disk that may not fit, a shed valve prediction, #768),
/// held for the binding that ran to raise as `UserWarning`s
/// ([`detached`]), on success or failure, whatever Python's logging
/// configuration.
///
/// shortcut: one buffer per process, so two bindings running at once on two
/// Python threads may raise each other's warnings, and a run that panics,
/// or a `_run_cli` beside a binding, takes the others' with it; key it by
/// run if that ever matters.
static USER_WARNINGS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// The log bridge: pyo3-log, except for core's user warnings, which go to
/// [`USER_WARNINGS`] instead of Python logging.
struct Bridge(pyo3_log::Logger);

impl log::Log for Bridge {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.target() == tylertoo_core::USER_WARNING_LOG_TARGET || self.0.enabled(metadata)
    }
    fn log(&self, record: &log::Record<'_>) {
        if record.target() == tylertoo_core::USER_WARNING_LOG_TARGET {
            USER_WARNINGS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(record.args().to_string());
        } else {
            self.0.log(record);
        }
    }
    fn flush(&self) {
        self.0.flush();
    }
}

/// Empty [`USER_WARNINGS`], returning what it held.
fn take_user_warnings() -> Vec<String> {
    std::mem::take(
        &mut *USER_WARNINGS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    )
}

/// Run `f` with the GIL released, then raise the user warnings it logged
/// ([`USER_WARNINGS`]), once each, from the caller's own frame; a warning
/// escalated to an error (`-W error`) is the exception the call raises.
fn detached<T: pyo3::marker::Ungil>(
    py: Python<'_>,
    f: impl pyo3::marker::Ungil + FnOnce() -> T,
) -> PyResult<T> {
    /// Empties the buffer when the run panics, so the next call does not
    /// raise this one's warnings.
    struct OnPanic;
    impl Drop for OnPanic {
        fn drop(&mut self) {
            if std::thread::panicking() {
                take_user_warnings();
            }
        }
    }
    let guard = OnPanic;
    let out = py.detach(f);
    drop(guard);
    let messages = take_user_warnings();
    let mut seen = std::collections::HashSet::new();
    for message in messages {
        if seen.insert(message.clone()) {
            PyErr::warn(
                py,
                &py.get_type::<PyUserWarning>(),
                &CString::new(message)?,
                1,
            )?;
        }
    }
    Ok(out)
}

/// Before each binding starts work: refresh the log bridge. The worker
/// pool is built by core's options validation, once the call's whole
/// configuration passed (#876), so a rejected call sizes nothing; not at
/// import, since a process forked after `import tylertoo` would inherit a
/// started pool without its threads and wait forever on its first parallel
/// job. A host that already owns the global pool keeps its size.
fn enter(py: Python<'_>) {
    refresh_log_levels(py);
}

/// A keyword argument that does not translate (an unknown spelling), as
/// `tylertoo.ConfigError`.
fn config_err(message: impl std::fmt::Display) -> PyErr {
    ConfigError::new_err(message.to_string())
}

/// `Display` plus the `#[source]` chain, `": "`-joined — what the CLI shows
/// through anyhow's `Caused by:` and what a Python message would otherwise
/// drop (an I/O error's "Permission denied (os error 13)" lives in
/// `source()`, which `Display` alone omits).
fn with_sources(e: &dyn std::error::Error) -> String {
    let mut out = e.to_string();
    let mut cause = e.source();
    while let Some(c) = cause {
        use std::fmt::Write as _;
        let _ = write!(out, ": {c}");
        cause = c.source();
    }
    out
}

// The public signatures and docstrings are generated from core defaults.
include!(concat!(env!("OUT_DIR"), "/signatures.rs"));

fn keywords(
    kwargs: Option<&Bound<'_, PyDict>>,
) -> PyResult<serde_json::Map<String, serde_json::Value>> {
    let mut out = serde_json::Map::new();
    if let Some(kwargs) = kwargs {
        let mut deserializer = pythonize::Depythonizer::from_object(kwargs);
        config_keywords::validate_rank_syntax(&mut deserializer).map_err(config_err)?;
        let py = kwargs.py();
        let fspath = py.import("os")?.getattr("fspath")?;
        for (key, value) in kwargs.iter() {
            let key = key.extract::<String>()?;
            let value = if !value.is_instance_of::<PyString>() && value.hasattr("__fspath__")? {
                fspath.call1((value,))?
            } else if key == "mask"
                && !value.is_instance_of::<PyString>()
                && value.hasattr("wkb")?
            {
                // A shapely geometry: core reads its own WKB (#826).
                let wkb: Vec<u8> = value.getattr("wkb")?.extract()?;
                pyo3::types::PyList::new(py, wkb)?.into_any()
            } else {
                value
            };
            let mut deserializer = pythonize::Depythonizer::from_object(&value);
            let value =
                config_keywords::deserialize_value(&key, &mut deserializer).map_err(config_err)?;
            out.insert(key, value);
        }
    }
    Ok(out)
}

/// A core error as the Python exception its [`ErrorKind`] names (#438): a
/// refused option is `tylertoo.ConfigError`, an input problem `ValueError`,
/// the memory preflight `MemoryError`, and a failed run `RuntimeError`,
/// prefixed `"{failed} failed: "` when the caller names the step.
fn to_py(kind: ErrorKind, message: String, failed: Option<&str>) -> PyErr {
    match kind {
        ErrorKind::Usage => config_err(message),
        ErrorKind::Input => PyValueError::new_err(message),
        ErrorKind::Resource => PyMemoryError::new_err(message),
        _ => PyRuntimeError::new_err(match failed {
            Some(step) => format!("{step} failed: {message}"),
            None => message,
        }),
    }
}

fn convert_error_to_py(e: ConvertError) -> PyErr {
    to_py(e.kind(), e.to_string(), Some("overview conversion"))
}

fn export_error_to_py(e: ExportError) -> PyErr {
    to_py(e.kind(), e.to_string(), Some("export"))
}

/// Each half maps the way its own call does; the cause chain is kept for
/// the facade's own errors.
fn tiles_error_to_py(e: TilesError) -> PyErr {
    match e {
        TilesError::Convert(inner) => convert_error_to_py(inner),
        TilesError::Export(inner) => export_error_to_py(inner),
        other => to_py(other.kind(), with_sources(&other), None),
    }
}

fn pyramid_error_to_py(e: PyramidError) -> PyErr {
    to_py(e.kind(), with_sources(&e), Some("pyramid build"))
}

/// The cause chain is kept, since `DecodeError` leaves it out of its own
/// `Display` (#396).
fn bake_error_to_py(e: tylertoo_core::BakeError) -> PyErr {
    to_py(e.kind(), with_sources(&e), Some("bake"))
}

fn decode_error_to_py(e: DecodeError) -> PyErr {
    to_py(e.kind(), with_sources(&e), Some("decode"))
}

/// A source-loss spill that could not be handed to Python.
fn accounting_error_to_py(e: tylertoo_core::internal::diagnostics::AccountingError) -> PyErr {
    let e = tylertoo_core::Error::from(e);
    to_py(e.kind(), e.to_string(), None)
}

/// A core report as the dict it is: every report struct serializes as a
/// map, keyed by its serde field names (the keys of the CLI's `--report`
/// JSON), so the Python and CLI reports cannot drift.
fn report_dict<T: serde::Serialize>(py: Python<'_>, report: &T) -> PyResult<Py<PyDict>> {
    Ok(pythonize::pythonize(py, report)?
        .cast_into::<PyDict>()?
        .unbind())
}

/// Replace display-only JSON filenames with `PyO3`'s native filesystem paths.
/// Keep every spill cleanup-managed until the entire result is ready.
fn report_dict_with_losses(
    py: Python<'_>,
    report: &impl serde::Serialize,
    losses: &[(
        &tylertoo_core::internal::diagnostics::SourceLosses,
        Option<&str>,
    )],
) -> PyResult<Py<PyDict>> {
    let dict = report_dict(py, report)?;
    attach_loss_paths(py, &dict, losses)?;
    for (losses, _) in losses {
        losses.publish_python();
    }
    Ok(dict)
}

/// Set each spilled `source_losses.path` in `dict` (under `section`, or at
/// the top level), without publishing the spills yet.
fn attach_loss_paths(
    py: Python<'_>,
    dict: &Py<PyDict>,
    losses: &[(
        &tylertoo_core::internal::diagnostics::SourceLosses,
        Option<&str>,
    )],
) -> PyResult<()> {
    for (losses, section) in losses {
        if let Some(path) = losses.python_path() {
            let parent = if let Some(section) = section {
                dict.bind(py)
                    .get_item(section)?
                    .ok_or_else(|| PyRuntimeError::new_err("missing report section"))?
            } else {
                dict.bind(py).clone().into_any()
            };
            parent.get_item("source_losses")?.set_item("path", path)?;
        }
    }
    Ok(())
}

fn check_keywords(
    command: &str,
    values: &serde_json::Map<String, serde_json::Value>,
) -> PyResult<()> {
    config_keywords::refuse_removed(values).map_err(config_err)?;
    let defaults = config_keywords::command_defaults(command);
    for key in values.keys() {
        if !defaults.contains_key(key) {
            return Err(config_err(format!("unknown keyword {key}")));
        }
    }
    Ok(())
}

/// `max_zoom="auto"` (#444) parses into the options' auto flag; the
/// conversion estimates it over its own source (#788).
fn overview_config(values: serde_json::Map<String, serde_json::Value>) -> PyResult<ConvertOptions> {
    check_keywords("overview", &values)?;
    config_keywords::convert(values, ConvertOptions::default()).map_err(convert_error_to_py)
}

fn tiles_config(values: serde_json::Map<String, serde_json::Value>) -> PyResult<TilesOptions> {
    check_keywords("convert", &values)?;
    config_keywords::tiles(values).map_err(tiles_error_to_py)
}

fn export_config(values: serde_json::Map<String, serde_json::Value>) -> PyResult<ExportOptions> {
    check_keywords("export_pmtiles", &values)?;
    config_keywords::export(values, ExportOptions::default()).map_err(config_err)
}

fn pyramid_config(
    values: serde_json::Map<String, serde_json::Value>,
) -> PyResult<tylertoo_core::internal::pyramid::PyramidOptions> {
    check_keywords("pyramid", &values)?;
    config_keywords::pyramid(values).map_err(config_err)
}

// --- functions -------------------------------------------------------------------

/// The #314 remedies as `convert()` spells them (#709).
const PY_REMEDIES: SpaceRemedies<'static> = SpaceRemedies {
    spill_dir: "spill_dir",
    keep_overview: "keep_overview",
};

signature_convert! {
fn convert(
    py: Python<'_>,
    input: &str,
    output: &str,
    args: &Bound<'_, pyo3::types::PyTuple>,
    kwargs: Option<&Bound<'_, PyDict>>,
) -> PyResult<Py<PyDict>> {
    let input_path = PathBuf::from(input);
    let output_path = PathBuf::from(output);

    let mut values = keywords(kwargs)?;
    if args.len() > config_keywords::CONVERT_POSITIONAL.len() {
        return Err(PyTypeError::new_err("convert received too many positional arguments"));
    }
    let positional = PyDict::new(py);
    for (key, value) in config_keywords::CONVERT_POSITIONAL.iter().zip(args.iter()) {
        if values.contains_key(*key) { return Err(PyTypeError::new_err(format!("multiple values for {key}"))); }
        positional.set_item(*key, value)?;
    }

    values.extend(keywords(Some(&positional))?);
    let shards = config_keywords::sharded(&mut values).map_err(config_err)?;
    let options = tiles_config(values)?;
    let _allocator = tylertoo_cli::apply_memory_profile_allocator(options.convert.profile, options.convert.memory_limit);
    enter(py);
    // #709/#779: core's whole preflight, before anything is read; the
    // facade runs it again, then resolves `max_zoom="auto"` over the source
    // it converts (#444, #788).
    options.validate().map_err(tiles_error_to_py)?;

    if let Some((shards, prepare_only)) = shards {
        let program = shard_program(py)?;
        let input = TilesInput::Path(input_path);
        if prepare_only {
            let prepared = detached(py, || {
                sharded::prepare(&input, &output_path, &options, &shards)
            })?
            .map_err(tiles_error_to_py)?;
            let dict = PyDict::new(py);
            dict.set_item("dir", prepared.dir().as_os_str())?;
            dict.set_item("jobs", prepared.job_names())?;
            return Ok(dict.into());
        }
        let report = detached(py, || {
            let prepared = sharded::prepare(&input, &output_path, &options, &shards)?;
            sharded::build(prepared, &program, &mut ())
        })?
        .map_err(tiles_error_to_py)?;
        return report_dict(py, &report);
    }

    // #314/#709: core's free-space preflight, raised before the run starts
    // (so it is heard on the failure it predicts) and naming the kwargs.
    // Core also logs it, CLI-spelled, which reaches Python `logging` (#445).
    let input = TilesInput::Path(input_path);
    if let Some(msg) = intermediate_space_preflight(&input, &output_path, &options, PY_REMEDIES) {
        PyErr::warn(py, &py.get_type::<PyUserWarning>(), &CString::new(msg)?, 1)?;
    }

    // Release the GIL while the Rust pipelines run.
    let outcome = detached(py, || convert_to_pmtiles(&input, &output_path, &options))?;
    match outcome.map_err(tiles_error_to_py)? {
        // The combined report (#439): the two halves the two-step chain's own
        // reports would carry, keyed like the CLI's `tiles --report` JSON.
        TilesOutcome::Converted(mut report) => {
            report.convert.source_losses = report.convert.source_losses
                .for_python()
                .map_err(accounting_error_to_py)?;
            report.export.source_losses = report.export.source_losses
                .for_python()
                .map_err(accounting_error_to_py)?;
            report_dict_with_losses(py, &*report, &[
                (&report.convert.source_losses, Some("convert")),
                (&report.export.source_losses, Some("export")),
            ])
        },
        // #821: one report per layer, each keyed like a plain run's.
        TilesOutcome::Layered(mut report) => {
            // The layers share one run's allowance for inline loss lists.
            let parts = report.layers.len();
            for layer in &mut report.layers {
                let r = &mut layer.report;
                r.convert.source_losses = r.convert.source_losses
                    .for_python_shared(parts)
                    .map_err(accounting_error_to_py)?;
                r.export.source_losses = r.export.source_losses
                    .for_python_shared(parts)
                    .map_err(accounting_error_to_py)?;
            }
            let dict = report_dict(py, &*report)?;
            fn spills(
                layer: &tylertoo_core::LayerReport,
            ) -> [(&tylertoo_core::internal::diagnostics::SourceLosses, Option<&'static str>); 2] {
                [
                    (&layer.report.convert.source_losses, Some("convert")),
                    (&layer.report.export.source_losses, Some("export")),
                ]
            }
            let layers = dict.bind(py).get_item("layers")?
                .ok_or_else(|| PyRuntimeError::new_err("missing report section"))?;
            for (i, layer) in report.layers.iter().enumerate() {
                let entry = layers.get_item(i)?.cast_into::<PyDict>()?.unbind();
                attach_loss_paths(py, &entry, &spills(layer))?;
            }
            // Only a complete result hands its spills to the caller.
            for layer in &report.layers {
                for (losses, _) in spills(layer) {
                    losses.publish_python();
                }
            }
            Ok(dict)
        },
        // Unreachable without a shard job, which this facade never sets.
        other => Err(PyRuntimeError::new_err(format!(
            "unexpected tiles outcome: {other:?}"
        ))),
    }
}
}

signature_overview! {
fn overview(
    py: Python<'_>,
    input: &Bound<'_, PyAny>,
    output: &str,
    kwargs: Option<&Bound<'_, PyDict>>,
) -> PyResult<Py<PyDict>> {
    let options = overview_config(keywords(kwargs)?)?;
    let _allocator = tylertoo_cli::apply_memory_profile_allocator(options.profile, options.memory_limit);
    enter(py);
    // #779: every rule that needs no input, before anything is read.
    options.validate().map_err(convert_error_to_py)?;

    // `str` stays the single-input path (files, directories, globs, remote
    // URLs/prefixes — resolved by core); `list[str]` is an explicit ordered
    // part list (v0.7 multi-partition). The str check runs FIRST: a str is
    // itself a sequence, so Vec extraction would happily split it into
    // characters.
    enum OverviewInput {
        Path(PathBuf),
        List(Vec<String>),
    }
    let parsed = if let Ok(s) = input.extract::<String>() {
        OverviewInput::Path(PathBuf::from(s))
    } else if let Ok(list) = input.extract::<Vec<String>>() {
        OverviewInput::List(list)
    } else {
        return Err(PyTypeError::new_err(
            "input must be a str path/URL or a list[str] of paths/URLs",
        ));
    };
    let output_path = PathBuf::from(output);

    // Release the GIL while the Rust pipeline runs.
    let mut report = detached(py, || match &parsed {
            OverviewInput::Path(input_path) => {
                convert_to_overviews(input_path, &output_path, &options)
            }
            OverviewInput::List(inputs) => {
                let source = ConvertSource::from_input_list(inputs).map_err(ConvertError::from)?;
                convert_to_overviews_sources(&source, &output_path, &options)
            }
        })?
        .map_err(convert_error_to_py)?;

    report.source_losses = report.source_losses
                .for_python()
                .map_err(accounting_error_to_py)?;
    report_dict_with_losses(py, &report, &[(&report.source_losses, None)])
}
}

signature_export_pmtiles! {
fn export_pmtiles(
    py: Python<'_>,
    input: &str,
    output: &str,
    kwargs: Option<&Bound<'_, PyDict>>,
) -> PyResult<Py<PyDict>> {
    let options = export_config(keywords(kwargs)?)?;
    let _allocator = tylertoo_cli::apply_memory_profile_allocator(options.profile, options.memory_limit);
    enter(py);
    let input_path = PathBuf::from(input);
    let output_path = PathBuf::from(output);

    let mut report = detached(py, || export_pmtiles_core(&input_path, &output_path, &options))?
        .map_err(export_error_to_py)?;

    report.source_losses = report.source_losses
                .for_python()
                .map_err(accounting_error_to_py)?;
    report_dict_with_losses(py, &report, &[(&report.source_losses, None)])
}
}

signature_validate! {
fn validate(py: Python<'_>, file: &str) -> PyResult<Py<PyDict>> {
    enter(py);
    let path = Path::new(file).to_path_buf();
    let report = py.detach(|| validate_file(&path)).map_err(|e| {
        let kind = tylertoo_core::internal::error::kind_of(&e).unwrap_or(ErrorKind::Runtime);
        to_py(kind, format!("could not open '{file}': {e}"), None)
    })?;

    let dict = PyDict::new(py);
    dict.set_item("valid", report.is_valid())?;
    let checks = PyList::empty(py);
    for check in &report.checks {
        let d = PyDict::new(py);
        d.set_item("name", &check.name)?;
        d.set_item("passed", check.passed)?;
        d.set_item("message", &check.message)?;
        checks.append(d)?;
    }
    dict.set_item("checks", checks)?;
    Ok(dict.into())
}
}

signature_decode! {
fn decode(
    py: Python<'_>,
    input: &str,
    output: &str,
    kwargs: Option<&Bound<'_, PyDict>>,
) -> PyResult<Py<PyDict>> {
    enter(py);
    let values = keywords(kwargs)?;
    let mut defaults = config_keywords::command_defaults("decode");
    for key in values.keys() { if !defaults.contains_key(key) { return Err(config_err(format!("unknown keyword {key}"))); } }
    defaults.extend(values);
    let options = DecodeOptions::default()
        .with_min_zoom(serde_json::from_value(defaults.remove("min_zoom").unwrap()).map_err(config_err)?)
        .with_max_zoom(serde_json::from_value(defaults.remove("max_zoom").unwrap()).map_err(config_err)?)
        .with_layer(serde_json::from_value(defaults.remove("layer").unwrap()).map_err(config_err)?);
    let input_path = PathBuf::from(input);
    let output_path = PathBuf::from(output);
    let report = py
        .detach(|| decode_pmtiles(&input_path, &output_path, &options))
        .map_err(decode_error_to_py)?;

    // Keyed like the CLI's `decode --report` JSON (`DecodeReport`'s serde
    // names); `zoom_range` stays a tuple.
    report_dict(py, &report)
}
}

signature_bake! {
fn bake(py: Python<'_>, geoparquet: &str, archive: &str, output: &str) -> PyResult<Py<PyDict>> {
    enter(py);
    let (geoparquet, archive, output) =
        (PathBuf::from(geoparquet), PathBuf::from(archive), PathBuf::from(output));
    let report = py
        .detach(|| tylertoo_core::bake(&geoparquet, &archive, &output))
        .map_err(bake_error_to_py)?;
    report_dict(py, &report)
}
}

signature_strip! {
fn strip(py: Python<'_>, baked: &str, output: &str) -> PyResult<Py<PyDict>> {
    enter(py);
    let (baked, output) = (PathBuf::from(baked), PathBuf::from(output));
    let report = py
        .detach(|| tylertoo_core::strip(&baked, &output))
        .map_err(bake_error_to_py)?;
    report_dict(py, &report)
}
}

signature_shard_job! {
fn shard_job(
    py: Python<'_>,
    dir: PathBuf,
    job: &str,
    kwargs: Option<&Bound<'_, PyDict>>,
) -> PyResult<Py<PyDict>> {
    let mut values = keywords(kwargs)?;
    check_keywords("shard_job", &values)?;
    let mut size = |key| -> PyResult<Option<usize>> {
        values.remove(key).map_or(Ok(None), serde_json::from_value).map_err(|e| config_err(format!("{key}: {e}")))
    };
    let resources = sharded::JobResources {
        workers: size("workers")?,
        memory_limit: size("memory_limit")?,
        supervised: false,
    };
    let job: sharded::Job = job.parse().map_err(config_err)?;
    let build = sharded::Prepared::open(&dir).map_err(tiles_error_to_py)?;
    let (profile, limit) = build.memory();
    let _allocator = tylertoo_cli::apply_memory_profile_allocator(profile, resources.memory_limit.or(limit));
    enter(py);
    let outcome = detached(py, || build.run_job(job, resources))?.map_err(tiles_error_to_py)?;
    match outcome {
        sharded::JobOutcome::Tiled(report) => report_dict(py, &report),
        sharded::JobOutcome::Merged(report, _) => report_dict(py, &report),
    }
}
}

signature_stats! {
fn stats(
    py: Python<'_>,
    archive: &str,
    kwargs: Option<&Bound<'_, PyDict>>,
) -> PyResult<Py<PyDict>> {
    enter(py);
    let values = keywords(kwargs)?;
    let mut defaults = config_keywords::command_defaults("stats");
    for key in values.keys() { if !defaults.contains_key(key) { return Err(config_err(format!("unknown keyword {key}"))); } }
    defaults.extend(values);
    let largest: usize = serde_json::from_value(defaults.remove("largest").unwrap()).map_err(|e| config_err(format!("largest: {e}")))?;
    let layers: bool = serde_json::from_value(defaults.remove("layers").unwrap()).map_err(|e| config_err(format!("layers: {e}")))?;
    let path = PathBuf::from(archive);
    let report = py
        .detach(|| {
            let index = ArchiveIndex::open(&path)?;
            compute_stats(&index, largest, layers)
        })
        .map_err(|e| {
            let kind = tylertoo_core::internal::error::kind_of(&e).unwrap_or(ErrorKind::Runtime);
            to_py(kind, format!("stats failed for '{archive}': {e}"), None)
        })?;
    // The same shape as the CLI's `stats --json`.
    report_dict(py, &report)
}
}

signature_pyramid! {
fn pyramid(
    py: Python<'_>,
    bands: Vec<String>,
    output: &str,
    kwargs: Option<&Bound<'_, PyDict>>,
) -> PyResult<Py<PyDict>> {
    // Spec grammar, band-set rules and the input-exists check are core's,
    // shared with the CLI's `--band` (#445).
    let options = pyramid_config(keywords(kwargs)?)?;
    let _allocator = tylertoo_cli::apply_memory_profile_allocator(options.export.profile, options.export.memory_limit);
    enter(py);
    options.validate().map_err(pyramid_error_to_py)?;
    let bands = parse_bands(&bands).map_err(config_err)?;
    let output_path = PathBuf::from(output);

    let report = detached(py, || build_pyramid(&bands, &output_path, &options))?
        .map_err(pyramid_error_to_py)?;
    // The same shape as the CLI's `pyramid --report` JSON.
    report_dict(py, &report)
}
}

signature_serve! {
fn serve(
    py: Python<'_>,
    archive: &Bound<'_, PyAny>,
    kwargs: Option<&Bound<'_, PyDict>>,
) -> PyResult<()> {
    enter(py);
    let values = keywords(kwargs)?;
    let mut defaults = config_keywords::command_defaults("serve");
    for key in values.keys() { if !defaults.contains_key(key) { return Err(config_err(format!("unknown keyword {key}"))); } }
    defaults.extend(values);
    let host: String = serde_json::from_value(defaults.remove("host").unwrap()).map_err(|e| config_err(format!("host: {e}")))?;
    let port: u16 = serde_json::from_value(defaults.remove("port").unwrap()).map_err(|e| config_err(format!("port: {e}")))?;
    // One origin, or a list of them, like the CLI's repeated `--cors`.
    let cors: Vec<String> = match defaults.remove("cors").unwrap() {
        serde_json::Value::String(origin) => vec![origin],
        v => serde_json::from_value(v).map_err(|e| config_err(format!("cors: {e}")))?,
    };
    // One path, or a list of them, like the CLI's `ARCHIVE...`.
    let archives: Vec<PathBuf> = match archive.extract::<PathBuf>() {
        Ok(path) => vec![path],
        Err(_) => archive.extract()?,
    };
    let server = py
        .detach(|| tylertoo_core::internal::serve::Server::bind(&archives, &host, port, &cors))
        .map_err(|e| to_py(e.kind(), e.to_string(), None))?;
    let builtins = PyModule::import(py, "builtins")?;
    builtins.getattr("print")?.call1((format!("Serving {} on {}", archives.len(), server.url()),))?;
    // On the main thread the loop polls Python's signal handlers, so Ctrl-C
    // raises KeyboardInterrupt here, as it does in `http.server`. Only the
    // main thread runs them, so elsewhere the loop never attaches: a daemon
    // thread that attaches while the interpreter exits crashes it.
    let threading = PyModule::import(py, "threading")?;
    let main = threading
        .call_method0("current_thread")?
        .is(threading.call_method0("main_thread")?);
    let mut interrupted = None;
    py.detach(|| {
        server.run(|| {
            !main
                || Python::attach(|py| py.check_signals())
                    .map_err(|e| interrupted = Some(e))
                    .is_ok()
        })
    })
    .map_err(|e| to_py(e.kind(), e.to_string(), None))?;
    interrupted.map_or(Ok(()), Err)
}
}

/// Native body of `tylertoo._defaults()`: every keyword default of every
/// function, keyed `{function: {keyword: default}}`, built from the core
/// `Default` impls (#779), also used to generate native signatures.
#[pyfunction]
fn _defaults(py: Python<'_>) -> PyResult<Py<PyDict>> {
    let out = PyDict::new(py);
    for name in [
        "convert",
        "overview",
        "export_pmtiles",
        "pyramid",
        "decode",
        "stats",
        "serve",
    ] {
        out.set_item(
            name,
            pythonize::pythonize(py, &config_keywords::command_defaults(name))?,
        )?;
    }
    Ok(out.unbind())
}

/// Run the CLI on `argv` (program name first) and return its exit status,
/// for `python -m tylertoo` (#819). The binary's own code: its stderr
/// logger, `--quiet`, and exit codes, a panic included (101).
#[pyfunction]
fn _run_cli(py: Python<'_>, argv: Vec<std::ffi::OsString>) -> PyResult<u8> {
    let program = shard_program(py)?;
    let code = py.detach(|| {
        tylertoo_cli::PROGRAM.get_or_init(|| program);
        tylertoo_cli::run(argv)
    });
    // After a binding installed the bridge, the CLI's user warnings land in
    // the buffer (and `RUST_LOG` is not read); print them, as `--quiet`
    // keeps warnings too.
    for message in take_user_warnings() {
        eprintln!("{message}");
    }
    Ok(code)
}

/// What runs `tylertoo` for a data shard, which is a process of its own.
fn shard_program(py: Python<'_>) -> PyResult<Vec<std::ffi::OsString>> {
    let python: Option<std::ffi::OsString> = py.import("sys")?.getattr("executable")?.extract()?;
    // `-P`: a `tylertoo.py` in the current directory is not this package.
    Ok(vec![
        python.unwrap_or_default(),
        "-P".into(),
        "-m".into(),
        "tylertoo".into(),
    ])
}

/// The compiled extension, imported as `tylertoo._tylertoo`.
///
/// `python/tylertoo/__init__.py` reexports the native functions directly.
///
/// The first binding call installs pyo3-log as the `log` backend (#445), so core's
/// diagnostics reach Python's `logging` under `tylertoo_core.*` (the Rust
/// module path, `::` → `.`) — the warnings and progress lines the CLI
/// prints. Records below DEBUG are never forwarded. Forwarding takes the GIL,
/// so every core call here runs inside `py.detach`: a worker thread logging
/// while this thread waited on it with the GIL held would deadlock.
#[pymodule]
fn _tylertoo(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("ConfigError", m.py().get_type::<ConfigError>())?;
    m.add_function(wrap_pyfunction!(convert, m)?)?;
    m.add_function(wrap_pyfunction!(overview, m)?)?;
    m.add_function(wrap_pyfunction!(export_pmtiles, m)?)?;
    m.add_function(wrap_pyfunction!(validate, m)?)?;
    m.add_function(wrap_pyfunction!(decode, m)?)?;
    m.add_function(wrap_pyfunction!(bake, m)?)?;
    m.add_function(wrap_pyfunction!(strip, m)?)?;
    m.add_function(wrap_pyfunction!(pyramid, m)?)?;
    m.add_function(wrap_pyfunction!(stats, m)?)?;
    m.add_function(wrap_pyfunction!(shard_job, m)?)?;
    m.add_function(wrap_pyfunction!(serve, m)?)?;
    m.add_function(wrap_pyfunction!(_defaults, m)?)?;
    m.add_function(wrap_pyfunction!(_run_cli, m)?)?;
    Ok(())
}

#[cfg(test)]
mod config_parity {
    use super::*;
    use clap::Parser;
    use serde_json::{json, Value};
    use tylertoo_core::internal::overview::config::cli;
    use tylertoo_core::internal::overview::convert::LevelPlan;

    /// A `--mask` file for the parity entries; validation reads it (#826).
    fn mask_file(test: &str) -> String {
        let path = std::env::temp_dir().join(format!(
            "tylertoo-parity-mask-{test}-{}.geojson",
            std::process::id()
        ));
        std::fs::write(
            &path,
            r#"{"type":"Polygon","coordinates":[[[0,0],[1,0],[1,1],[0,0]]]}"#,
        )
        .unwrap();
        path.to_str().unwrap().to_owned()
    }

    fn native_keywords(value: Value) -> serde_json::Map<String, Value> {
        Python::attach(|py| {
            let value = pythonize::pythonize(py, &value).unwrap();
            keywords(Some(value.cast::<PyDict>().unwrap())).unwrap()
        })
    }

    #[test]
    fn overview_cli_python_core_configs_are_equal() {
        let defaults = cli::OverviewArgs::parse_from(["overview", "in", "out"]);
        let cli_defaults = cli::overview_options(&defaults).unwrap();
        let python = overview_config(native_keywords(json!({}))).unwrap();
        let core = ConvertOptions::default()
            .with_generalization(&Default::default(), false)
            .unwrap();
        let expected = serde_json::to_value(core.validate().unwrap().options()).unwrap();
        assert_eq!(
            serde_json::to_value(cli_defaults.validate().unwrap().options()).unwrap(),
            expected
        );
        assert_eq!(
            serde_json::to_value(python.validate().unwrap().options()).unwrap(),
            expected
        );
        let mask = mask_file("overview");
        let args = cli::OverviewArgs::parse_from([
            "overview",
            "in",
            "out",
            "--mask",
            &mask,
            "--min-zoom",
            "1",
            "--max-zoom",
            "3",
            "--row-group-size",
            "1234",
            "--no-cascade",
            "--drop-lines",
            "--sort-direction",
            "asc",
            "--include-property",
            "id",
        ]);
        let cli = cli::overview_options(&args).unwrap();
        let python = overview_config(native_keywords(json!({"min_zoom": 1, "max_zoom": 3, "row_group_size": 1234, "cascade": false, "drop_lines": true, "sort_direction": "asc", "include_properties": ["id"], "mask": mask}))).unwrap();
        let mut core = ConvertOptions::default()
            .with_levels(LevelPlan::ZoomRange {
                min_zoom: 1,
                max_zoom: 3,
            })
            .with_max_row_group_size(1234);
        core.simplify.cascade = false;
        core.density.kinds.lines = true;
        core.assign.sort_direction = tylertoo_core::internal::overview::assign::SortDirection::Asc;
        core.properties.include = Some(vec!["id".into()]);
        core.mask = Some(std::path::PathBuf::from(&mask).into());
        let core = serde_json::to_value(core.validate().unwrap().options()).unwrap();
        assert_eq!(
            serde_json::to_value(cli.validate().unwrap().options()).unwrap(),
            core
        );
        assert_eq!(
            serde_json::to_value(python.validate().unwrap().options()).unwrap(),
            core
        );
    }

    #[test]
    fn tiles_cli_python_core_configs_are_equal() {
        let defaults = cli::TilesArgs::parse_from(["tiles", "in", "out"]);
        let cli_defaults = cli::tiles_options(&defaults).unwrap();
        let python = tiles_config(native_keywords(json!({}))).unwrap();
        // Serialization skips the flag (#964).
        for options in [&cli_defaults, &python, &TilesOptions::default()] {
            assert!(options.convert.auto_max_zoom);
        }
        let core = {
            let mut options = TilesOptions::default();
            options.convert = options
                .convert
                .with_generalization(&Default::default(), false)
                .unwrap();
            options
        };
        let expected = serde_json::to_value(core.validate().unwrap().options()).unwrap();
        assert_eq!(
            serde_json::to_value(cli_defaults.validate().unwrap().options()).unwrap(),
            expected
        );
        assert_eq!(
            serde_json::to_value(python.validate().unwrap().options()).unwrap(),
            expected
        );
        let mask = mask_file("tiles");
        let args = cli::TilesArgs::parse_from([
            "tiles",
            "in",
            "out",
            "--mask",
            &mask,
            "--verbatim",
            "--point-thinning",
            "2",
            "--extent",
            "8192",
            "--max-compressed-tile-size",
            "1M",
            "--layer-name",
            "places",
        ]);
        let cli = cli::tiles_options(&args).unwrap();
        let python = tiles_config(native_keywords(json!({"verbatim": true, "point_thinning": 2.0, "extent": 8192, "max_compressed_tile_size": 1048576, "layer_name": "places", "mask": mask}))).unwrap();
        let mut core = TilesOptions::default();
        core.convert = core.convert.verbatim();
        core.convert.assign.point_thinning = 2.0;
        core.export = core.export.verbatim();
        core.export.extent = 8192;
        core.export.compressed_tile_size_limit = Some(1048576);
        core.layer_name = Some("places".into());
        core.convert.mask = Some(std::path::PathBuf::from(&mask).into());
        let core = serde_json::to_value(core.validate().unwrap().options()).unwrap();
        assert_eq!(
            serde_json::to_value(cli.validate().unwrap().options()).unwrap(),
            core
        );
        assert_eq!(
            serde_json::to_value(python.validate().unwrap().options()).unwrap(),
            core
        );
    }

    /// #821: `--layer-column` and `layer_column=` build the same options,
    /// and both refuse it beside a layer name.
    #[test]
    fn tiles_layer_column_cli_python_core_configs_are_equal() {
        let args = cli::TilesArgs::parse_from(["tiles", "in", "out", "--layer-column", "crop"]);
        let cli = cli::tiles_options(&args).unwrap();
        let python = tiles_config(native_keywords(json!({"layer_column": "crop"}))).unwrap();
        let core = TilesOptions::default().with_layer_column(Some("crop".into()));
        let core = serde_json::to_value(core.validate().unwrap().options()).unwrap();
        assert_eq!(
            serde_json::to_value(cli.validate().unwrap().options()).unwrap(),
            core
        );
        assert_eq!(
            serde_json::to_value(python.validate().unwrap().options()).unwrap(),
            core
        );

        assert!(cli::TilesArgs::try_parse_from([
            "tiles",
            "in",
            "out",
            "--layer-column",
            "crop",
            "--layer-name",
            "x",
        ])
        .is_err());
        let both = tiles_config(native_keywords(
            json!({"layer_column": "crop", "layer_name": "x"}),
        ))
        .unwrap();
        assert!(both
            .validate()
            .unwrap_err()
            .to_string()
            .contains("--layer-name"));
    }

    #[test]
    fn export_cli_python_core_configs_are_equal() {
        let defaults = cli::ExportPmtilesArgs::parse_from(["export-pmtiles", "in", "out"]);
        let cli_defaults = cli::export_options(&defaults).unwrap();
        let python = export_config(native_keywords(json!({}))).unwrap();
        let core = ExportOptions::default();
        let expected = serde_json::to_value(core.validate().unwrap().options()).unwrap();
        assert_eq!(
            serde_json::to_value(cli_defaults.validate().unwrap().options()).unwrap(),
            expected
        );
        assert_eq!(
            serde_json::to_value(python.validate().unwrap().options()).unwrap(),
            expected
        );
        let args = cli::ExportPmtilesArgs::parse_from([
            "export-pmtiles",
            "in",
            "out",
            "--extent",
            "8192",
            "--tile-buffer",
            "4",
            "--name",
            "Example",
            "--include-property",
            "rank",
            "--feature-order",
            "rank:desc",
            "--no-simple-clip-fastpath",
            "--max-zoom-simplify-factor",
            "0.5",
        ]);
        let cli = cli::export_options(&args).unwrap();
        let python = export_config(native_keywords(json!({"extent": 8192, "tile_buffer": 4, "name": "Example", "include_properties": ["rank"], "feature_order": "rank:desc", "simple_clip_fastpath": false, "max_zoom_simplify_factor": 0.5}))).unwrap();
        let mut core = ExportOptions::default()
            .with_extent(8192)
            .with_tile_buffer(4)
            .with_simple_clip_fastpath(false)
            .with_max_zoom_simplify_factor(Some(0.5))
            .with_feature_order("rank:desc".parse().unwrap());
        core.metadata.name = Some("Example".into());
        core.properties.include = Some(vec!["rank".into()]);
        let core = serde_json::to_value(core.validate().unwrap().options()).unwrap();
        assert_eq!(
            serde_json::to_value(cli.validate().unwrap().options()).unwrap(),
            core
        );
        assert_eq!(
            serde_json::to_value(python.validate().unwrap().options()).unwrap(),
            core
        );
    }

    /// #802: `--no-simplification-of-shared-nodes` and
    /// `no_simplification_of_shared_nodes=True` turn the shared-border pins
    /// on alike; `tiles` hands it to both halves.
    #[test]
    fn shared_nodes_cli_python_core_configs_are_equal() {
        let flag = "--no-simplification-of-shared-nodes";
        let keywords = || native_keywords(json!({"no_simplification_of_shared_nodes": true}));
        let same = |cli: Value, python: Value, core: Value| {
            assert_eq!(cli, core);
            assert_eq!(python, core);
        };

        let args = cli::OverviewArgs::parse_from(["overview", "in", "out", flag]);
        let mut core = ConvertOptions::default();
        core.simplify.shared_nodes = true;
        same(
            serde_json::to_value(cli::overview_options(&args).unwrap()).unwrap(),
            serde_json::to_value(overview_config(keywords()).unwrap()).unwrap(),
            serde_json::to_value(core).unwrap(),
        );

        let args = cli::TilesArgs::parse_from(["tiles", "in", "out", flag]);
        let mut core = TilesOptions::default();
        core.convert.simplify.shared_nodes = true;
        core.export.shared_nodes = true;
        same(
            serde_json::to_value(cli::tiles_options(&args).unwrap()).unwrap(),
            serde_json::to_value(tiles_config(keywords()).unwrap()).unwrap(),
            serde_json::to_value(core).unwrap(),
        );

        let args = cli::ExportPmtilesArgs::parse_from(["export-pmtiles", "in", "out", flag]);
        same(
            serde_json::to_value(cli::export_options(&args).unwrap()).unwrap(),
            serde_json::to_value(export_config(keywords()).unwrap()).unwrap(),
            serde_json::to_value(ExportOptions::default().with_shared_nodes(true)).unwrap(),
        );
    }

    /// #822: `--preset tippecanoe` and `preset="tippecanoe"` resolve to the
    /// same options on every command that takes it, explicit values winning.
    #[test]
    fn preset_cli_python_core_configs_are_equal() {
        use tylertoo_core::internal::overview::config::Preset;
        let same = |cli: Value, python: Value, core: Value| {
            assert_eq!(cli, core);
            assert_eq!(python, core);
        };
        let tippecanoe = Some(Preset::Tippecanoe);

        let args = cli::TilesArgs::parse_from([
            "tiles",
            "in",
            "out",
            "--preset",
            "tippecanoe",
            "--tile-buffer",
            "3",
            "--simplify-factor",
            "0.5",
        ]);
        let python = tiles_config(native_keywords(
            json!({"preset": "tippecanoe", "tile_buffer": 3, "simplify_factor": 0.5}),
        ))
        .unwrap();
        let mut core = TilesOptions::default();
        core.convert.levels = LevelPlan::ZoomRange {
            min_zoom: 0,
            max_zoom: 14,
        };
        core.convert = Preset::convert(tippecanoe, core.convert);
        core.convert.simplify.factor = Some(0.5);
        core.export = Preset::export(tippecanoe, core.export);
        core.export.tile_buffer = 3;
        same(
            serde_json::to_value(cli::tiles_options(&args).unwrap()).unwrap(),
            serde_json::to_value(python).unwrap(),
            serde_json::to_value(core).unwrap(),
        );

        let args =
            cli::OverviewArgs::parse_from(["overview", "in", "out", "--preset", "tippecanoe"]);
        let python = overview_config(native_keywords(json!({"preset": "tippecanoe"}))).unwrap();
        same(
            serde_json::to_value(cli::overview_options(&args).unwrap()).unwrap(),
            serde_json::to_value(python).unwrap(),
            serde_json::to_value(Preset::convert(tippecanoe, ConvertOptions::default())).unwrap(),
        );

        let args = cli::ExportPmtilesArgs::parse_from([
            "export-pmtiles",
            "in",
            "out",
            "--preset",
            "tippecanoe",
            "--size-valve",
            "merge",
        ]);
        let python = export_config(native_keywords(
            json!({"preset": "tippecanoe", "size_valve": "merge"}),
        ))
        .unwrap();
        let mut core = Preset::export(tippecanoe, ExportOptions::default());
        core.size_valve = tylertoo_core::SizeValve::Merge;
        same(
            serde_json::to_value(cli::export_options(&args).unwrap()).unwrap(),
            serde_json::to_value(python).unwrap(),
            serde_json::to_value(core).unwrap(),
        );
    }

    /// #768: `--valve-max-step` and `valve_max_step=` set the same field
    /// on every command that exports, and both refuse a ratio of 1.
    #[test]
    fn valve_max_step_cli_python_core_configs_are_equal() {
        let flags = ["--valve-max-step", "1.25"];
        let keywords = |step: f64| native_keywords(json!({"valve_max_step": step}));
        let core = ExportOptions::default().with_valve_max_step(1.25);

        let args = cli::ExportPmtilesArgs::parse_from(
            [&["export-pmtiles", "in", "out"][..], &flags].concat(),
        );
        let expected = serde_json::to_value(&core).unwrap();
        assert_eq!(
            serde_json::to_value(cli::export_options(&args).unwrap()).unwrap(),
            expected
        );
        assert_eq!(
            serde_json::to_value(export_config(keywords(1.25)).unwrap()).unwrap(),
            expected
        );
        let args = cli::TilesArgs::parse_from([&["tiles", "in", "out"][..], &flags].concat());
        assert_eq!(
            cli::tiles_options(&args).unwrap().export.valve_max_step,
            1.25
        );
        assert_eq!(
            tiles_config(keywords(1.25)).unwrap().export.valve_max_step,
            1.25
        );
        let args = cli::PyramidArgs::parse_from(
            [
                &["pyramid", "out", "--band", "0-3:never-read.parquet"][..],
                &flags,
            ]
            .concat(),
        );
        assert_eq!(
            cli::pyramid_options(&args).unwrap().export.valve_max_step,
            1.25
        );
        assert_eq!(
            pyramid_config(keywords(1.25))
                .unwrap()
                .export
                .valve_max_step,
            1.25
        );

        let args = cli::ExportPmtilesArgs::parse_from([
            "export-pmtiles",
            "in",
            "out",
            "--valve-max-step",
            "1",
        ]);
        assert!(cli::export_options(&args).unwrap().validate().is_err());
        assert!(export_config(keywords(1.0)).unwrap().validate().is_err());
    }

    /// #823: `--tile-format` and `--mlt-profile` on every command that
    /// takes them. MLT validates only in a build with the `mlt` feature.
    #[cfg(feature = "mlt")]
    #[test]
    fn tile_format_cli_python_core_configs_are_equal() {
        use tylertoo_core::{MltProfile, TileFormat};
        let flags = ["--tile-format", "mlt", "--mlt-profile", "native"];
        let keywords = || native_keywords(json!({"tile_format": "mlt", "mlt_profile": "native"}));
        let mlt = |e: ExportOptions| {
            e.with_tile_format(TileFormat::Mlt)
                .with_mlt_profile(MltProfile::Native)
        };

        let args = cli::ExportPmtilesArgs::parse_from(
            [&["export-pmtiles", "in", "out"][..], &flags].concat(),
        );
        let core = mlt(ExportOptions::default());
        let expected = serde_json::to_value(core.validate().unwrap().options()).unwrap();
        let cli = cli::export_options(&args).unwrap();
        assert_eq!(
            serde_json::to_value(cli.validate().unwrap().options()).unwrap(),
            expected
        );
        let python = export_config(keywords()).unwrap();
        assert_eq!(
            serde_json::to_value(python.validate().unwrap().options()).unwrap(),
            expected
        );

        let args = cli::TilesArgs::parse_from([&["tiles", "in", "out"][..], &flags].concat());
        let mut core = TilesOptions::default();
        core.convert = core
            .convert
            .with_generalization(&Default::default(), false)
            .unwrap();
        core.export = mlt(core.export);
        let expected = serde_json::to_value(core.validate().unwrap().options()).unwrap();
        let cli = cli::tiles_options(&args).unwrap();
        assert_eq!(
            serde_json::to_value(cli.validate().unwrap().options()).unwrap(),
            expected
        );
        let python = tiles_config(keywords()).unwrap();
        assert_eq!(
            serde_json::to_value(python.validate().unwrap().options()).unwrap(),
            expected
        );

        let args = cli::PyramidArgs::parse_from(
            [
                &["pyramid", "out", "--band", "0-3:never-read.parquet"][..],
                &flags,
            ]
            .concat(),
        );
        let mut core = tylertoo_core::internal::pyramid::PyramidOptions::default();
        core.export = mlt(core.export);
        let expected = serde_json::to_value(core.validate().unwrap().options()).unwrap();
        let cli = cli::pyramid_options(&args).unwrap();
        assert_eq!(
            serde_json::to_value(cli.validate().unwrap().options()).unwrap(),
            expected
        );
        let python = pyramid_config(keywords()).unwrap();
        assert_eq!(
            serde_json::to_value(python.validate().unwrap().options()).unwrap(),
            expected
        );
    }

    #[test]
    fn pyramid_cli_python_core_configs_are_equal() {
        let defaults =
            cli::PyramidArgs::parse_from(["pyramid", "out", "--band", "0-3:never-read.parquet"]);
        let cli_defaults = cli::pyramid_options(&defaults).unwrap();
        let python = pyramid_config(native_keywords(json!({}))).unwrap();
        let core = tylertoo_core::internal::pyramid::PyramidOptions::default();
        let expected = serde_json::to_value(core.validate().unwrap().options()).unwrap();
        assert_eq!(
            serde_json::to_value(cli_defaults.validate().unwrap().options()).unwrap(),
            expected
        );
        assert_eq!(
            serde_json::to_value(python.validate().unwrap().options()).unwrap(),
            expected
        );
        let args = cli::PyramidArgs::parse_from([
            "pyramid",
            "out",
            "--band",
            "0-3:never-read.parquet",
            "--generalize",
            "--max-tile-size",
            "1M",
            "--extent",
            "8192",
            "--name",
            "Bands",
            "--allow-missing-zooms",
            "--profile",
            "bounded",
            "--accumulate-attribute",
            "pop:sum",
            "--cluster-categories",
            "kind",
            "--cell-column",
            "h3_cell",
            "--weight-column",
            "count",
        ]);
        let cli = cli::pyramid_options(&args).unwrap();
        let python = pyramid_config(native_keywords(json!({"generalize": true, "tile_size_limit": 1048576, "extent": 8192, "name": "Bands", "allow_missing_zooms": true, "profile": "bounded", "accumulate_attributes": ["pop:sum"], "cluster_categories": "kind", "cell_column": "h3_cell", "weight_column": "count"}))).unwrap();
        let mut core = tylertoo_core::internal::pyramid::PyramidOptions::new(true);
        core.export.profile = tylertoo_core::MemoryProfile::Bounded;
        core.export.tile_size_limit = Some(1048576);
        core.export.extent = 8192;
        core.metadata.name = Some("Bands".into());
        core.allow_missing_zooms = true;
        core.accumulate = vec![tylertoo_core::AccumulateSpec::new(
            "pop",
            tylertoo_core::AccumulateOp::Sum,
        )];
        core.cluster_categories = Some("kind".into());
        core.cell_column = Some("h3_cell".into());
        core.weight_column = Some("count".into());
        let core = serde_json::to_value(core.validate().unwrap().options()).unwrap();
        assert_eq!(
            serde_json::to_value(cli.validate().unwrap().options()).unwrap(),
            core
        );
        assert_eq!(
            serde_json::to_value(python.validate().unwrap().options()).unwrap(),
            core
        );
    }
}

#[cfg(test)]
mod error_classes {
    use super::*;

    /// #438: every [`ErrorKind`] maps to one Python exception class, and only
    /// a failed run carries the step prefix.
    #[test]
    fn exception_class_follows_the_error_kind() {
        Python::attach(|py| {
            let table = [
                (ErrorKind::Usage, py.get_type::<ConfigError>(), "m"),
                (ErrorKind::Input, py.get_type::<PyValueError>(), "m"),
                (ErrorKind::Resource, py.get_type::<PyMemoryError>(), "m"),
                (
                    ErrorKind::Runtime,
                    py.get_type::<PyRuntimeError>(),
                    "step failed: m",
                ),
            ];
            for (kind, class, message) in table {
                let err = to_py(kind, "m".to_owned(), Some("step"));
                assert!(err.get_type(py).is(&class), "{kind:?}: {err}");
                assert_eq!(err.value(py).to_string(), message, "{kind:?}");
            }
        });
    }

    /// The mappers read the kind from core: a band whose convert refused an
    /// option is a `ConfigError`, not a failed pyramid build.
    #[test]
    fn a_band_convert_refusal_is_a_config_error() {
        Python::attach(|py| {
            let err = pyramid_error_to_py(PyramidError::band_convert(
                "a",
                ConvertError::AccumulateWithoutCluster,
            ));
            assert!(err.get_type(py).is(py.get_type::<ConfigError>()), "{err}");
        });
    }
}
