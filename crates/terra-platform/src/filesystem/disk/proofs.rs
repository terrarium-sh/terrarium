//! The natives are models that assert the range they receive lies inside the handle's capacity
//! and record that they ran and whether they failed. The handle's descriptor is never used.
use super::*;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

const DESCRIPTOR: i32 = 3;
const LONGEST_BUFFER: usize = 4;

static CAPACITY: AtomicU64 = AtomicU64::new(0);
static READS: AtomicUsize = AtomicUsize::new(0);
static WRITES: AtomicUsize = AtomicUsize::new(0);
static DISCARDS: AtomicUsize = AtomicUsize::new(0);
static NATIVE_FAILED: AtomicBool = AtomicBool::new(false);

fn close_model(_descriptor: &mut OwnedFd) {}

fn assert_inside_capacity(file: &File, offset: u64, len: u64) {
    assert!(
        file.as_raw_fd() == DESCRIPTOR,
        "a native gets the handle's own file"
    );
    let capacity = CAPACITY.load(Ordering::Relaxed);
    assert!(
        offset <= capacity && len <= capacity - offset,
        "a native range lies inside the capacity"
    );
}

fn native_result() -> io::Result<()> {
    if kani::any() {
        Ok(())
    } else {
        NATIVE_FAILED.store(true, Ordering::Relaxed);
        Err(io::Error::from(io::ErrorKind::Other))
    }
}

/// The guest bytes of a transfer as two runs, split anywhere.
fn any_runs(guest: &[AtomicU8]) -> [&[AtomicU8]; 2] {
    let split = kani::any_where(|split: &usize| *split <= guest.len());
    guest.split_at(split).into()
}

/// A read that fills the guest bytes, or ends short or fails, both of which count as a failure.
fn read_at_model(file: &File, offset: u64, guest: &[&[AtomicU8]]) -> io::Result<usize> {
    let len = guest[0].len() + guest[1].len();
    assert_inside_capacity(file, offset, len as u64);
    READS.fetch_add(1, Ordering::Relaxed);
    if len > 0 && kani::any() {
        NATIVE_FAILED.store(true, Ordering::Relaxed);
        return Ok(kani::any_where(|read: &usize| *read < len));
    }
    native_result().map(|()| len)
}

fn write_all_at_model(file: &File, offset: u64, guest: &[&[AtomicU8]]) -> io::Result<()> {
    let len = guest[0].len() + guest[1].len();
    assert_inside_capacity(file, offset, len as u64);
    WRITES.fetch_add(1, Ordering::Relaxed);
    native_result()
}

fn discard_model(file: &File, offset: u64, len: u64) -> io::Result<()> {
    assert_inside_capacity(file, offset, len);
    DISCARDS.fetch_add(1, Ordering::Relaxed);
    native_result()
}

fn sync_data_model(_file: &File) -> io::Result<()> {
    native_result()
}

#[allow(unsafe_code)]
fn handle(access: AccessMode) -> DiskHandle {
    let capacity = kani::any();
    CAPACITY.store(capacity, Ordering::Relaxed);
    // SAFETY: the models never use the descriptor, and the closing drop is stubbed out.
    let file = unsafe { File::from_raw_fd(DESCRIPTOR) };
    DiskHandle {
        file,
        capacity,
        access,
    }
}

fn any_access() -> AccessMode {
    if kani::any() {
        AccessMode::ReadOnly
    } else {
        AccessMode::ReadWrite
    }
}

fn is_inside(capacity: u64, offset: u64, len: u64) -> bool {
    u128::from(offset) + u128::from(len) <= u128::from(capacity)
}

/// For the result of a native-backed call: `Io` exactly when the model failed.
fn assert_io_means_native_failure(result: Result<(), DiskError>) {
    assert!(
        (result == Err(DiskError::Io)) == NATIVE_FAILED.load(Ordering::Relaxed),
        "the call reports Io exactly when its native failed"
    );
}

/// `check_range` admits exactly the ranges inside the capacity, for every u64, and reports
/// an overflowing end as out of range.
#[kani::proof]
#[kani::unwind(1)]
fn check_range_admits_exactly_the_ranges_inside_capacity() {
    let (capacity, offset, len) = (kani::any(), kani::any(), kani::any());
    let result = check_range(capacity, offset, len);
    assert!(result.is_ok() == is_inside(capacity, offset, len));
    assert!(result.is_ok() || result == Err(DiskError::OutOfRange));
    kani::cover!(result.is_ok(), "a range inside the capacity");
    kani::cover!(offset.checked_add(len).is_none(), "an overflowing range");
}

/// `read_at` reaches the native read once for a range inside the capacity, never for one outside,
/// and a native failure is `Io`. The buffer is at most four bytes; `check_range` carries the
/// length arithmetic for every u64.
#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(std::os::fd::OwnedFd::drop, close_model)]
#[kani::stub(positional::read_at, read_at_model)]
fn read_at_reaches_the_native_only_inside_capacity() {
    let disk = handle(any_access());
    let offset = kani::any();
    let guest = [const { AtomicU8::new(0) }; LONGEST_BUFFER];
    let len = kani::any_where(|len: &usize| *len <= LONGEST_BUFFER);
    let result = disk.read_at(offset, &any_runs(&guest[..len]));
    let inside = is_inside(disk.capacity, offset, len as u64);
    assert!(READS.load(Ordering::Relaxed) == usize::from(inside));
    assert!(inside || result == Err(DiskError::OutOfRange));
    if inside {
        assert_io_means_native_failure(result);
    }
    kani::cover!(result.is_ok(), "a read reaches the native and succeeds");
    kani::cover!(result == Err(DiskError::Io), "a native read fails");
}

/// `write_at` refuses a read-only handle before anything else; otherwise it reaches the native
/// write once for a range inside the capacity and never for one outside.
#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(std::os::fd::OwnedFd::drop, close_model)]
#[kani::stub(positional::write_all_at, write_all_at_model)]
fn write_at_reaches_the_native_only_for_writable_handles_inside_capacity() {
    let mut disk = handle(any_access());
    let offset = kani::any();
    let guest = [const { AtomicU8::new(0) }; LONGEST_BUFFER];
    let len = kani::any_where(|len: &usize| *len <= LONGEST_BUFFER);
    let result = disk.write_at(offset, &any_runs(&guest[..len]));
    let inside = is_inside(disk.capacity, offset, len as u64);
    let writable = !disk.access.is_read_only();
    assert!(WRITES.load(Ordering::Relaxed) == usize::from(writable && inside));
    if !writable {
        assert!(result == Err(DiskError::ReadOnly));
    } else if !inside {
        assert!(result == Err(DiskError::OutOfRange));
    } else {
        assert_io_means_native_failure(result);
    }
    kani::cover!(result.is_ok(), "a write reaches the native and succeeds");
    kani::cover!(result == Err(DiskError::Io), "a native write fails");
    kani::cover!(!writable, "a read-only handle refuses");
}

/// `discard` for every u64 offset and length: a read-only handle is refused before anything
/// else, and the native punches only a non-empty range inside the capacity; an empty one
/// succeeds without it.
#[kani::proof]
#[kani::unwind(1)]
#[kani::stub(std::os::fd::OwnedFd::drop, close_model)]
#[kani::stub(discard_file, discard_model)]
fn discard_reaches_the_native_only_for_writable_handles_inside_capacity() {
    let mut disk = handle(any_access());
    let (offset, len) = (kani::any(), kani::any());
    let result = disk.discard(offset, len);
    let inside = is_inside(disk.capacity, offset, len);
    let writable = !disk.access.is_read_only();
    assert!(DISCARDS.load(Ordering::Relaxed) == usize::from(writable && inside && len != 0));
    if !writable {
        assert!(result == Err(DiskError::ReadOnly));
    } else if !inside {
        assert!(result == Err(DiskError::OutOfRange));
    } else if len == 0 {
        assert!(result.is_ok());
    } else {
        assert_io_means_native_failure(result);
    }
    kani::cover!(
        result.is_ok() && len != 0,
        "a discard reaches the native and succeeds"
    );
    kani::cover!(
        writable && inside && len == 0,
        "an empty discard skips the native"
    );
    kani::cover!(result == Err(DiskError::Io), "a native discard fails");
    kani::cover!(!writable, "a read-only handle refuses");
}

/// A read-only handle reports its access and capacity, reaches neither mutating native for any
/// offset and length, and `sync` reports `Io` exactly when the file's sync fails.
#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(std::os::fd::OwnedFd::drop, close_model)]
#[kani::stub(positional::write_all_at, write_all_at_model)]
#[kani::stub(discard_file, discard_model)]
#[kani::stub(std::fs::File::sync_data, sync_data_model)]
fn read_only_handle_reaches_no_mutating_native() {
    let mut disk = handle(AccessMode::ReadOnly);
    assert!(disk.access() == AccessMode::ReadOnly);
    assert!(disk.capacity() == CAPACITY.load(Ordering::Relaxed));
    let (offset, len) = (kani::any(), kani::any());
    let guest = [const { AtomicU8::new(0) }; LONGEST_BUFFER];
    let write_len = kani::any_where(|len: &usize| *len <= LONGEST_BUFFER);
    assert!(disk.write_at(offset, &any_runs(&guest[..write_len])) == Err(DiskError::ReadOnly));
    assert!(disk.discard(offset, len) == Err(DiskError::ReadOnly));
    assert!(WRITES.load(Ordering::Relaxed) == 0 && DISCARDS.load(Ordering::Relaxed) == 0);
    let synced = disk.sync();
    assert_io_means_native_failure(synced);
    kani::cover!(synced.is_ok(), "a sync succeeds");
    kani::cover!(synced == Err(DiskError::Io), "a sync fails");
}

/// A native punch the filesystem does not support counts as done; every other failure stays as
/// it was.
#[kani::proof]
#[kani::unwind(7)]
fn an_unsupported_punch_counts_as_done() {
    let kinds = [
        io::ErrorKind::Unsupported,
        io::ErrorKind::Other,
        io::ErrorKind::PermissionDenied,
        io::ErrorKind::InvalidInput,
        io::ErrorKind::NotFound,
        io::ErrorKind::Interrupted,
    ];
    let kind = kinds[kani::any_where(|index: &usize| *index < kinds.len())];
    let result = ignore_unsupported(io::Error::from(kind));
    assert!(result.is_ok() == (kind == io::ErrorKind::Unsupported));
    assert!(result.as_ref().is_ok() || result.as_ref().is_err_and(|error| error.kind() == kind));
    kani::cover!(result.is_ok(), "an unsupported punch is done");
    kani::cover!(
        kind == io::ErrorKind::PermissionDenied && result.is_err(),
        "another failure is kept"
    );
    core::mem::forget(result);
}
