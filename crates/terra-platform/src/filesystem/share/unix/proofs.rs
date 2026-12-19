//! Every OS call here is a model that asserts what the real call may receive: the caller's
//! descriptor (or one opened through a modelled open on it), a name `validate_leaf` accepted,
//! link-refusing flags and permission-bit-only modes. The validators are stubbed to record
//! the one value they accept; names are compared by address and length.
use super::*;
use rustix::fd::{AsFd, AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use rustix::fs::{FileType, StatVfs, StatVfsMountFlags};
use std::ffi::CString;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering};

const DIRECTORY: RawFd = 3;
const SECOND_DIRECTORY: RawFd = 4;
const OPENED_DESCRIPTOR: RawFd = 10;

static LEAF_ADDRESS: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];
static LEAF_LENGTH: [AtomicUsize; 2] = [AtomicUsize::new(usize::MAX), AtomicUsize::new(usize::MAX)];
static LEAVES_ACCEPTED: AtomicUsize = AtomicUsize::new(0);
static TARGET_ADDRESS: AtomicUsize = AtomicUsize::new(0);
static TARGET_LENGTH: AtomicUsize = AtomicUsize::new(usize::MAX);
static OPENED: AtomicBool = AtomicBool::new(false);
static OPEN_FLAGS: AtomicU32 = AtomicU32::new(0);
static OPENS_DOT: AtomicBool = AtomicBool::new(false);
static MAY_CREATE: AtomicBool = AtomicBool::new(false);
static OPEN_CREATED: AtomicBool = AtomicBool::new(false);
static EXPECTED_ACCESS_BITS: AtomicU32 = AtomicU32::new(0);
static CHMOD_ONLY_OPENED: AtomicBool = AtomicBool::new(false);
static STATTED_DESCRIPTOR: AtomicI32 = AtomicI32::new(-1);
static STATTED_MODE: AtomicU32 = AtomicU32::new(0);
static CHMOD_DESCRIPTOR: AtomicI32 = AtomicI32::new(-1);
static CHMOD_VIA_PROC: AtomicBool = AtomicBool::new(false);
static TIMES_BY_EMPTY_PATH: AtomicBool = AtomicBool::new(false);
static UNLINK_FLAGS: AtomicU32 = AtomicU32::new(0);
static STATTED_BY_NAME: AtomicBool = AtomicBool::new(false);
static STATTED_LEAF_MODE: AtomicU32 = AtomicU32::new(0);
static CHMODDED_BY_NAME: AtomicBool = AtomicBool::new(false);
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

fn validate_leaf_model(name: &str, rules: LeafRules) -> Result<(), FileError> {
    assert!(
        rules == LeafRules::Unix,
        "a Unix leaf is checked by the Unix rules"
    );
    if kani::any() {
        let index = LEAVES_ACCEPTED.load(Ordering::Relaxed);
        assert!(index < 2, "no harness accepts more than two names");
        LEAF_ADDRESS[index].store(name.as_ptr() as usize, Ordering::Relaxed);
        LEAF_LENGTH[index].store(name.len(), Ordering::Relaxed);
        LEAVES_ACCEPTED.store(index + 1, Ordering::Relaxed);
        Ok(())
    } else {
        Err(FileError::Invalid)
    }
}

fn validate_target_model(target: &str) -> Result<(), FileError> {
    if kani::any() {
        TARGET_ADDRESS.store(target.as_ptr() as usize, Ordering::Relaxed);
        TARGET_LENGTH.store(target.len(), Ordering::Relaxed);
        Ok(())
    } else {
        Err(FileError::Invalid)
    }
}

fn close_model(_descriptor: &mut OwnedFd) {}

fn path_text<P: rustix::path::Arg>(path: &P) -> &str {
    path.as_str().expect("names are UTF-8")
}

fn assert_leaf(path: &str, index: usize) {
    assert!(
        LEAVES_ACCEPTED.load(Ordering::Relaxed) > index
            && LEAF_ADDRESS[index].load(Ordering::Relaxed) == path.as_ptr() as usize
            && LEAF_LENGTH[index].load(Ordering::Relaxed) == path.len(),
        "a syscall names only a leaf validate_leaf accepted"
    );
}

fn assert_target(path: &str) {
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
    assert!(
        mode.as_raw_mode() & !0o777 == 0,
        "modes keep only permission bits"
    );
}

fn assert_not_following(flags: AtFlags) {
    assert!(
        flags.contains(AtFlags::SYMLINK_NOFOLLOW),
        "a named stat or utimens never follows a link"
    );
}

fn errno() -> rustix::io::Errno {
    match kani::any_where(|choice: &u8| *choice < 3) {
        0 => rustix::io::Errno::EXIST,
        1 => rustix::io::Errno::NOENT,
        _ => rustix::io::Errno::PERM,
    }
}

#[allow(unsafe_code)]
fn any_stat() -> rustix::fs::Stat {
    // SAFETY: Stat is plain integers; all-zero is a valid value.
    let mut stat: rustix::fs::Stat = unsafe { std::mem::zeroed() };
    stat.st_mode = kani::any();
    stat
}

#[allow(unsafe_code)]
fn openat_model<P: rustix::path::Arg, Fd: AsFd>(
    directory: Fd,
    path: P,
    flags: OFlags,
    mode: Mode,
) -> rustix::io::Result<OwnedFd> {
    assert_descriptor(directory.as_fd().as_raw_fd(), DIRECTORY);
    let path = path_text(&path);
    if OPENS_DOT.load(Ordering::Relaxed) {
        assert!(path == ".", "a directory is reread through `.`");
    } else {
        assert_leaf(path, 0);
    }
    assert!(
        flags.contains(OFlags::NOFOLLOW),
        "openat never follows a link"
    );
    assert_masked(mode);
    assert!(
        !flags.intersects(OFlags::TRUNC | OFlags::APPEND),
        "an open never truncates or appends"
    );
    if flags.contains(OFlags::CREATE) {
        assert!(
            MAY_CREATE.load(Ordering::Relaxed),
            "only a creating call creates"
        );
        assert!(flags.contains(OFlags::EXCL), "a creating open is exclusive");
        OPEN_CREATED.store(true, Ordering::Relaxed);
    }
    assert!(
        (flags & OFlags::RWMODE).bits() == EXPECTED_ACCESS_BITS.load(Ordering::Relaxed),
        "an open asks for exactly the access it was given"
    );
    OPEN_FLAGS.store(flags.bits(), Ordering::Relaxed);
    if kani::any() {
        OPENED.store(true, Ordering::Relaxed);
        // SAFETY: the models never use or close the descriptor; see close_model.
        Ok(unsafe { OwnedFd::from_raw_fd(OPENED_DESCRIPTOR) })
    } else {
        Err(errno())
    }
}

fn fstat_model<Fd: AsFd>(file: Fd) -> rustix::io::Result<rustix::fs::Stat> {
    let descriptor = file.as_fd().as_raw_fd();
    assert_descriptor(descriptor, DIRECTORY);
    if kani::any() {
        let stat = any_stat();
        STATTED_DESCRIPTOR.store(descriptor, Ordering::Relaxed);
        STATTED_MODE.store(u32::from(stat.st_mode), Ordering::Relaxed);
        Ok(stat)
    } else {
        Err(errno())
    }
}

fn statat_model<P: rustix::path::Arg, Fd: AsFd>(
    directory: Fd,
    path: P,
    flags: AtFlags,
) -> rustix::io::Result<rustix::fs::Stat> {
    assert_descriptor(directory.as_fd().as_raw_fd(), DIRECTORY);
    assert_leaf(path_text(&path), 0);
    assert_not_following(flags);
    STATTED_BY_NAME.store(true, Ordering::Relaxed);
    if kani::any() {
        let stat = any_stat();
        STATTED_LEAF_MODE.store(u32::from(stat.st_mode), Ordering::Relaxed);
        Ok(stat)
    } else {
        Err(errno())
    }
}

fn mkdirat_model<P: rustix::path::Arg, Fd: AsFd>(
    directory: Fd,
    path: P,
    mode: Mode,
) -> rustix::io::Result<()> {
    assert_descriptor(directory.as_fd().as_raw_fd(), DIRECTORY);
    assert_leaf(path_text(&path), 0);
    assert_masked(mode);
    if kani::any() { Ok(()) } else { Err(errno()) }
}

fn assert_directory_or_regular(descriptor: RawFd) {
    let kind = FileType::from_raw_mode(STATTED_MODE.load(Ordering::Relaxed));
    assert!(
        STATTED_DESCRIPTOR.load(Ordering::Relaxed) == descriptor
            && matches!(kind, FileType::Directory | FileType::RegularFile),
        "a mode change reaches only a stat-checked directory or regular file"
    );
}

fn fchmod_model<Fd: AsFd>(file: Fd, mode: Mode) -> rustix::io::Result<()> {
    let descriptor = file.as_fd().as_raw_fd();
    assert_descriptor(descriptor, DIRECTORY);
    assert!(
        descriptor != DIRECTORY || !CHMOD_ONLY_OPENED.load(Ordering::Relaxed),
        "a mode change never reaches the caller's directory"
    );
    assert_masked(mode);
    assert_directory_or_regular(descriptor);
    CHMOD_DESCRIPTOR.store(descriptor, Ordering::Relaxed);
    match kani::any_where(|choice: &u8| *choice < 3) {
        0 => Ok(()),
        1 => Err(rustix::io::Errno::BADF),
        _ => Err(rustix::io::Errno::PERM),
    }
}

fn chmodat_model<P: rustix::path::Arg, Fd: AsFd>(
    directory: Fd,
    path: P,
    mode: Mode,
    flags: AtFlags,
) -> rustix::io::Result<()> {
    assert_descriptor(directory.as_fd().as_raw_fd(), DIRECTORY);
    assert_leaf(path_text(&path), 0);
    assert_masked(mode);
    assert!(
        flags.contains(AtFlags::SYMLINK_NOFOLLOW),
        "a named mode change never follows a link"
    );
    assert!(
        STATTED_BY_NAME.load(Ordering::Relaxed)
            && matches!(
                FileType::from_raw_mode(STATTED_LEAF_MODE.load(Ordering::Relaxed)),
                FileType::Directory | FileType::RegularFile
            ),
        "a named mode change reaches only a stat-checked directory or regular file"
    );
    CHMODDED_BY_NAME.store(true, Ordering::Relaxed);
    if kani::any() { Ok(()) } else { Err(errno()) }
}

/// Each time is a whole second plus less than one, or the omission an absent time asks for, so a
/// guest value never arrives as `UTIME_NOW`.
fn assert_plain_times(times: &Timestamps) {
    for time in [&times.last_access, &times.last_modification] {
        assert!(
            (0..1_000_000_000).contains(&time.tv_nsec)
                || (time.tv_sec == 0 && time.tv_nsec == rustix::fs::UTIME_OMIT),
            "a time reaches the kernel as a plain time or an omission"
        );
    }
}

fn futimens_model<Fd: AsFd>(file: Fd, times: &Timestamps) -> rustix::io::Result<()> {
    assert_descriptor(file.as_fd().as_raw_fd(), DIRECTORY);
    assert_plain_times(times);
    if kani::any() { Ok(()) } else { Err(errno()) }
}

/// `futimens` on an `O_PATH` handle, which the kernel refuses with `EBADF`.
fn path_handle_futimens_model<Fd: AsFd>(file: Fd, times: &Timestamps) -> rustix::io::Result<()> {
    assert_descriptor(file.as_fd().as_raw_fd(), DIRECTORY);
    assert_plain_times(times);
    Err(rustix::io::Errno::BADF)
}

/// The seam as macOS has it: no `O_PATH`.
fn without_path_handles() -> Option<OFlags> {
    None
}

/// Packs up to 16 bytes little-endian, at compile time, so a path compares without a loop.
const fn packed(bytes: &[u8]) -> u128 {
    let mut value = 0;
    let mut at = 0;
    while at < bytes.len() {
        value |= (bytes[at] as u128) << (8 * at);
        at += 1;
    }
    value
}

fn set_permissions_model<P: AsRef<Path>>(
    path: P,
    permissions: std::fs::Permissions,
) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    let descriptor = CHMOD_DESCRIPTOR.load(Ordering::Relaxed);
    const DIRECTORY_LINK: u128 = packed(b"/proc/self/fd/3");
    const OPENED_LINK: u128 = packed(b"/proc/self/fd/10");
    let (length, expected) = match descriptor {
        DIRECTORY => (15, DIRECTORY_LINK),
        OPENED_DESCRIPTOR => (16, OPENED_LINK),
        _ => panic!("the fallback follows an fchmod on the handle"),
    };
    let bytes = path.as_ref().as_os_str().as_bytes();
    assert!(
        bytes.len() == length,
        "the fallback path has the link's length"
    );
    let mut chunk = [0_u8; 16];
    chunk[..length].copy_from_slice(bytes);
    assert!(
        u128::from_le_bytes(chunk) == expected,
        "the fallback names the /proc link of the handle being changed"
    );
    assert!(
        permissions.mode() & !0o777 == 0,
        "modes keep only permission bits"
    );
    assert_directory_or_regular(descriptor);
    CHMOD_VIA_PROC.store(true, Ordering::Relaxed);
    if kani::any() {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(1))
    }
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

fn utimensat_model<P: rustix::path::Arg, Fd: AsFd>(
    directory: Fd,
    path: P,
    times: &Timestamps,
    flags: AtFlags,
) -> rustix::io::Result<()> {
    assert_descriptor(directory.as_fd().as_raw_fd(), DIRECTORY);
    assert_plain_times(times);
    let path = path_text(&path);
    if TIMES_BY_EMPTY_PATH.load(Ordering::Relaxed) {
        assert!(
            path.is_empty() && flags.contains(AtFlags::EMPTY_PATH),
            "a handle's times are set through an empty path"
        );
    } else {
        assert_leaf(path, 0);
        assert_not_following(flags);
    }
    if kani::any() { Ok(()) } else { Err(errno()) }
}

#[allow(unsafe_code)]
fn readlinkat_model<P: rustix::path::Arg, Fd: AsFd, B: Into<Vec<u8>>>(
    directory: Fd,
    path: P,
    reuse: B,
) -> rustix::io::Result<CString> {
    std::mem::forget(reuse);
    assert_descriptor(directory.as_fd().as_raw_fd(), DIRECTORY);
    assert_leaf(path_text(&path), 0);
    if !kani::any::<bool>() {
        return Err(errno());
    }
    let byte: u8 = kani::any();
    kani::assume(byte != 0);
    // SAFETY: the vec ends in its only nul.
    Ok(unsafe { CString::from_vec_with_nul_unchecked(vec![byte, 0]) })
}

/// Skips UTF-8 validation of the heap string, which CBMC cannot afford; a refused target
/// returns `Err` before `validate_target`, so only the accepted path matters here.
#[allow(unsafe_code)]
fn cstr_to_str_model(target: &std::ffi::CStr) -> Result<&str, std::str::Utf8Error> {
    let bytes = target.to_bytes();
    if kani::any() {
        kani::assume(bytes.is_ascii());
        // SAFETY: ASCII is valid UTF-8.
        Ok(unsafe { std::str::from_utf8_unchecked(bytes) })
    } else {
        Err(std::str::from_utf8(&[0xff]).unwrap_err())
    }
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

fn linkat_model<P: rustix::path::Arg, Q: rustix::path::Arg, PFd: AsFd, QFd: AsFd>(
    old_directory: PFd,
    old_name: P,
    new_directory: QFd,
    new_name: Q,
    flags: AtFlags,
) -> rustix::io::Result<()> {
    assert_descriptor(old_directory.as_fd().as_raw_fd(), DIRECTORY);
    assert_descriptor(new_directory.as_fd().as_raw_fd(), SECOND_DIRECTORY);
    assert_leaf(path_text(&old_name), 0);
    assert_leaf(path_text(&new_name), 1);
    assert!(
        !flags.contains(AtFlags::SYMLINK_FOLLOW),
        "a hard link never follows a link"
    );
    if kani::any() { Ok(()) } else { Err(errno()) }
}

fn renameat_model<P: rustix::path::Arg, Q: rustix::path::Arg, PFd: AsFd, QFd: AsFd>(
    old_directory: PFd,
    old_name: P,
    new_directory: QFd,
    new_name: Q,
) -> rustix::io::Result<()> {
    assert_descriptor(old_directory.as_fd().as_raw_fd(), DIRECTORY);
    assert_descriptor(new_directory.as_fd().as_raw_fd(), SECOND_DIRECTORY);
    assert_leaf(path_text(&old_name), 0);
    assert_leaf(path_text(&new_name), 1);
    if kani::any() { Ok(()) } else { Err(errno()) }
}

fn unlinkat_model<P: rustix::path::Arg, Fd: AsFd>(
    directory: Fd,
    path: P,
    flags: AtFlags,
) -> rustix::io::Result<()> {
    assert_descriptor(directory.as_fd().as_raw_fd(), DIRECTORY);
    assert_leaf(path_text(&path), 0);
    assert!(
        flags.bits() == UNLINK_FLAGS.load(Ordering::Relaxed),
        "unlinkat removes a file with no flags and a directory with REMOVEDIR"
    );
    if kani::any() { Ok(()) } else { Err(errno()) }
}

fn assert_handle(file: &File) {
    assert_eq!(
        file.as_raw_fd(),
        DIRECTORY,
        "a handle call stays on its handle"
    );
}

fn read_at_model(file: &File, buffer: &mut [u8], _offset: u64) -> io::Result<usize> {
    assert_handle(file);
    if !INTERRUPTED.swap(true, Ordering::Relaxed) && kani::any() {
        return Err(io::Error::from(io::ErrorKind::Interrupted));
    }
    if kani::any() {
        Ok(kani::any_where(|count: &usize| *count <= buffer.len()))
    } else {
        Err(io::Error::from_raw_os_error(5))
    }
}

fn sync_model(file: &File) -> io::Result<()> {
    assert_handle(file);
    if kani::any() {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(5))
    }
}

/// A proof with every syscall replaced by its asserting model.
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
fn directory(descriptor: RawFd) -> File {
    // SAFETY: the modelled syscalls never use or close the descriptor.
    unsafe { File::from_raw_fd(descriptor) }
}

fn name_of(bytes: &[u8; 2]) -> &str {
    let length = kani::any_where(|length: &usize| *length <= bytes.len());
    let name = std::str::from_utf8(&bytes[..length]);
    kani::assume(name.is_ok());
    name.unwrap_or_default()
}

/// Any access, recorded as the access bits `openat_model` expects.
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
    /// `stat_file` stats only the handle it was given.
    #[kani::stub(rustix::fs::fstat, fstat_model)]
    #[kani::unwind(5)]
    fn stat_file_touches_only_its_handle() {
        let result = stat_file(&directory(DIRECTORY));
        kani::cover!(result.is_ok(), "a handle stats");
    }
}

syscall_proof! {
    /// `stat_at` stats one validated leaf below the caller's directory without following a link.
    #[kani::stub(rustix::fs::statat, statat_model)]
    #[kani::unwind(5)]
    fn stat_at_stats_a_validated_leaf_without_following_links() {
        let bytes = kani::any();
        let result = stat_at(&directory(DIRECTORY), name_of(&bytes));
        kani::cover!(result.is_ok(), "a validated leaf stats");
    }
}

syscall_proof! {
    /// `create_open_at`, for every access and disposition, opens one validated leaf below the
    /// caller's directory without following a link, creates with permission bits only,
    /// changes the mode only of its own descriptor, and returns `Ok` only for a regular file
    /// whose stat it took on the descriptor it opened.
    #[kani::stub(rustix::fs::openat, openat_model)]
    #[kani::stub(rustix::fs::fstat, fstat_model)]
    #[kani::stub(rustix::fs::fchmod, fchmod_model)]
    #[kani::stub(std::fs::set_permissions, set_permissions_model)]
    #[kani::unwind(5)]
    fn create_open_at_opens_a_validated_regular_file_with_masked_mode() {
        let bytes = kani::any();
        let access = any_expected_access();
        let disposition = match kani::any_where(|choice: &u8| *choice < 3) {
            0 => Disposition::Open,
            1 => Disposition::Create,
            _ => Disposition::Exclusive,
        };
        MAY_CREATE.store(disposition != Disposition::Open, Ordering::Relaxed);
        CHMOD_ONLY_OPENED.store(true, Ordering::Relaxed);
        let result = create_open_at(
            &directory(DIRECTORY),
            name_of(&bytes),
            access,
            disposition,
            kani::any(),
        );
        let chmodded = CHMOD_DESCRIPTOR.load(Ordering::Relaxed);
        assert!(chmodded == -1 || chmodded == OPENED_DESCRIPTOR);
        if disposition == Disposition::Open {
            assert!(!OPEN_CREATED.load(Ordering::Relaxed) && chmodded == -1);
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
        kani::cover!(result.is_ok() && disposition == Disposition::Create, "create or open");
        kani::cover!(
            result.is_ok() && disposition == Disposition::Exclusive,
            "exclusive create"
        );
        kani::cover!(CHMOD_VIA_PROC.load(Ordering::Relaxed), "a created file falls back to /proc");
    }
}

syscall_proof! {
    /// `open_directory_at` opens one validated leaf below the caller's directory as a
    /// directory without following a link.
    #[kani::stub(rustix::fs::openat, openat_model)]
    #[kani::unwind(5)]
    fn open_directory_at_opens_a_validated_leaf_as_a_directory() {
        let bytes = kani::any();
        let result = open_directory_at(&directory(DIRECTORY), name_of(&bytes));
        if result.is_ok() {
            assert!(OPEN_FLAGS.load(Ordering::Relaxed) & OFlags::DIRECTORY.bits() != 0);
        }
        kani::cover!(result.is_ok(), "a validated leaf opens");
    }
}

syscall_proof! {
    /// `open_metadata_at` opens one validated leaf below the caller's directory as a
    /// metadata-only handle without following a link.
    #[kani::stub(rustix::fs::openat, openat_model)]
    #[kani::unwind(5)]
    #[cfg(target_os = "linux")]
    fn open_metadata_at_opens_a_validated_leaf_as_a_path_handle() {
        let bytes = kani::any();
        let result = open_metadata_at(&directory(DIRECTORY), name_of(&bytes));
        if result.is_ok() {
            assert!(OPEN_FLAGS.load(Ordering::Relaxed) & OFlags::PATH.bits() != 0);
        }
        kani::cover!(result.is_ok(), "a validated leaf opens");
    }
}

syscall_proof! {
    /// `create_directory_at` makes one validated leaf below the caller's directory with
    /// permission bits only.
    #[kani::stub(rustix::fs::mkdirat, mkdirat_model)]
    #[kani::unwind(5)]
    fn create_directory_at_makes_a_validated_leaf_with_masked_mode() {
        let bytes = kani::any();
        let result = create_directory_at(&directory(DIRECTORY), name_of(&bytes), kani::any());
        kani::cover!(result.is_ok(), "a directory is made");
    }
}

syscall_proof! {
    /// `set_mode_file` changes a handle's mode, through `fchmod` or its own `/proc/self/fd`
    /// link, only for a stat-checked directory or regular file and with permission bits only.
    #[kani::stub(rustix::fs::fchmod, fchmod_model)]
    #[kani::stub(rustix::fs::fstat, fstat_model)]
    #[kani::stub(std::fs::set_permissions, set_permissions_model)]
    #[kani::unwind(5)]
    #[cfg(target_os = "linux")]
    fn set_mode_file_changes_only_a_checked_handle_with_masked_mode() {
        let result = set_mode_file(&directory(DIRECTORY), kani::any());
        kani::cover!(result.is_ok(), "a handle changes mode");
        kani::cover!(CHMOD_VIA_PROC.load(Ordering::Relaxed), "the /proc fallback runs");
    }
}

syscall_proof! {
    /// `set_mode_at` changes one validated leaf's mode through a metadata handle it opened on
    /// the caller's directory, never through the path.
    #[kani::stub(rustix::fs::openat, openat_model)]
    #[kani::stub(rustix::fs::fchmod, fchmod_model)]
    #[kani::stub(rustix::fs::fstat, fstat_model)]
    #[kani::stub(std::fs::set_permissions, set_permissions_model)]
    #[kani::unwind(5)]
    #[cfg(target_os = "linux")]
    fn set_mode_at_changes_a_validated_leaf_through_its_own_handle() {
        let bytes = kani::any();
        CHMOD_ONLY_OPENED.store(true, Ordering::Relaxed);
        let result = set_mode_at(&directory(DIRECTORY), name_of(&bytes), kani::any());
        let chmodded = CHMOD_DESCRIPTOR.load(Ordering::Relaxed);
        assert!(chmodded == -1 || chmodded == OPENED_DESCRIPTOR);
        kani::cover!(result.is_ok(), "a leaf changes mode");
        kani::cover!(CHMOD_VIA_PROC.load(Ordering::Relaxed), "the /proc fallback runs");
    }
}

syscall_proof! {
    /// Without `O_PATH` (macOS), `open_metadata_at` makes no syscall and answers `Unsupported`
    /// for every name `validate_leaf` accepts.
    #[kani::stub(crate::filesystem::share::unix::path_handle_flag, without_path_handles)]
    #[kani::stub(rustix::fs::openat, openat_model)]
    #[kani::stub(rustix::fs::statat, statat_model)]
    #[kani::unwind(5)]
    fn open_metadata_at_without_path_handles_makes_no_syscall() {
        let result = open_metadata_at(&directory(DIRECTORY), name_of(&kani::any()));
        assert!(matches!(result, Err(FileError::Unsupported | FileError::Invalid)));
        assert!(!OPENED.load(Ordering::Relaxed) && !STATTED_BY_NAME.load(Ordering::Relaxed));
        kani::cover!(
            matches!(result, Err(FileError::Unsupported)),
            "metadata handle refused without syscalls"
        );
    }
}

syscall_proof! {
    /// Without `O_PATH` (macOS), `set_mode_file` calls only `fchmod`, on the caller's handle,
    /// only after a stat of that handle showed a directory or regular file, with permission bits
    /// only.
    #[kani::stub(crate::filesystem::share::unix::path_handle_flag, without_path_handles)]
    #[kani::stub(rustix::fs::fchmod, fchmod_model)]
    #[kani::stub(rustix::fs::fstat, fstat_model)]
    #[kani::stub(std::fs::set_permissions, set_permissions_model)]
    #[kani::unwind(5)]
    fn set_mode_file_by_fchmod_changes_only_a_checked_handle_with_masked_mode() {
        let result = set_mode_file(&directory(DIRECTORY), kani::any());
        assert!(!CHMOD_VIA_PROC.load(Ordering::Relaxed));
        assert!(CHMOD_DESCRIPTOR.load(Ordering::Relaxed) != -1 || !result.is_ok());
        kani::cover!(result.is_ok(), "a handle changes mode");
    }
}

syscall_proof! {
    /// Without `O_PATH` (macOS), `set_mode_at` calls `chmodat` on the caller's directory, for
    /// one validated leaf, without following a link, only after a link-refusing stat of that
    /// leaf showed a directory or regular file, with permission bits only.
    #[kani::stub(crate::filesystem::share::unix::path_handle_flag, without_path_handles)]
    #[kani::stub(rustix::fs::statat, statat_model)]
    #[kani::stub(rustix::fs::chmodat, chmodat_model)]
    #[kani::unwind(5)]
    fn set_mode_at_by_chmodat_changes_only_a_checked_validated_leaf_with_masked_mode() {
        let bytes = kani::any();
        let result = set_mode_at(&directory(DIRECTORY), name_of(&bytes), kani::any());
        assert!(CHMODDED_BY_NAME.load(Ordering::Relaxed) || !result.is_ok());
        kani::cover!(result.is_ok(), "a leaf changes mode");
    }
}

syscall_proof! {
    /// `set_times_file` on a handle `futimens` accepts (every macOS handle) sets the times of
    /// that handle alone.
    #[kani::stub(rustix::fs::futimens, futimens_model)]
    #[kani::unwind(5)]
    fn set_times_file_by_futimens_sets_only_its_handle() {
        let result = set_times_file(&directory(DIRECTORY), any_time(), any_time());
        kani::cover!(result.is_ok(), "a handle's times change");
    }
}

syscall_proof! {
    /// `statfs` queries only the handle it was given.
    #[kani::stub(rustix::fs::fstatvfs, fstatvfs_model)]
    #[kani::unwind(5)]
    fn statfs_touches_only_its_handle() {
        let result = statfs(&directory(DIRECTORY));
        kani::cover!(result.is_ok(), "a handle reports");
    }
}

syscall_proof! {
    /// `set_times_file` sets the times of an `O_PATH` handle it was given through an empty path.
    #[kani::stub(rustix::fs::futimens, path_handle_futimens_model)]
    #[kani::stub(rustix::fs::utimensat, utimensat_model)]
    #[kani::unwind(5)]
    #[cfg(target_os = "linux")]
    fn set_times_file_sets_only_its_handle_through_an_empty_path() {
        TIMES_BY_EMPTY_PATH.store(true, Ordering::Relaxed);
        let result = set_times_file(&directory(DIRECTORY), any_time(), any_time());
        kani::cover!(result.is_ok(), "a handle's times change");
    }
}

syscall_proof! {
    /// `set_times_at` sets the times of one validated leaf below the caller's directory
    /// without following a link.
    #[kani::stub(rustix::fs::utimensat, utimensat_model)]
    #[kani::unwind(5)]
    fn set_times_at_sets_a_validated_leaf_without_following_links() {
        let bytes = kani::any();
        let result =
            set_times_at(&directory(DIRECTORY), name_of(&bytes), any_time(), any_time());
        kani::cover!(result.is_ok(), "a leaf's times change");
    }
}

syscall_proof! {
    /// `readlink_at` reads one validated leaf below the caller's directory and returns `Ok`
    /// only with the target `validate_target` accepted.
    #[kani::stub(rustix::fs::readlinkat, readlinkat_model)]
    #[kani::stub(std::ffi::CStr::to_str, cstr_to_str_model)]
    #[kani::unwind(5)]
    fn readlink_at_returns_only_a_validated_target() {
        let bytes = kani::any();
        let root = directory(DIRECTORY);
        let result = readlink_at(&root, &root, name_of(&bytes));
        if let Ok(target) = &result {
            assert_target(target);
        }
        kani::cover!(result.is_ok(), "a target is read");
    }
}

syscall_proof! {
    /// `symlink_at` makes one validated leaf below the caller's directory pointing at exactly
    /// the target `validate_target` accepted.
    #[kani::stub(rustix::fs::symlinkat, symlinkat_model)]
    #[kani::unwind(5)]
    fn symlink_at_links_only_a_validated_target_at_a_validated_leaf() {
        let name_bytes = kani::any();
        let target_bytes = kani::any();
        let root = directory(DIRECTORY);
        let result = symlink_at(&root, &root, name_of(&name_bytes), name_of(&target_bytes));
        kani::cover!(result.is_ok(), "a link is made");
    }
}

syscall_proof! {
    /// `link_at` links one validated leaf of the first directory to one validated leaf of the
    /// second, without following links.
    #[kani::stub(rustix::fs::linkat, linkat_model)]
    #[kani::unwind(5)]
    fn link_at_joins_two_validated_leaves_without_following_links() {
        let old_bytes = kani::any();
        let new_bytes = kani::any();
        let result = link_at(
            &directory(DIRECTORY),
            name_of(&old_bytes),
            &directory(SECOND_DIRECTORY),
            name_of(&new_bytes),
        );
        kani::cover!(result.is_ok(), "a link is made");
    }
}

syscall_proof! {
    /// `rename_at` moves one validated leaf of the first directory to one validated leaf of
    /// the second, in that order.
    #[kani::stub(rustix::fs::renameat, renameat_model)]
    #[kani::unwind(5)]
    fn rename_at_moves_between_two_validated_leaves() {
        let old_bytes = kani::any();
        let new_bytes = kani::any();
        let result = rename_at(
            &directory(DIRECTORY),
            name_of(&old_bytes),
            &directory(SECOND_DIRECTORY),
            name_of(&new_bytes),
        );
        kani::cover!(result.is_ok(), "a leaf moves");
    }
}

syscall_proof! {
    /// `unlink_file_at` unlinks one validated leaf below the caller's directory with no flags,
    /// so a directory is never removed.
    #[kani::stub(rustix::fs::unlinkat, unlinkat_model)]
    #[kani::unwind(5)]
    fn unlink_file_at_unlinks_a_validated_leaf_without_removedir() {
        UNLINK_FLAGS.store(AtFlags::empty().bits(), Ordering::Relaxed);
        let bytes = kani::any();
        let result = unlink_file_at(&directory(DIRECTORY), name_of(&bytes));
        kani::cover!(result.is_ok(), "a file unlinks");
    }
}

syscall_proof! {
    /// `remove_directory_at` removes one validated leaf below the caller's directory with
    /// exactly `REMOVEDIR`.
    #[kani::stub(rustix::fs::unlinkat, unlinkat_model)]
    #[kani::unwind(5)]
    fn remove_directory_at_removes_a_validated_leaf_with_removedir() {
        UNLINK_FLAGS.store(AtFlags::REMOVEDIR.bits(), Ordering::Relaxed);
        let bytes = kani::any();
        let result = remove_directory_at(&directory(DIRECTORY), name_of(&bytes));
        kani::cover!(result.is_ok(), "a directory is removed");
    }
}

syscall_proof! {
    /// `read_at` reads only the handle it was given.
    #[kani::stub(<std::fs::File as std::os::unix::fs::FileExt>::read_at, read_at_model)]
    #[kani::unwind(5)]
    fn read_at_touches_only_its_handle() {
        let mut buffer = [0_u8; 2];
        let result = read_at(&directory(DIRECTORY), kani::any(), &mut buffer);
        kani::cover!(result.is_ok(), "a handle reads");
    }
}

syscall_proof! {
    /// `sync_data` syncs only the handle it was given.
    #[kani::stub(std::fs::File::sync_data, sync_model)]
    #[kani::unwind(5)]
    fn sync_data_touches_only_its_handle() {
        let result = sync_data(&directory(DIRECTORY));
        kani::cover!(result.is_ok(), "a handle syncs");
    }
}

syscall_proof! {
    /// `directory_reader` reopens only the handle it was given, through `.`, without following
    /// a link. `next_entry` has its own proof over a scripted listing.
    #[kani::stub(rustix::fs::openat, openat_model)]
    #[kani::unwind(5)]
    fn directory_reader_reopens_only_its_handle_through_dot() {
        OPENS_DOT.store(true, Ordering::Relaxed);
        let result = directory_reader(&directory(DIRECTORY));
        if result.is_ok() {
            assert!(OPEN_FLAGS.load(Ordering::Relaxed) & OFlags::DIRECTORY.bits() != 0);
        }
        kani::cover!(result.is_ok(), "a directory is reopened");
    }
}

fn refused_listing_model<Fd: Into<OwnedFd>>(fd: Fd) -> rustix::io::Result<rustix::fs::Dir> {
    drop(fd.into());
    Err(rustix::io::Errno::NOMEM)
}

syscall_proof! {
    /// A listing that cannot start reports its error rather than an empty listing.
    #[kani::stub(rustix::fs::openat, openat_model)]
    #[kani::stub(rustix::fs::Dir::new, refused_listing_model)]
    #[kani::unwind(5)]
    fn a_listing_that_cannot_start_reports_its_error() {
        OPENS_DOT.store(true, Ordering::Relaxed);
        let result = directory_reader(&directory(DIRECTORY));
        assert!(result.is_err());
        kani::cover!(
            matches!(result, Err(FileError::OutOfMemory)),
            "the listing itself fails to start"
        );
    }
}

syscall_proof! {
    /// `entry_from_dirent` never returns `.` or `..`, returns only the entry's own UTF-8 name, and
    /// stats an unknown kind only through the reader's own descriptor, by the entry's own name,
    /// without following a link. `DirectoryReader::next` only calls `next_entry` over
    /// `RawListing::read_raw`.
    #[kani::stub(rustix::fs::statat, statat_model)]
    #[kani::unwind(5)]
    fn directory_entries_are_utf8_names_statted_only_by_their_own_name() {
        let bytes: [u8; 2] = kani::any();
        let length = kani::any_where(|length: &usize| *length <= bytes.len());
        let name = &bytes[..length];
        LEAF_ADDRESS[0].store(name.as_ptr() as usize, Ordering::Relaxed);
        LEAF_LENGTH[0].store(name.len(), Ordering::Relaxed);
        LEAVES_ACCEPTED.store(1, Ordering::Relaxed);
        let file_type = match kani::any_where(|choice: &u8| *choice < 8) {
            0 => RustixFileType::Directory,
            1 => RustixFileType::RegularFile,
            2 => RustixFileType::Symlink,
            3 => RustixFileType::BlockDevice,
            4 => RustixFileType::CharacterDevice,
            5 => RustixFileType::Fifo,
            6 => RustixFileType::Socket,
            _ => RustixFileType::Unknown,
        };
        let directory = directory(DIRECTORY);
        let entry = entry_from_dirent(Some(directory.as_fd()), name, file_type);
        if let Some(entry) = &entry {
            assert!(entry.name != "." && entry.name != "..");
            assert!(entry.name.as_bytes() == name);
        }
        if file_type != RustixFileType::Unknown {
            assert!(!STATTED_BY_NAME.load(Ordering::Relaxed));
        }
        kani::cover!(entry.is_some(), "an entry is returned");
        kani::cover!(STATTED_BY_NAME.load(Ordering::Relaxed), "an unknown kind is statted");
        kani::cover!(entry.is_none(), "an entry is skipped");
        // ponytail: Kani 0.68 can model `"".to_owned()` with a nonzero capacity, which fails
        // std's drop; remove this forget on the next Kani.
        std::mem::forget(entry);
    }
}

/// Every u32 mode keeps exactly its permission bits through `mode_bits`, so setuid, setgid,
/// sticky and file-type bits never survive it.
#[kani::proof]
#[kani::unwind(2)]
fn modes_keep_only_their_permission_bits() {
    let mode: u32 = kani::any();
    assert!(mode_bits(mode).as_raw_mode() == mode & 0o777);
    kani::cover!(mode & 0o7000 != 0, "setuid, setgid or sticky is requested");
}

/// Linux errno numbers, written out so the table `map_errno` follows is pinned by value.
#[cfg(target_os = "linux")]
fn expected_error(code: i32) -> FileError {
    match code {
        13 => FileError::Access,
        1 => FileError::NotPermitted,
        30 => FileError::ReadOnly,
        2 => FileError::Missing,
        20 => FileError::NotDirectory,
        21 => FileError::IsDirectory,
        17 => FileError::Exists,
        39 => FileError::NotEmpty,
        40 => FileError::Loop,
        22 => FileError::Invalid,
        36 => FileError::NameTooLong,
        38 | 95 => FileError::Unsupported,
        18 => FileError::CrossDevice,
        16 => FileError::Busy,
        28 | 122 => FileError::NoSpace,
        31 => FileError::TooManyLinks,
        9 => FileError::BadDescriptor,
        75 => FileError::Overflow,
        90 => FileError::MessageSize,
        23 | 24 => FileError::DescriptorBudget,
        12 => FileError::OutOfMemory,
        27 => FileError::FileTooLarge,
        26 => FileError::TextFileBusy,
        _ => FileError::Io,
    }
}

/// Every Linux errno from 1 to 4095 maps as the table says, and an I/O error with no OS code is
/// `Io`: no errno is left unmapped or mapped twice.
#[cfg(target_os = "linux")]
#[kani::proof]
#[kani::unwind(2)]
fn errnos_map_exactly_as_the_table_says() {
    let code = kani::any_where(|code: &i32| (1..4096).contains(code));
    let expected = expected_error(code);
    assert!(map_errno(rustix::io::Errno::from_raw_os_error(code)) == expected);
    assert!(map_io(io::Error::from_raw_os_error(code)) == expected);
    assert!(map_io(io::Error::from(io::ErrorKind::Other)) == FileError::Io);
    kani::cover!(
        expected == FileError::Unsupported && code == 95,
        "ENOTSUP is unsupported"
    );
    kani::cover!(
        expected == FileError::Io && code > 200,
        "an unlisted errno is an I/O error"
    );
}

/// A scripted listing: each of two raw entries is an error, a name `next_entry` skips, a
/// name it passes on, or a name that is not UTF-8, and then the listing ends.
struct ScriptedListing {
    choices: [u8; 2],
    read: usize,
}

impl RawListing for ScriptedListing {
    fn read_raw<R>(
        &mut self,
        handle: impl FnOnce(
            Result<(&[u8], RustixFileType), rustix::io::Errno>,
            Option<rustix::fd::BorrowedFd<'_>>,
        ) -> R,
    ) -> Option<R> {
        let choice = *self.choices.get(self.read)?;
        self.read += 1;
        let name: &[u8] = match choice {
            0 => return Some(handle(Err(rustix::io::Errno::NOENT), None)),
            1 => b".",
            2 => b"..",
            3 => b"a",
            4 => &[0xff],
            _ => b"b",
        };
        Some(handle(Ok((name, RustixFileType::RegularFile)), None))
    }
}

/// One `next_entry` call on a listing returns the first name that is neither "." nor ".." nor
/// invalid UTF-8, or the mapped error of the first read error before it, or the end if the
/// listing holds neither, and leaves the listing just past what it consumed. Every later call
/// starts from that state, so a listing is delivered in order, none skipped but those names.
#[kani::proof]
#[kani::unwind(6)]
fn a_listing_call_returns_the_first_deliverable_entry_or_error() {
    let choices: [u8; 2] = kani::any();
    kani::assume(choices.iter().all(|choice| *choice < 6));
    let mut listing = ScriptedListing { choices, read: 0 };
    let result = next_entry(&mut listing);
    let deciding = choices
        .iter()
        .position(|choice| matches!(choice, 0 | 3 | 5));
    match deciding {
        None => {
            assert!(matches!(result, Ok(None)));
            assert!(listing.read == 2);
        }
        Some(index) => {
            assert!(listing.read == index + 1);
            match choices[index] {
                0 => assert!(result.as_ref().err() == Some(&FileError::Missing)),
                3 => assert!(result.as_ref().is_ok_and(|entry| {
                    entry.as_ref().is_some_and(|entry| {
                        entry.name.as_bytes() == b"a" && entry.kind == Kind::RegularFile
                    })
                })),
                _ => assert!(result.as_ref().is_ok_and(|entry| {
                    entry.as_ref().is_some_and(|entry| {
                        entry.name.as_bytes() == b"b" && entry.kind == Kind::RegularFile
                    })
                })),
            }
        }
    }
    kani::cover!(
        deciding == Some(1) && matches!(result, Ok(Some(_))),
        "entries are skipped"
    );
    kani::cover!(
        deciding == Some(0) && result.is_err(),
        "a read error is returned"
    );
    kani::cover!(deciding.is_none(), "the end of the listing is returned");
}

const MOUNT_SOURCE_BYTES: usize = 5;

/// Every mount source of up to five of `/`, `.` and `a` is accepted exactly when it is
/// absolute without a `..` segment, and then yields exactly its other segments but the empty
/// ones and `.`, in order, as slices of the source itself.
#[kani::proof]
#[kani::unwind(7)]
fn mount_sources_yield_exactly_their_plain_absolute_names() {
    let mut bytes = [0_u8; MOUNT_SOURCE_BYTES];
    for byte in &mut bytes {
        *byte = [b'/', b'.', b'a'][kani::any_where(|choice: &usize| *choice < 3)];
    }
    let length = kani::any_where(|length: &usize| *length <= MOUNT_SOURCE_BYTES);
    let source = &bytes[..length];
    let mut expected = [(0_usize, 0_usize); MOUNT_SOURCE_BYTES];
    let (mut names, mut skipped, mut has_parent, mut start) = (0, 0, false, 0);
    for end in 0..=length {
        if end == length || source[end] == b'/' {
            let segment = &source[start..end];
            has_parent |= segment == b"..";
            if !segment.is_empty() && segment != b"." {
                expected[names] = (start, end - start);
                names += 1;
            } else if start > 0 {
                skipped += 1;
            }
            start = end + 1;
        }
    }
    match plain_absolute_names(source) {
        Ok(yielded) => {
            assert!(length > 0 && source[0] == b'/' && !has_parent);
            let mut count = 0;
            for name in yielded {
                let (offset, bytes) = expected[count];
                assert!(std::ptr::eq(name, &source[offset..offset + bytes]));
                count += 1;
            }
            assert!(count == names, "every name is yielded");
            kani::cover!(names == 2, "a two-name source is accepted");
            kani::cover!(skipped > 0, "an empty or `.` segment is skipped");
        }
        Err(_) => {
            assert!(length == 0 || source[0] != b'/' || has_parent);
            kani::cover!(has_parent && source[0] == b'/', "a `..` segment is refused");
            kani::cover!(
                length > 0 && source[0] != b'/',
                "a relative source is refused"
            );
        }
    }
}

#[cfg(target_os = "linux")]
mod root_walk {
    use super::*;
    use rustix::fs::{Mode, OFlags};
    use std::ffi::OsStr;
    use std::os::fd::AsFd;
    use std::os::unix::ffi::OsStrExt as _;

    /// For every sequence of up to four names, the walk opens each one, and only those, below
    /// the descriptor the previous open returned, starting from the one it was given; every open
    /// refuses links and non-directories, parents are opened for search only and the last name for
    /// reading; the result is the last descriptor, and a failed open ends the walk.
    #[kani::proof]
    #[kani::unwind(6)]
    #[kani::stub(<std::os::fd::OwnedFd as std::ops::Drop>::drop, close_model)]
    #[allow(unsafe_code)]
    fn the_root_walk_opens_each_name_below_the_previous_without_following_links() {
        const NAMES: [&[u8]; 2] = [b"a", b"b"];
        let mut names = [NAMES[0]; 4];
        for name in &mut names {
            *name = NAMES[kani::any_where(|choice: &usize| *choice < 2)];
        }
        let name_count = kani::any_where(|count: &usize| *count <= 4);
        let names = &names[..name_count];
        let required = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fail_at: usize = kani::any();
        let mut opened = 0;
        let mut last = DIRECTORY;
        // SAFETY: the models never use the descriptor, and the closing drop is stubbed out.
        let start = unsafe { File::from_raw_fd(DIRECTORY) };
        let result = open_each_name(names.iter().copied(), start, |directory, name, flags| {
            assert!(
                directory.as_raw_fd() == last,
                "each open is below the previous one"
            );
            assert!(opened < name_count && std::ptr::eq(name, names[opened]));
            assert!(
                flags.contains(required),
                "links and non-directories are refused"
            );
            let is_parent = opened + 1 < name_count;
            assert!(flags.contains(OFlags::PATH) == is_parent);
            assert!(
                is_parent || flags.difference(required).is_empty(),
                "the leaf is read-only"
            );
            if opened == fail_at {
                return Err(io::Error::from(io::ErrorKind::Other));
            }
            opened += 1;
            last += 1;
            // SAFETY: as above.
            Ok(unsafe { File::from_raw_fd(last) })
        });
        if fail_at < name_count {
            assert!(
                result.is_err() && opened == fail_at,
                "a failed open ends the walk"
            );
            kani::cover!(opened > 0, "a walk fails part way");
            return;
        }
        let result = result.expect("the models open every name");
        assert!(result.as_raw_fd() == last);
        assert!(opened == name_count, "every name is opened");
        kani::cover!(opened == 2, "a two-name walk completes");
        kani::cover!(opened == 0, "the root itself opens nothing");
    }

    static ROOT_OPENS: AtomicUsize = AtomicUsize::new(0);
    static NAME_OPENS: AtomicUsize = AtomicUsize::new(0);

    #[allow(unsafe_code)]
    fn root_open_model<P: AsRef<Path>>(path: P) -> io::Result<File> {
        assert!(
            path.as_ref().as_os_str().as_bytes() == b"/",
            "the walk starts at the host root"
        );
        ROOT_OPENS.fetch_add(1, Ordering::Relaxed);
        if kani::any() {
            // SAFETY: the models never use the descriptor, and the closing drop is stubbed out.
            Ok(unsafe { File::from_raw_fd(DIRECTORY) })
        } else {
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        }
    }

    /// An open of `/a/b`'s names as the walk hands them over: `a` for search, then `b` to read.
    #[allow(unsafe_code)]
    fn openat_model<P: rustix::path::Arg, Fd: AsFd>(
        directory: Fd,
        name: P,
        flags: OFlags,
        mode: Mode,
    ) -> rustix::io::Result<OwnedFd> {
        let opened = NAME_OPENS.fetch_add(1, Ordering::Relaxed);
        assert!(directory.as_fd().as_raw_fd() == DIRECTORY + opened as i32);
        assert!(mode.is_empty());
        assert!(path_text(&name) == ["a", "b"][opened]);
        let access = if opened == 0 {
            OFlags::PATH
        } else {
            OFlags::RDONLY
        };
        assert!(
            flags == access | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            "the walk's flags reach the open unchanged"
        );
        // SAFETY: as above.
        Ok(unsafe { OwnedFd::from_raw_fd(DIRECTORY + opened as i32 + 1) })
    }

    /// `open_share_root` checks a source before it opens anything, starts its walk at the host
    /// root and hands the walk its names: a refused source opens nothing, a host root that cannot
    /// be opened ends the call, and an accepted one reaches every name. The two proofs above cover
    /// every source and walk; this one ties them to the function the grant calls.
    #[kani::proof]
    #[kani::unwind(5)]
    #[kani::stub(std::fs::File::open, root_open_model)]
    #[kani::stub(rustix::fs::openat, openat_model)]
    #[kani::stub(<std::os::fd::OwnedFd as std::ops::Drop>::drop, close_model)]
    fn open_share_root_checks_then_walks_from_the_host_root() {
        let source: &[u8] =
            [b"/a/b".as_slice(), b"a", b"/.."][kani::any_where(|index: &usize| *index < 3)];
        let result = open_share_root(Path::new(OsStr::from_bytes(source)));
        let (root_opens, name_opens) = (
            ROOT_OPENS.load(Ordering::Relaxed),
            NAME_OPENS.load(Ordering::Relaxed),
        );
        if source == b"/a/b" {
            assert!(root_opens == 1);
            assert!(result.is_ok() == (name_opens == 2));
            kani::cover!(result.is_ok(), "an accepted source is walked");
            kani::cover!(result.is_err(), "an unopenable host root ends the call");
        } else {
            assert!(result.is_err() && root_opens == 0 && name_opens == 0);
            kani::cover!(source == b"a", "a refused source opens nothing");
        }
    }
}
