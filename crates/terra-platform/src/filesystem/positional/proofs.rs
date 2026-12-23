//! One native call is a model that asserts it gets the handle's file and exactly the bytes the
//! transfer has left, at the file offset they belong to.
use super::*;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

const DESCRIPTOR: i32 = 3;
const GUEST_BYTES: usize = 2;

static FILE_OFFSET: AtomicU64 = AtomicU64::new(0);
static GUEST_ADDRESS: AtomicUsize = AtomicUsize::new(0);
static GUEST_LENGTH: AtomicUsize = AtomicUsize::new(0);
static MOVED: AtomicUsize = AtomicUsize::new(0);
static HAS_MOVED_NOTHING: AtomicBool = AtomicBool::new(false);
static HAS_FAILED: AtomicBool = AtomicBool::new(false);
static WAS_INTERRUPTED: AtomicBool = AtomicBool::new(false);

fn close_model(_descriptor: &mut OwnedFd) {}

fn native_once(file: &File, offset: u64, guest: &[&[AtomicU8]]) -> io::Result<usize> {
    let moved = MOVED.load(Ordering::Relaxed);
    assert!(file.as_raw_fd() == DESCRIPTOR);
    assert!(offset == FILE_OFFSET.load(Ordering::Relaxed) + moved as u64);
    let mut len = 0;
    for run in guest {
        assert!(!run.is_empty());
        assert!(run.as_ptr().addr() == GUEST_ADDRESS.load(Ordering::Relaxed) + moved + len);
        len += run.len();
    }
    assert!(len == GUEST_LENGTH.load(Ordering::Relaxed) - moved);
    if !WAS_INTERRUPTED.load(Ordering::Relaxed) && kani::any() {
        WAS_INTERRUPTED.store(true, Ordering::Relaxed);
        return Err(io::ErrorKind::Interrupted.into());
    }
    if kani::any() {
        HAS_FAILED.store(true, Ordering::Relaxed);
        return Err(io::ErrorKind::Other.into());
    }
    let count = kani::any_where(|count: &usize| *count <= len);
    HAS_MOVED_NOTHING.store(count == 0, Ordering::Relaxed);
    MOVED.store(moved + count, Ordering::Relaxed);
    Ok(count)
}

/// Runs `transfer` over any file offset and up to `GUEST_BYTES` guest bytes in two runs. The runs
/// adjoin, so an address tells which byte of the transfer a run starts at.
#[allow(unsafe_code)]
fn any_transfer<T>(transfer: impl FnOnce(&File, u64, &[&[AtomicU8]]) -> T) -> (T, usize) {
    // SAFETY: the models never use the descriptor, and the closing drop is stubbed out.
    let file = unsafe { File::from_raw_fd(DESCRIPTOR) };
    let guest = [const { AtomicU8::new(0) }; GUEST_BYTES];
    let len = kani::any_where(|len: &usize| *len <= GUEST_BYTES);
    let offset = kani::any_where(|offset: &u64| offset.checked_add(len as u64).is_some());
    FILE_OFFSET.store(offset, Ordering::Relaxed);
    GUEST_ADDRESS.store(guest.as_ptr().addr(), Ordering::Relaxed);
    GUEST_LENGTH.store(len, Ordering::Relaxed);
    let split = kani::any_where(|split: &usize| *split <= len);
    let runs = [&guest[..split], &guest[split..len]];
    (transfer(&file, offset, &runs), len)
}

/// A read hands native code only the guest bytes still to fill, reports exactly what native code
/// read, is short only at the end of the file, and fails exactly when a native read fails.
#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(<std::os::fd::OwnedFd as std::ops::Drop>::drop, close_model)]
#[kani::stub(native::read_once, native_once)]
fn reads_fill_the_guest_bytes_or_stop_at_the_end_of_the_file() {
    let (result, len) = any_transfer(read_at);
    let was_interrupted = WAS_INTERRUPTED.load(Ordering::Relaxed);
    assert!(result.is_err() == HAS_FAILED.load(Ordering::Relaxed));
    if let Ok(read) = result {
        assert!(read == MOVED.load(Ordering::Relaxed) && read <= len);
        assert!(read == len || HAS_MOVED_NOTHING.load(Ordering::Relaxed));
        kani::cover!(
            read == GUEST_BYTES && was_interrupted,
            "a retried full read"
        );
        kani::cover!(read < len, "a read ends at the end of the file");
        kani::cover!(len == 0, "an empty read");
    } else {
        kani::cover!(len > 0, "a native read fails");
        core::mem::forget(result);
    }
}

/// A write hands native code only the guest bytes still to write, and succeeds exactly when native
/// code took all of them.
#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(<std::os::fd::OwnedFd as std::ops::Drop>::drop, close_model)]
#[kani::stub(native::write_once, native_once)]
fn writes_move_every_guest_byte_or_fail() {
    let (result, len) = any_transfer(write_all_at);
    let was_interrupted = WAS_INTERRUPTED.load(Ordering::Relaxed);
    let has_failed = HAS_FAILED.load(Ordering::Relaxed);
    let has_moved_nothing = HAS_MOVED_NOTHING.load(Ordering::Relaxed);
    assert!(result.is_err() == (has_failed || has_moved_nothing));
    assert!(result.is_err() || MOVED.load(Ordering::Relaxed) == len);
    kani::cover!(
        result.is_ok() && len == GUEST_BYTES && was_interrupted,
        "a retried full write"
    );
    kani::cover!(result.is_ok() && len == 0, "an empty write");
    kani::cover!(has_failed, "a native write fails");
    kani::cover!(has_moved_nothing, "a native write takes nothing");
    core::mem::forget(result);
}
