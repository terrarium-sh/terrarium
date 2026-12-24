//! The guest bytes of one transfer: runs of host-mapped guest RAM that it fills or drains in order.

use core::sync::atomic::AtomicU8;

#[must_use]
pub fn total_len(runs: &[&[AtomicU8]]) -> usize {
    runs.iter().map(|run| run.len()).sum()
}

/// The non-empty runs that remain after the first `skip` bytes.
pub fn runs_after<'a>(
    runs: &[&'a [AtomicU8]],
    mut skip: usize,
) -> impl Iterator<Item = &'a [AtomicU8]> {
    runs.iter().filter_map(move |run| {
        let (skipped, left) = run.split_at(skip.min(run.len()));
        skip -= skipped.len();
        (!left.is_empty()).then_some(left)
    })
}
