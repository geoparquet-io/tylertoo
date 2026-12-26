use tylertoo_core::MemoryProfile;

/// Apply the frontend allocator policy for the lifetime of the returned guard.
///
/// How long mimalloc keeps freed pages: not at all under `bounded`, 100 ms
/// under `auto` or a memory limit, else its own 1 s. While guards overlap, the shortest
/// delay holds; the last one dropped restores the prior setting. Builds using
/// the system allocator or dhat do nothing.
///
/// PERF (#870): at `--memory-limit 1G` a segments export held 1.1 GB for 0.3
/// live, all of it freed within the last second. 100 ms holds 0.9 GB; purging
/// at once costs a quarter more time.
///
/// PERF (#922): on 64 cores a second is a tenth of an `auto` run, and the pages
/// freed in it were 0.8 GB of the peak on NZ, Mato Grosso and Moldova parcels.
#[must_use = "the purge setting is restored when the guard drops"]
pub fn apply_memory_profile_allocator(
    profile: MemoryProfile,
    memory_limit: Option<usize>,
) -> AllocatorGuard {
    let limited = tylertoo_core::internal::memory_limit_in_force(memory_limit);
    let delay = purge_delay(profile, limited);
    if let Some(delay) = delay {
        lock().enter(delay, backend::get, backend::set);
        // Pages freed so far wait out the delay before, and hold up later ones.
        backend::purge();
    }
    AllocatorGuard { delay }
}

/// Holds a purge delay; restores the one before on drop, even on panic.
pub struct AllocatorGuard {
    delay: Option<i64>,
}

impl Drop for AllocatorGuard {
    fn drop(&mut self) {
        if let Some(delay) = self.delay {
            lock().exit(delay, backend::set);
        }
    }
}

/// The policy decision in milliseconds, compiled in every configuration so
/// `--all-features` (dhat) CI still tests it.
fn purge_delay(profile: MemoryProfile, limited: bool) -> Option<i64> {
    match profile {
        MemoryProfile::Bounded => Some(0),
        MemoryProfile::Auto => Some(100),
        _ => limited.then_some(100),
    }
}

/// The delays of the live guards, and the setting to restore after the last.
struct Scope {
    live: Vec<i64>,
    saved: i64,
}

impl Scope {
    fn enter(&mut self, delay: i64, get: impl FnOnce() -> i64, set: impl FnOnce(i64)) {
        if self.live.is_empty() {
            self.saved = get();
        }
        self.live.push(delay);
        set(self.delay());
    }

    fn exit(&mut self, delay: i64, set: impl FnOnce(i64)) {
        if let Some(i) = self.live.iter().position(|&d| d == delay) {
            self.live.swap_remove(i);
        }
        set(self.delay());
    }

    /// The shortest of the live delays and the saved one. A negative one
    /// never purges.
    fn delay(&self) -> i64 {
        let saved = (self.live.is_empty() || self.saved >= 0).then_some(self.saved);
        (self.live.iter().copied().chain(saved))
            .min()
            .unwrap_or(self.saved)
    }
}

fn lock() -> std::sync::MutexGuard<'static, Scope> {
    static SCOPE: std::sync::Mutex<Scope> = std::sync::Mutex::new(Scope {
        live: Vec::new(),
        saved: 0,
    });
    // The state stays consistent across a panic, so a poisoned lock is usable.
    SCOPE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(all(
    any(target_env = "musl", feature = "mimalloc"),
    not(feature = "dhat-heap")
))]
mod backend {
    // Retain mimalloc's native link edge in library consumers too.
    use mimalloc as _;
    extern "C" {
        fn mi_collect(force: bool);
        fn mi_option_get(option: std::ffi::c_int) -> std::ffi::c_long;
        fn mi_option_set(option: std::ffi::c_int, value: std::ffi::c_long);
    }
    pub(super) fn purge() {
        // SAFETY: a call into mimalloc's own state; no pointers.
        unsafe { mi_collect(true) };
    }

    // libmimalloc-sys 0.1.49, c_src/mimalloc/{v2,v3}/include/mimalloc.h:
    // mi_option_purge_delay = 15. Local bindings avoid `extended`'s cty dep.
    const PURGE_DELAY: std::ffi::c_int = 15;

    pub(super) fn get() -> i64 {
        // SAFETY: valid option id; no pointers.
        i64::from(unsafe { mi_option_get(PURGE_DELAY) })
    }
    pub(super) fn set(value: i64) {
        // SAFETY: valid option id and delay in milliseconds; no pointers.
        unsafe { mi_option_set(PURGE_DELAY, value as std::ffi::c_long) };
    }
}

#[cfg(not(all(
    any(target_env = "musl", feature = "mimalloc"),
    not(feature = "dhat-heap")
)))]
mod backend {
    pub(super) fn get() -> i64 {
        0
    }
    pub(super) fn set(_: i64) {}
    pub(super) fn purge() {}
}

#[cfg(test)]
mod policy_tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn bounded_purges_at_once_and_auto_or_a_limit_soon() {
        use MemoryProfile::{Auto, Bounded, Speed};
        for limited in [false, true] {
            assert_eq!(purge_delay(Bounded, limited), Some(0));
            assert_eq!(purge_delay(Auto, limited), Some(100));
            assert_eq!(purge_delay(Speed, limited), limited.then_some(100));
        }
    }

    /// The delay in force after each step, over a prior setting.
    fn run(prior: i64, steps: &[(char, i64)]) -> Vec<i64> {
        let delay = Cell::new(prior);
        let mut scope = Scope {
            live: Vec::new(),
            saved: 0,
        };
        (steps.iter())
            .map(|&(step, d)| {
                match step {
                    '+' => scope.enter(d, || delay.get(), |v| delay.set(v)),
                    _ => scope.exit(d, |v| delay.set(v)),
                }
                delay.get()
            })
            .collect()
    }

    #[test]
    fn overlapping_scopes_hold_the_shortest_delay_and_restore_the_first() {
        // In any order of exits, and again after a full cycle.
        let steps = [('+', 100), ('+', 0), ('+', 0), ('-', 0), ('-', 100)];
        let steps = [
            &steps[..],
            &[('-', 0), ('+', 0), ('+', 100), ('-', 0), ('-', 100)],
        ]
        .concat();
        let held = [100, 0, 0, 0, 0, 1000, 0, 0, 100, 1000];
        assert_eq!(run(1000, &steps), held);
        // The user's own shorter delay stays; never purging does not.
        assert_eq!(run(10, &[('+', 100), ('-', 100)]), [10, 10]);
        assert_eq!(run(-1, &[('+', 100), ('-', 100)]), [100, -1]);
    }
}

#[cfg(all(
    test,
    any(target_env = "musl", feature = "mimalloc"),
    not(feature = "dhat-heap")
))]
mod tests {
    use super::*;

    #[test]
    fn guards_set_then_restore_the_real_option() {
        // One test owns this process-global option.
        let before = backend::get();
        // Set the bundled default explicitly so an environment override cannot
        // mask a missing Bounded write (e.g. MIMALLOC_PURGE_DELAY=0).
        backend::set(1000);
        drop(apply_memory_profile_allocator(MemoryProfile::Auto, None));
        assert_eq!(backend::get(), 1000);
        {
            let _outer = apply_memory_profile_allocator(MemoryProfile::Bounded, None);
            assert_eq!(backend::get(), 0);
            drop(apply_memory_profile_allocator(MemoryProfile::Bounded, None));
            assert_eq!(backend::get(), 0, "outer guard still alive");
            drop(apply_memory_profile_allocator(
                MemoryProfile::Speed,
                Some(1 << 30),
            ));
            assert_eq!(backend::get(), 0, "a limit leaves a live Bounded alone");
        }
        assert_eq!(backend::get(), 1000);
        {
            let _limited = apply_memory_profile_allocator(MemoryProfile::Auto, Some(1 << 30));
            assert_eq!(backend::get(), 100);
        }
        assert_eq!(backend::get(), 1000);
        backend::set(before);
    }
}
