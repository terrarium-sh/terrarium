use std::fs::File;
use std::io;
use std::path::Path;

use rustix::fs::{AtFlags, FileType, Mode, OFlags, RawMode, Timespec, Timestamps};
use terra_limits::errno::{EACCES, EINVAL, EIO, EOPNOTSUPP, ESTALE};

pub(super) use super::open_share_root as open_granted_directory;
use super::{
    Access, DirectoryEntry, Disposition, EntryType, FileError, FileId, Kind, LeafRules, Object,
    ObjectId, PreparedMetadataChanges, Stat, Time, validate_leaf_for, validate_path_for,
};
use crate::filesystem::FilesystemStat;

pub(super) use os::change_metadata_at;
use os::{SEARCH_ONLY, map_errno, raw_stat_at, raw_stat_file};

const PERMISSION_BITS: u32 = 0o777;
pub(super) type FileTimes = Timestamps;

/// Only the last directory needs read permission.
pub(super) fn open_share_root(root: &Path) -> io::Result<File> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    os::open_root(root, flags)
        .map(File::from)
        .map_err(Into::into)
}

pub fn file_identity(file: &File) -> io::Result<FileId> {
    Ok(raw_stat_file(file)?.identity)
}

fn validate_leaf(name: &str) -> Result<(), FileError> {
    validate_leaf_for(name, LeafRules::Unix)
}

#[allow(clippy::needless_pass_by_value)]
pub(super) fn map_io(error: io::Error) -> FileError {
    match error.raw_os_error() {
        Some(code) => map_errno(rustix::io::Errno::from_raw_os_error(code)),
        None => FileError(EIO),
    }
}

fn kind_of(file_type: FileType) -> Kind {
    match file_type {
        FileType::Directory => Kind::Directory,
        FileType::RegularFile => Kind::RegularFile,
        FileType::Symlink => Kind::SymbolicLink,
        FileType::BlockDevice => Kind::BlockDevice,
        FileType::CharacterDevice => Kind::CharacterDevice,
        FileType::Fifo => Kind::Fifo,
        FileType::Socket => Kind::Socket,
        FileType::Unknown => Kind::Other,
    }
}

pub(super) fn stat_file(file: &File) -> Result<Stat, FileError> {
    raw_stat_file(file).map_err(map_errno)
}

pub(super) fn stat_at(directory: &File, name: &str) -> Result<Stat, FileError> {
    validate_leaf(name)?;
    raw_stat_at(directory, name, AtFlags::SYMLINK_NOFOLLOW).map_err(map_errno)
}

fn permissions(mode: u32) -> Mode {
    Mode::from_raw_mode((mode & PERMISSION_BITS) as RawMode)
}

/// Opens `path` below `directory` and follows no link in it. With `O_PATH`, a link at its end is
/// opened itself.
fn open_beneath(
    directory: &File,
    path: &str,
    flags: OFlags,
    mode: Mode,
) -> Result<File, FileError> {
    let flags = flags | OFlags::CLOEXEC;
    let opened = os::open_beneath(directory, path, flags, mode);
    opened.map(File::from).map_err(|error| match error {
        // The object was moved out of `directory` meanwhile.
        rustix::io::Errno::XDEV => FileError(ESTALE),
        error => map_errno(error),
    })
}

const fn access_flags(access: Access) -> OFlags {
    match access {
        Access::Read => OFlags::RDONLY,
        Access::Write => OFlags::WRONLY,
        Access::ReadWrite => OFlags::RDWR,
    }
}

pub(super) fn create_open_at(
    directory: &File,
    name: &str,
    access: Access,
    disposition: Disposition,
    mode: u32,
) -> Result<(File, Stat), FileError> {
    validate_leaf(name)?;
    let (creation, mode) = match disposition {
        Disposition::Open => (OFlags::empty(), Mode::empty()),
        Disposition::Create => (OFlags::CREATE, permissions(mode)),
        Disposition::Exclusive => (OFlags::CREATE | OFlags::EXCL, permissions(mode)),
    };
    let flags = access_flags(access) | OFlags::NONBLOCK | creation;
    let file = open_beneath(directory, name, flags, mode)?;
    let stat = stat_file(&file)?;
    super::ensure_regular_file(stat.kind)?;
    Ok((file, stat))
}

pub(super) fn open_directory_beneath(directory: &File, path: &str) -> Result<File, FileError> {
    validate_path_for(path, LeafRules::Unix)?;
    // Naming entries in a directory must not need read permission on it.
    let flags = SEARCH_ONLY | OFlags::DIRECTORY;
    open_beneath(directory, path, flags, Mode::empty())
}

pub(super) fn create_directory_at(
    directory: &File,
    name: &str,
    mode: u32,
) -> Result<Stat, FileError> {
    validate_leaf(name)?;
    rustix::fs::mkdirat(directory, name, permissions(mode)).map_err(map_errno)?;
    let stat = stat_at(directory, name)?;
    if stat.kind != Kind::Directory {
        return Err(FileError(ESTALE));
    }
    Ok(stat)
}

fn ensure_mode_changeable(kind: Kind) -> Result<(), FileError> {
    match kind {
        Kind::Directory | Kind::RegularFile => Ok(()),
        Kind::SymbolicLink => Err(FileError(EACCES)),
        Kind::BlockDevice | Kind::CharacterDevice | Kind::Fifo | Kind::Socket | Kind::Other => {
            Err(FileError(EOPNOTSUPP))
        }
    }
}

pub(super) fn set_mode_file(object: &Object, mode: u32) -> Result<(), FileError> {
    rustix::fs::fchmod(&**object, permissions(mode)).map_err(map_errno)
}

pub(super) fn statfs(file: &File) -> Result<FilesystemStat, FileError> {
    let stat = rustix::fs::fstatvfs(file).map_err(map_errno)?;
    let block_size = if stat.f_frsize == 0 {
        stat.f_bsize
    } else {
        stat.f_frsize
    };
    if block_size == 0 {
        return Err(FileError(EIO));
    }
    Ok(FilesystemStat {
        blocks: stat.f_blocks,
        blocks_free: stat.f_bfree,
        blocks_available: stat.f_bavail,
        files: stat.f_files,
        files_free: stat.f_ffree,
        block_size: u32::try_from(block_size).map_err(|_| FileError(EIO))?,
        name_max: u32::try_from(stat.f_namemax).map_err(|_| FileError(EIO))?,
    })
}

fn timespec(time: Option<Time>) -> Timespec {
    match time {
        Some(time) => Timespec {
            tv_sec: time.seconds,
            tv_nsec: time.nanoseconds.into(),
        },
        None => Timespec {
            tv_sec: 0,
            tv_nsec: rustix::fs::UTIME_OMIT,
        },
    }
}

#[allow(clippy::unnecessary_wraps)]
pub(super) fn prepare_file_times(
    accessed: Option<Time>,
    modified: Option<Time>,
) -> Result<FileTimes, FileError> {
    Ok(Timestamps {
        last_access: timespec(accessed),
        last_modification: timespec(modified),
    })
}

pub(super) fn set_times_file(object: &Object, times: &FileTimes) -> Result<(), FileError> {
    rustix::fs::futimens(&**object, times).map_err(map_errno)
}

/// macOS has no metadata-only handle, so the check and each change find the object by name.
#[cfg(any(target_os = "macos", kani))]
pub(super) fn change_named_metadata_at(
    directory: &File,
    name: &str,
    expected: ObjectId,
    changes: &PreparedMetadataChanges,
) -> Result<Stat, FileError> {
    let stat = stat_at(directory, name)?;
    stat.ensure_is(expected)?;
    if changes.is_empty() {
        return Ok(stat);
    }
    if let Some(mode) = changes.mode {
        ensure_mode_changeable(expected.kind)?;
        rustix::fs::chmodat(
            directory,
            name,
            permissions(mode),
            AtFlags::SYMLINK_NOFOLLOW,
        )
        .map_err(map_errno)?;
    }
    if let Some(times) = &changes.times {
        rustix::fs::utimensat(directory, name, times, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(map_errno)?;
    }
    stat_at(directory, name)
}

pub(super) fn readlink_at(
    directory: &File,
    name: &str,
    expected: ObjectId,
) -> Result<String, FileError> {
    stat_at(directory, name)?.ensure_is(expected)?;
    let target = rustix::fs::readlinkat(directory, name, Vec::new()).map_err(map_errno)?;
    let target = target.into_string().map_err(|_| FileError(EINVAL))?;
    super::validate_target(&target)?;
    Ok(target)
}

pub(super) fn symlink_at(directory: &File, name: &str, target: &str) -> Result<Stat, FileError> {
    validate_leaf(name)?;
    super::validate_target(target)?;
    rustix::fs::symlinkat(target, directory, name).map_err(map_errno)?;
    let stat = stat_at(directory, name)?;
    if stat.kind != Kind::SymbolicLink {
        return Err(FileError(ESTALE));
    }
    Ok(stat)
}

pub(super) fn link_at(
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

pub(super) fn rename_at(
    old_directory: &File,
    old_name: &str,
    new_directory: &File,
    new_name: &str,
) -> Result<(), FileError> {
    validate_leaf(old_name)?;
    validate_leaf(new_name)?;
    rustix::fs::renameat(old_directory, old_name, new_directory, new_name).map_err(map_errno)
}

pub(super) fn remove_at(
    directory: &File,
    name: &str,
    entry_type: EntryType,
) -> Result<(), FileError> {
    validate_leaf(name)?;
    let flags = match entry_type {
        EntryType::NonDirectory => AtFlags::empty(),
        EntryType::Directory => AtFlags::REMOVEDIR,
    };
    rustix::fs::unlinkat(directory, name, flags).map_err(map_errno)
}

pub(super) fn sync_data(file: &File) -> Result<(), FileError> {
    file.sync_data().map_err(map_io)
}

pub(super) fn sync_directory(directory: &File) -> Result<(), FileError> {
    directory.sync_all().map_err(map_io)
}

pub(super) fn reopen_directory(directory: &File) -> Result<File, FileError> {
    open_beneath(
        directory,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY,
        Mode::empty(),
    )
}

/// Lists the directory from its start, without names that are not UTF-8.
pub(super) fn entries(
    directory: &File,
) -> Result<impl Iterator<Item = Result<DirectoryEntry, FileError>>, FileError> {
    let entries = rustix::fs::Dir::read_from(directory).map_err(map_errno)?;
    Ok(entries.filter_map(|entry| match entry {
        Ok(entry) => {
            let name = entry.file_name().to_str().ok()?;
            if matches!(name, "." | "..") {
                return None;
            }
            Some(Ok(DirectoryEntry {
                name: name.to_owned(),
                kind: kind_of(entry.file_type()),
            }))
        }
        Err(error) => Some(Err(map_errno(error))),
    }))
}

#[cfg(target_os = "linux")]
mod os {
    use super::{
        FileError, FileId, Kind, ObjectId, PERMISSION_BITS, PreparedMetadataChanges, Stat, Time,
        ensure_mode_changeable, kind_of, map_io, stat_file, validate_leaf,
    };
    use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags, ResolveFlags};
    use std::fs::File;
    use std::os::fd::{AsFd, OwnedFd};
    use std::path::Path;
    use terra_limits::errno::EOPNOTSUPP;

    pub(super) const SEARCH_ONLY: OFlags = OFlags::PATH;

    pub(super) fn open_root(root: &Path, flags: OFlags) -> rustix::io::Result<OwnedFd> {
        rustix::fs::openat2(CWD, root, flags, Mode::empty(), ResolveFlags::NO_SYMLINKS)
    }

    /// Opening a socket, or a FIFO nobody reads, for writing gives `ENXIO`. The guest kernel takes
    /// `ENOSYS` for a request that never works.
    pub(super) fn map_errno(error: rustix::io::Errno) -> FileError {
        FileError(match error.raw_os_error() {
            libc::ENXIO | libc::ENOSYS => EOPNOTSUPP,
            number => number,
        })
    }

    pub(super) fn raw_stat_file(file: impl AsFd) -> rustix::io::Result<Stat> {
        raw_stat_at(file, "", AtFlags::EMPTY_PATH)
    }

    pub(super) fn raw_stat_at(
        directory: impl AsFd,
        name: &str,
        flags: AtFlags,
    ) -> rustix::io::Result<Stat> {
        use rustix::fs::{StatxFlags, StatxTimestamp};

        let wanted = StatxFlags::BASIC_STATS | StatxFlags::BTIME;
        // Otherwise listing a directory would mount everything autofs offers there.
        let flags = flags | AtFlags::NO_AUTOMOUNT;
        let stat = rustix::fs::statx(directory, name, flags, wanted)?;
        let kind = kind_of(FileType::from_raw_mode(stat.stx_mode.into()));
        let time = |time: StatxTimestamp| {
            Some(Time {
                seconds: time.tv_sec,
                nanoseconds: time.tv_nsec,
            })
        };
        // overlayfs, which has no block device, gives an object a new birth time when it copies it up
        // for its first change.
        let has_steady_birth_time = matches!(kind, Kind::RegularFile | Kind::Directory)
            && stat.stx_dev_major != 0
            && stat.stx_mask & StatxFlags::BTIME.bits() != 0;
        Ok(Stat {
            identity: FileId {
                volume: rustix::fs::makedev(stat.stx_dev_major, stat.stx_dev_minor),
                high: if has_steady_birth_time {
                    wrapping_nanoseconds(stat.stx_btime)
                } else {
                    0
                },
                low: stat.stx_ino,
            },
            kind,
            mode: Some(stat.stx_mode.into()),
            link_count: stat.stx_nlink.into(),
            size: stat.stx_size,
            accessed: time(stat.stx_atime),
            modified: time(stat.stx_mtime),
            changed: time(stat.stx_ctime),
        })
    }

    const fn wrapping_nanoseconds(time: rustix::fs::StatxTimestamp) -> u64 {
        time.tv_sec
            .cast_unsigned()
            .wrapping_mul(1_000_000_000)
            .wrapping_add(time.tv_nsec as u64)
    }

    pub(super) fn open_beneath(
        directory: &File,
        path: &str,
        flags: OFlags,
        mode: Mode,
    ) -> rustix::io::Result<OwnedFd> {
        let resolve = ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS;
        rustix::fs::openat2(directory, path, flags | OFlags::NOFOLLOW, mode, resolve)
    }

    /// An `O_PATH` handle refuses `fchmod`; its `/proc/self/fd` link reaches the same inode.
    fn chmod_through_proc_link(file: &impl AsFd, mode: u32) -> Result<(), FileError> {
        use std::os::unix::ffi::OsStrExt as _;
        const PROC_FD_DIRECTORY: &[u8] = b"/proc/self/fd/";
        let digits = rustix::path::DecInt::from_fd(file);
        let mut link = [0_u8; PROC_FD_DIRECTORY.len() + 20];
        let (directory, rest) = link.split_at_mut(PROC_FD_DIRECTORY.len());
        directory.copy_from_slice(PROC_FD_DIRECTORY);
        rest[..digits.as_bytes().len()].copy_from_slice(digits.as_bytes());
        let length = PROC_FD_DIRECTORY.len() + digits.as_bytes().len();
        std::fs::set_permissions(
            Path::new(std::ffi::OsStr::from_bytes(&link[..length])),
            std::os::unix::fs::PermissionsExt::from_mode(mode & PERMISSION_BITS),
        )
        .map_err(map_io)
    }

    pub(in super::super) fn change_metadata_at(
        directory: &File,
        name: &str,
        expected: ObjectId,
        changes: &PreparedMetadataChanges,
    ) -> Result<Stat, FileError> {
        validate_leaf(name)?;
        let object = super::open_beneath(directory, name, OFlags::PATH, Mode::empty())?;
        let stat = stat_file(&object)?;
        stat.ensure_is(expected)?;
        if changes.is_empty() {
            return Ok(stat);
        }
        if let Some(mode) = changes.mode {
            ensure_mode_changeable(expected.kind)?;
            chmod_through_proc_link(&object, mode)?;
        }
        if let Some(times) = &changes.times {
            // An `O_PATH` handle refuses `futimens`; an empty path names the handle itself.
            rustix::fs::utimensat(&object, "", times, AtFlags::EMPTY_PATH).map_err(map_errno)?;
        }
        stat_file(&object)
    }
}

#[cfg(target_os = "macos")]
mod os {
    use super::{FileError, FileId, Stat, Time, kind_of};
    use rustix::fs::{AtFlags, FileType, Mode, OFlags};
    use std::fs::File;
    use std::os::fd::{AsFd, OwnedFd};
    use std::path::Path;
    use terra_limits::errno::{
        EDQUOT, EIO, ELOOP, ENAMETOOLONG, ENOTEMPTY, EOPNOTSUPP, EOVERFLOW, ESTALE,
    };

    pub(in super::super) use super::change_named_metadata_at as change_metadata_at;

    pub(super) const SEARCH_ONLY: OFlags = OFlags::from_bits_retain(libc::O_SEARCH.cast_unsigned());

    pub(super) fn open_root(root: &Path, flags: OFlags) -> rustix::io::Result<OwnedFd> {
        rustix::fs::open(root, flags | OFlags::NOFOLLOW_ANY, Mode::empty())
    }

    /// The first 34 numbers are also Linux's, except `EDEADLK`.
    pub(super) fn map_errno(error: rustix::io::Errno) -> FileError {
        FileError(match error.raw_os_error() {
            libc::ENXIO | libc::ENOSYS | libc::ENOTSUP | libc::EOPNOTSUPP => EOPNOTSUPP,
            libc::ELOOP => ELOOP,
            libc::ENAMETOOLONG => ENAMETOOLONG,
            libc::ENOTEMPTY => ENOTEMPTY,
            libc::EDQUOT => EDQUOT,
            libc::ESTALE => ESTALE,
            libc::EOVERFLOW => EOVERFLOW,
            libc::EDEADLK => EIO,
            number @ 1..=34 => number,
            _ => EIO,
        })
    }

    /// APFS never reuses an inode number, and setting an old modification time moves the birth time.
    fn stat_of(stat: &rustix::fs::Stat) -> Stat {
        Stat {
            identity: FileId {
                volume: i64::from(stat.st_dev).cast_unsigned(),
                high: 0,
                low: stat.st_ino,
            },
            kind: kind_of(FileType::from_raw_mode(stat.st_mode)),
            mode: Some(stat.st_mode.into()),
            link_count: stat.st_nlink.into(),
            size: u64::try_from(stat.st_size).unwrap_or(0),
            accessed: Some(Time {
                seconds: stat.st_atime,
                nanoseconds: u32::try_from(stat.st_atime_nsec).unwrap_or(0),
            }),
            modified: Some(Time {
                seconds: stat.st_mtime,
                nanoseconds: u32::try_from(stat.st_mtime_nsec).unwrap_or(0),
            }),
            changed: Some(Time {
                seconds: stat.st_ctime,
                nanoseconds: u32::try_from(stat.st_ctime_nsec).unwrap_or(0),
            }),
        }
    }

    pub(super) fn raw_stat_file(file: impl AsFd) -> rustix::io::Result<Stat> {
        rustix::fs::fstat(file).map(|stat| stat_of(&stat))
    }

    pub(super) fn raw_stat_at(
        directory: impl AsFd,
        name: &str,
        flags: AtFlags,
    ) -> rustix::io::Result<Stat> {
        rustix::fs::statat(directory, name, flags).map(|stat| stat_of(&stat))
    }

    pub(super) fn open_beneath(
        directory: &File,
        path: &str,
        flags: OFlags,
        mode: Mode,
    ) -> rustix::io::Result<OwnedFd> {
        rustix::fs::openat(directory, path, flags | OFlags::NOFOLLOW_ANY, mode)
    }
}

#[cfg(kani)]
mod proofs;

#[cfg(test)]
mod tests {
    use super::super::MetadataChanges;
    use super::*;
    use terra_limits::errno::{EISDIR, ELOOP, ENOTDIR, EPERM};

    fn open_root(path: &Path) -> File {
        open_share_root(path).expect("open root")
    }

    fn link_target_at(directory: &File, name: &str) -> Result<String, FileError> {
        readlink_at(directory, name, stat_at(directory, name)?.object())
    }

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
        let root = open_root(&base);

        for link in ["abs", "up"] {
            assert!(open_directory_beneath(&root, link).is_err(), "{link}");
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
        assert_eq!(link_target_at(&root, "abs"), Err(FileError(EPERM)));
        assert_eq!(
            create_open_at(&root, "fifo", Access::Read, Disposition::Open, 0).map(|_| ()),
            Err(FileError(EOPNOTSUPP))
        );
        std::fs::create_dir(base.join("dir")).expect("dir");
        for disposition in [Disposition::Open, Disposition::Create] {
            assert_eq!(
                create_open_at(&root, "dir", Access::Read, disposition, 0o644).map(|_| ()),
                Err(FileError(EISDIR))
            );
            assert_eq!(
                create_open_at(&root, "abs", Access::Read, disposition, 0o644).map(|_| ()),
                Err(FileError(ELOOP))
            );
        }

        #[cfg(target_os = "linux")]
        {
            let mode = MetadataChanges {
                mode: Some(0o600),
                ..MetadataChanges::default()
            }
            .prepare()
            .unwrap();
            for (name, expected_error) in
                [("abs", FileError(EACCES)), ("fifo", FileError(EOPNOTSUPP))]
            {
                let object = stat_at(&root, name).expect("stat").object();
                assert_eq!(
                    change_metadata_at(&root, name, object, &mode),
                    Err(expected_error),
                    "{name}"
                );
            }
        }

        link_at(&root, "abs", &root, "linked").expect("hard link the symlink itself");
        assert_eq!(
            stat_at(&root, "linked").expect("stat hard link").identity,
            stat_at(&root, "abs")
                .expect("stat original symlink")
                .identity,
        );
        assert!(remove_at(&root, "abs", EntryType::Directory).is_err());
        assert!(remove_at(&root, "dir", EntryType::NonDirectory).is_err());
        assert!(base.join("abs").is_symlink());
        assert!(base.join("dir").is_dir());
    }

    #[test]
    fn create_uses_exact_access_and_preserves_existing_contents_and_mode() {
        let temporary = tempfile::tempdir().expect("root");
        let base = temporary.path().canonicalize().expect("canonical root");
        let root = open_root(&base);
        for (name, access, access_flags) in [
            ("read", Access::Read, OFlags::RDONLY),
            ("write", Access::Write, OFlags::WRONLY),
            ("both", Access::ReadWrite, OFlags::RDWR),
        ] {
            let (file, stat) = create_open_at(&root, name, access, Disposition::Exclusive, 0o4600)
                .expect("exclusive create");
            let flags = rustix::fs::fcntl_getfl(&file).expect("get file flags");
            assert_eq!(flags & OFlags::RWMODE, access_flags);
            assert!(flags.contains(OFlags::NONBLOCK));
            assert_eq!(stat.mode.expect("Unix mode") & 0o7777, 0o600);
        }
        std::fs::write(base.join("read"), "keep").expect("write fixture");
        let (_, stat) = create_open_at(&root, "read", Access::Read, Disposition::Create, 0)
            .expect("open existing");
        assert_eq!(stat.mode.expect("Unix mode") & 0o7777, 0o600);
        assert_eq!(
            open_directory_beneath(&root, "read").map(|_| ()),
            Err(FileError(ENOTDIR)),
        );
        assert_eq!(
            std::fs::read(base.join("read")).expect("read fixture"),
            b"keep"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn change_metadata_at_uses_path_handles_and_validates_names_and_links() {
        use std::os::unix::fs::PermissionsExt as _;

        let temporary = tempfile::tempdir().expect("root");
        let base = temporary.path().canonicalize().expect("canonical root");
        let original = base.join("original");
        std::fs::write(&original, b"original").expect("write original");
        let root = open_root(&base);
        let original_object = stat_at(&root, "original").expect("stat original").object();
        std::fs::set_permissions(&original, std::fs::Permissions::from_mode(0o000))
            .expect("remove permissions");
        let restore = MetadataChanges {
            mode: Some(0o600),
            ..MetadataChanges::default()
        }
        .prepare()
        .unwrap();
        let moved = base.join("moved");
        std::fs::rename(&original, &moved).expect("rename original");
        std::fs::write(&original, b"replacement").expect("replace original");
        assert_eq!(
            change_metadata_at(&root, "original", original_object, &restore),
            Err(FileError(ESTALE))
        );
        std::fs::rename(&moved, &original).expect("restore original");
        let changed = change_metadata_at(&root, "original", original_object, &restore)
            .expect("restore mode on 0000 file");
        assert_eq!(changed.mode.expect("Unix mode") & 0o777, 0o600);
        for name in ["../original", "original/child", "original\0"] {
            assert_eq!(
                change_metadata_at(&root, name, original_object, &restore),
                Err(FileError(EINVAL))
            );
        }

        let directory = base.join("dir");
        std::fs::create_dir(&directory).expect("directory");
        let directory_object = stat_at(&root, "dir").expect("stat directory").object();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o000))
            .expect("remove directory permissions");
        let time = Time {
            seconds: 1_700_000_000,
            nanoseconds: 0,
        };
        let directory_changes = MetadataChanges {
            mode: Some(0o700),
            accessed: Some(time),
            modified: Some(time),
        }
        .prepare()
        .unwrap();
        let stat = change_metadata_at(&root, "dir", directory_object, &directory_changes)
            .expect("change metadata-only directory");
        assert_eq!(stat.mode.expect("Unix mode") & 0o777, 0o700);
        assert_eq!(stat.accessed, Some(time));
        assert_eq!(stat.modified, Some(time));

        std::os::unix::fs::symlink("\\absolute", base.join("link")).expect("host symlink");
        assert_eq!(link_target_at(&root, "link"), Err(FileError(EPERM)));
    }

    /// A guest can set both times, the lowest only where the filesystem can hold it.
    #[test]
    fn times_before_1970_neither_panic_nor_change() {
        let temporary = tempfile::tempdir().expect("root");
        let base = temporary.path().canonicalize().expect("canonical root");
        std::fs::write(base.join("file"), b"x").expect("fixture");
        let root = open_root(&base);
        let (file, _) =
            create_open_at(&root, "file", Access::Read, Disposition::Open, 0).expect("open file");
        let object = Object::File(file);
        for seconds in [-5, i64::MIN] {
            let time = Time {
                seconds,
                nanoseconds: 0,
            };
            let times = MetadataChanges {
                accessed: Some(time),
                modified: Some(time),
                ..MetadataChanges::default()
            }
            .prepare()
            .unwrap()
            .times
            .unwrap();
            set_times_file(&object, &times).expect("set times");
            let named = stat_at(&root, "file").expect("stat name");
            assert_eq!(stat_file(&object).expect("stat handle"), named);
            assert!(named.modified.is_some_and(|time| time.seconds < 0));
        }
    }

    /// A chmod the kernel denies keeps its errno instead of collapsing to `Io`; procfs refuses
    /// every mode change with `EPERM`, whoever asks.
    #[cfg(target_os = "linux")]
    #[test]
    fn chmod_failures_keep_their_errno() {
        let object = Object::File(File::open("/proc/self/environ").expect("procfs file"));
        assert_eq!(set_mode_file(&object, 0o777), Err(FileError(EPERM)));
    }
}
