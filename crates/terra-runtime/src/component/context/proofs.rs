//! The interrupt line of a device and the signal budget that bounds its wakeups.
use super::{InterruptLine, MAX_SIGNALS_PER_WINDOW, memory_error};
use crate::component::bindings::memory;
use crate::memory::MemoryError;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

/// How often the device loop was woken.
static WAKES: AtomicU32 = AtomicU32::new(0);

fn record_wake(_: &tokio::sync::Notify) {
    WAKES.fetch_add(1, Ordering::Relaxed);
}

/// `set-asserted` takes a level and no line number, so it can only move the calling device's own
/// line. A fresh line is deasserted with an empty window. From any level and any budget within
/// the cap, the line ends at the requested level; a change wakes the device loop exactly once and
/// spends one signal while the window has room, a change past the budget wakes nothing, and an
/// unchanged level touches neither. A window end empties the window and nothing else. So no
/// window spends more than `MAX_SIGNALS_PER_WINDOW` wakeups.
#[kani::proof]
#[kani::stub(tokio::sync::Notify::notify_one, record_wake)]
#[kani::unwind(4)]
fn the_line_follows_the_level_and_wakes_only_on_a_change_within_the_budget() {
    let fresh = InterruptLine::new();
    assert!(!fresh.is_asserted && fresh.window_count == 0);
    let mut line = InterruptLine {
        is_asserted: kani::any(),
        window_count: kani::any_where(|count: &u32| *count <= MAX_SIGNALS_PER_WINDOW),
        wake: Arc::clone(&fresh.wake),
    };
    let (was_asserted, before) = (line.is_asserted, line.window_count);
    if kani::any() {
        line.end_window();
        assert!(line.is_asserted == was_asserted && line.window_count == 0);
        assert!(WAKES.load(Ordering::Relaxed) == 0);
        kani::cover!(before > 0, "a window end empties the window");
        return;
    }
    let asserted: bool = kani::any();
    line.set_asserted(asserted);
    let wakes = WAKES.load(Ordering::Relaxed);
    let has_room = before < MAX_SIGNALS_PER_WINDOW;
    assert!(line.is_asserted == asserted);
    assert!(wakes == u32::from(was_asserted != asserted && has_room));
    assert!(line.window_count == before + wakes);
    assert!(line.window_count <= MAX_SIGNALS_PER_WINDOW);
    kani::cover!(wakes == 1, "a change wakes the device");
    kani::cover!(was_asserted == asserted, "no change, no wakeup");
    kani::cover!(
        was_asserted != asserted && !has_room,
        "a change past the budget moves the line without a wakeup"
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
