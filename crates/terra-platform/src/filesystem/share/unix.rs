use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;

use rustix::fs::{
    AtFlags, FileType as RustixFileType, Mode, OFlags, RawMode, Timespec, Timestamps,
};

use super::{
    Access, DirectoryEntry, Disposition, FileError, FileId, Kind, LeafRules, Stat, Time,
    validate_leaf_for,
};
use crate::filesystem::FilesystemStat;

pub(super) fn open_share_root(root: &Path) -> io::Result<File> {
    let names = plain_absolute_names(std::os::unix::ffi::OsStrExt::as_bytes(root.as_os_str()))?;
    #[cfg(target_os = "macos")]
    {
        let _ = names;
        Ok(rustix::fs::open(
            root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW_ANY | OFlags::CLOEXEC,
            Mode::empty(),
        )?
        .into())
    }
    #[cfg(target_os = "linux")]
    {
        open_each_name(names, File::open("/")?, |directory, name, flags| {
            rustix::fs::openat(directory, name, flags, Mode::empty())
                .map(File::from)
                .map_err(io::Error::from)
        })
    }
}

pub(super) fn open_granted_directory(root: &Path) -> io::Result<File> {
    open_share_root(root)
}

pub fn file_identity(file: &File) -> io::Result<FileId> {
    Ok(stat_of(rustix::fs::fstat(file)?).identity)
}

/// The names of an absolute path without `..`, skipping the empty and `.` segments the kernel
/// skips too.
fn plain_absolute_names(root: &[u8]) -> io::Result<impl Iterator<Item = &[u8]> + Clone> {
    let names = root
        .split(|&byte| byte == b'/')
        .filter(|name| !matches!(*name, b"" | b"."));
    if root.first() != Some(&b'/') || names.clone().any(|name| name == b"..") {
        return Err(io::Error::other("mount source is not an absolute path"));
    }
    Ok(names)
}

/// Opens each name below `start`, the previous one: parents need only search permission
/// (`O_PATH`), as on macOS and Windows; the last name is read.
#[cfg(target_os = "linux")]
fn open_each_name<'a>(
    names: impl Iterator<Item = &'a [u8]>,
    start: File,
    mut open_below: impl FnMut(&File, &[u8], OFlags) -> io::Result<File>,
) -> io::Result<File> {
    let mut directory = start;
    let mut names = names.peekable();
    while let Some(name) = names.next() {
        let access = if names.peek().is_some() {
            OFlags::PATH
        } else {
            OFlags::RDONLY
        };
        directory = open_below(
            &directory,
            name,
            access | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        )?;
    }
    Ok(directory)
}

fn validate_leaf(name: &str) -> Result<(), FileError> {
    validate_leaf_for(name, LeafRules::Unix)
}

pub struct DirectoryReader {
    directory: rustix::fs::Dir,
}

pub(super) fn map_errno(error: rustix::io::Errno) -> FileError {
    match error.raw_os_error() {
        libc::EACCES => FileError::Access,
        libc::EPERM => FileError::NotPermitted,
        libc::EROFS => FileError::ReadOnly,
        libc::ENOENT => FileError::Missing,
        libc::ENOTDIR => FileError::NotDirectory,
        libc::EISDIR => FileError::IsDirectory,
        libc::EEXIST => FileError::Exists,
        libc::ENOTEMPTY => FileError::NotEmpty,
        libc::ELOOP => FileError::Loop,
        libc::EINVAL => FileError::Invalid,
        libc::ENAMETOOLONG => FileError::NameTooLong,
        libc::ENOSYS | libc::ENOTSUP => FileError::Unsupported,
        code if code == libc::EOPNOTSUPP => FileError::Unsupported,
        libc::EXDEV => FileError::CrossDevice,
        libc::EBUSY => FileError::Busy,
        libc::ENOSPC | libc::EDQUOT => FileError::NoSpace,
        libc::EMLINK => FileError::TooManyLinks,
        libc::EBADF => FileError::BadDescriptor,
        libc::EOVERFLOW => FileError::Overflow,
        libc::EMSGSIZE => FileError::MessageSize,
        libc::EMFILE | libc::ENFILE => FileError::DescriptorBudget,
        libc::ENOMEM => FileError::OutOfMemory,
        libc::EFBIG => FileError::FileTooLarge,
        libc::ETXTBSY => FileError::TextFileBusy,
        _ => FileError::Io,
    }
}

#[allow(clippy::needless_pass_by_value)]
pub(super) fn map_io(error: io::Error) -> FileError {
    match error.raw_os_error() {
        Some(code) => map_errno(rustix::io::Errno::from_raw_os_error(code)),
        None => FileError::Io,
    }
}

fn kind_of(file_type: RustixFileType) -> Kind {
    match file_type {
        RustixFileType::Directory => Kind::Directory,
        RustixFileType::RegularFile => Kind::RegularFile,
        RustixFileType::Symlink => Kind::SymbolicLink,
        RustixFileType::BlockDevice => Kind::BlockDevice,
        RustixFileType::CharacterDevice => Kind::CharacterDevice,
        RustixFileType::Fifo => Kind::Fifo,
        RustixFileType::Socket => Kind::Socket,
        RustixFileType::Unknown => Kind::Other,
    }
}

#[allow(
    clippy::cast_sign_loss,
    clippy::unnecessary_cast,
    clippy::useless_conversion
)]
fn stat_of(stat: rustix::fs::Stat) -> Stat {
    let mode = u32::from(stat.st_mode);
    let kind = kind_of(RustixFileType::from_raw_mode(stat.st_mode));
    Stat {
        identity: FileId {
            volume: stat.st_dev as u64,
            high: 0,
            low: stat.st_ino as u64,
        },
        kind,
        mode: Some(mode),
        link_count: u64::from(stat.st_nlink),
        size: u64::try_from(stat.st_size).unwrap_or(0),
        accessed: Some(Time {
            seconds: i64::try_from(stat.st_atime).unwrap_or(0),
            nanoseconds: u32::try_from(stat.st_atime_nsec).unwrap_or(0),
        }),
        modified: Some(Time {
            seconds: i64::try_from(stat.st_mtime).unwrap_or(0),
            nanoseconds: u32::try_from(stat.st_mtime_nsec).unwrap_or(0),
        }),
        changed: Some(Time {
            seconds: i64::try_from(stat.st_ctime).unwrap_or(0),
            nanoseconds: u32::try_from(stat.st_ctime_nsec).unwrap_or(0),
        }),
    }
}

pub fn stat_file(file: &File) -> Result<Stat, FileError> {
    rustix::fs::fstat(file).map(stat_of).map_err(map_errno)
}

pub fn stat_at(directory: &File, name: &str) -> Result<Stat, FileError> {
    validate_leaf(name)?;
    rustix::fs::statat(directory, name, AtFlags::SYMLINK_NOFOLLOW)
        .map(stat_of)
        .map_err(map_errno)
}

#[allow(clippy::expect_used)]
fn mode_bits(mode: u32) -> Mode {
    Mode::from_raw_mode(RawMode::try_from(mode & 0o777).expect("permission bits fit every RawMode"))
}

fn open_flags(access: Access) -> OFlags {
    let base = match access {
        Access::Read => OFlags::RDONLY,
        Access::Write => OFlags::WRONLY,
        Access::ReadWrite => OFlags::RDWR,
    };
    base | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK
}

pub fn create_open_at(
    directory: &File,
    name: &str,
    access: Access,
    disposition: Disposition,
    mode: u32,
) -> Result<(File, Stat), FileError> {
    validate_leaf(name)?;
    let flags = open_flags(access);
    let create_mode = mode_bits(mode);
    let create = || {
        rustix::fs::openat(
            directory,
            name,
            flags | OFlags::CREATE | OFlags::EXCL,
            create_mode,
        )
    };
    let open = || rustix::fs::openat(directory, name, flags, Mode::empty());
    let (fd, created) = match disposition {
        Disposition::Open => (open().map_err(map_errno)?, false),
        Disposition::Exclusive => (create().map_err(map_errno)?, true),
        Disposition::Create => match create() {
            Ok(fd) => (fd, true),
            Err(rustix::io::Errno::EXIST) => (open().map_err(map_errno)?, false),
            Err(error) => return Err(map_errno(error)),
        },
    };
    let file = File::from(fd);
    let mut stat = stat_file(&file)?;
    super::ensure_regular_file(stat.kind)?;
    if created {
        match apply_mode_file(&file, mode) {
            Ok(()) => {
                stat.mode = stat.mode.map(|current| (current & !0o777) | (mode & 0o777));
            }
            Err(FileError::Unsupported | FileError::NotPermitted) => {}
            Err(error) => return Err(error),
        }
    }
    Ok((file, stat))
}

pub fn open_directory_at(directory: &File, name: &str) -> Result<File, FileError> {
    validate_leaf(name)?;
    let fd = rustix::fs::openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(map_errno)?;
    Ok(File::from(fd))
}

/// `O_PATH`, where the system has it: a handle on metadata alone, which needs no read
/// permission.
#[cfg(target_os = "linux")]
#[allow(clippy::unnecessary_wraps)]
fn path_handle_flag() -> Option<OFlags> {
    Some(OFlags::PATH)
}

#[cfg(not(target_os = "linux"))]
fn path_handle_flag() -> Option<OFlags> {
    None
}

pub fn open_metadata_at(directory: &File, name: &str) -> Result<File, FileError> {
    validate_leaf(name)?;
    let path_handle = path_handle_flag().ok_or(FileError::Unsupported)?;
    let fd = rustix::fs::openat(
        directory,
        name,
        path_handle | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(map_errno)?;
    Ok(File::from(fd))
}

pub fn create_directory_at(directory: &File, name: &str, mode: u32) -> Result<(), FileError> {
    validate_leaf(name)?;
    rustix::fs::mkdirat(directory, name, mode_bits(mode)).map_err(map_errno)
}

/// An `O_PATH` handle refuses `fchmod`; its `/proc/self/fd` link reaches the same inode.
fn chmod_through_proc_link(file: &File, mode: u32) -> Result<(), FileError> {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::PermissionsExt as _;
    const PROC_FD_DIRECTORY: &[u8] = b"/proc/self/fd/";
    let digits = rustix::path::DecInt::from_fd(file);
    let mut link = [0_u8; PROC_FD_DIRECTORY.len() + 20];
    let (directory, rest) = link.split_at_mut(PROC_FD_DIRECTORY.len());
    directory.copy_from_slice(PROC_FD_DIRECTORY);
    rest[..digits.as_bytes().len()].copy_from_slice(digits.as_bytes());
    let length = PROC_FD_DIRECTORY.len() + digits.as_bytes().len();
    std::fs::set_permissions(
        Path::new(std::ffi::OsStr::from_bytes(&link[..length])),
        std::fs::Permissions::from_mode(mode & 0o777),
    )
    .map_err(map_io)
}

fn ensure_mode_changeable(kind: Kind) -> Result<(), FileError> {
    if matches!(kind, Kind::Directory | Kind::RegularFile) {
        Ok(())
    } else {
        Err(FileError::Access)
    }
}

fn apply_mode_file(file: &File, mode: u32) -> Result<(), FileError> {
    match rustix::fs::fchmod(file, mode_bits(mode)) {
        Err(rustix::io::Errno::BADF) if path_handle_flag().is_some() => {
            chmod_through_proc_link(file, mode)
        }
        result => result.map_err(map_errno),
    }
}

pub fn set_mode_file(file: &File, mode: u32) -> Result<(), FileError> {
    ensure_mode_changeable(stat_file(file)?.kind)?;
    apply_mode_file(file, mode)
}

/// Changes the mode through a metadata handle where the system has one, so the kind check and
/// the change reach the same inode.
pub fn set_mode_at(directory: &File, name: &str, mode: u32) -> Result<(), FileError> {
    if path_handle_flag().is_some() {
        return set_mode_file(&open_metadata_at(directory, name)?, mode);
    }
    ensure_mode_changeable(stat_at(directory, name)?.kind)?;
    rustix::fs::chmodat(directory, name, mode_bits(mode), AtFlags::SYMLINK_NOFOLLOW)
        .map_err(map_errno)
}

pub fn statfs(file: &File) -> Result<FilesystemStat, FileError> {
    let stat = rustix::fs::fstatvfs(file).map_err(map_errno)?;
    let block_size = if stat.f_frsize == 0 {
        stat.f_bsize
    } else {
        stat.f_frsize
    };
    if block_size == 0 {
        return Err(FileError::Io);
    }
    Ok(FilesystemStat {
        blocks: stat.f_blocks,
        blocks_free: stat.f_bfree,
        blocks_available: stat.f_bavail,
        files: stat.f_files,
        files_free: stat.f_ffree,
        block_size: u32::try_from(block_size).map_err(|_| FileError::Io)?,
        name_max: u32::try_from(stat.f_namemax).map_err(|_| FileError::Io)?,
    })
}

/// Refuses nanoseconds past a second: two such values are the kernel's `UTIME_NOW` and
/// `UTIME_OMIT` markers, which would silently change what the guest asked for.
fn timespec(time: Option<Time>) -> Result<Timespec, FileError> {
    match time {
        Some(time) if time.nanoseconds >= 1_000_000_000 => Err(FileError::Invalid),
        Some(time) => Ok(Timespec {
            tv_sec: time.seconds,
            tv_nsec: time.nanoseconds.into(),
        }),
        None => Ok(Timespec {
            tv_sec: 0,
            tv_nsec: rustix::fs::UTIME_OMIT,
        }),
    }
}

fn timestamps(accessed: Option<Time>, modified: Option<Time>) -> Result<Timestamps, FileError> {
    Ok(Timestamps {
        last_access: timespec(accessed)?,
        last_modification: timespec(modified)?,
    })
}

/// An `O_PATH` handle refuses `futimens`; an empty path names the handle itself.
#[cfg(target_os = "linux")]
fn utimens_empty_path(file: &File, times: &Timestamps) -> rustix::io::Result<()> {
    rustix::fs::utimensat(file, "", times, AtFlags::EMPTY_PATH)
}

#[cfg(not(target_os = "linux"))]
fn utimens_empty_path(_file: &File, _times: &Timestamps) -> rustix::io::Result<()> {
    Err(rustix::io::Errno::BADF)
}

pub fn set_times_file(
    file: &File,
    accessed: Option<Time>,
    modified: Option<Time>,
) -> Result<(), FileError> {
    let times = timestamps(accessed, modified)?;
    match rustix::fs::futimens(file, &times) {
        Err(rustix::io::Errno::BADF) => utimens_empty_path(file, &times),
        result => result,
    }
    .map_err(map_errno)
}

pub fn set_times_at(
    directory: &File,
    name: &str,
    accessed: Option<Time>,
    modified: Option<Time>,
) -> Result<(), FileError> {
    validate_leaf(name)?;
    let times = timestamps(accessed, modified)?;
    rustix::fs::utimensat(directory, name, &times, AtFlags::SYMLINK_NOFOLLOW).map_err(map_errno)
}

pub fn readlink_at(_root: &File, directory: &File, name: &str) -> Result<String, FileError> {
    validate_leaf(name)?;
    let target = rustix::fs::readlinkat(directory, name, Vec::new()).map_err(map_errno)?;
    let target = target.to_str().map_err(|_| FileError::Invalid)?.to_owned();
    super::validate_target(&target)?;
    Ok(target)
}

pub fn symlink_at(
    _root: &File,
    directory: &File,
    name: &str,
    target: &str,
) -> Result<(), FileError> {
    validate_leaf(name)?;
    super::validate_target(target)?;
    rustix::fs::symlinkat(target, directory, name).map_err(map_errno)
}

pub fn link_at(
    source_directory: &File,
    source_name: &str,
    destination_directory: &File,
    destination_name: &str,
) -> Result<(), FileError> {
    validate_leaf(source_name)?;
    validate_leaf(destination_name)?;
    rustix::fs::linkat(
        source_directory,
        source_name,
        destination_directory,
        destination_name,
        AtFlags::empty(),
    )
    .map_err(map_errno)
}

pub fn rename_at(
    old_directory: &File,
    old_name: &str,
    new_directory: &File,
    new_name: &str,
) -> Result<(), FileError> {
    validate_leaf(old_name)?;
    validate_leaf(new_name)?;
    rustix::fs::renameat(old_directory, old_name, new_directory, new_name).map_err(map_errno)
}

pub fn unlink_file_at(directory: &File, name: &str) -> Result<(), FileError> {
    validate_leaf(name)?;
    rustix::fs::unlinkat(directory, name, AtFlags::empty()).map_err(map_errno)
}

pub fn remove_directory_at(directory: &File, name: &str) -> Result<(), FileError> {
    validate_leaf(name)?;
    rustix::fs::unlinkat(directory, name, AtFlags::REMOVEDIR).map_err(map_errno)
}

pub fn read_at(file: &File, offset: u64, buffer: &mut [u8]) -> Result<usize, FileError> {
    loop {
        match file.read_at(buffer, offset) {
            Ok(count) => return Ok(count),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(map_io(error)),
        }
    }
}

pub fn sync_data(file: &File) -> Result<(), FileError> {
    file.sync_data().map_err(map_io)
}

pub fn sync_directory(directory: &File) -> Result<(), FileError> {
    directory.sync_all().map_err(map_io)
}

pub fn directory_reader(file: &File) -> Result<DirectoryReader, FileError> {
    let fd = rustix::fs::openat(
        file,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(map_errno)?;
    let directory = rustix::fs::Dir::new(fd).map_err(map_errno)?;
    Ok(DirectoryReader { directory })
}

fn entry_from_dirent(
    directory: Option<rustix::fd::BorrowedFd<'_>>,
    name_bytes: &[u8],
    file_type: RustixFileType,
) -> Option<DirectoryEntry> {
    if matches!(name_bytes, b"." | b"..") {
        return None;
    }
    let name = std::str::from_utf8(name_bytes).ok()?.to_owned();
    let mut kind = kind_of(file_type);
    if kind == Kind::Other
        && let Some(directory) = directory
        && let Ok(stat) = rustix::fs::statat(directory, name_bytes, AtFlags::SYMLINK_NOFOLLOW)
    {
        kind = kind_of(RustixFileType::from_raw_mode(stat.st_mode));
    }
    Some(DirectoryEntry { name, kind })
}

/// A directory listing as `next_entry` reads it: each raw entry, passed to `handle` with the
/// descriptor `entry_from_dirent` may stat through.
trait RawListing {
    fn read_raw<R>(
        &mut self,
        handle: impl FnOnce(
            Result<(&[u8], RustixFileType), rustix::io::Errno>,
            Option<rustix::fd::BorrowedFd<'_>>,
        ) -> R,
    ) -> Option<R>;
}

impl RawListing for rustix::fs::Dir {
    fn read_raw<R>(
        &mut self,
        handle: impl FnOnce(
            Result<(&[u8], RustixFileType), rustix::io::Errno>,
            Option<rustix::fd::BorrowedFd<'_>>,
        ) -> R,
    ) -> Option<R> {
        let entry = self.read()?;
        let directory = self.fd().ok();
        Some(match entry {
            Ok(entry) => handle(
                Ok((entry.file_name().to_bytes(), entry.file_type())),
                directory,
            ),
            Err(error) => handle(Err(error), directory),
        })
    }
}

fn next_entry(listing: &mut impl RawListing) -> Result<Option<DirectoryEntry>, FileError> {
    loop {
        let Some(listed) = listing.read_raw(|raw, directory| {
            let (name_bytes, file_type) = raw.map_err(map_errno)?;
            Ok(entry_from_dirent(directory, name_bytes, file_type))
        }) else {
            return Ok(None);
        };
        if let Some(entry) = listed? {
            return Ok(Some(entry));
        }
    }
}

impl DirectoryReader {
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<DirectoryEntry>, FileError> {
        next_entry(&mut self.directory)
    }
}

#[cfg(kani)]
mod proofs;

#[cfg(test)]
mod tests {
    use super::*;

    /// A hostile guest can name a host link or FIFO, so `NOFOLLOW` and the kind check must refuse
    /// each on a real filesystem.
    #[test]
    fn host_links_and_fifos_are_refused() {
        let temp = tempfile::tempdir().expect("root");
        let base = temp.path().canonicalize().expect("canonical root");
        std::os::unix::fs::symlink("/", base.join("abs")).expect("abs link");
        std::os::unix::fs::symlink("..", base.join("up")).expect("up link");
        let status = std::process::Command::new("mkfifo")
            .arg(base.join("fifo"))
            .status()
            .expect("mkfifo");
        assert!(status.success());
        let root = super::super::open_share_root(&base).expect("open root");

        for link in ["abs", "up"] {
            assert!(open_directory_at(&root, link).is_err(), "{link}");
            for disposition in [Disposition::Open, Disposition::Create] {
                assert!(
                    create_open_at(&root, link, Access::Read, disposition, 0o644).is_err(),
                    "{link}"
                );
            }
            assert_ne!(
                stat_at(&root, link).expect("stat link").kind,
                Kind::Directory
            );
        }
        assert_eq!(
            readlink_at(&root, &root, "abs"),
            Err(FileError::NotPermitted)
        );
        assert_eq!(
            create_open_at(&root, "fifo", Access::Read, Disposition::Open, 0).map(|_| ()),
            Err(FileError::Unsupported)
        );
        std::fs::create_dir(base.join("dir")).expect("dir");
        for disposition in [Disposition::Open, Disposition::Create] {
            assert_eq!(
                create_open_at(&root, "dir", Access::Read, disposition, 0o644).map(|_| ()),
                Err(FileError::IsDirectory)
            );
            assert_eq!(
                create_open_at(&root, "abs", Access::Read, disposition, 0o644).map(|_| ()),
                Err(FileError::Loop)
            );
        }

        assert!(base.join("abs").is_symlink());
    }

    /// A chmod the kernel denies keeps its errno instead of collapsing to `Io`; procfs refuses
    /// every mode change with `EPERM`, whoever asks.
    #[cfg(target_os = "linux")]
    #[test]
    fn chmod_failures_keep_their_errno() {
        let file = File::open("/proc/self/environ").expect("procfs file");
        assert_eq!(set_mode_file(&file, 0o777), Err(FileError::NotPermitted));
    }
}
