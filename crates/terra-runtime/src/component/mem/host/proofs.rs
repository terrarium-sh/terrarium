//! Error mapping for the memory reclaim host import.
use super::{map_reclaim_error, terra};
use crate::memory::ReclaimError;

/// Every runtime reclaim error reaches the guest as its own error, collapsing host failures
/// (`Io` and `Unsupported`) to `Error::Io`.
#[kani::proof]
#[kani::unwind(2)]
fn reclaim_errors_map_to_their_guest_error() {
    let all = [
        ReclaimError::Invalid,
        ReclaimError::Unsupported,
        ReclaimError::TooLarge,
        ReclaimError::Io,
    ];
    let error = all[kani::any_where(|index: &usize| *index < all.len())];
    let expected = match error {
        ReclaimError::Invalid => terra::mem::host::Error::Invalid,
        ReclaimError::TooLarge => terra::mem::host::Error::TooLarge,
        ReclaimError::Io | ReclaimError::Unsupported => terra::mem::host::Error::Io,
    };
    assert!(map_reclaim_error(error) == expected);
    kani::cover!(error == ReclaimError::Invalid);
    kani::cover!(error == ReclaimError::TooLarge);
    kani::cover!(error == ReclaimError::Io);
    kani::cover!(error == ReclaimError::Unsupported);
}
