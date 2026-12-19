//! The interrupt line of a device and the signal budget that bounds its wakeups.
use super::{InterruptSignals, MAX_SIGNALS_PER_WINDOW, memory_error, record_line_level};
use crate::component::bindings::memory;
use crate::memory::MemoryError;

fn any_signals() -> InterruptSignals {
    InterruptSignals {
        window_count: kani::any_where(|count: &u32| *count <= MAX_SIGNALS_PER_WINDOW),
        dropped: kani::any(),
    }
}

/// No sequence of signals and window ends lets a device spend more than `MAX_SIGNALS_PER_WINDOW`
/// signals in one window: a fresh budget is empty, and from any budget within the cap, one
/// `signal` is delivered exactly when the window has room, a refused one is counted as dropped,
/// and a window end clears only the window count. Sequential only; the budget is plain data
/// behind `&mut`.
#[kani::proof]
#[kani::unwind(2)]
fn signals_never_exceed_the_window_cap_and_refusals_are_counted() {
    let fresh = InterruptSignals::new();
    assert_eq!((fresh.window_count, fresh.dropped()), (0, 0));

    let mut signals = any_signals();
    let (before_count, before_dropped) = (signals.window_count, signals.dropped());
    if kani::any() {
        let delivered = signals.signal();
        assert_eq!(delivered, before_count < MAX_SIGNALS_PER_WINDOW);
        assert_eq!(signals.window_count, before_count + u32::from(delivered));
        assert_eq!(
            signals.dropped(),
            before_dropped.saturating_add(u64::from(!delivered))
        );
        kani::cover!(delivered);
        kani::cover!(!delivered);
        kani::cover!(
            !delivered && before_dropped == u64::MAX,
            "dropped saturates"
        );
    } else {
        signals.end_window();
        assert_eq!(
            (signals.window_count, signals.dropped()),
            (0, before_dropped)
        );
        kani::cover!(before_count > 0, "window end clears the count");
    }
    assert!(signals.window_count <= MAX_SIGNALS_PER_WINDOW);
}

/// `set-asserted` takes a level and no line number, so it can only move the calling device's own
/// line. For any level and budget, the line ends at the requested level, and a wakeup is due
/// exactly when the level changed and the budget had room; an unchanged level leaves the budget
/// untouched, and a changed one spends exactly one signal.
#[kani::proof]
#[kani::unwind(2)]
fn the_line_follows_the_level_and_wakes_only_on_a_change_within_the_budget() {
    let was_asserted: bool = kani::any();
    let asserted: bool = kani::any();
    let mut is_asserted = was_asserted;
    let mut signals = any_signals();
    let (before_count, before_dropped) = (signals.window_count, signals.dropped());
    let has_room = before_count < MAX_SIGNALS_PER_WINDOW;
    let wakes = record_line_level(&mut is_asserted, &mut signals, asserted);
    assert!(is_asserted == asserted);
    assert!(wakes == (was_asserted != asserted && has_room));
    if was_asserted == asserted {
        assert!((signals.window_count, signals.dropped()) == (before_count, before_dropped));
    } else {
        assert!(signals.window_count == before_count + u32::from(has_room));
        assert!(signals.dropped() == before_dropped.saturating_add(u64::from(!has_room)));
    }
    assert!(signals.window_count <= MAX_SIGNALS_PER_WINDOW);
    kani::cover!(wakes, "a change wakes the device");
    kani::cover!(was_asserted == asserted, "no change, no wakeup");
    kani::cover!(
        was_asserted != asserted && !has_room,
        "a change past the budget is dropped"
    );
}

/// Every runtime memory refusal reaches the guest as its own error.
#[kani::proof]
#[kani::unwind(4)]
fn memory_refusals_reach_the_guest_as_their_own_error() {
    let all = [
        MemoryError::OutOfRange,
        MemoryError::TooLarge,
        MemoryError::Unmapped,
    ];
    let (first, second) = (
        all[kani::any_where(|index: &usize| *index < all.len())],
        all[kani::any_where(|index: &usize| *index < all.len())],
    );
    assert!((memory_error(first) == memory_error(second)) == (first == second));
    for error in all {
        let expected = match error {
            MemoryError::OutOfRange => memory::MemoryError::OutOfRange,
            MemoryError::TooLarge => memory::MemoryError::TooLarge,
            MemoryError::Unmapped => memory::MemoryError::Unmapped,
        };
        assert!(memory_error(error) == expected);
    }
    kani::cover!(first != second, "two errors stay apart");
}
