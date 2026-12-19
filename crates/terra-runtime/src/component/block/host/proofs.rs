//! The pure rules of the block host: which requests a job refuses and how backing errors reach
//! the guest.
use super::*;

/// A request is refused as too large past `max_len`, else as out of range unless it ends inside
/// the capacity without overflow, for every u64.
#[kani::proof]
#[kani::unwind(1)]
fn a_request_is_admitted_only_inside_the_limits() {
    let (offset, len, max_len, capacity): (u64, u64, u64, u64) =
        (kani::any(), kani::any(), kani::any(), kani::any());
    let result = check_request(offset, len, max_len, capacity);
    if len > max_len {
        assert!(result == Err(disk::DiskError::TooLarge));
    } else if u128::from(offset) + u128::from(len) > u128::from(capacity) {
        assert!(result == Err(disk::DiskError::OutOfRange));
    } else {
        assert!(result.is_ok());
    }
    kani::cover!(result.is_ok(), "a request is admitted");
    kani::cover!(result == Err(disk::DiskError::TooLarge), "too large");
    kani::cover!(
        result == Err(disk::DiskError::OutOfRange) && offset.checked_add(len).is_none(),
        "an overflowing range"
    );
}

/// Every backing error reaches the guest as its own error.
#[kani::proof]
#[kani::unwind(4)]
fn backing_errors_reach_the_guest_as_their_own_error() {
    let all = [
        BackingError::OutOfRange,
        BackingError::ReadOnly,
        BackingError::Io,
    ];
    let (first, second) = (
        all[kani::any_where(|index: &usize| *index < 3)],
        all[kani::any_where(|index: &usize| *index < 3)],
    );
    assert!((guest_error(first) == guest_error(second)) == (first == second));
    for error in all {
        let expected = match error {
            BackingError::OutOfRange => disk::DiskError::OutOfRange,
            BackingError::ReadOnly => disk::DiskError::Readonly,
            BackingError::Io => disk::DiskError::Io,
        };
        assert!(guest_error(error) == expected);
    }
    kani::cover!(first != second, "two errors stay apart");
}
