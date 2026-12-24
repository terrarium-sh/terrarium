//! Host disk capabilities for the Wasm block device.

use crate::component::AccessMode;
use crate::memory::write_runs;
use std::sync::atomic::AtomicU8;
use std::sync::{Mutex, PoisonError};
use terra_platform::filesystem::disk::check_range;
pub use terra_platform::filesystem::disk::{DiskError, DiskHandle};
use terra_platform::guest_runs::total_len;
use terra_protocol::packed_image::PackedImage;

/// The one disk a component instance reaches.
pub enum DiskGrant {
    File(DiskHandle),
    Packed(PackedDisk),
}

impl DiskGrant {
    pub(super) const fn capacity(&self) -> u64 {
        match self {
            Self::File(disk) => disk.capacity(),
            Self::Packed(disk) => disk.capacity,
        }
    }

    pub(super) const fn access(&self) -> AccessMode {
        match self {
            Self::File(disk) => disk.access(),
            Self::Packed(_) => AccessMode::ReadOnly,
        }
    }

    pub(super) fn read_at(&self, offset: u64, guest: &[&[AtomicU8]]) -> Result<(), DiskError> {
        match self {
            Self::File(disk) => disk.read_at(offset, guest),
            Self::Packed(disk) => disk.read_at(offset, guest),
        }
    }

    pub(super) fn write_at(&self, offset: u64, guest: &[&[AtomicU8]]) -> Result<(), DiskError> {
        match self {
            Self::File(disk) => disk.write_at(offset, guest),
            Self::Packed(_) => Err(DiskError::ReadOnly),
        }
    }

    pub(super) fn discard(&self, offset: u64, len: u64) -> Result<(), DiskError> {
        match self {
            Self::File(disk) => disk.discard(offset, len),
            Self::Packed(_) => Err(DiskError::ReadOnly),
        }
    }

    pub(super) fn sync(&self) -> Result<(), DiskError> {
        match self {
            Self::File(disk) => disk.sync(),
            Self::Packed(_) => Ok(()),
        }
    }
}

/// Read-only disk decoded chunk by chunk from a packed image; one decoded
/// chunk stays cached.
pub struct PackedDisk {
    capacity: u64,
    image: Mutex<PackedImage<'static>>,
}

impl PackedDisk {
    #[must_use]
    pub fn new(image: PackedImage<'static>) -> Self {
        Self {
            capacity: image.image_bytes(),
            image: Mutex::new(image),
        }
    }

    fn read_at(&self, offset: u64, guest: &[&[AtomicU8]]) -> Result<(), DiskError> {
        let mut bytes = vec![0; total_len(guest)];
        check_range(self.capacity, offset, bytes.len() as u64)?;
        self.image
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .read_at(offset, &mut bytes)
            .map_err(|_| DiskError::Io)?;
        write_runs(guest, 0, &bytes);
        Ok(())
    }
}

#[cfg(kani)]
mod proofs;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::memory::tests::{guest_bytes, host_bytes};
    use std::sync::MutexGuard;
    use terra_protocol::guest_image::GuestImage;
    use terra_protocol::packed_image::{chunk_bytes, compress_fast, pack, pack_fast_leaked};

    const CHUNK: usize = chunk_bytes(GuestImage::Boot) as usize;

    /// An empty disk in a temporary file that only the grant still reaches.
    pub(crate) fn temporary_disk(capacity: u64, access: AccessMode) -> DiskGrant {
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(capacity).unwrap();
        DiskGrant::File(DiskHandle::open(file.path(), access).unwrap())
    }

    pub(crate) fn packed_disk(contents: &[u8]) -> DiskGrant {
        let image = pack_fast_leaked(contents, GuestImage::Boot).unwrap();
        DiskGrant::Packed(PackedDisk::new(image))
    }

    /// Keeps every read of the packed `disk` waiting until the guard drops.
    pub(crate) fn hold_reads(disk: &DiskGrant) -> MutexGuard<'_, PackedImage<'static>> {
        let DiskGrant::Packed(disk) = disk else {
            panic!("only a packed disk's reads can be held");
        };
        disk.image.lock().unwrap()
    }

    fn contents() -> Vec<u8> {
        (0..2 * CHUNK + 100)
            .map(|index| u8::try_from((index * 13 + index / 97) % 256).unwrap())
            .collect()
    }

    /// A disk whose chunks listed by `is_corrupt` are stored as blocks that fail to decode.
    fn disk_with_corrupt_chunks(is_corrupt: impl Fn(usize) -> bool) -> PackedDisk {
        let mut index = 0;
        let packed = pack(&contents(), GuestImage::Boot, |chunk| {
            let corrupt = is_corrupt(index);
            index += 1;
            if corrupt {
                Ok(vec![0xff; 16])
            } else {
                compress_fast(chunk)
            }
        })
        .unwrap();
        PackedDisk::new(PackedImage::parse(packed.leak(), GuestImage::Boot).unwrap())
    }

    /// Reads inside one chunk, across chunk boundaries and ending exactly at
    /// capacity all return the original bytes.
    #[test]
    fn reads_match_the_image_across_chunks_and_at_the_end() {
        let image = contents();
        let disk = packed_disk(&image);
        assert_eq!(disk.capacity(), image.len() as u64);
        assert_eq!(disk.access(), AccessMode::ReadOnly);
        assert_eq!(
            disk.write_at(0, &[&guest_bytes(&[0; 512])]),
            Err(DiskError::ReadOnly)
        );
        assert_eq!(disk.discard(0, 512), Err(DiskError::ReadOnly));
        for (offset, len) in [
            (0, 512),
            (CHUNK - 10, 20),
            (CHUNK - 10, CHUNK + 20),
            (3, image.len() - 3),
            (image.len() - 7, 7),
            (image.len(), 0),
        ] {
            let guest = guest_bytes(&vec![0; len]);
            disk.read_at(offset as u64, &[&guest]).unwrap();
            assert_eq!(
                host_bytes(&guest),
                image[offset..offset + len],
                "{offset}+{len}"
            );
        }
    }

    /// A chunk that fails to decode surfaces as an I/O error, and the failed
    /// decode, which overwrote the cache buffer, never serves the previously
    /// cached chunk's bytes as that chunk again.
    #[test]
    fn a_corrupt_chunk_is_an_io_error_and_leaves_no_stale_cache() {
        let image = contents();
        let disk = disk_with_corrupt_chunks(|index| index == 0);
        let guest = guest_bytes(&[0; 16]);
        disk.read_at(CHUNK as u64, &[&guest]).unwrap();
        assert_eq!(disk.read_at(0, &[&guest]), Err(DiskError::Io));
        disk.read_at(CHUNK as u64, &[&guest]).unwrap();
        assert_eq!(host_bytes(&guest), image[CHUNK..CHUNK + 16]);
    }
}
