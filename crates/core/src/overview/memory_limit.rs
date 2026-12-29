//! How much memory this process may use: the machine's available memory, its
//! cgroup limits, and the `--memory-limit` and environment overrides.

/// Available system RAM in bytes for auto memory budgets — the convert-side
/// `Auto` profile (#294) and the export-side partition-wave preflight (#303)
/// share this probe so both honour the same override, container awareness and
/// fallback semantics.
///
/// Order of precedence:
/// 1. `TYLERTOO_AUTO_MEM_LIMIT_BYTES` env override (ops / testing knob — treat
///    the box as having this many bytes of available RAM);
/// 2. `min(cgroup memory headroom, /proc/meminfo MemAvailable)` — the cgroup
///    term is what makes the probe container-aware (#481): under Slurm, Docker
///    or k8s the machine figure can overstate the real budget by an order of
///    magnitude (a 160 GiB cgroup on a 2 TB node), which had `auto` pick
///    `speed` and OOM. "Headroom", not the bare limit: the decision happens
///    after pass 1 has already charged tens of GiB to the cgroup, so the
///    non-reclaimable part of the cgroup's current usage is subtracted — the
///    same sense as the machine term's `MemAvailable` (#485);
/// 3. `None` (callers fall back to a fixed conservative budget — see
///    [`MemoryBudget::remaining`]'s fallback allowance, which export's
///    wave sizing shares).
///
/// The machine/cgroup probe is computed once per process and cached (the
/// `TYLERTOO_AUTO_MEM_LIMIT_BYTES` override is not: it is read on every call,
/// so set it before a run starts, not during one). Only export reads it
/// (`export_budget`: its waves, its valve floors and the join's fits),
/// every input is process-global, and a cached figure also keeps the paired
/// "decide" and "log/assert" calls from disagreeing when `MemAvailable`
/// drifts between them. Convert sizes from its own uncached
/// `MemoryBudget::probe`.
///
/// Must NOT be called before the memory it should count as free is freed:
/// the first call freezes the figure, and a pre-scan call would cache a
/// near-empty-cgroup headroom that inflates every later `auto` decision.
/// Pre-scan checks (the #543 pass-1 memory preflight) use the uncached
/// [`probe_preflight_memory_limit`].
pub(super) fn available_memory_bytes() -> Option<u64> {
    #[cfg(test)]
    AVAILABLE_MEMORY_CALLS.with(|c| c.set(c.get() + 1));
    #[expect(
        clippy::disallowed_types,
        reason = "#455: cache the memory probe; fresh hard-limit preflights remain separate"
    )]
    static CACHED: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    available_memory_bytes_in(&CACHED, auto_mem_limit_override())
}

/// [`available_memory_bytes`] over an explicit cache and override. The
/// override is never cached: it is read on every call, so a long-lived
/// process (Python) that sets or clears `TYLERTOO_AUTO_MEM_LIMIT_BYTES`
/// after its first conversion is honoured, and a cached machine figure never
/// outlives the override that was in force when it was probed (found in the #708 work; the other env caches are #804).
#[expect(
    clippy::disallowed_types,
    reason = "#455: the memory probe cache, injectable so the override can be tested"
)]
fn available_memory_bytes_in(
    cache: &std::sync::OnceLock<Option<u64>>,
    over: Option<u64>,
) -> Option<u64> {
    over.or_else(|| *cache.get_or_init(probe_machine_memory_bytes))
}

#[cfg(test)]
thread_local! {
    /// Test seam: calls to [`available_memory_bytes`] made on this thread.
    /// Per-thread, so parallel tests that legitimately warm the process-wide
    /// cache cannot race an assertion that some code path never touched it.
    static AVAILABLE_MEMORY_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Test seam: how many times [`available_memory_bytes`] (and so its
/// process-wide cache) has been touched on the calling thread.
#[cfg(test)]
pub(super) fn available_memory_bytes_calls_on_this_thread() -> usize {
    AVAILABLE_MEMORY_CALLS.with(std::cell::Cell::get)
}

/// The `memory_limit` option's bytes (#876), 0 while no run has set one.
#[expect(
    clippy::disallowed_types,
    reason = "#876: the memory limit option is process-wide, like the probe it overrides"
)]
static MEMORY_LIMIT_OPTION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Set the `memory_limit` option's override, which every memory probe reads
/// first (#876). Options validation calls it
/// ([`super::convert::apply_run_resources`]); `None` keeps the current one.
///
/// shortcut: process-wide and sticky, so in one process (Python) a later
/// call without `memory_limit` keeps an earlier call's, and concurrent
/// runs share one; upgrade to a per-run budget threaded from the options
/// when callers mix limits in one process.
pub(super) fn set_memory_limit_option(bytes: Option<usize>) {
    if let Some(bytes) = bytes {
        MEMORY_LIMIT_OPTION.store(
            u64::try_from(bytes).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
    }
}

/// Whether the `memory_limit` option is a share ([`MemoryLimitSource::Share`]).
#[expect(
    clippy::disallowed_types,
    reason = "#548: it says what the process-wide memory limit option is"
)]
static MEMORY_SHARE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// This process runs one shard, and its `memory_limit` option is its share.
pub(super) fn set_memory_share() {
    MEMORY_SHARE.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub(super) fn memory_is_a_share() -> bool {
    MEMORY_SHARE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Test seam: the `memory_limit` option's bytes, 0 while unset.
#[cfg(test)]
pub(super) fn memory_limit_option() -> u64 {
    MEMORY_LIMIT_OPTION.load(std::sync::atomic::Ordering::Relaxed)
}

/// Whether the caller limits the memory a run with this `memory_limit` may
/// use: by the option, this call's or an earlier one's, or the environment.
pub fn memory_limit_in_force(memory_limit: Option<usize>) -> bool {
    memory_limit.is_some() || auto_mem_limit_override().is_some()
}

/// The memory override: the `memory_limit` option, else
/// `TYLERTOO_AUTO_MEM_LIMIT_BYTES` when set to a plain number.
fn auto_mem_limit_override() -> Option<u64> {
    mem_limit_override(
        MEMORY_LIMIT_OPTION.load(std::sync::atomic::Ordering::Relaxed),
        std::env::var("TYLERTOO_AUTO_MEM_LIMIT_BYTES")
            .ok()
            .as_deref(),
    )
}

/// [`auto_mem_limit_override`] on the option's bytes (0: unset) and the env
/// var's text (test seam).
fn mem_limit_override(option: u64, env: Option<&str>) -> Option<u64> {
    (option > 0)
        .then_some(option)
        .or_else(|| env?.trim().parse::<u64>().ok())
}

/// The uncached machine/cgroup probe, without the override: what the
/// process-wide cache holds.
fn probe_machine_memory_bytes() -> Option<u64> {
    release_retained_memory();
    let machine = read_proc_mem_available();
    let cgroup = cgroup_memory_limit_bytes();
    effective_available(machine, cgroup)
}

/// Return the allocator's freed but retained pages to the OS, so the probe
/// does not count memory the process has already let go (#876). mimalloc
/// (the CLI's and the wheel's allocator) purges freed pages only after its
/// purge delay (100 ms under `auto`, 1 s under `speed`), so a `tiles` export probed
/// right after the convert freed its pass-2 state counted 1-1.8 GiB of free
/// memory as held. glibc keeps freed chunks in its arenas until trimmed.
/// It runs once per process, with the cached probe; the export re-faults
/// what it releases (~50 ms a run).
///
/// One `mi_collect(true)`, on the calling thread: it frees that thread's
/// heap and purges the shared arenas' purgeable pages. Pages still owned by
/// a live pool worker's heap can stay until that worker reuses or collects
/// them. Linux only, the one platform whose probe reads anything.
fn release_retained_memory() {
    #[cfg(all(target_os = "linux", feature = "mimalloc", not(feature = "dhat-heap")))]
    {
        use libmimalloc_sys as _;
        extern "C" {
            fn mi_collect(force: bool);
        }
        // SAFETY: plain FFI call into mimalloc's own state; it takes no
        // pointers.
        unsafe { mi_collect(true) };
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: plain FFI call; it only returns free heap pages to the kernel.
    unsafe {
        libc::malloc_trim(0);
    }
}

/// Combine the machine-wide availability figure with the cgroup limit: the
/// budget is whichever is smaller, and either may be absent.
fn effective_available(machine: Option<u64>, cgroup: Option<u64>) -> Option<u64> {
    match (machine, cgroup) {
        (Some(m), Some(c)) => Some(m.min(c)),
        (only, None) | (None, only) => only,
    }
}

/// Record the binding cgroup budget in this operation's channel.
pub(super) fn memory_diagnostic(sink: &crate::diagnostics::Diagnostics) {
    record_memory_budget(
        sink,
        auto_mem_limit_override(),
        read_proc_mem_available(),
        cgroup_memory_limit_bytes(),
    );
}

/// [`memory_diagnostic`] over explicit figures. Under the
/// `TYLERTOO_AUTO_MEM_LIMIT_BYTES` override the cgroup sets no budget
/// ([`available_memory_bytes`]), so there is none to report.
fn record_memory_budget(
    sink: &crate::diagnostics::Diagnostics,
    over: Option<u64>,
    machine: Option<u64>,
    cgroup: Option<u64>,
) {
    if over.is_some() {
        return;
    }
    if let Some(limit) = cgroup.filter(|&limit| machine.is_none_or(|m| m > limit)) {
        sink.once(crate::diagnostics::Diagnostic::MemoryBudget {
            count: 1,
            machine,
            limit,
        });
    }
}

/// Where a pre-scan memory figure came from (#543). Only a real hard cgroup
/// limit — where going over means an OOM kill — may justify failing a run up
/// front; every other figure is advisory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MemoryLimitSource {
    /// The `memory_limit` option or `TYLERTOO_AUTO_MEM_LIMIT_BYTES`: what
    /// the caller lets the run use, not a statement about the box.
    Override,
    /// One shard's part of a machine that others run on beside it (#548):
    /// past it, a neighbour is killed.
    Share,
    /// `/proc/meminfo` `MemAvailable`: momentary, and excludes swap.
    MemAvailable,
    /// cgroup v2 `memory.max` / v1 `memory.limit_in_bytes`: the OOM-kill limit.
    CgroupMax,
    /// cgroup v2 `memory.high`: a throttle ceiling, not an OOM limit.
    CgroupHigh,
}

impl MemoryLimitSource {
    /// Whether exceeding this figure means the kernel kills the process.
    pub(super) fn is_hard(self) -> bool {
        matches!(self, Self::CgroupMax)
    }

    /// How user-facing messages name this figure.
    pub(super) fn describe(self) -> &'static str {
        match self {
            Self::Override => "--memory-limit / TYLERTOO_AUTO_MEM_LIMIT_BYTES override",
            Self::Share => "this shard's share of the machine's memory (`tylertoo shard-job` runs it alone, with all of it)",
            Self::MemAvailable => "available memory (MemAvailable)",
            Self::CgroupMax => "cgroup hard memory limit (memory.max)",
            Self::CgroupHigh => "cgroup memory.high throttle limit",
        }
    }
}

/// A pre-scan memory figure and the probe term that supplied it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MemoryLimit {
    pub(super) bytes: u64,
    pub(super) source: MemoryLimitSource,
}

/// Uncached, source-attributed memory probe for the #543 pass-1 preflight.
///
/// Same terms as [`available_memory_bytes`] (override, else the minimum of
/// `MemAvailable`, cgroup `memory.max` headroom and cgroup `memory.high`
/// headroom), but it (1) never reads or initializes that function's
/// process-wide cache — it runs before pass 1, and caching a pre-scan figure
/// would inflate every later `auto` decision (#485) — and (2) reports which
/// term binds, so the preflight can hard-error only against a real OOM limit.
/// On a tie the hard limit is reported. `None` when nothing could be probed
/// (e.g. macOS without the override).
pub(super) fn probe_preflight_memory_limit() -> Option<MemoryLimit> {
    probe_uncached_memory_limit(true)
}

/// Uncached figure past which the process is killed rather than throttled,
/// for export's dense-tile refusal (#665): the override, else the smaller of
/// `MemAvailable` and the cgroup hard-limit headroom.
///
/// Uncached because [`available_memory_bytes`] is frozen at its first call
/// and the refusal must see what the process holds when it checks. cgroup
/// `memory.high` is left out: going over it throttles and reclaims, it does
/// not kill.
pub(super) fn probe_oom_memory_limit() -> Option<MemoryLimit> {
    probe_uncached_memory_limit(false)
}

/// The two uncached probes above: the override, else the binding term of
/// `MemAvailable`, cgroup `memory.max` and, when `with_memory_high`, cgroup
/// `memory.high`.
fn probe_uncached_memory_limit(with_memory_high: bool) -> Option<MemoryLimit> {
    if let Some(bytes) = auto_mem_limit_override() {
        return Some(MemoryLimit {
            bytes,
            source: if memory_is_a_share() {
                MemoryLimitSource::Share
            } else {
                MemoryLimitSource::Override
            },
        });
    }
    let machine = read_proc_mem_available().map(|bytes| MemoryLimit {
        bytes,
        source: MemoryLimitSource::MemAvailable,
    });
    let [cg_max, cg_high] = if cfg!(target_os = "linux") {
        read_cgroup_memory_limits_by_source(std::path::Path::new("/"))
    } else {
        [None, None]
    };
    binding_memory_limit([machine, cg_max, cg_high.filter(|_| with_memory_high)])
}

/// The smallest of the probed figures (a hard limit wins a tie).
fn binding_memory_limit(candidates: [Option<MemoryLimit>; 3]) -> Option<MemoryLimit> {
    candidates
        .into_iter()
        .flatten()
        .min_by_key(|l| (l.bytes, !l.source.is_hard()))
}

/// [`read_cgroup_memory_limit`], split by source: `[hard (v2 memory.max or v1
/// limit_in_bytes), v2 memory.high]` headrooms. v2 first; v1 only when v2
/// reports neither.
fn read_cgroup_memory_limits_by_source(root: &std::path::Path) -> [Option<MemoryLimit>; 2] {
    let with = |source| move |bytes| MemoryLimit { bytes, source };
    let v2_max = read_cgroup_v2_headroom(root, &["memory.max"]);
    let v2_high = read_cgroup_v2_headroom(root, &["memory.high"]);
    let hard = if v2_max.is_none() && v2_high.is_none() {
        read_cgroup_v1_limit(root)
    } else {
        v2_max
    };
    [
        hard.map(with(MemoryLimitSource::CgroupMax)),
        v2_high.map(with(MemoryLimitSource::CgroupHigh)),
    ]
}

/// At or above this, a cgroup memory limit means "no limit". cgroup v1 writes a
/// sentinel (`u64::MAX` rounded down to a page multiple, typically
/// 9223372036854771712) instead of a word, and that is many orders of magnitude
/// past any real machine's RAM.
const CGROUP_UNLIMITED_SENTINEL: u64 = 1 << 60;

/// The memory limit (bytes) this process's cgroup imposes, if any.
///
/// Linux-only by construction: on other platforms the cgroup filesystem does
/// not exist, so the probe is skipped outright and the caller keeps the
/// machine figure (`None` on macOS, where `/proc/meminfo` is absent too).
fn cgroup_memory_limit_bytes() -> Option<u64> {
    if cfg!(target_os = "linux") {
        read_cgroup_memory_limit(std::path::Path::new("/"))
    } else {
        None
    }
}

/// Container-aware memory headroom under `root` (`/` in production; a tempdir
/// in tests). cgroup v2 first, then the v1 memory controller.
fn read_cgroup_memory_limit(root: &std::path::Path) -> Option<u64> {
    read_cgroup_v2_limit(root).or_else(|| read_cgroup_v1_limit(root))
}

/// cgroup v2: `/sys/fs/cgroup<path>/memory.{max,high}`, where `<path>` comes
/// from the `0::<path>` line of `/proc/self/cgroup`.
///
/// Both files bound the budget: `memory.max` is the hard limit (OOM kill),
/// `memory.high` the throttle ceiling systemd's `MemoryHigh=` and some Slurm
/// setups use — often with `memory.max` left at `max`, which made a
/// `memory.max`-only probe a no-op there (#485). The level's limit is the
/// smaller of the two.
fn read_cgroup_v2_limit(root: &std::path::Path) -> Option<u64> {
    read_cgroup_v2_headroom(root, &["memory.max", "memory.high"])
}

/// cgroup v2 headroom under the smallest of `files` along this process's path.
fn read_cgroup_v2_headroom(root: &std::path::Path, files: &[&str]) -> Option<u64> {
    read_cgroup_headroom(
        root,
        CgroupSelector::V2,
        "sys/fs/cgroup",
        files,
        "memory.current",
        &["inactive_file", "slab_reclaimable"],
    )
}

/// cgroup v1: `/sys/fs/cgroup/memory<path>/memory.limit_in_bytes`, where
/// `<path>` comes from the `memory`-controller line of `/proc/self/cgroup`.
///
/// Approximation: the v1 memory controller is assumed to be mounted at
/// `/sys/fs/cgroup/memory`. Distros that co-mount controllers expose it at a
/// combined directory instead (`/sys/fs/cgroup/memory,hugetlb`), usually with a
/// `memory` symlink beside it — where the symlink is absent, the probe simply
/// finds nothing and abstains (the machine figure is then the only term), which
/// is the same fail-soft behavior as a missing file. Parsing `/proc/mounts` to
/// find the real mount point would remove the approximation; v1 is legacy
/// enough that it has not been worth the extra failure surface.
fn read_cgroup_v1_limit(root: &std::path::Path) -> Option<u64> {
    read_cgroup_headroom(
        root,
        CgroupSelector::V1Memory,
        "sys/fs/cgroup/memory",
        &["memory.limit_in_bytes"],
        "memory.usage_in_bytes",
        &["total_inactive_file"],
    )
}

fn read_cgroup_headroom(
    root: &std::path::Path,
    selector: CgroupSelector,
    mount: &str,
    files: &[&str],
    usage: &str,
    reclaimable: &[&str],
) -> Option<u64> {
    let rel = proc_self_cgroup_path(root, selector).unwrap_or_default();
    let binding = min_limit_along_path(&root.join(mount), &rel, files)?;
    Some(subtract_unreclaimable_usage(
        binding.bytes,
        &binding.dir,
        usage,
        reclaimable,
    ))
}

/// Turn a cgroup *limit* into the *headroom* left under it (#485).
///
/// The machine term of the probe is `MemAvailable` — what is still obtainable —
/// while a cgroup limit is a ceiling that the process may already be sitting
/// near: the `auto` decisions run after pass 1 has charged tens of GiB to the
/// cgroup, so the bare limit is systematically optimistic. Subtract the part of
/// current usage that cannot be reclaimed under pressure: current usage minus
/// the reclaimable page cache / slab reported by `memory.stat`.
///
/// Fail-soft: if either the usage file or `memory.stat` cannot be read, no
/// adjustment is made and the bare limit is returned — a probe must never turn
/// a missing file into a wrong (tiny) budget.
fn subtract_unreclaimable_usage(
    limit: u64,
    dir: &std::path::Path,
    usage_file: &str,
    reclaimable_keys: &[&str],
) -> u64 {
    let Some(usage) = read_u64_file(&dir.join(usage_file)) else {
        return limit;
    };
    let Some(reclaimable) = sum_stat_keys(&dir.join("memory.stat"), reclaimable_keys) else {
        return limit;
    };
    limit.saturating_sub(usage.saturating_sub(reclaimable))
}

/// A whole-file `u64` (`memory.current`, `memory.usage_in_bytes`). `None` when
/// the file is missing or does not hold a plain number.
fn read_u64_file(path: &std::path::Path) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Sum the named keys of a `key value`-per-line `memory.stat`. `None` only when
/// the file cannot be read; keys that are absent or unparseable contribute 0,
/// which biases the result toward a smaller (safer) headroom figure.
fn sum_stat_keys(path: &std::path::Path, keys: &[&str]) -> Option<u64> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut total: u64 = 0;
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(key), Some(value)) = (fields.next(), fields.next()) else {
            continue;
        };
        if keys.contains(&key) {
            total = total.saturating_add(value.parse().unwrap_or(0));
        }
    }
    Some(total)
}

/// Which `/proc/self/cgroup` line to pick.
#[derive(Clone, Copy)]
pub(super) enum CgroupSelector {
    /// The unified-hierarchy line: `0::<path>` (empty controller list).
    V2,
    /// A v1 line whose controller list contains `memory`.
    V1Memory,
}

/// The cgroup path this process belongs to, per `/proc/self/cgroup`
/// (`hierarchy-ID:controller-list:path`). `None` when the file is missing or
/// carries no matching line.
pub(super) fn proc_self_cgroup_path(
    root: &std::path::Path,
    want: CgroupSelector,
) -> Option<String> {
    let text = std::fs::read_to_string(root.join("proc/self/cgroup")).ok()?;
    text.lines().find_map(|line| {
        let mut parts = line.splitn(3, ':');
        let hierarchy = parts.next()?;
        let controllers = parts.next()?;
        let path = parts.next()?;
        let selected = match want {
            CgroupSelector::V2 => hierarchy == "0" && controllers.is_empty(),
            CgroupSelector::V1Memory => controllers.split(',').any(|c| c == "memory"),
        };
        selected.then(|| path.to_string())
    })
}

/// The binding cgroup limit: its value and the directory that supplied it (the
/// usage/stat files of that same level are what the headroom adjustment reads).
struct BindingCgroupLimit {
    dir: std::path::PathBuf,
    bytes: u64,
}

/// The smallest limit written in any of `files` at `base` or any directory
/// along `rel`, with the directory it came from.
///
/// cgroup v2 enforces the **minimum** limit over the whole chain — an
/// ancestor's tighter `memory.max` binds a child that set none — so the
/// effective limit is the min over the path, not the leaf's value. `None` when
/// every level is unlimited, absent or unparseable, and also when `rel`
/// contains a `..` component: a path that would escape the mount root means the
/// probe cannot trust what it is reading, so it abstains rather than reporting
/// some other cgroup's limit.
fn min_limit_along_path(
    base: &std::path::Path,
    rel: &str,
    files: &[&str],
) -> Option<BindingCgroupLimit> {
    let mut dir = base.to_path_buf();
    let mut best = level_limit(&dir, files);
    for component in rel.split('/') {
        if component.is_empty() || component == "." {
            continue;
        }
        if component == ".." {
            return None;
        }
        dir.push(component);
        best = match (best, level_limit(&dir, files)) {
            (Some(a), Some(b)) => Some(if b.bytes < a.bytes { b } else { a }),
            (only, None) | (None, only) => only,
        };
    }
    best
}

/// The limit one cgroup directory imposes: the smallest of `files` that holds a
/// real value (v2 has two — the hard `memory.max` and the throttle
/// `memory.high`), or `None` when the level sets none.
fn level_limit(dir: &std::path::Path, files: &[&str]) -> Option<BindingCgroupLimit> {
    files
        .iter()
        .filter_map(|file| parse_cgroup_limit(&dir.join(file)))
        .min()
        .map(|bytes| BindingCgroupLimit {
            dir: dir.to_path_buf(),
            bytes,
        })
}

/// One cgroup limit file: a byte count, or `None` for `max`, the v1 "unlimited"
/// sentinel, a missing file, or anything unparseable (never panics — a probe
/// must not be able to fail a conversion).
///
/// `0` is a real limit, not "unset": a cgroup with `memory.high` (or
/// `memory.max`) at 0 is throttled to nothing, and reporting it as such forces
/// the bounded path — the fail-safe direction.
fn parse_cgroup_limit(path: &std::path::Path) -> Option<u64> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: u64 = text.trim().parse().ok()?;
    (value < CGROUP_UNLIMITED_SENTINEL).then_some(value)
}

#[cfg(target_os = "linux")]
fn read_proc_mem_available() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    for line in text.lines() {
        // Format: "MemAvailable:   12345678 kB"
        if let Some(rest) = line.strip_prefix("MemAvailable:") {
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kb.saturating_mul(1024));
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn read_proc_mem_available() -> Option<u64> {
    None
}

/// Unit tests for the container-aware memory probe (#481).
///
/// Every reader takes a filesystem root so these build fake `/proc` + `/sys`
/// trees in a tempdir — the tests are therefore platform-independent and run
/// on macOS, where the real cgroup paths do not exist.
#[cfg(test)]
mod cgroup_tests {
    use super::*;

    /// #665: on Linux `/proc/meminfo` always answers, so export's dense-tile
    /// refusal always has a figure, and never cgroup `memory.high`, which
    /// throttles rather than kills.
    #[cfg(target_os = "linux")]
    #[test]
    fn probe_oom_memory_limit_reads_the_machine_without_memory_high() {
        let limit = probe_oom_memory_limit().expect("Linux has /proc/meminfo");
        assert!(limit.bytes > 0);
        assert_ne!(limit.source, MemoryLimitSource::CgroupHigh);
    }
    use std::fs;
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;

    const GIB: u64 = 1024 * 1024 * 1024;

    /// This process's `RssAnon`, in bytes.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn rss_anon_bytes() -> u64 {
        let status = fs::read_to_string("/proc/self/status").unwrap();
        let kib = status
            .lines()
            .find_map(|l| l.strip_prefix("RssAnon:"))
            .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
            .unwrap();
        kib << 10
    }

    /// #876: a `tiles` run probes its export budget just after the convert
    /// freed its pass-2 state, and the allocator still held those pages, so
    /// up to ~1.8 GiB of free memory counted as used and z13 spilled. The
    /// probe returns them first. 128 MiB of 32 KiB chunks, each pinned by a
    /// kept 64 B neighbour so glibc cannot trim them on free. When the
    /// allocator returned them anyway (glibc serving the chunks by `mmap`),
    /// there is nothing to check.
    #[test]
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn the_probe_returns_freed_heap_pages_before_it_reads() {
        // RSS is per process: a parallel test's allocation would hide the release.
        if !crate::overview::stream::tests::run_alone_in(
            module_path!(),
            "the_probe_returns_freed_heap_pages_before_it_reads",
        ) {
            return;
        }
        const TOTAL: u64 = 128 << 20;
        let base = rss_anon_bytes();
        let mut kept = Vec::new();
        let freed: Vec<Vec<u8>> = (0..TOTAL / (32 << 10))
            .map(|_| {
                let chunk = vec![1u8; 32 << 10];
                kept.push(vec![1u8; 64]);
                chunk
            })
            .collect();
        drop(freed);
        let before = rss_anon_bytes();
        let retained = before.saturating_sub(base);
        if retained < TOTAL / 2 {
            eprintln!(
                "the allocator kept {} MiB after the free; nothing to release",
                retained >> 20
            );
            return;
        }
        let _ = probe_machine_memory_bytes();
        let released = before.saturating_sub(rss_anon_bytes());
        assert!(released >= TOTAL / 2, "released {} MiB", released >> 20);
        drop(kept);
    }

    /// #876: the `memory_limit` option wins over the env var, which wins
    /// over the probe; an env value that is not a number is ignored.
    #[test]
    fn the_memory_limit_option_wins_over_the_env_var() {
        assert_eq!(mem_limit_override(5 << 30, Some("1024")), Some(5 << 30));
        assert_eq!(mem_limit_override(0, Some(" 1024 ")), Some(1024));
        assert_eq!(mem_limit_override(0, Some("24G")), None);
        assert_eq!(mem_limit_override(0, None), None);
    }

    /// The env override is not frozen by the cache: set after the cache is
    /// populated it wins, and cleared again the cached figure returns. This
    /// is what made Python's later `TYLERTOO_AUTO_MEM_LIMIT_BYTES` a no-op.
    #[test]
    #[expect(clippy::disallowed_types, reason = "#455: exercises the probe cache")]
    fn override_is_honoured_after_the_cache_is_populated() {
        let cache = std::sync::OnceLock::new();
        assert_eq!(available_memory_bytes_in(&cache, None), cache_value(&cache));
        let machine = *cache.get().unwrap();
        assert_eq!(
            available_memory_bytes_in(&cache, Some(1 << 20)),
            Some(1 << 20)
        );
        assert_eq!(available_memory_bytes_in(&cache, None), machine);
    }

    #[expect(clippy::disallowed_types, reason = "#455: exercises the probe cache")]
    fn cache_value(cache: &std::sync::OnceLock<Option<u64>>) -> Option<u64> {
        *cache.get().unwrap()
    }

    /// Write `contents` to `root/rel`, creating parent directories.
    fn write_file(root: &Path, rel: &str, contents: &str) -> PathBuf {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        path
    }

    /// A fake root with a cgroup-v2 `/proc/self/cgroup` line for `path`.
    fn v2_root(path: &str) -> TempDir {
        let dir = TempDir::new().unwrap();
        write_file(dir.path(), "proc/self/cgroup", &format!("0::{path}\n"));
        dir
    }

    #[test]
    fn v2_leaf_limit_is_used() {
        let dir = v2_root("/slurm/job_42");
        write_file(
            dir.path(),
            "sys/fs/cgroup/slurm/job_42/memory.max",
            "171798691840\n",
        );
        assert_eq!(
            read_cgroup_memory_limit(dir.path()),
            Some(160 * GIB),
            "a leaf memory.max must be reported as the cgroup limit"
        );
    }

    #[test]
    fn v2_ancestor_limit_binds_when_leaf_is_max() {
        let dir = v2_root("/slurm/job_42");
        write_file(
            dir.path(),
            "sys/fs/cgroup/slurm/memory.max",
            "171798691840\n",
        );
        write_file(dir.path(), "sys/fs/cgroup/slurm/job_42/memory.max", "max\n");
        assert_eq!(
            read_cgroup_memory_limit(dir.path()),
            Some(160 * GIB),
            "an unlimited leaf must inherit the nearest limited ancestor"
        );
    }

    #[test]
    fn v2_takes_the_minimum_along_the_path() {
        let dir = v2_root("/slurm/job_42");
        // Ancestor is tighter than the leaf: cgroup v2 enforces the minimum.
        write_file(dir.path(), "sys/fs/cgroup/memory.max", "max\n");
        write_file(dir.path(), "sys/fs/cgroup/slurm/memory.max", "1073741824\n");
        write_file(
            dir.path(),
            "sys/fs/cgroup/slurm/job_42/memory.max",
            "171798691840\n",
        );
        assert_eq!(
            read_cgroup_memory_limit(dir.path()),
            Some(GIB),
            "the tightest limit along the path must win"
        );
    }

    /// #543: the preflight probe splits the cgroup figure by source, so the
    /// hard `memory.max` and the throttle `memory.high` stay distinguishable.
    #[test]
    fn preflight_limits_split_v2_max_and_high() {
        let dir = v2_root("/slurm/job_42");
        write_file(
            dir.path(),
            "sys/fs/cgroup/slurm/memory.max",
            "171798691840\n",
        );
        write_file(
            dir.path(),
            "sys/fs/cgroup/slurm/job_42/memory.high",
            "107374182400\n",
        );
        assert_eq!(
            read_cgroup_memory_limits_by_source(dir.path()),
            [
                Some(MemoryLimit {
                    bytes: 160 * GIB,
                    source: MemoryLimitSource::CgroupMax,
                }),
                Some(MemoryLimit {
                    bytes: 100 * GIB,
                    source: MemoryLimitSource::CgroupHigh,
                }),
            ]
        );
        // The auto probe's combined figure is unchanged: the lower of the two.
        assert_eq!(read_cgroup_memory_limit(dir.path()), Some(100 * GIB));
    }

    /// #543: a v1 `memory.limit_in_bytes` is a hard (OOM) limit.
    #[test]
    fn preflight_limits_treat_v1_as_hard() {
        let dir = TempDir::new().unwrap();
        write_file(dir.path(), "proc/self/cgroup", "7:memory:/slurm/job_42\n");
        write_file(
            dir.path(),
            "sys/fs/cgroup/memory/slurm/job_42/memory.limit_in_bytes",
            "171798691840\n",
        );
        assert_eq!(
            read_cgroup_memory_limits_by_source(dir.path()),
            [
                Some(MemoryLimit {
                    bytes: 160 * GIB,
                    source: MemoryLimitSource::CgroupMax,
                }),
                None,
            ]
        );
    }

    /// #543: the binding preflight figure is the smallest, reported with its
    /// source; a hard limit wins a tie.
    #[test]
    fn preflight_binding_limit_is_the_minimum_with_its_source() {
        let l = |bytes, source| Some(MemoryLimit { bytes, source });
        assert_eq!(
            binding_memory_limit([
                l(50, MemoryLimitSource::MemAvailable),
                l(80, MemoryLimitSource::CgroupMax),
                None,
            ]),
            l(50, MemoryLimitSource::MemAvailable)
        );
        assert_eq!(
            binding_memory_limit([
                l(80, MemoryLimitSource::MemAvailable),
                l(80, MemoryLimitSource::CgroupMax),
                l(90, MemoryLimitSource::CgroupHigh),
            ]),
            l(80, MemoryLimitSource::CgroupMax)
        );
        assert_eq!(binding_memory_limit([None, None, None]), None);
    }

    #[test]
    fn v2_all_max_is_unlimited() {
        let dir = v2_root("/slurm/job_42");
        write_file(dir.path(), "sys/fs/cgroup/memory.max", "max\n");
        write_file(dir.path(), "sys/fs/cgroup/slurm/memory.max", "max\n");
        write_file(dir.path(), "sys/fs/cgroup/slurm/job_42/memory.max", "max\n");
        assert_eq!(read_cgroup_memory_limit(dir.path()), None);
    }

    #[test]
    fn v2_root_cgroup_without_proc_file_still_reads_the_mount_root() {
        let dir = TempDir::new().unwrap();
        write_file(dir.path(), "sys/fs/cgroup/memory.max", "171798691840\n");
        assert_eq!(
            read_cgroup_memory_limit(dir.path()),
            Some(160 * GIB),
            "a missing /proc/self/cgroup must not hide the mount-root limit"
        );
    }

    #[test]
    fn v1_limit_is_used() {
        let dir = TempDir::new().unwrap();
        write_file(dir.path(), "proc/self/cgroup", "7:memory:/slurm/job_42\n");
        write_file(
            dir.path(),
            "sys/fs/cgroup/memory/slurm/job_42/memory.limit_in_bytes",
            "171798691840\n",
        );
        assert_eq!(read_cgroup_memory_limit(dir.path()), Some(160 * GIB));
    }

    #[test]
    fn v1_controller_root_limit_is_used_without_a_proc_path() {
        let dir = TempDir::new().unwrap();
        write_file(
            dir.path(),
            "sys/fs/cgroup/memory/memory.limit_in_bytes",
            "171798691840",
        );
        assert_eq!(read_cgroup_memory_limit(dir.path()), Some(160 * GIB));
    }

    #[test]
    fn v1_unlimited_sentinel_is_none() {
        let dir = TempDir::new().unwrap();
        write_file(
            dir.path(),
            "sys/fs/cgroup/memory/memory.limit_in_bytes",
            "9223372036854771712\n",
        );
        assert_eq!(
            read_cgroup_memory_limit(dir.path()),
            None,
            "the v1 'unlimited' sentinel must not be treated as a real limit"
        );
    }

    #[test]
    fn absent_files_are_none() {
        let dir = TempDir::new().unwrap();
        assert_eq!(read_cgroup_memory_limit(dir.path()), None);
    }

    // --- memory.high (#485, S2-2) ---------------------------------------

    #[test]
    fn v2_memory_high_binds_when_max_is_unlimited() {
        // systemd MemoryHigh= / some Slurm setups throttle via memory.high and
        // leave memory.max at "max" — a memory.max-only probe was a no-op there.
        let dir = v2_root("/user.slice/job");
        write_file(
            dir.path(),
            "sys/fs/cgroup/user.slice/job/memory.max",
            "max\n",
        );
        write_file(
            dir.path(),
            "sys/fs/cgroup/user.slice/job/memory.high",
            "171798691840\n",
        );
        assert_eq!(read_cgroup_memory_limit(dir.path()), Some(160 * GIB));
    }

    #[test]
    fn v2_takes_the_lower_of_max_and_high() {
        let dir = v2_root("/user.slice/job");
        write_file(
            dir.path(),
            "sys/fs/cgroup/user.slice/job/memory.max",
            "171798691840\n",
        );
        write_file(
            dir.path(),
            "sys/fs/cgroup/user.slice/job/memory.high",
            "1073741824\n",
        );
        assert_eq!(
            read_cgroup_memory_limit(dir.path()),
            Some(GIB),
            "the throttle ceiling binds below the hard limit"
        );
        // …and an ancestor's memory.high still binds a leaf that set neither.
        let dir = v2_root("/user.slice/job");
        write_file(
            dir.path(),
            "sys/fs/cgroup/user.slice/memory.high",
            "1073741824\n",
        );
        assert_eq!(read_cgroup_memory_limit(dir.path()), Some(GIB));
    }

    // --- headroom: limit minus non-reclaimable usage (#485, S2-1) -------

    #[test]
    fn v2_subtracts_non_reclaimable_current_usage() {
        let dir = v2_root("/slurm/job_42");
        let cg = "sys/fs/cgroup/slurm/job_42";
        write_file(dir.path(), &format!("{cg}/memory.max"), "171798691840\n");
        write_file(
            dir.path(),
            &format!("{cg}/memory.current"),
            &(100 * GIB).to_string(),
        );
        write_file(
            dir.path(),
            &format!("{cg}/memory.stat"),
            &format!(
                "anon {}\ninactive_file {}\nslab_reclaimable {}\nslab_unreclaimable {}\n",
                70 * GIB,
                20 * GIB,
                10 * GIB,
                GIB
            ),
        );
        // 160 GiB limit − (100 GiB used − 30 GiB reclaimable) = 90 GiB.
        assert_eq!(read_cgroup_memory_limit(dir.path()), Some(90 * GIB));
    }

    #[test]
    fn v2_usage_is_read_from_the_binding_level() {
        // The ancestor's limit binds, so the ancestor's usage is what counts —
        // reading the leaf's (smaller) usage would overstate the headroom.
        let dir = v2_root("/slurm/job_42");
        write_file(
            dir.path(),
            "sys/fs/cgroup/slurm/memory.max",
            &(8 * GIB).to_string(),
        );
        write_file(
            dir.path(),
            "sys/fs/cgroup/slurm/memory.current",
            &(6 * GIB).to_string(),
        );
        write_file(
            dir.path(),
            "sys/fs/cgroup/slurm/memory.stat",
            "inactive_file 0\n",
        );
        write_file(
            dir.path(),
            "sys/fs/cgroup/slurm/job_42/memory.max",
            &(64 * GIB).to_string(),
        );
        write_file(
            dir.path(),
            "sys/fs/cgroup/slurm/job_42/memory.current",
            &(1024 * 1024).to_string(),
        );
        write_file(
            dir.path(),
            "sys/fs/cgroup/slurm/job_42/memory.stat",
            "inactive_file 0\n",
        );
        assert_eq!(read_cgroup_memory_limit(dir.path()), Some(2 * GIB));
    }

    #[test]
    fn v2_unreadable_usage_or_stat_leaves_the_limit_alone() {
        // memory.current present, memory.stat missing → no adjustment.
        let dir = v2_root("/slurm/job_42");
        let cg = "sys/fs/cgroup/slurm/job_42";
        write_file(dir.path(), &format!("{cg}/memory.max"), "171798691840\n");
        write_file(
            dir.path(),
            &format!("{cg}/memory.current"),
            &(100 * GIB).to_string(),
        );
        assert_eq!(read_cgroup_memory_limit(dir.path()), Some(160 * GIB));

        // memory.stat present, memory.current missing → no adjustment either.
        let dir = v2_root("/slurm/job_42");
        write_file(dir.path(), &format!("{cg}/memory.max"), "171798691840\n");
        write_file(
            dir.path(),
            &format!("{cg}/memory.stat"),
            "inactive_file 0\n",
        );
        assert_eq!(read_cgroup_memory_limit(dir.path()), Some(160 * GIB));
    }

    #[test]
    fn usage_above_the_limit_saturates_to_zero() {
        let dir = v2_root("/slurm/job_42");
        let cg = "sys/fs/cgroup/slurm/job_42";
        write_file(dir.path(), &format!("{cg}/memory.max"), &GIB.to_string());
        write_file(
            dir.path(),
            &format!("{cg}/memory.current"),
            &(4 * GIB).to_string(),
        );
        write_file(
            dir.path(),
            &format!("{cg}/memory.stat"),
            "inactive_file 0\n",
        );
        assert_eq!(
            read_cgroup_memory_limit(dir.path()),
            Some(0),
            "an over-budget cgroup reports no headroom, never an underflowed one"
        );
    }

    #[test]
    fn v1_subtracts_total_inactive_file() {
        let dir = TempDir::new().unwrap();
        write_file(dir.path(), "proc/self/cgroup", "7:memory:/slurm/job_42\n");
        let cg = "sys/fs/cgroup/memory/slurm/job_42";
        write_file(
            dir.path(),
            &format!("{cg}/memory.limit_in_bytes"),
            "171798691840\n",
        );
        write_file(
            dir.path(),
            &format!("{cg}/memory.usage_in_bytes"),
            &(100 * GIB).to_string(),
        );
        write_file(
            dir.path(),
            &format!("{cg}/memory.stat"),
            &format!("cache {}\ntotal_inactive_file {}\n", 40 * GIB, 30 * GIB),
        );
        // 160 GiB − (100 GiB − 30 GiB) = 90 GiB.
        assert_eq!(read_cgroup_memory_limit(dir.path()), Some(90 * GIB));
    }

    // --- hardening (#485, S3-2 / S3-3) ----------------------------------

    #[test]
    fn zero_limit_is_a_real_limit() {
        let dir = v2_root("/slurm/job_42");
        write_file(dir.path(), "sys/fs/cgroup/slurm/job_42/memory.high", "0\n");
        assert_eq!(
            read_cgroup_memory_limit(dir.path()),
            Some(0),
            "a zero limit must force the bounded path, not read as 'unlimited'"
        );
    }

    #[test]
    fn dot_dot_in_the_cgroup_path_makes_the_probe_abstain() {
        let dir = v2_root("/slurm/../other/job");
        write_file(
            dir.path(),
            "sys/fs/cgroup/memory.max",
            &(8 * GIB).to_string(),
        );
        write_file(
            dir.path(),
            "sys/fs/cgroup/other/job/memory.max",
            &(4 * GIB).to_string(),
        );
        assert_eq!(
            read_cgroup_memory_limit(dir.path()),
            None,
            "a path that could escape the mount root must not yield a limit"
        );
    }

    #[test]
    fn garbage_content_is_none_without_panicking() {
        let dir = TempDir::new().unwrap();
        write_file(dir.path(), "proc/self/cgroup", "not a cgroup file at all\n");
        write_file(
            dir.path(),
            "sys/fs/cgroup/memory.max",
            "\u{1f600} not a number",
        );
        write_file(
            dir.path(),
            "sys/fs/cgroup/memory/memory.limit_in_bytes",
            "-1",
        );
        assert_eq!(read_cgroup_memory_limit(dir.path()), None);
    }

    #[test]
    fn effective_available_takes_the_minimum() {
        // The #481 case: 2 TB machine, 160 GiB cgroup.
        assert_eq!(
            effective_available(Some(2048 * GIB), Some(160 * GIB)),
            Some(160 * GIB),
            "the cgroup limit must cap the machine figure"
        );
        assert_eq!(
            effective_available(Some(8 * GIB), Some(160 * GIB)),
            Some(8 * GIB)
        );
        assert_eq!(effective_available(Some(8 * GIB), None), Some(8 * GIB));
        assert_eq!(effective_available(None, Some(160 * GIB)), Some(160 * GIB));
        assert_eq!(effective_available(None, None), None);
    }

    #[test]
    fn memory_budget_diagnostic_names_the_cgroup_only_when_it_binds() {
        let budget = |over, machine, cgroup| {
            let sink = crate::diagnostics::Diagnostics::default();
            record_memory_budget(&sink, over, machine, cgroup);
            sink.snapshot()
        };
        assert_eq!(budget(None, Some(8 * GIB), Some(GIB)).len(), 1);
        assert!(budget(None, Some(GIB), Some(8 * GIB)).is_empty());
        assert!(
            budget(Some(4 * GIB), Some(8 * GIB), Some(GIB)).is_empty(),
            "the TYLERTOO_AUTO_MEM_LIMIT_BYTES override, not the cgroup, sets the budget"
        );
    }
}
