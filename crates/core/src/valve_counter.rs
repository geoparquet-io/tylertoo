//! Test-only work accounting, isolated in a private Rayon pool like `gzip_counter`.
//! Thread locals avoid diagnostic globals and include nested Rayon work.
use std::cell::RefCell;

#[derive(Clone, Debug, Default)]
pub(crate) struct Counts {
    pub parts_interact: usize,
    pub rings_quantized: usize,
    /// Box sweeps over a merged feature's parts in dense mode (#908).
    pub part_sweeps: usize,
    /// Merged features whose parts were checked on rayon's workers.
    pub forked_part_checks: usize,
    pub coalesce_calls: usize,
    /// Source geometries a tile gave back once a pass had drawn them.
    pub released: usize,
    /// Steps from a member to the one that stands for its group.
    pub root_steps: usize,
    pub draw_sorts: usize,
    pub draw_elements: usize,
    pub gap_rows: usize,
    /// Parallel work items the gap measure ran: one per row chunk, not per row.
    pub gap_tasks: usize,
    /// `to_finite_geometry` copies made by a specialized arm.
    pub finite_fast: usize,
    /// `to_finite_geometry` conversions that took the upstream fallback.
    pub finite_fallback: usize,
}

thread_local! {
    static COUNTS: RefCell<Counts> = RefCell::new(Counts::default());
}

pub(crate) fn note(f: impl FnOnce(&mut Counts)) {
    COUNTS.with(|c| f(&mut c.borrow_mut()));
}

pub(crate) fn draw_sort(elements: usize) {
    note(|c| {
        c.draw_sorts += 1;
        c.draw_elements += elements;
    });
}

pub(crate) fn ring() {
    note(|c| c.rings_quantized += 1);
}

pub(crate) fn measure<T: Send>(f: impl FnOnce() -> T + Send) -> (T, Counts) {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    let value = pool.install(f);
    let mut total = Counts::default();
    for c in pool.broadcast(|_| COUNTS.with(|c| c.borrow().clone())) {
        total.parts_interact += c.parts_interact;
        total.rings_quantized += c.rings_quantized;
        total.part_sweeps += c.part_sweeps;
        total.forked_part_checks += c.forked_part_checks;
        total.coalesce_calls += c.coalesce_calls;
        total.released += c.released;
        total.root_steps += c.root_steps;
        total.draw_sorts += c.draw_sorts;
        total.draw_elements += c.draw_elements;
        total.gap_rows += c.gap_rows;
        total.gap_tasks += c.gap_tasks;
        total.finite_fast += c.finite_fast;
        total.finite_fallback += c.finite_fallback;
    }
    (value, total)
}

#[test]
fn valve_work_counter_includes_workers_and_isolates_measurements() {
    use rayon::prelude::*;
    let (_, counts) = measure(|| {
        (0..100)
            .into_par_iter()
            .for_each(|_| note(|c| c.gap_rows += 1));
    });
    assert_eq!(counts.gap_rows, 100);
    let (_, counts) = measure(|| ());
    assert_eq!(counts.gap_rows, 0);
}
