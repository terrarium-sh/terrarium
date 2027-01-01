//! The kernel and rustix are trusted to implement their operations. Models record the directory
//! handles, validated leaf names, open flags and permission modes supplied by Terra.
use super::super::proofs::{close_model, kind_from};
use super::*;
use rustix::fd::{AsFd, AsRawFd, FromRawFd as _, OwnedFd, RawFd};
use rustix::fs::{FileType, Mode, ResolveFlags, StatVfs, StatVfsMountFlags};
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};
use terra_limits::errno::ENOMEM;

const DIRECTORY: RawFd = 3;
const SECOND_DIRECTORY: RawFd = 4;
const OPENED_DESCRIPTOR: RawFd = 10;

static LEAF_ADDRESS: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];
static LEAF_LENGTH: [AtomicUsize; 2] = [AtomicUsize::new(usize::MAX), AtomicUsize::new(usize::MAX)];
static LEAVES_ACCEPTED: AtomicUsize = AtomicUsize::new(0);
static PATH_ADDRESS: AtomicUsize = AtomicUsize::new(0);
static PATH_LENGTH: AtomicUsize = AtomicUsize::new(usize::MAX);
static TARGET_ADDRESS: AtomicUsize = AtomicUsize::new(0);
static TARGET_LENGTH: AtomicUsize = AtomicUsize::new(usize::MAX);
static OPENED: AtomicBool = AtomicBool::new(false);
static OPEN_ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
static MAY_CREATE: AtomicBool = AtomicBool::new(false);
static MAY_OPEN_EXISTING: AtomicBool = AtomicBool::new(false);
static CREATE_FOUND_EXISTING: AtomicBool = AtomicBool::new(false);
static OPEN_CREATED: AtomicBool = AtomicBool::new(false);
static EXPECTED_ACCESS_BITS: AtomicU32 = AtomicU32::new(0);
static EXPECTED_OPEN_FLAGS: AtomicU32 = AtomicU32::new(0);
static REQUESTED_MODE: AtomicU32 = AtomicU32::new(0);
static STATTED_DESCRIPTOR: AtomicI32 = AtomicI32::new(-1);
static STATTED_MODE: AtomicU32 = AtomicU32::new(0);
static CHMOD_DESCRIPTOR: AtomicI32 = AtomicI32::new(-1);
static STATTED_BY_NAME: AtomicBool = AtomicBool::new(false);
static STATTED_LEAF_MODE: AtomicU32 = AtomicU32::new(0);
static UNLINK_FLAGS: AtomicU32 = AtomicU32::new(0);

fn validate_leaf_model(name: &str, rules: LeafRules) -> Result<(), FileError> {
    assert!(rules == LeafRules::Unix);
    if kani::any() {
        let index = LEAVES_ACCEPTED.load(Ordering::Relaxed);
        assert!(index < 2, "no harness accepts more than two names");
        LEAF_ADDRESS[index].store(name.as_ptr() as usize, Ordering::Relaxed);
        LEAF_LENGTH[index].store(name.len(), Ordering::Relaxed);
        LEAVES_ACCEPTED.store(index + 1, Ordering::Relaxed);
        Ok(())
    } else {
        Err(FileError(EINVAL))
    }
}

fn validate_path_model(path: &str, rules: LeafRules) -> Result<(), FileError> {
    assert!(rules == LeafRules::Unix);
    if kani::any() {
        PATH_ADDRESS.store(path.as_ptr() as usize, Ordering::Relaxed);
        PATH_LENGTH.store(path.len(), Ordering::Relaxed);
        Ok(())
    } else {
        Err(FileError(EINVAL))
    }
}

fn validate_target_model(target: &str) -> Result<(), FileError> {
    if kani::any() {
        TARGET_ADDRESS.store(target.as_ptr() as usize, Ordering::Relaxed);
        TARGET_LENGTH.store(target.len(), Ordering::Relaxed);
        Ok(())
    } else {
        Err(FileError(EINVAL))
    }
}

fn path_text<P: rustix::path::Arg>(path: &P) -> &str {
    path.as_str().expect("names are UTF-8")
}

fn assert_leaf(path: impl AsRef<[u8]>, index: usize) {
    let path = path.as_ref();
    assert!(
        LEAVES_ACCEPTED.load(Ordering::Relaxed) > index
            && LEAF_ADDRESS[index].load(Ordering::Relaxed) == path.as_ptr() as usize
            && LEAF_LENGTH[index].load(Ordering::Relaxed) == path.len(),
        "a syscall names only a leaf validate_leaf accepted"
    );
}

fn assert_target(path: impl AsRef<[u8]>) {
    let path = path.as_ref();
    assert!(
        TARGET_ADDRESS.load(Ordering::Relaxed) == path.as_ptr() as usize
            && TARGET_LENGTH.load(Ordering::Relaxed) == path.len(),
        "a link target is exactly one validate_target accepted"
    );
}

fn assert_descriptor(descriptor: RawFd, caller: RawFd) {
    assert!(
        descriptor == caller || (descriptor == OPENED_DESCRIPTOR && OPENED.load(Ordering::Relaxed)),
        "a syscall gets the caller's handle or one it opened on it"
    );
}

fn assert_masked(mode: Mode) {
    assert!(mode.as_raw_mode() & !0o777 == 0);
}

fn assert_not_following(flags: AtFlags) {
    assert!(flags.contains(AtFlags::SYMLINK_NOFOLLOW));
}

fn assert_plain_times(times: &Timestamps) {
    for time in [&times.last_access, &times.last_modification] {
        assert!(
            (0..1_000_000_000).contains(&time.tv_nsec)
                || (time.tv_sec == 0 && time.tv_nsec == rustix::fs::UTIME_OMIT),
            "a time reaches the kernel as a plain time or an omission"
        );
    }
}

fn errno() -> rustix::io::Errno {
    match kani::any_where(|choice: &u8| *choice < 3) {
        0 => rustix::io::Errno::EXIST,
        1 => rustix::io::Errno::NOENT,
        _ => rustix::io::Errno::PERM,
    }
}

#[allow(unsafe_code)]
fn any_opened() -> rustix::io::Result<OwnedFd> {
    if kani::any() {
        OPENED.store(true, Ordering::Relaxed);
        // SAFETY: the models never use or close the descriptor; see close_model.
        Ok(unsafe { OwnedFd::from_raw_fd(OPENED_DESCRIPTOR) })
    } else {
        Err(errno())
    }
}

#[allow(unsafe_code)]
fn any_opened_file() -> Result<File, FileError> {
    if kani::any() {
        OPENED.store(true, Ordering::Relaxed);
        // SAFETY: the models never use or close the descriptor; see close_model.
        Ok(unsafe { File::from_raw_fd(OPENED_DESCRIPTOR) })
    } else {
        Err(map_errno(errno()))
    }
}

fn assert_confined<Fd: AsFd>(directory: Fd, flags: OFlags, resolve: ResolveFlags) {
    assert!(directory.as_fd().as_raw_fd() == DIRECTORY);
    assert!(resolve == ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS);
    assert!(flags.contains(OFlags::NOFOLLOW | OFlags::CLOEXEC));
}

/// Model of `open_beneath`, which `open_beneath_confines_every_open` proves calls `openat2`.
fn open_beneath_leaf_model(
    directory: &File,
    path: &str,
    flags: OFlags,
    mode: Mode,
) -> Result<File, FileError> {
    assert!(directory.as_raw_fd() == DIRECTORY);
    assert_leaf(path, 0);
    let attempt = OPEN_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
    let creating_flags = OFlags::CREATE | OFlags::EXCL;
    let expected_flags = OFlags::from_bits_retain(
        EXPECTED_ACCESS_BITS.load(Ordering::Relaxed) | EXPECTED_OPEN_FLAGS.load(Ordering::Relaxed),
    );
    assert!(flags.difference(creating_flags) == expected_flags);
    let is_creating = flags.contains(OFlags::CREATE);
    if is_creating {
        assert!(MAY_CREATE.load(Ordering::Relaxed) && attempt == 0);
        assert!(flags.contains(OFlags::EXCL));
        assert!(mode.as_raw_mode() == REQUESTED_MODE.load(Ordering::Relaxed) & 0o777);
        OPEN_CREATED.store(true, Ordering::Relaxed);
    } else {
        assert!(!flags.contains(OFlags::EXCL) && mode.is_empty());
        assert!(if MAY_CREATE.load(Ordering::Relaxed) {
            attempt == 1
                && MAY_OPEN_EXISTING.load(Ordering::Relaxed)
                && CREATE_FOUND_EXISTING.load(Ordering::Relaxed)
        } else {
            attempt == 0
        });
    }
    let opened = any_opened_file();
    if let Err(error) = &opened {
        OPEN_CREATED.store(false, Ordering::Relaxed);
        CREATE_FOUND_EXISTING.store(
            is_creating && *error == FileError(EEXIST),
            Ordering::Relaxed,
        );
    }
    opened
}

fn open_beneath_dir_model(
    directory: &File,
    path: &str,
    flags: OFlags,
    mode: Mode,
) -> Result<File, FileError> {
    assert!(directory.as_raw_fd() == DIRECTORY);
    assert!(mode.is_empty());
    if PATH_LENGTH.load(Ordering::Relaxed) != usize::MAX {
        assert!(
            PATH_ADDRESS.load(Ordering::Relaxed) == path.as_ptr() as usize
                && PATH_LENGTH.load(Ordering::Relaxed) == path.len()
        );
        assert!(flags == OFlags::PATH | OFlags::DIRECTORY);
    } else {
        assert!(path.len() == 1 && path.as_bytes()[0] == b'.');
        assert!(flags == OFlags::RDONLY | OFlags::DIRECTORY);
    }
    OPEN_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
    any_opened_file()
}

static STATX_DEVICE_MAJOR: AtomicU32 = AtomicU32::new(0);
static STATX_DEVICE_MINOR: AtomicU32 = AtomicU32::new(0);
static STATX_INODE: AtomicU64 = AtomicU64::new(0);
static STATX_MASK: AtomicU32 = AtomicU32::new(0);
static STATX_BIRTH_SECONDS: AtomicU64 = AtomicU64::new(0);
static STATX_BIRTH_NANOSECONDS: AtomicU32 = AtomicU32::new(0);

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn statx_model<P: rustix::path::Arg, Fd: AsFd>(
    directory: Fd,
    path: P,
    flags: AtFlags,
    mask: rustix::fs::StatxFlags,
) -> rustix::io::Result<rustix::fs::Statx> {
    let descriptor = directory.as_fd().as_raw_fd();
    assert_descriptor(descriptor, DIRECTORY);
    assert!(mask.contains(rustix::fs::StatxFlags::BTIME));
    let path = path_text(&path);
    let by_name = !flags.contains(AtFlags::EMPTY_PATH);
    if by_name {
        assert_leaf(path, 0);
        assert_not_following(flags);
        STATTED_BY_NAME.store(true, Ordering::Relaxed);
    } else {
        assert!(path.is_empty());
        assert!(flags.difference(AtFlags::NO_AUTOMOUNT) == AtFlags::EMPTY_PATH);
    }
    if !kani::any::<bool>() {
        return Err(errno());
    }
    // SAFETY: Statx is plain integers; all-zero is a valid value.
    let mut stat: rustix::fs::Statx = unsafe { std::mem::zeroed() };
    stat.stx_mode = kani::any();
    stat.stx_mask = kani::any();
    stat.stx_ino = kani::any();
    stat.stx_dev_major = kani::any();
    stat.stx_dev_minor = kani::any();
    stat.stx_btime.tv_sec = kani::any();
    stat.stx_btime.tv_nsec = kani::any();
    if by_name {
        STATTED_LEAF_MODE.store(u32::from(stat.stx_mode), Ordering::Relaxed);
    } else {
        STATTED_DESCRIPTOR.store(descriptor, Ordering::Relaxed);
        STATTED_MODE.store(u32::from(stat.stx_mode), Ordering::Relaxed);
    }
    STATX_DEVICE_MAJOR.store(stat.stx_dev_major, Ordering::Relaxed);
    STATX_DEVICE_MINOR.store(stat.stx_dev_minor, Ordering::Relaxed);
    STATX_INODE.store(stat.stx_ino, Ordering::Relaxed);
    STATX_MASK.store(stat.stx_mask, Ordering::Relaxed);
    STATX_BIRTH_SECONDS.store(stat.stx_btime.tv_sec.cast_unsigned(), Ordering::Relaxed);
    STATX_BIRTH_NANOSECONDS.store(stat.stx_btime.tv_nsec, Ordering::Relaxed);
    Ok(stat)
}

#[cfg(target_os = "linux")]
fn assert_stat_of_statx(stat: &Stat, mode: u32) {
    let file_type = FileType::from_raw_mode(mode);
    assert!(
        stat.identity.volume
            == rustix::fs::makedev(
                STATX_DEVICE_MAJOR.load(Ordering::Relaxed),
                STATX_DEVICE_MINOR.load(Ordering::Relaxed),
            )
    );
    assert!(stat.identity.high == 0);
    assert!(stat.identity.low == STATX_INODE.load(Ordering::Relaxed));
    assert!((stat.kind == Kind::RegularFile) == (file_type == FileType::RegularFile));
    assert!((stat.kind == Kind::Directory) == (file_type == FileType::Directory));
    assert!((stat.kind == Kind::SymbolicLink) == (file_type == FileType::Symlink));
    let has_birth_time =
        STATX_MASK.load(Ordering::Relaxed) & rustix::fs::StatxFlags::BTIME.bits() != 0;
    let has_steady_birth_time = matches!(file_type, FileType::RegularFile | FileType::Directory)
        && STATX_DEVICE_MAJOR.load(Ordering::Relaxed) != 0;
    let expected = if has_steady_birth_time && has_birth_time {
        STATX_BIRTH_SECONDS
            .load(Ordering::Relaxed)
            .wrapping_mul(1_000_000_000)
            .wrapping_add(STATX_BIRTH_NANOSECONDS.load(Ordering::Relaxed).into())
    } else {
        0
    };
    assert!(stat.generation == expected);
}

fn mkdirat_model<P: rustix::path::Arg, Fd: AsFd>(
    directory: Fd,
    path: P,
    mode: Mode,
) -> rustix::io::Result<()> {
    assert!(directory.as_fd().as_raw_fd() == DIRECTORY);
    assert_leaf(path_text(&path), 0);
    assert!(mode.as_raw_mode() == REQUESTED_MODE.load(Ordering::Relaxed) & 0o777);
    if kani::any() { Ok(()) } else { Err(errno()) }
}

fn created_fchmod_model<Fd: AsFd>(file: Fd, mode: Mode) -> rustix::io::Result<()> {
    let descriptor = file.as_fd().as_raw_fd();
    assert!(descriptor == OPENED_DESCRIPTOR && OPENED.load(Ordering::Relaxed));
    assert!(OPEN_CREATED.load(Ordering::Relaxed));
    assert_masked(mode);
    assert!(
        STATTED_DESCRIPTOR.load(Ordering::Relaxed) == descriptor
            && FileType::from_raw_mode(STATTED_MODE.load(Ordering::Relaxed))
                == FileType::RegularFile
    );
    CHMOD_DESCRIPTOR.store(descriptor, Ordering::Relaxed);
    if kani::any() { Ok(()) } else { Err(errno()) }
}

fn direct_fchmod_model<Fd: AsFd>(file: Fd, mode: Mode) -> rustix::io::Result<()> {
    assert!(file.as_fd().as_raw_fd() == DIRECTORY);
    assert!(mode.as_raw_mode() == REQUESTED_MODE.load(Ordering::Relaxed) & 0o777);
    assert_masked(mode);
    if kani::any() { Ok(()) } else { Err(errno()) }
}

fn futimens_model<Fd: AsFd>(file: Fd, times: &Timestamps) -> rustix::io::Result<()> {
    assert_descriptor(file.as_fd().as_raw_fd(), DIRECTORY);
    assert_plain_times(times);
    if kani::any() { Ok(()) } else { Err(errno()) }
}

fn fstatvfs_model<Fd: AsFd>(file: Fd) -> rustix::io::Result<StatVfs> {
    assert_descriptor(file.as_fd().as_raw_fd(), DIRECTORY);
    if kani::any() {
        Ok(StatVfs {
            f_bsize: kani::any(),
            f_frsize: kani::any(),
            f_blocks: kani::any(),
            f_bfree: kani::any(),
            f_bavail: kani::any(),
            f_files: kani::any(),
            f_ffree: kani::any(),
            f_favail: kani::any(),
            f_fsid: kani::any(),
            f_flag: StatVfsMountFlags::empty(),
            f_namemax: kani::any(),
        })
    } else {
        Err(errno())
    }
}

#[allow(unsafe_code)]
fn readlinkat_model<P: rustix::path::Arg, Fd: AsFd, B: Into<Vec<u8>>>(
    directory: Fd,
    path: P,
    reuse: B,
) -> rustix::io::Result<CString> {
    std::mem::forget(reuse);
    assert_descriptor(directory.as_fd().as_raw_fd(), DIRECTORY);
    assert!(path_text(&path).as_ptr() as usize == CHECKED_NAME_ADDRESS.load(Ordering::Relaxed));
    assert!(IS_EXPECTED_OBJECT.load(Ordering::Relaxed));
    if !kani::any::<bool>() {
        return Err(errno());
    }
    let byte: u8 = kani::any();
    kani::assume(byte != 0);
    // SAFETY: the vec ends in its only nul.
    Ok(unsafe { CString::from_vec_with_nul_unchecked(vec![byte, 0]) })
}

fn symlinkat_model<P: rustix::path::Arg, Q: rustix::path::Arg, Fd: AsFd>(
    target: P,
    directory: Fd,
    name: Q,
) -> rustix::io::Result<()> {
    assert_descriptor(directory.as_fd().as_raw_fd(), DIRECTORY);
    assert_target(path_text(&target));
    assert_leaf(path_text(&name), 0);
    if kani::any() { Ok(()) } else { Err(errno()) }
}

fn assert_two_leaves<PFd: AsFd, QFd: AsFd>(
    old_directory: PFd,
    old_name: &str,
    new_directory: QFd,
    new_name: &str,
) {
    assert!(old_directory.as_fd().as_raw_fd() == DIRECTORY);
    assert!(new_directory.as_fd().as_raw_fd() == SECOND_DIRECTORY);
    assert_leaf(old_name, 0);
    assert_leaf(new_name, 1);
}

fn linkat_model<P: rustix::path::Arg, Q: rustix::path::Arg, PFd: AsFd, QFd: AsFd>(
    old_directory: PFd,
    old_name: P,
    new_directory: QFd,
    new_name: Q,
    flags: AtFlags,
) -> rustix::io::Result<()> {
    assert_two_leaves(
        old_directory,
        path_text(&old_name),
        new_directory,
        path_text(&new_name),
    );
    assert!(flags.is_empty());
    if kani::any() { Ok(()) } else { Err(errno()) }
}

fn renameat_model<P: rustix::path::Arg, Q: rustix::path::Arg, PFd: AsFd, QFd: AsFd>(
    old_directory: PFd,
    old_name: P,
    new_directory: QFd,
    new_name: Q,
) -> rustix::io::Result<()> {
    assert_two_leaves(
        old_directory,
        path_text(&old_name),
        new_directory,
        path_text(&new_name),
    );
    if kani::any() { Ok(()) } else { Err(errno()) }
}

fn unlinkat_model<P: rustix::path::Arg, Fd: AsFd>(
    directory: Fd,
    path: P,
    flags: AtFlags,
) -> rustix::io::Result<()> {
    assert!(directory.as_fd().as_raw_fd() == DIRECTORY);
    assert_leaf(path_text(&path), 0);
    assert!(flags.bits() == UNLINK_FLAGS.load(Ordering::Relaxed));
    if kani::any() { Ok(()) } else { Err(errno()) }
}

fn sync_model(file: &std::fs::File) -> io::Result<()> {
    assert_eq!(file.as_raw_fd(), DIRECTORY);
    if kani::any() {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(5))
    }
}

fn without_path_handles() -> Option<OFlags> {
    None
}

const fn packed(bytes: &[u8]) -> u128 {
    let mut value = 0;
    let mut at = 0;
    while at < bytes.len() {
        value |= (bytes[at] as u128) << (8 * at);
        at += 1;
    }
    value
}

macro_rules! syscall_proof {
    ($(#[$meta:meta])* fn $name:ident() $body:block) => {
        $(#[$meta])*
        #[kani::proof]
        #[kani::stub(crate::filesystem::share::names::validate_leaf_for, validate_leaf_model)]
        #[kani::stub(crate::filesystem::share::names::validate_target, validate_target_model)]
        #[kani::stub(<std::os::fd::OwnedFd as std::ops::Drop>::drop, close_model)]
        #[allow(unsafe_code)]
        fn $name() $body
    };
}

#[allow(unsafe_code)]
fn file(descriptor: RawFd) -> File {
    // SAFETY: the modelled syscalls never use or close the descriptor.
    unsafe { File::from_raw_fd(descriptor) }
}

fn name_of(bytes: &[u8; 2]) -> &str {
    let length = kani::any_where(|length: &usize| *length <= bytes.len());
    let name = std::str::from_utf8(&bytes[..length]);
    kani::assume(name.is_ok());
    name.unwrap_or_default()
}

fn any_expected_access() -> Access {
    let (access, bits) = match kani::any_where(|choice: &u8| *choice < 3) {
        0 => (Access::Read, OFlags::RDONLY),
        1 => (Access::Write, OFlags::WRONLY),
        _ => (Access::ReadWrite, OFlags::RDWR),
    };
    EXPECTED_ACCESS_BITS.store(bits.bits(), Ordering::Relaxed);
    access
}

fn any_time() -> Option<Time> {
    kani::any::<bool>().then(|| Time {
        seconds: kani::any(),
        nanoseconds: kani::any(),
    })
}

syscall_proof! {
    /// `stat_file` stats only its handle, and `stat_at` stats one validated leaf without
    /// following a link; both report the identity, kind and generation from `statx`.
    #[kani::stub(rustix::fs::statx::statx, statx_model)]
    #[cfg(target_os = "linux")]
    #[kani::unwind(5)]
    fn stat_touches_only_its_handle_or_validated_leaf() {
        let by_name: bool = kani::any();
        let bytes = kani::any();
        let result = if by_name {
            stat_at(&file(DIRECTORY), name_of(&bytes))
        } else {
            stat_file(&file(DIRECTORY))
        };
        if let Ok(stat) = &result {
            assert_stat_of_statx(
                stat,
                if by_name {
                    STATTED_LEAF_MODE.load(Ordering::Relaxed)
                } else {
                    STATTED_MODE.load(Ordering::Relaxed)
                },
            );
            kani::cover!(
                !by_name && stat.kind == Kind::Directory && stat.generation != 0,
                "a directory has a generation on a block device"
            );
            kani::cover!(
                by_name && stat.kind == Kind::RegularFile && stat.generation == 0,
                "a file has none elsewhere"
            );
        }
        kani::cover!(by_name && result.is_ok(), "a validated leaf stats");
        kani::cover!(!by_name && result.is_ok(), "a handle stats");
    }
}

syscall_proof! {
    /// `create_open_at`, for every access and disposition, opens one validated leaf via
    /// `open_beneath`, creates with permission bits only, adjusts the mode only of its own
    /// created descriptor, and returns `Ok` only for a regular file.
    #[kani::stub(crate::filesystem::share::unix::open_beneath, open_beneath_leaf_model)]
    #[kani::stub(rustix::fs::statx::statx, statx_model)]
    #[kani::stub(rustix::fs::fchmod, created_fchmod_model)]
    #[kani::unwind(5)]
    #[cfg(target_os = "linux")]
    fn create_open_at_opens_a_validated_regular_file_with_masked_mode() {
        let bytes = kani::any();
        let access = any_expected_access();
        let disposition = match kani::any_where(|choice: &u8| *choice < 3) {
            0 => Disposition::Open,
            1 => Disposition::Create,
            _ => Disposition::Exclusive,
        };
        MAY_CREATE.store(disposition != Disposition::Open, Ordering::Relaxed);
        MAY_OPEN_EXISTING.store(disposition == Disposition::Create, Ordering::Relaxed);
        EXPECTED_OPEN_FLAGS.store(OFlags::NONBLOCK.bits(), Ordering::Relaxed);
        let mode = kani::any();
        REQUESTED_MODE.store(mode, Ordering::Relaxed);
        let result = create_open_at(&file(DIRECTORY), name_of(&bytes), access, disposition, mode);
        let chmodded = CHMOD_DESCRIPTOR.load(Ordering::Relaxed);
        assert!(chmodded == -1 || chmodded == OPENED_DESCRIPTOR);
        if !OPEN_CREATED.load(Ordering::Relaxed) {
            assert!(chmodded == -1);
        }
        if let Ok((_, stat)) = &result {
            assert!(stat.kind == Kind::RegularFile);
            assert!(STATTED_DESCRIPTOR.load(Ordering::Relaxed) == OPENED_DESCRIPTOR);
            assert!(
                FileType::from_raw_mode(STATTED_MODE.load(Ordering::Relaxed))
                    == FileType::RegularFile
            );
        }
        kani::cover!(result.is_ok() && disposition == Disposition::Open, "open");
        kani::cover!(
            result.is_ok() && CREATE_FOUND_EXISTING.load(Ordering::Relaxed),
            "an ordinary create opens an existing file without changing its mode"
        );
        kani::cover!(
            result.is_ok() && disposition == Disposition::Exclusive,
            "exclusive create"
        );
        kani::cover!(
            chmodded == OPENED_DESCRIPTOR,
            "a created file adjusts its mode"
        );
    }
}

syscall_proof! {
    /// `open_directory_beneath` opens only a validated path as a directory, and
    /// `reopen_directory` reopens only its own directory through `.`.
    #[kani::stub(crate::filesystem::share::names::validate_path_for, validate_path_model)]
    #[kani::stub(crate::filesystem::share::unix::open_beneath, open_beneath_dir_model)]
    #[kani::unwind(5)]
    #[cfg(target_os = "linux")]
    fn directory_opens_use_only_confined_paths() {
        let is_reopen: bool = kani::any();
        let bytes = kani::any();
        let result = if is_reopen {
            reopen_directory(&file(DIRECTORY))
        } else {
            open_directory_beneath(&file(DIRECTORY), name_of(&bytes))
        };
        let is_accepted = is_reopen || PATH_LENGTH.load(Ordering::Relaxed) != usize::MAX;
        assert!(OPEN_ATTEMPTS.load(Ordering::Relaxed) == usize::from(is_accepted));
        if let Ok(opened) = &result {
            assert!(is_accepted && opened.as_raw_fd() == OPENED_DESCRIPTOR);
        }
        kani::cover!(is_reopen && result.is_ok(), "a directory is reopened");
        kani::cover!(!is_reopen && result.is_ok(), "a validated path opens");
        kani::cover!(!is_reopen && !is_accepted, "a refused path opens nothing");
    }
}

static GIVEN_FLAGS: AtomicU32 = AtomicU32::new(0);
static GIVEN_MODE: AtomicU32 = AtomicU32::new(0);
static ANSWERED_ERRNO: AtomicI32 = AtomicI32::new(0);

fn open_as_given_model<Fd: AsFd, P: rustix::path::Arg>(
    directory: Fd,
    path: P,
    flags: OFlags,
    mode: Mode,
    resolve: ResolveFlags,
) -> rustix::io::Result<OwnedFd> {
    assert_confined(directory, flags, resolve);
    let path = path_text(&path);
    assert!(
        PATH_ADDRESS.load(Ordering::Relaxed) == path.as_ptr() as usize
            && PATH_LENGTH.load(Ordering::Relaxed) == path.len()
    );
    let given = OFlags::from_bits_retain(GIVEN_FLAGS.load(Ordering::Relaxed));
    assert!(flags == given | OFlags::NOFOLLOW | OFlags::CLOEXEC);
    assert!(mode.bits() == GIVEN_MODE.load(Ordering::Relaxed));
    OPEN_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
    let code = kani::any_where(|code: &i32| (0..4096).contains(code));
    ANSWERED_ERRNO.store(code, Ordering::Relaxed);
    if code == 0 {
        // SAFETY: the models never use or close the descriptor; see close_model.
        #[allow(unsafe_code)]
        Ok(unsafe { OwnedFd::from_raw_fd(OPENED_DESCRIPTOR) })
    } else {
        Err(rustix::io::Errno::from_raw_os_error(code))
    }
}

syscall_proof! {
    /// Whatever the path, flags and mode, `open_beneath` makes one `openat2` below the given
    /// directory that neither leaves it nor follows a link, adds only `O_NOFOLLOW` and
    /// `O_CLOEXEC`, and returns what that call opened, or `Stale` for `EXDEV`.
    #[kani::stub(rustix::fs::openat2::openat2, open_as_given_model)]
    #[kani::unwind(5)]
    #[cfg(target_os = "linux")]
    fn open_beneath_confines_every_open() {
        let bytes = kani::any();
        let path = name_of(&bytes);
        let flags = OFlags::from_bits_retain(kani::any());
        let mode = Mode::from_bits_retain(kani::any());
        PATH_ADDRESS.store(path.as_ptr() as usize, Ordering::Relaxed);
        PATH_LENGTH.store(path.len(), Ordering::Relaxed);
        GIVEN_FLAGS.store(flags.bits(), Ordering::Relaxed);
        GIVEN_MODE.store(mode.bits(), Ordering::Relaxed);
        let result = open_beneath(&file(DIRECTORY), path, flags, mode);
        assert!(OPEN_ATTEMPTS.load(Ordering::Relaxed) == 1);
        let code = ANSWERED_ERRNO.load(Ordering::Relaxed);
        match &result {
            Ok(opened) => assert!(code == 0 && opened.as_raw_fd() == OPENED_DESCRIPTOR),
            Err(error) if code == libc::EXDEV => assert!(*error == FileError(ESTALE)),
            Err(error) => assert!(*error == map_errno(rustix::io::Errno::from_raw_os_error(code))),
        }
        kani::cover!(result.is_ok(), "an open succeeds");
        kani::cover!(code == libc::EXDEV, "a moved object is stale");
        kani::cover!(code != 0 && code != libc::EXDEV, "another open fails");
    }
}

static EXPECTED_VOLUME: AtomicU64 = AtomicU64::new(0);
static EXPECTED_HIGH: AtomicU64 = AtomicU64::new(0);
static EXPECTED_LOW: AtomicU64 = AtomicU64::new(0);
static EXPECTED_GENERATION: AtomicU64 = AtomicU64::new(0);
static EXPECTED_KIND: AtomicU8 = AtomicU8::new(0);
static IS_STATTED: AtomicBool = AtomicBool::new(false);
static IS_EXPECTED_OBJECT: AtomicBool = AtomicBool::new(false);
static IS_CHANGED: AtomicBool = AtomicBool::new(false);
static CHECKED_NAME_ADDRESS: AtomicUsize = AtomicUsize::new(0);

fn any_expected_object() -> ObjectId {
    let kind = kani::any_where(|kind: &u8| *kind < 8);
    let object = ObjectId {
        file: FileId {
            volume: kani::any(),
            high: kani::any(),
            low: kani::any(),
        },
        generation: kani::any(),
        kind: kind_from(kind),
    };
    EXPECTED_VOLUME.store(object.file.volume, Ordering::Relaxed);
    EXPECTED_HIGH.store(object.file.high, Ordering::Relaxed);
    EXPECTED_LOW.store(object.file.low, Ordering::Relaxed);
    EXPECTED_GENERATION.store(object.generation, Ordering::Relaxed);
    EXPECTED_KIND.store(kind, Ordering::Relaxed);
    object
}

fn checked_stat() -> Result<Stat, FileError> {
    if !kani::any::<bool>() {
        return Err(FileError(EIO));
    }
    let stat = Stat {
        identity: FileId {
            volume: kani::any(),
            high: kani::any(),
            low: kani::any(),
        },
        generation: kani::any(),
        kind: kind_from(kani::any_where(|kind: &u8| *kind < 8)),
        mode: None,
        link_count: 1,
        size: 0,
        accessed: None,
        modified: None,
        changed: None,
    };
    if !IS_STATTED.swap(true, Ordering::Relaxed) {
        let is_expected = stat.identity.volume == EXPECTED_VOLUME.load(Ordering::Relaxed)
            && stat.identity.high == EXPECTED_HIGH.load(Ordering::Relaxed)
            && stat.identity.low == EXPECTED_LOW.load(Ordering::Relaxed)
            && stat.generation == EXPECTED_GENERATION.load(Ordering::Relaxed)
            && stat.kind == kind_from(EXPECTED_KIND.load(Ordering::Relaxed));
        IS_EXPECTED_OBJECT.store(is_expected, Ordering::Relaxed);
    }
    Ok(stat)
}

fn handle_stat_model(target: &File) -> Result<Stat, FileError> {
    assert!(target.as_raw_fd() == OPENED_DESCRIPTOR && OPENED.load(Ordering::Relaxed));
    checked_stat()
}

fn name_stat_model(directory: &File, name: &str) -> Result<Stat, FileError> {
    assert_eq!(directory.as_raw_fd(), DIRECTORY);
    CHECKED_NAME_ADDRESS.store(name.as_ptr() as usize, Ordering::Relaxed);
    checked_stat()
}

fn record_handle_change(descriptor: RawFd) {
    assert!(descriptor == OPENED_DESCRIPTOR && OPENED.load(Ordering::Relaxed));
    assert!(IS_EXPECTED_OBJECT.load(Ordering::Relaxed));
    IS_CHANGED.store(true, Ordering::Relaxed);
}

fn object_set_permissions_model<P: AsRef<Path>>(
    path: P,
    permissions: std::fs::Permissions,
) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let bytes = path.as_ref().as_os_str().as_bytes();
    let mut chunk = [0_u8; 16];
    assert!(bytes.len() == 16);
    chunk.copy_from_slice(bytes);
    assert!(u128::from_le_bytes(chunk) == const { packed(b"/proc/self/fd/10") });
    assert!(permissions.mode() & !0o777 == 0);
    assert!(matches!(
        kind_from(EXPECTED_KIND.load(Ordering::Relaxed)),
        Kind::Directory | Kind::RegularFile
    ));
    record_handle_change(OPENED_DESCRIPTOR);
    Ok(())
}

fn object_utimensat_model<P: rustix::path::Arg, Fd: AsFd>(
    directory: Fd,
    path: P,
    times: &Timestamps,
    flags: AtFlags,
) -> rustix::io::Result<()> {
    record_handle_change(directory.as_fd().as_raw_fd());
    assert_plain_times(times);
    assert!(path_text(&path).is_empty() && flags == AtFlags::EMPTY_PATH);
    Ok(())
}

fn record_name_change(descriptor: RawFd, name: &[u8]) {
    assert!(descriptor == DIRECTORY);
    assert!(name.as_ptr() as usize == CHECKED_NAME_ADDRESS.load(Ordering::Relaxed));
    assert!(IS_EXPECTED_OBJECT.load(Ordering::Relaxed));
    IS_CHANGED.store(true, Ordering::Relaxed);
}

fn named_chmodat_model<P: rustix::path::Arg, Fd: AsFd>(
    directory: Fd,
    path: P,
    mode: Mode,
    flags: AtFlags,
) -> rustix::io::Result<()> {
    record_name_change(directory.as_fd().as_raw_fd(), path_text(&path).as_bytes());
    assert!(flags == AtFlags::SYMLINK_NOFOLLOW);
    assert_masked(mode);
    assert!(matches!(
        kind_from(EXPECTED_KIND.load(Ordering::Relaxed)),
        Kind::Directory | Kind::RegularFile
    ));
    if kani::any() { Ok(()) } else { Err(errno()) }
}

fn named_utimensat_model<P: rustix::path::Arg, Fd: AsFd>(
    directory: Fd,
    path: P,
    times: &Timestamps,
    flags: AtFlags,
) -> rustix::io::Result<()> {
    record_name_change(directory.as_fd().as_raw_fd(), path_text(&path).as_bytes());
    assert_not_following(flags);
    assert_plain_times(times);
    if kani::any() { Ok(()) } else { Err(errno()) }
}

fn check_change_metadata_at() {
    let bytes = kani::any();
    let changes = MetadataChanges {
        mode: kani::any(),
        accessed: any_time(),
        modified: any_time(),
    };
    let result = change_metadata_at(
        &file(DIRECTORY),
        name_of(&bytes),
        any_expected_object(),
        &changes,
    );
    let is_stale =
        IS_STATTED.load(Ordering::Relaxed) && !IS_EXPECTED_OBJECT.load(Ordering::Relaxed);
    if is_stale {
        assert!(result == Err(FileError(ESTALE)));
        assert!(!IS_CHANGED.load(Ordering::Relaxed));
    }
    if result.is_ok() {
        assert!(IS_EXPECTED_OBJECT.load(Ordering::Relaxed));
    }
    kani::cover!(
        result.is_ok() && changes.mode.is_some() && changes.has_times(),
        "the expected object changes"
    );
    kani::cover!(is_stale, "another object is stale");
}

syscall_proof! {
    /// With `O_PATH`, `change_metadata_at` opens one metadata handle via `open_beneath` and
    /// changes only that handle after its stat showed the expected object.
    #[kani::stub(crate::filesystem::share::unix::open_beneath, open_beneath_leaf_model)]
    #[kani::stub(crate::filesystem::share::unix::stat_file, handle_stat_model)]
    #[kani::stub(std::fs::set_permissions, object_set_permissions_model)]
    #[kani::stub(rustix::fs::utimensat, object_utimensat_model)]
    #[kani::unwind(5)]
    #[cfg(target_os = "linux")]
    fn change_metadata_at_changes_only_the_handle_that_showed_the_expected_object() {
        EXPECTED_ACCESS_BITS.store(OFlags::PATH.bits(), Ordering::Relaxed);
        EXPECTED_OPEN_FLAGS.store(0, Ordering::Relaxed);
        check_change_metadata_at();
    }
}

syscall_proof! {
    /// Without `O_PATH` (macOS), `change_metadata_at` changes by name, without following a link,
    /// only the name whose stat showed the expected object.
    #[kani::stub(crate::filesystem::share::unix::path_handle_flag, without_path_handles)]
    #[kani::stub(crate::filesystem::share::unix::stat_at, name_stat_model)]
    #[kani::stub(rustix::fs::chmodat, named_chmodat_model)]
    #[kani::stub(rustix::fs::utimensat, named_utimensat_model)]
    #[kani::unwind(5)]
    fn change_metadata_at_by_name_changes_only_the_name_that_showed_the_expected_object() {
        check_change_metadata_at();
    }
}

syscall_proof! {
    /// Handle-only operations (`set_mode_file`, `set_times_file`, `statfs`, `sync_data`,
    /// `sync_directory`) touch only the caller's handle, mask modes, and omit/bound timestamps.
    #[kani::stub(rustix::fs::fchmod, direct_fchmod_model)]
    #[kani::stub(rustix::fs::futimens, futimens_model)]
    #[kani::stub(rustix::fs::fstatvfs, fstatvfs_model)]
    #[kani::stub(std::fs::File::sync_data, sync_model)]
    #[kani::stub(std::fs::File::sync_all, sync_model)]
    #[kani::unwind(5)]
    fn handle_calls_touch_only_their_handle() {
        let choice = kani::any_where(|choice: &u8| *choice < 5);
        let is_ok = match choice {
            0 => {
                let mode = kani::any();
                REQUESTED_MODE.store(mode, Ordering::Relaxed);
                set_mode_file(&file(DIRECTORY), mode).is_ok()
            }
            1 => set_times_file(&file(DIRECTORY), any_time(), any_time()).is_ok(),
            2 => statfs(&file(DIRECTORY)).is_ok(),
            3 => sync_data(&file(DIRECTORY)).is_ok(),
            _ => sync_directory(&file(DIRECTORY)).is_ok(),
        };
        kani::cover!(choice == 0 && is_ok, "mode changes");
        kani::cover!(choice == 1 && is_ok, "times change");
        kani::cover!(choice == 2 && is_ok, "statfs reports");
        kani::cover!(choice == 3 && is_ok, "data syncs");
        kani::cover!(choice == 4 && is_ok, "directory syncs");
    }
}

fn created_stat_at_model(directory: &File, name: &str) -> Result<Stat, FileError> {
    assert_eq!(directory.as_raw_fd(), DIRECTORY);
    assert_leaf(name, 0);
    CHECKED_NAME_ADDRESS.store(name.as_ptr() as usize, Ordering::Relaxed);
    checked_stat()
}

fn created_change_metadata_at_model(
    directory: &File,
    name: &str,
    expected: ObjectId,
    changes: &MetadataChanges,
) -> Result<Stat, FileError> {
    assert_eq!(directory.as_raw_fd(), DIRECTORY);
    assert_leaf(name, 0);
    assert!(expected.kind == Kind::Directory);
    assert!(changes.mode == Some(REQUESTED_MODE.load(Ordering::Relaxed)));
    assert!(!changes.has_times());
    if kani::any() {
        Ok(Stat {
            identity: expected.file,
            generation: expected.generation,
            kind: Kind::Directory,
            mode: changes.mode,
            link_count: 1,
            size: 0,
            accessed: None,
            modified: None,
            changed: None,
        })
    } else {
        Err(map_errno(errno()))
    }
}

syscall_proof! {
    /// Directory leaf syscalls accept only validated leaves (and validated link targets), read a
    /// link only after its name showed the expected object, mask `mkdirat` mode, return a
    /// directory stat for `create_directory_at` and a symlink stat for `symlink_at`, never follow
    /// links on `linkat`, and pass `REMOVEDIR` only for `rmdir`.
    #[kani::stub(crate::filesystem::share::unix::stat_at, created_stat_at_model)]
    #[kani::stub(crate::filesystem::share::unix::change_metadata_at, created_change_metadata_at_model)]
    #[kani::stub(rustix::fs::mkdirat, mkdirat_model)]
    #[kani::stub(rustix::fs::readlinkat, readlinkat_model)]
    #[kani::stub(rustix::fs::symlinkat, symlinkat_model)]
    #[kani::stub(rustix::fs::linkat, linkat_model)]
    #[kani::stub(rustix::fs::renameat, renameat_model)]
    #[kani::stub(rustix::fs::unlinkat, unlinkat_model)]
    #[kani::unwind(5)]
    fn leaf_syscalls_use_only_validated_names() {
        let choice = kani::any_where(|choice: &u8| *choice < 7);
        let first_bytes = kani::any();
        let second_bytes = kani::any();
        let first = name_of(&first_bytes);
        let second = name_of(&second_bytes);
        let is_ok = match choice {
            0 => {
                let mode = kani::any();
                REQUESTED_MODE.store(mode, Ordering::Relaxed);
                let result = create_directory_at(&file(DIRECTORY), first, mode);
                if let Ok(stat) = &result {
                    assert!(stat.kind == Kind::Directory);
                }
                result.is_ok()
            }
            1 => match readlink_at(&file(DIRECTORY), first, any_expected_object()) {
                Ok(target) => {
                    assert_target(target);
                    true
                }
                Err(_) => false,
            },
            2 => {
                let result = symlink_at(&file(DIRECTORY), first, second);
                if let Ok(stat) = &result {
                    assert!(stat.kind == Kind::SymbolicLink);
                }
                result.is_ok()
            }
            3 => link_at(&file(DIRECTORY), first, &file(SECOND_DIRECTORY), second).is_ok(),
            4 => rename_at(&file(DIRECTORY), first, &file(SECOND_DIRECTORY), second).is_ok(),
            5 => {
                UNLINK_FLAGS.store(AtFlags::empty().bits(), Ordering::Relaxed);
                remove_at(&file(DIRECTORY), first, EntryType::NonDirectory).is_ok()
            }
            _ => {
                UNLINK_FLAGS.store(AtFlags::REMOVEDIR.bits(), Ordering::Relaxed);
                remove_at(&file(DIRECTORY), first, EntryType::Directory).is_ok()
            }
        };
        kani::cover!(choice == 0 && is_ok, "directory made");
        kani::cover!(choice == 1 && is_ok, "target read");
        kani::cover!(choice == 2 && is_ok, "link made");
        kani::cover!(choice == 3 && is_ok, "hard link made");
        kani::cover!(choice == 4 && is_ok, "leaf moved");
        kani::cover!(choice == 5 && is_ok, "file unlinked");
        kani::cover!(choice == 6 && is_ok, "directory removed");
    }
}

fn refused_listing_model<Fd: AsFd>(directory: Fd) -> rustix::io::Result<rustix::fs::Dir> {
    assert!(directory.as_fd().as_raw_fd() == DIRECTORY);
    Err(rustix::io::Errno::NOMEM)
}

syscall_proof! {
    /// A listing of the caller's directory that cannot start reports its error rather than an
    /// empty listing.
    #[kani::stub(rustix::fs::Dir::read_from, refused_listing_model)]
    #[kani::unwind(5)]
    fn a_listing_that_cannot_start_reports_its_error() {
        let directory = file(DIRECTORY);
        let result = entries(&directory);
        assert!(result.is_err());
        kani::cover!(
            matches!(result, Err(FileError(ENOMEM))),
            "the listing itself fails to start"
        );
    }
}

syscall_proof! {
    /// `known_kind` keeps a listed kind, and stats only an unknown one, through the listed
    /// directory, by the listed name, without following a link.
    #[kani::stub(rustix::fs::statx::statx, statx_model)]
    #[kani::unwind(5)]
    #[cfg(target_os = "linux")]
    fn an_unknown_entry_is_statted_only_by_its_own_name() {
        let bytes = kani::any();
        let name = name_of(&bytes);
        LEAF_ADDRESS[0].store(name.as_ptr() as usize, Ordering::Relaxed);
        LEAF_LENGTH[0].store(name.len(), Ordering::Relaxed);
        LEAVES_ACCEPTED.store(1, Ordering::Relaxed);
        let listed = kind_from(kani::any_where(|kind: &u8| *kind < 8));
        let kind = known_kind(&file(DIRECTORY), name, listed);
        let is_statted = STATTED_BY_NAME.load(Ordering::Relaxed);
        assert!(is_statted == (listed == Kind::Other));
        if listed != Kind::Other {
            assert!(kind == listed);
        }
        kani::cover!(is_statted && kind == Kind::Directory, "an unknown kind is found");
        kani::cover!(is_statted && kind == Kind::Other, "an unknown kind stays unknown");
        kani::cover!(!is_statted, "a known kind is kept");
    }
}

#[kani::proof]
#[kani::unwind(2)]
fn host_file_types_map_to_their_own_kind() {
    let (file_type, kind) = match kani::any_where(|choice: &u8| *choice < 8) {
        0 => (FileType::Directory, Kind::Directory),
        1 => (FileType::RegularFile, Kind::RegularFile),
        2 => (FileType::Symlink, Kind::SymbolicLink),
        3 => (FileType::BlockDevice, Kind::BlockDevice),
        4 => (FileType::CharacterDevice, Kind::CharacterDevice),
        5 => (FileType::Fifo, Kind::Fifo),
        6 => (FileType::Socket, Kind::Socket),
        _ => (FileType::Unknown, Kind::Other),
    };
    assert!(kind_of(file_type) == kind);
    kani::cover!(kind == Kind::Other, "an unknown type is mapped");
}

#[kani::proof]
#[kani::unwind(2)]
fn modes_keep_only_their_permission_bits() {
    let mode: u32 = kani::any();
    assert!(permissions(mode).as_raw_mode() == mode & 0o777);
    kani::cover!(mode & 0o7000 != 0, "setuid, setgid or sticky is requested");
}

/// A Linux error number reaches the guest as it is, except the two a guest would misread, and an
/// error without a number is `EIO`.
#[cfg(target_os = "linux")]
#[kani::proof]
#[kani::unwind(2)]
fn errnos_pass_through_but_for_unsupported_calls() {
    let code = kani::any_where(|code: &i32| (1..4096).contains(code));
    let is_unsupported = code == libc::ENXIO || code == libc::ENOSYS;
    let expected = FileError(if is_unsupported { EOPNOTSUPP } else { code });
    assert!(map_errno(rustix::io::Errno::from_raw_os_error(code)) == expected);
    assert!(map_io(io::Error::from_raw_os_error(code)) == expected);
    assert!(map_io(io::Error::from(io::ErrorKind::Other)) == FileError(EIO));
    kani::cover!(is_unsupported, "an unsupported call");
    kani::cover!(!is_unsupported, "any other error");
}

static ROOT_OPENS: AtomicUsize = AtomicUsize::new(0);

fn open_root_model<Fd: AsFd, P: rustix::path::Arg>(
    directory: Fd,
    path: P,
    flags: OFlags,
    mode: Mode,
    resolve: ResolveFlags,
) -> rustix::io::Result<OwnedFd> {
    assert!(directory.as_fd().as_raw_fd() == libc::AT_FDCWD);
    let path = path_text(&path);
    assert!(
        PATH_ADDRESS.load(Ordering::Relaxed) == path.as_ptr() as usize
            && PATH_LENGTH.load(Ordering::Relaxed) == path.len()
    );
    assert!(resolve == ResolveFlags::NO_SYMLINKS);
    assert!(flags == OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC);
    assert!(mode.is_empty());
    ROOT_OPENS.fetch_add(1, Ordering::Relaxed);
    any_opened()
}

#[kani::proof]
#[kani::unwind(8)]
#[kani::stub(rustix::fs::openat2::openat2, open_root_model)]
#[kani::stub(<std::os::fd::OwnedFd as std::ops::Drop>::drop, close_model)]
#[cfg(target_os = "linux")]
fn open_share_root_opens_only_a_plain_absolute_source_once() {
    let choice = kani::any_where(|choice: &usize| *choice < 7);
    let (source, is_plain) = [
        ("/", true),
        ("/a/b", true),
        ("/a..", true),
        ("", false),
        ("a/b", false),
        ("/..", false),
        ("/a/../b", false),
    ][choice];
    PATH_ADDRESS.store(source.as_ptr() as usize, Ordering::Relaxed);
    PATH_LENGTH.store(source.len(), Ordering::Relaxed);
    let result = crate::filesystem::share::open_share_root(Path::new(source));
    assert!(ROOT_OPENS.load(Ordering::Relaxed) == usize::from(is_plain));
    assert!(is_plain || result.is_err());
    kani::cover!(result.is_ok() && choice == 1, "a plain source opens");
    kani::cover!(result.is_err() && is_plain, "a refused open ends the call");
    kani::cover!(choice == 6, "a `..` segment is refused");
}
