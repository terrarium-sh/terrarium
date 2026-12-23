//! Host disk capabilities for the Wasm block device.

use crate::component::AccessMode;
use crate::memory::write_runs;
use std::sync::atomic::AtomicU8;
use terra_platform::filesystem::disk::{DiskError, DiskHandle, check_range};
use terra_platform::guest_runs::total_len;
use terra_protocol::packed_image::PackedImage;

#[cfg(any(test, feature = "test-support"))]
pub use bounded_disk::BoundedDisk;

#[cfg(any(test, feature = "test-support"))]
mod bounded_disk {
    use super::{AtomicU8, BackingError, BlockBacking, check_range, total_len, write_runs};
    use crate::component::AccessMode;
    use crate::memory::append_runs;

    /// In-memory disk for tests: fixed capacity with the real read-only mode
    /// enforced on every mutation path.
    pub struct BoundedDisk {
        data: Vec<u8>,
        access: AccessMode,
    }

    impl BoundedDisk {
        #[must_use]
        pub fn new(capacity: usize, access: AccessMode) -> Self {
            Self {
                data: vec![0u8; capacity],
                access,
            }
        }

        fn range(&self, offset: u64, len: usize) -> Result<std::ops::Range<usize>, BackingError> {
            let len_u64 = u64::try_from(len).map_err(|_| BackingError::OutOfRange)?;
            check_range(self.capacity(), offset, len_u64)?;
            let start = usize::try_from(offset).map_err(|_| BackingError::OutOfRange)?;
            let end = start.checked_add(len).ok_or(BackingError::OutOfRange)?;
            Ok(start..end)
        }
    }

    impl BlockBacking for BoundedDisk {
        fn capacity(&self) -> u64 {
            u64::try_from(self.data.len()).unwrap_or(u64::MAX)
        }

        fn access(&self) -> AccessMode {
            self.access
        }

        fn read_at(&self, offset: u64, guest: &[&[AtomicU8]]) -> Result<(), BackingError> {
            write_runs(guest, 0, &self.data[self.range(offset, total_len(guest))?]);
            Ok(())
        }

        fn write_at(&mut self, offset: u64, guest: &[&[AtomicU8]]) -> Result<(), BackingError> {
            if self.access.is_read_only() {
                return Err(BackingError::ReadOnly);
            }
            let mut bytes = Vec::new();
            append_runs(guest, &mut bytes);
            let range = self.range(offset, bytes.len())?;
            self.data[range].copy_from_slice(&bytes);
            Ok(())
        }

        fn discard(&mut self, offset: u64, len: u64) -> Result<(), BackingError> {
            if self.access.is_read_only() {
                return Err(BackingError::ReadOnly);
            }
            let len = usize::try_from(len).map_err(|_| BackingError::OutOfRange)?;
            let range = self.range(offset, len)?;
            self.data[range].fill(0);
            Ok(())
        }

        fn sync(&self) -> Result<(), BackingError> {
            Ok(())
        }
    }
}

/// Host storage operations exposed to the block component, moving bytes straight to and from
/// guest RAM.
pub trait BlockBacking {
    fn capacity(&self) -> u64;
    fn access(&self) -> AccessMode;
    fn read_at(&self, offset: u64, guest: &[&[AtomicU8]]) -> Result<(), BackingError>;
    fn write_at(&mut self, offset: u64, guest: &[&[AtomicU8]]) -> Result<(), BackingError>;
    fn discard(&mut self, offset: u64, len: u64) -> Result<(), BackingError>;
    fn sync(&self) -> Result<(), BackingError>;
}

/// The one disk grant bound to a component instance. Capacity and
/// read-only enforcement live in these native methods on every path;
/// a check inside the component never constrains it after compromise.
pub enum DiskGrant {
    #[cfg(any(test, feature = "test-support"))]
    Mem(BoundedDisk),
    File(FileDisk),
    Packed(PackedDisk),
}

impl DiskGrant {
    fn as_backing(&self) -> &dyn BlockBacking {
        match self {
            #[cfg(any(test, feature = "test-support"))]
            Self::Mem(disk) => disk,
            Self::File(disk) => disk,
            Self::Packed(disk) => disk,
        }
    }

    fn as_backing_mut(&mut self) -> &mut dyn BlockBacking {
        match self {
            #[cfg(any(test, feature = "test-support"))]
            Self::Mem(disk) => disk,
            Self::File(disk) => disk,
            Self::Packed(disk) => disk,
        }
    }
}

impl BlockBacking for DiskGrant {
    fn capacity(&self) -> u64 {
        self.as_backing().capacity()
    }

    fn access(&self) -> AccessMode {
        self.as_backing().access()
    }

    fn read_at(&self, offset: u64, guest: &[&[AtomicU8]]) -> Result<(), BackingError> {
        self.as_backing().read_at(offset, guest)
    }

    fn write_at(&mut self, offset: u64, guest: &[&[AtomicU8]]) -> Result<(), BackingError> {
        self.as_backing_mut().write_at(offset, guest)
    }

    fn discard(&mut self, offset: u64, len: u64) -> Result<(), BackingError> {
        self.as_backing_mut().discard(offset, len)
    }

    fn sync(&self) -> Result<(), BackingError> {
        self.as_backing().sync()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackingError {
    OutOfRange,
    ReadOnly,
    Io,
}

impl From<DiskError> for BackingError {
    fn from(error: DiskError) -> Self {
        match error {
            DiskError::OutOfRange => Self::OutOfRange,
            DiskError::ReadOnly => Self::ReadOnly,
            DiskError::Io => Self::Io,
        }
    }
}

/// Read-only disk decoded chunk by chunk from a packed image; one decoded
/// chunk stays cached.
pub struct PackedDisk {
    capacity: u64,
    image: std::sync::Mutex<PackedImage<'static>>,
}

impl PackedDisk {
    #[must_use]
    pub fn new(image: PackedImage<'static>) -> Self {
        Self {
            capacity: image.image_bytes(),
            image: std::sync::Mutex::new(image),
        }
    }
}

impl BlockBacking for PackedDisk {
    fn capacity(&self) -> u64 {
        self.capacity
    }

    fn access(&self) -> AccessMode {
        AccessMode::ReadOnly
    }

    fn read_at(&self, offset: u64, guest: &[&[AtomicU8]]) -> Result<(), BackingError> {
        let mut bytes = vec![0; total_len(guest)];
        check_range(self.capacity, offset, bytes.len() as u64)?;
        self.image
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .read_at(offset, &mut bytes)
            .map_err(|_| BackingError::Io)?;
        write_runs(guest, 0, &bytes);
        Ok(())
    }

    fn write_at(&mut self, _offset: u64, _guest: &[&[AtomicU8]]) -> Result<(), BackingError> {
        Err(BackingError::ReadOnly)
    }

    fn discard(&mut self, _offset: u64, _len: u64) -> Result<(), BackingError> {
        Err(BackingError::ReadOnly)
    }

    fn sync(&self) -> Result<(), BackingError> {
        Ok(())
    }
}

/// File-backed grant; the boundary rules live in [`DiskHandle`].
pub struct FileDisk(DiskHandle);

impl FileDisk {
    pub fn open(path: &std::path::Path, access: AccessMode) -> std::io::Result<Self> {
        DiskHandle::open(path, access).map(Self)
    }
}

impl BlockBacking for FileDisk {
    fn capacity(&self) -> u64 {
        self.0.capacity()
    }

    fn access(&self) -> AccessMode {
        self.0.access()
    }

    fn read_at(&self, offset: u64, guest: &[&[AtomicU8]]) -> Result<(), BackingError> {
        self.0.read_at(offset, guest).map_err(Into::into)
    }

    fn write_at(&mut self, offset: u64, guest: &[&[AtomicU8]]) -> Result<(), BackingError> {
        self.0.write_at(offset, guest).map_err(Into::into)
    }

    fn discard(&mut self, offset: u64, len: u64) -> Result<(), BackingError> {
        self.0.discard(offset, len).map_err(Into::into)
    }

    fn sync(&self) -> Result<(), BackingError> {
        self.0.sync().map_err(Into::into)
    }
}

#[cfg(kani)]
pub(crate) mod proofs;

#[cfg(test)]
mod file_tests {
    use super::{BackingError, BlockBacking, FileDisk};
    use crate::component::AccessMode;
    use crate::memory::tests::{guest_bytes, host_bytes};

    fn backing_file() -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(4096).unwrap();
        file
    }

    #[test]
    fn file_round_trip_persists_across_reopen() {
        let file = backing_file();
        {
            let mut disk = FileDisk::open(file.path(), AccessMode::ReadWrite).unwrap();
            disk.write_at(1536, &[&guest_bytes(&[0xAB; 512])]).unwrap();
            disk.sync().unwrap();
        }
        let disk = FileDisk::open(file.path(), AccessMode::ReadOnly).unwrap();
        let guest = guest_bytes(&[0; 512]);
        disk.read_at(1536, &[&guest]).unwrap();
        assert_eq!(host_bytes(&guest), [0xAB; 512]);
    }

    #[test]
    fn file_bounds_reject_past_end_and_overflow_without_extending_the_image() {
        let file = backing_file();
        let mut disk = FileDisk::open(file.path(), AccessMode::ReadWrite).unwrap();
        let byte = guest_bytes(&[1]);
        assert_eq!(disk.capacity(), 4096);
        for offset in [4096, u64::MAX] {
            assert_eq!(
                disk.read_at(offset, &[&byte]),
                Err(BackingError::OutOfRange)
            );
            assert_eq!(
                disk.write_at(offset, &[&byte]),
                Err(BackingError::OutOfRange)
            );
            assert_eq!(disk.discard(offset, 1), Err(BackingError::OutOfRange));
        }
        disk.write_at(4095, &[&byte]).unwrap();
        disk.discard(4095, 1).unwrap();
        let mut readonly = FileDisk::open(file.path(), AccessMode::ReadOnly).unwrap();
        assert_eq!(readonly.write_at(0, &[&byte]), Err(BackingError::ReadOnly));
        assert_eq!(readonly.discard(0, 1), Err(BackingError::ReadOnly));
        assert_eq!(file.as_file().metadata().unwrap().len(), 4096);
        file.as_file().set_len(8192).unwrap();
        assert_eq!(disk.capacity(), 4096);
        assert_eq!(disk.write_at(4096, &[&byte]), Err(BackingError::OutOfRange));
    }
}

#[cfg(test)]
mod packed_tests {
    use super::{BackingError, BlockBacking, PackedDisk};
    use crate::component::AccessMode;
    use crate::memory::tests::{guest_bytes, host_bytes};
    use terra_protocol::guest_image::GuestImage;
    use terra_protocol::packed_image::{
        PackedImage, chunk_bytes, compress_fast, pack, pack_fast_leaked,
    };

    const CHUNK: usize = chunk_bytes(GuestImage::Boot) as usize;

    fn contents() -> Vec<u8> {
        (0..2 * CHUNK + 100)
            .map(|index| u8::try_from((index * 13 + index / 97) % 256).unwrap())
            .collect()
    }

    fn disk() -> PackedDisk {
        PackedDisk::new(pack_fast_leaked(&contents(), GuestImage::Boot).unwrap())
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
        let disk = disk();
        assert_eq!(disk.capacity(), image.len() as u64);
        assert_eq!(disk.access(), AccessMode::ReadOnly);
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
        assert_eq!(disk.read_at(0, &[&guest]), Err(BackingError::Io));
        disk.read_at(CHUNK as u64, &[&guest]).unwrap();
        assert_eq!(host_bytes(&guest), image[CHUNK..CHUNK + 16]);
    }
}
