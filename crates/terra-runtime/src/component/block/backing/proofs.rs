//! `PackedImage::read_at` is a model that records its call; the image itself is never used.
use super::*;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

const LONGEST_BUFFER: usize = 4;
const GUEST: [AtomicU8; LONGEST_BUFFER] = [const { AtomicU8::new(0) }; LONGEST_BUFFER];

static IMAGE_READS: AtomicUsize = AtomicUsize::new(0);
static LAST_OFFSET: AtomicU64 = AtomicU64::new(0);
static LAST_LENGTH: AtomicU64 = AtomicU64::new(0);

/// The guest bytes of a transfer as two runs, split anywhere.
fn any_runs(guest: &[AtomicU8]) -> [&[AtomicU8]; 2] {
    let split = kani::any_where(|split: &usize| *split <= guest.len());
    guest.split_at(split).into()
}

/// The image's lifetime is early-bound, as on `PackedImage::read_at`, so Kani accepts the stub.
fn image_read_model<'a>(_: &mut PackedImage<'a>, offset: u64, buf: &mut [u8]) -> std::io::Result<()>
where
    'a: 'a,
{
    IMAGE_READS.fetch_add(1, Ordering::Relaxed);
    LAST_OFFSET.store(offset, Ordering::Relaxed);
    LAST_LENGTH.store(buf.len() as u64, Ordering::Relaxed);
    if kani::any() {
        Ok(())
    } else {
        Err(std::io::Error::from(std::io::ErrorKind::Other))
    }
}

/// The runtime's memory proofs show where decoded bytes land.
fn decoded_bytes_model(_: &[&[AtomicU8]], _: usize, bytes: &[u8]) -> usize {
    bytes.len()
}

/// Keeps file I/O, which no packed grant reaches, out of the solver.
fn unreached_file_read(_: &DiskHandle, _: u64, _: &[&[AtomicU8]]) -> Result<(), DiskError> {
    panic!("a packed grant reads its image")
}

/// A packed disk reads the image once, with the guest's offset and length, only for a range
/// `check_range` admits; a failed decode is `Io`.
#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(PackedImage::read_at, image_read_model)]
#[kani::stub(DiskHandle::read_at, unreached_file_read)]
#[kani::stub(write_runs, decoded_bytes_model)]
fn a_packed_disk_reads_the_image_only_inside_capacity() {
    let capacity = kani::any();
    let disk = DiskGrant::Packed(PackedDisk::new(PackedImage::without_blocks(capacity)));
    let offset = kani::any();
    let guest = GUEST;
    let len = kani::any_where(|len: &usize| *len <= LONGEST_BUFFER);
    let result = disk.read_at(offset, &any_runs(&guest[..len]));
    let is_inside = u128::from(offset) + len as u128 <= u128::from(capacity);
    assert!(IMAGE_READS.load(Ordering::Relaxed) == usize::from(is_inside));
    if is_inside {
        assert!(LAST_OFFSET.load(Ordering::Relaxed) == offset);
        assert!(LAST_LENGTH.load(Ordering::Relaxed) == len as u64);
        assert!(result.is_ok() || result == Err(DiskError::Io));
    } else {
        assert!(result == Err(DiskError::OutOfRange));
    }
    kani::cover!(result.is_ok(), "a read reaches the image");
    kani::cover!(result == Err(DiskError::Io), "a failed decode is Io");
    kani::cover!(!is_inside, "a read past capacity is refused");
    core::mem::forget(disk);
}
