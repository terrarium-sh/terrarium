//! Positional file I/O straight into and out of guest RAM.

use core::sync::atomic::AtomicU8;
use std::{fs::File, io};

use crate::guest_runs::{runs_after, total_len};

/// Fills the guest runs in order from `offset`, stopping short only at the end of the file.
pub(super) fn read_at(file: &File, offset: u64, guest: &[&[AtomicU8]]) -> io::Result<usize> {
    transfer(offset, guest, |offset, left| {
        native::read_once(file, offset, left)
    })
}

pub(super) fn write_all_at(file: &File, offset: u64, guest: &[&[AtomicU8]]) -> io::Result<()> {
    let written = transfer(offset, guest, |offset, left| {
        native::write_once(file, offset, left)
    })?;
    if written < total_len(guest) {
        return Err(io::ErrorKind::WriteZero.into());
    }
    Ok(())
}

/// Repeats `once` on the runs still left until none are or it moves nothing.
fn transfer(
    offset: u64,
    guest: &[&[AtomicU8]],
    once: impl Fn(u64, &[&[AtomicU8]]) -> io::Result<usize>,
) -> io::Result<usize> {
    let mut done = 0;
    while done < total_len(guest) {
        let left: Vec<_> = runs_after(guest, done).collect();
        match once(offset + done as u64, &left) {
            Ok(0) => break,
            Ok(moved) => done += moved,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(done)
}

#[cfg(unix)]
#[allow(unsafe_code)]
mod native {
    use core::sync::atomic::AtomicU8;
    use std::{ffi::c_int, fs::File, io, os::fd::AsRawFd as _};

    pub(super) fn read_once(file: &File, offset: u64, guest: &[&[AtomicU8]]) -> io::Result<usize> {
        let (vectors, count) = vectors(guest)?;
        // SAFETY: the kernel writes only the bytes of each vector, which are lent as atomics.
        let read = unsafe {
            libc::preadv(
                file.as_raw_fd(),
                vectors.as_ptr(),
                count,
                offset.cast_signed(),
            )
        };
        usize::try_from(read).map_err(|_| io::Error::last_os_error())
    }

    pub(super) fn write_once(file: &File, offset: u64, guest: &[&[AtomicU8]]) -> io::Result<usize> {
        let (vectors, count) = vectors(guest)?;
        // SAFETY: the kernel reads only the bytes of each vector, which are lent as atomics.
        let written = unsafe {
            libc::pwritev(
                file.as_raw_fd(),
                vectors.as_ptr(),
                count,
                offset.cast_signed(),
            )
        };
        usize::try_from(written).map_err(|_| io::Error::last_os_error())
    }

    fn vectors(guest: &[&[AtomicU8]]) -> io::Result<(Vec<libc::iovec>, c_int)> {
        let vectors: Vec<_> = guest
            .iter()
            .map(|run| libc::iovec {
                iov_base: run.as_ptr().cast_mut().cast(),
                iov_len: run.len(),
            })
            .collect();
        let count = c_int::try_from(vectors.len()).map_err(io::Error::other)?;
        Ok((vectors, count))
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod native {
    use core::sync::atomic::AtomicU8;
    use std::{fs::File, io, os::windows::io::AsRawHandle as _};
    use windows_sys::Win32::{
        Foundation::ERROR_HANDLE_EOF,
        Storage::FileSystem::{ReadFile, WriteFile},
        System::IO::OVERLAPPED,
    };

    // Windows has no scattered transfer for buffered files, so one call moves only the first run.
    pub(super) fn read_once(file: &File, offset: u64, guest: &[&[AtomicU8]]) -> io::Result<usize> {
        let guest = guest.first().copied().unwrap_or_default();
        let mut read = 0;
        // SAFETY: the kernel writes at most `length` bytes into memory lent as atomics, and the
        // call on a synchronous handle returns only once it is done with every pointer.
        let is_read = unsafe {
            ReadFile(
                file.as_raw_handle(),
                guest.as_ptr().cast_mut().cast(),
                length(guest),
                &raw mut read,
                &mut at(offset),
            )
        };
        completed(is_read, read)
    }

    pub(super) fn write_once(file: &File, offset: u64, guest: &[&[AtomicU8]]) -> io::Result<usize> {
        let guest = guest.first().copied().unwrap_or_default();
        let mut written = 0;
        // SAFETY: the kernel reads at most `length` bytes from memory lent as atomics, and the
        // call on a synchronous handle returns only once it is done with every pointer.
        let is_written = unsafe {
            WriteFile(
                file.as_raw_handle(),
                guest.as_ptr().cast(),
                length(guest),
                &raw mut written,
                &mut at(offset),
            )
        };
        completed(is_written, written)
    }

    fn length(guest: &[AtomicU8]) -> u32 {
        u32::try_from(guest.len()).unwrap_or(u32::MAX)
    }

    fn at(offset: u64) -> OVERLAPPED {
        let mut position = OVERLAPPED::default();
        position.Anonymous.Anonymous.Offset = (offset & 0xffff_ffff) as u32;
        position.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
        position
    }

    fn completed(is_done: i32, count: u32) -> io::Result<usize> {
        if is_done != 0 {
            return Ok(count as usize);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_HANDLE_EOF.cast_signed()) {
            return Ok(0);
        }
        Err(error)
    }
}

#[cfg(all(kani, unix))]
mod proofs;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn guest_bytes(bytes: &[u8]) -> Vec<AtomicU8> {
        bytes.iter().copied().map(AtomicU8::new).collect()
    }

    pub(crate) fn host_bytes(guest: &[AtomicU8]) -> Vec<u8> {
        guest
            .iter()
            .map(|byte| byte.load(core::sync::atomic::Ordering::Relaxed))
            .collect()
    }

    #[test]
    fn transfers_keep_the_neighbouring_bytes_and_read_short_only_at_the_end() {
        let file = tempfile::tempfile().unwrap();
        write_all_at(&file, 0, &[&guest_bytes(&[0x11; 16])]).unwrap();
        let (first, second) = (guest_bytes(b"gu"), guest_bytes(b"est"));
        write_all_at(&file, 5, &[&first, &[], &second]).unwrap();
        assert_eq!(file.metadata().unwrap().len(), 16);

        let guest = guest_bytes(&[0; 20]);
        let runs = [&guest[12..15], &guest[1..6]];
        assert_eq!(read_at(&file, 4, &runs).unwrap(), 8);
        assert_eq!(
            host_bytes(&guest[..16]),
            b"\x00est\x11\x11\x00\x00\x00\x00\x00\x00\x11gu\x00".as_slice()
        );
        assert_eq!(read_at(&file, 10, &runs).unwrap(), 6);
        assert_eq!(read_at(&file, 16, &runs).unwrap(), 0);
    }
}
