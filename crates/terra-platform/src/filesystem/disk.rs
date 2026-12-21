//! A block backing file that the guest reaches only through range- and access-checked calls.

use super::AccessMode;
use std::{fs::File, io, path::Path};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskError {
    OutOfRange,
    ReadOnly,
    Io,
}

/// Fails unless `offset..offset + len` lies inside `capacity`, without overflow.
pub fn check_range(capacity: u64, offset: u64, len: u64) -> Result<(), DiskError> {
    let end = offset.checked_add(len).ok_or(DiskError::OutOfRange)?;
    if end > capacity {
        return Err(DiskError::OutOfRange);
    }
    Ok(())
}

/// Fixed-size block image opened with `access` and no resize path; each call checks access and
/// range before any native I/O.
pub struct DiskHandle {
    file: File,
    capacity: u64,
    access: AccessMode,
}

impl DiskHandle {
    pub fn open(path: &Path, access: AccessMode) -> io::Result<Self> {
        let file = open_disk(path, access)?;
        let capacity = file.metadata()?.len();
        Ok(Self {
            file,
            capacity,
            access,
        })
    }

    #[must_use]
    pub const fn capacity(&self) -> u64 {
        self.capacity
    }

    #[must_use]
    pub const fn access(&self) -> AccessMode {
        self.access
    }

    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), DiskError> {
        check_range(self.capacity, offset, buf.len() as u64)?;
        read_exact_at(&self.file, offset, buf).map_err(|_| DiskError::Io)
    }

    pub fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), DiskError> {
        self.ensure_writable()?;
        check_range(self.capacity, offset, buf.len() as u64)?;
        write_all_at(&self.file, offset, buf).map_err(|_| DiskError::Io)
    }

    pub fn discard(&mut self, offset: u64, len: u64) -> Result<(), DiskError> {
        self.ensure_writable()?;
        check_range(self.capacity, offset, len)?;
        discard(&self.file, offset, len).map_err(|_| DiskError::Io)
    }

    pub fn sync(&self) -> Result<(), DiskError> {
        self.file.sync_all().map_err(|_| DiskError::Io)
    }

    const fn ensure_writable(&self) -> Result<(), DiskError> {
        if self.access.is_read_only() {
            return Err(DiskError::ReadOnly);
        }
        Ok(())
    }
}

#[cfg(windows)]
fn positional_io(
    offset: u64,
    total: usize,
    zero_error: impl Fn() -> io::Error,
    mut step: impl FnMut(usize, u64) -> io::Result<usize>,
) -> io::Result<()> {
    let mut done = 0;
    while done < total {
        let at = offset
            .checked_add(u64::try_from(done).map_err(io::Error::other)?)
            .ok_or_else(|| io::Error::other("file offset overflow"))?;
        match step(done, at) {
            Ok(0) => return Err(zero_error()),
            Ok(len) => done += len,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn read_exact_at(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt as _;
        file.read_exact_at(buf, offset)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt as _;
        positional_io(
            offset,
            buf.len(),
            || io::Error::from(io::ErrorKind::UnexpectedEof),
            |done, at| file.seek_read(&mut buf[done..], at),
        )
    }
}

pub fn write_all_at(file: &File, offset: u64, buf: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt as _;
        file.write_all_at(buf, offset)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt as _;
        positional_io(
            offset,
            buf.len(),
            || io::Error::new(io::ErrorKind::WriteZero, "zero-length positional write"),
            |done, at| file.seek_write(&buf[done..], at),
        )
    }
}

fn discard(file: &File, offset: u64, len: u64) -> io::Result<()> {
    if len == 0 {
        return Ok(());
    }
    discard_file(file, offset, len)
}

fn open_disk(path: &Path, access: AccessMode) -> io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(!access.is_read_only());
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits().cast_signed());
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("block backing must be a regular file"));
    }
    Ok(file)
}

#[cfg(target_os = "linux")]
fn discard_file(file: &File, offset: u64, len: u64) -> io::Result<()> {
    rustix::fs::fallocate(
        file,
        rustix::fs::FallocateFlags::PUNCH_HOLE | rustix::fs::FallocateFlags::KEEP_SIZE,
        offset,
        len,
    )
    .map_err(io::Error::from)
    .or_else(ignore_unsupported)
}

#[cfg(target_os = "macos")]
fn discard_file(file: &File, offset: u64, len: u64) -> io::Result<()> {
    use std::os::fd::AsRawFd as _;
    let block = rustix::fs::fstatvfs(file)
        .map_err(io::Error::from)?
        .f_frsize;
    if block == 0 {
        return Err(io::Error::other("zero filesystem block size"));
    }
    let end = offset
        .checked_add(len)
        .ok_or_else(|| io::Error::other("discard range overflow"))?;
    let offset = offset
        .div_ceil(block)
        .checked_mul(block)
        .ok_or_else(|| io::Error::other("discard range overflow"))?;
    let end = end / block * block;
    if end <= offset {
        return Ok(());
    }
    let range = libc::fpunchhole_t {
        fp_flags: 0,
        reserved: 0,
        fp_offset: libc::off_t::try_from(offset).map_err(io::Error::other)?,
        fp_length: libc::off_t::try_from(end - offset).map_err(io::Error::other)?,
    };
    #[allow(unsafe_code)]
    // SAFETY: `file` is open and `range` lives for the call with the layout `F_PUNCHHOLE` expects.
    let result = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PUNCHHOLE, &range) };
    if result == 0 {
        Ok(())
    } else {
        ignore_unsupported(io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn discard_file(file: &File, offset: u64, len: u64) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        FILE_ZERO_DATA_INFORMATION, FSCTL_SET_SPARSE, FSCTL_SET_ZERO_DATA,
    };
    let start = i64::try_from(offset).map_err(io::Error::other)?;
    let end = start
        .checked_add(i64::try_from(len).map_err(io::Error::other)?)
        .ok_or_else(|| io::Error::other("discard range overflow"))?;
    let mut returned = 0;
    #[allow(unsafe_code)]
    // SAFETY: `file` is live, no input or output buffers are passed, and `returned` is writable.
    let sparse = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_SPARSE,
            core::ptr::null(),
            0,
            core::ptr::null_mut(),
            0,
            &raw mut returned,
            core::ptr::null_mut(),
        )
    };
    if sparse == 0 {
        return zero_file_range(file, offset, len);
    }
    let range = FILE_ZERO_DATA_INFORMATION {
        FileOffset: start,
        BeyondFinalZero: end,
    };
    #[allow(unsafe_code)]
    // SAFETY: `file` is live, `range` matches the size passed for `FSCTL_SET_ZERO_DATA`, and `returned` is writable.
    let zeroed = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_ZERO_DATA,
            (&raw const range).cast(),
            u32::try_from(core::mem::size_of_val(&range)).map_err(io::Error::other)?,
            core::ptr::null_mut(),
            0,
            &raw mut returned,
            core::ptr::null_mut(),
        )
    };
    if zeroed == 0 {
        return zero_file_range(file, offset, len);
    }
    Ok(())
}

#[cfg(windows)]
fn zero_file_range(file: &File, mut offset: u64, mut len: u64) -> io::Result<()> {
    let end = offset
        .checked_add(len)
        .ok_or_else(|| io::Error::other("discard range overflow"))?;
    if end > file.metadata()?.len() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    let zeroes = vec![0; usize::try_from(len.min(64 * 1024)).map_err(io::Error::other)?];
    while len > 0 {
        let chunk = usize::try_from(len.min(zeroes.len() as u64)).map_err(io::Error::other)?;
        write_all_at(file, offset, &zeroes[..chunk])?;
        offset += chunk as u64;
        len -= chunk as u64;
    }
    Ok(())
}

#[cfg(unix)]
fn ignore_unsupported(error: io::Error) -> io::Result<()> {
    (error.kind() == io::ErrorKind::Unsupported).ok_or(error)
}

#[cfg(all(kani, unix))]
mod proofs;

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A FIFO at a backing path is refused as not a regular file; without `O_NONBLOCK` the
    /// read-only open would block until a writer appeared.
    #[test]
    fn a_fifo_backing_is_refused_without_blocking() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("disk");
        let status = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            sender.send(DiskHandle::open(&path, AccessMode::ReadOnly).is_err())
        });
        let refused = receiver.recv_timeout(std::time::Duration::from_secs(30));
        assert_eq!(refused, Ok(true));
    }
}

#[cfg(all(test, windows))]
mod windows_discard_tests {
    use super::*;

    #[test]
    fn zero_fill_fallback_preserves_neighbors_and_file_length() {
        let file = tempfile::tempfile().unwrap();
        file.set_len(200_000).unwrap();
        write_all_at(&file, 0, &vec![0xa5; 200_000]).unwrap();
        zero_file_range(&file, 500, 131_000).unwrap();
        let mut contents = vec![0; 200_000];
        read_exact_at(&file, 0, &mut contents).unwrap();
        assert!(contents[..500].iter().all(|byte| *byte == 0xa5));
        assert!(contents[500..131_500].iter().all(|byte| *byte == 0));
        assert!(contents[131_500..].iter().all(|byte| *byte == 0xa5));
        assert!(zero_file_range(&file, 199_999, 2).is_err());
        assert_eq!(file.metadata().unwrap().len(), 200_000);
    }
}
