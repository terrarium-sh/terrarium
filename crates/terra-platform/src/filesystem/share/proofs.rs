//! Every native call is a model asserting what it receives: the handle's own file, and a
//! handle that was writable for every mutation. Models record their calls in statics.
use super::*;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const FIRST_DESCRIPTOR: i32 = 3;
const OPENED_DESCRIPTOR: i32 = 10;

static IS_READ_ONLY: [AtomicBool; 2] = [AtomicBool::new(false), AtomicBool::new(false)];
static NATIVE_CALLS: AtomicUsize = AtomicUsize::new(0);
static GUEST_BYTES: [AtomicU8; 4] = [const { AtomicU8::new(0) }; 4];

fn handle(index: usize, is_read_only: bool) -> ShareHandle {
    handle_in(index, is_read_only, ShareId::mint())
}

#[allow(unsafe_code)]
fn handle_in(index: usize, is_read_only: bool, share: ShareId) -> ShareHandle {
    IS_READ_ONLY[index].store(is_read_only, Ordering::Relaxed);
    let access = if is_read_only {
        AccessMode::ReadOnly
    } else {
        AccessMode::ReadWrite
    };
    // SAFETY: the models never use the descriptor, and the closing drop is stubbed out.
    let file = unsafe { File::from_raw_fd(FIRST_DESCRIPTOR + index as i32) };
    ShareHandle {
        file,
        access,
        share,
    }
}

/// A handle of the same share as `other` when `is_same` holds, and of a fresh one otherwise.
fn handle_beside(index: usize, other: &ShareHandle, is_same: bool) -> ShareHandle {
    let share = if is_same {
        other.share
    } else {
        ShareId::mint()
    };
    handle_in(index, kani::any(), share)
}

#[allow(unsafe_code)]
fn opened_file() -> File {
    // SAFETY: as in `handle`.
    unsafe { File::from_raw_fd(OPENED_DESCRIPTOR) }
}

fn close_model(_descriptor: &mut OwnedFd) {}

fn calls() -> usize {
    NATIVE_CALLS.load(Ordering::Relaxed)
}

/// Records a native call that gets exactly the files of handles `0..files.len()`.
fn reach(files: &[&File]) {
    for (index, file) in files.iter().enumerate() {
        assert!(
            file.as_raw_fd() == FIRST_DESCRIPTOR + index as i32,
            "a native call gets the handle's own file"
        );
    }
    NATIVE_CALLS.fetch_add(1, Ordering::Relaxed);
}

/// Records a native call that changes the share.
fn mutate(files: &[&File]) {
    reach(files);
    for index in 0..files.len() {
        assert!(
            !IS_READ_ONLY[index].load(Ordering::Relaxed),
            "a mutating native call never gets a read-only handle"
        );
    }
}

fn outcome<T>(value: T) -> Result<T, FileError> {
    if kani::any() {
        Ok(value)
    } else {
        Err(FileError::Io)
    }
}

fn any_stat() -> Stat {
    Stat {
        identity: FileId {
            volume: kani::any(),
            high: kani::any(),
            low: kani::any(),
        },
        kind: Kind::RegularFile,
        mode: None,
        link_count: kani::any(),
        size: kani::any(),
        accessed: None,
        modified: None,
        changed: None,
    }
}

fn any_time() -> Option<Time> {
    kani::any::<bool>().then(|| Time {
        seconds: kani::any(),
        nanoseconds: kani::any(),
    })
}

fn any_access() -> Access {
    match kani::any_where(|choice: &u8| *choice < 3) {
        0 => Access::Read,
        1 => Access::Write,
        _ => Access::ReadWrite,
    }
}

fn any_disposition() -> Disposition {
    match kani::any_where(|choice: &u8| *choice < 3) {
        0 => Disposition::Open,
        1 => Disposition::Create,
        _ => Disposition::Exclusive,
    }
}

fn stat_file_model(file: &File) -> Result<Stat, FileError> {
    reach(&[file]);
    outcome(any_stat())
}

fn stat_at_model(directory: &File, _name: &str) -> Result<Stat, FileError> {
    reach(&[directory]);
    outcome(any_stat())
}

fn create_open_at_model(
    directory: &File,
    _name: &str,
    access: Access,
    disposition: Disposition,
    _mode: u32,
) -> Result<(File, Stat), FileError> {
    if access.writes() || disposition != Disposition::Open {
        mutate(&[directory]);
    } else {
        reach(&[directory]);
    }
    outcome((opened_file(), any_stat()))
}

fn open_directory_at_model(directory: &File, _name: &str) -> Result<File, FileError> {
    reach(&[directory]);
    outcome(opened_file())
}

fn create_directory_at_model(directory: &File, _name: &str, _mode: u32) -> Result<(), FileError> {
    mutate(&[directory]);
    outcome(())
}

fn set_mode_file_model(file: &File, _mode: u32) -> Result<(), FileError> {
    mutate(&[file]);
    outcome(())
}

fn set_mode_at_model(directory: &File, _name: &str, _mode: u32) -> Result<(), FileError> {
    mutate(&[directory]);
    outcome(())
}

fn statfs_model(file: &File) -> Result<FilesystemStat, FileError> {
    reach(&[file]);
    outcome(FilesystemStat {
        blocks: kani::any(),
        blocks_free: kani::any(),
        blocks_available: kani::any(),
        files: kani::any(),
        files_free: kani::any(),
        block_size: kani::any(),
        name_max: kani::any(),
    })
}

fn set_times_file_model(
    file: &File,
    _accessed: Option<Time>,
    _modified: Option<Time>,
) -> Result<(), FileError> {
    mutate(&[file]);
    outcome(())
}

fn set_times_at_model(
    directory: &File,
    _name: &str,
    _accessed: Option<Time>,
    _modified: Option<Time>,
) -> Result<(), FileError> {
    mutate(&[directory]);
    outcome(())
}

fn readlink_at_model(root: &File, directory: &File, _name: &str) -> Result<String, FileError> {
    reach(&[root, directory]);
    Err(FileError::Io)
}

fn symlink_at_model(
    root: &File,
    directory: &File,
    _name: &str,
    _target: &str,
) -> Result<(), FileError> {
    mutate(&[root, directory]);
    outcome(())
}

fn link_at_model(
    source_directory: &File,
    _source_name: &str,
    destination_directory: &File,
    _destination_name: &str,
) -> Result<(), FileError> {
    mutate(&[source_directory, destination_directory]);
    outcome(())
}

fn unlink_file_at_model(directory: &File, _name: &str) -> Result<(), FileError> {
    mutate(&[directory]);
    outcome(())
}

fn read_at_model(file: &File, _offset: u64, guest: &[&[AtomicU8]]) -> io::Result<usize> {
    reach(&[file]);
    Ok(guest[0].len() + guest[1].len())
}

fn sync_data_model(file: &File) -> Result<(), FileError> {
    reach(&[file]);
    outcome(())
}

fn directory_reader_model(file: &File) -> Result<DirectoryReader, FileError> {
    reach(&[file]);
    Err(FileError::Io)
}

fn set_len_model(file: &File, _size: u64) -> std::io::Result<()> {
    mutate(&[file]);
    Ok(())
}

fn sync_all_model(file: &File) -> std::io::Result<()> {
    reach(&[file]);
    Ok(())
}

fn write_all_at_model(file: &File, _offset: u64, guest: &[&[AtomicU8]]) -> io::Result<()> {
    mutate(&[file]);
    Ok(())
}

/// A proof with the listed native calls replaced by their asserting models.
macro_rules! share_proof {
    (
        $(#[$meta:meta])*
        stubs [$($native:path => $model:ident),+]
        unwind $unwind:literal
        fn $name:ident() $body:block
    ) => {
        $(#[$meta])*
        #[kani::proof]
        #[kani::unwind($unwind)]
        #[kani::stub(<std::os::fd::OwnedFd as std::ops::Drop>::drop, close_model)]
        $(#[kani::stub($native, $model)])+
        #[allow(unsafe_code)]
        fn $name() $body
    };
}

/// The method on a read-only handle returns `ReadOnly` and reaches no native call; on a
/// writable handle it reaches native code with the handle's own file.
macro_rules! refusal_proof {
    ($(#[$meta:meta])* $name:ident, $native:path => $model:ident, |$handle:ident| $call:expr) => {
        share_proof! {
            $(#[$meta])*
            stubs [$native => $model]
            unwind 5
            fn $name() {
                let $handle = handle(0, true);
                assert!($call.err() == Some(FileError::ReadOnly));
                assert!(calls() == 0);
                let $handle = handle(0, false);
                let _ = $call;
                kani::cover!(calls() == 1, "a writable handle reaches the native call");
            }
        }
    };
}

refusal_proof!(
    /// `create_directory_at` refuses a read-only handle.
    create_directory_refuses_read_only,
    crate::filesystem::share::unix::create_directory_at => create_directory_at_model,
    |directory| directory.create_directory_at("a", kani::any())
);
refusal_proof!(
    /// `set_mode` refuses a read-only handle.
    set_mode_refuses_read_only,
    crate::filesystem::share::unix::set_mode_file => set_mode_file_model,
    |file| file.set_mode(kani::any())
);
refusal_proof!(
    /// `set_mode_at` refuses a read-only handle.
    set_mode_at_refuses_read_only,
    crate::filesystem::share::unix::set_mode_at => set_mode_at_model,
    |directory| directory.set_mode_at("a", kani::any())
);
refusal_proof!(
    /// `set_times` refuses a read-only handle.
    set_times_refuses_read_only,
    crate::filesystem::share::unix::set_times_file => set_times_file_model,
    |file| file.set_times(any_time(), any_time())
);
refusal_proof!(
    /// `set_times_at` refuses a read-only handle.
    set_times_at_refuses_read_only,
    crate::filesystem::share::unix::set_times_at => set_times_at_model,
    |directory| directory.set_times_at("a", any_time(), any_time())
);
refusal_proof!(
    /// `unlink_file_at` refuses a read-only handle.
    unlink_refuses_read_only,
    crate::filesystem::share::unix::unlink_file_at => unlink_file_at_model,
    |directory| directory.unlink_file_at("a")
);
refusal_proof!(
    /// `remove_directory_at` refuses a read-only handle.
    remove_directory_refuses_read_only,
    crate::filesystem::share::unix::remove_directory_at => unlink_file_at_model,
    |directory| directory.remove_directory_at("a")
);
refusal_proof!(
    /// `set_size` refuses a read-only handle.
    set_size_refuses_read_only,
    std::fs::File::set_len => set_len_model,
    |file| file.set_size(kani::any())
);
refusal_proof!(
    /// `write_at` refuses a read-only handle.
    write_refuses_read_only,
    crate::filesystem::positional::write_all_at => write_all_at_model,
    |file| file.write_at(0, &[&GUEST_BYTES[..1], &GUEST_BYTES[..1]])
);

share_proof! {
    /// `create_open_at` refuses a read-only handle exactly when the access writes or the
    /// disposition creates; a read open reaches native code.
    stubs [crate::filesystem::share::unix::create_open_at => create_open_at_model]
    unwind 5
    fn create_open_refuses_read_only_writes_and_creations() {
        let access = any_access();
        let disposition = any_disposition();
        let directory = handle(0, true);
        let result = directory.create_open_at("a", access, disposition, kani::any());
        if access.writes() || disposition != Disposition::Open {
            assert!(result.err() == Some(FileError::ReadOnly));
            assert!(calls() == 0);
        } else {
            assert!(calls() == 1);
            kani::cover!(result.is_ok(), "a read-only handle opens a file to read");
        }
    }
}

share_proof! {
    /// `open_at` refuses a read-only handle exactly when the access writes.
    stubs [crate::filesystem::share::unix::create_open_at => create_open_at_model]
    unwind 5
    fn open_refuses_read_only_writes() {
        let access = any_access();
        let directory = handle(0, true);
        let result = directory.open_at("a", access);
        if access.writes() {
            assert!(result.err() == Some(FileError::ReadOnly));
            assert!(calls() == 0);
        } else {
            assert!(calls() == 1);
            kani::cover!(result.is_ok(), "a read-only handle opens a file to read");
        }
    }
}

/// A two-handle method refuses handles of different shares with `CrossDevice`, then, when
/// it mutates, a read-only handle with `ReadOnly`, all before any native call. It reaches
/// native code, with each handle's own file in argument order, otherwise.
macro_rules! two_handle_proof {
    ($(#[$meta:meta])* $name:ident, mutates: $mutates:expr, $native:path => $model:ident, |$first:ident, $second:ident| $call:expr) => {
        share_proof! {
            $(#[$meta])*
            stubs [$native => $model]
            unwind 5
            fn $name() {
                let $first = handle(0, kani::any());
                let is_same_share = kani::any();
                let $second = handle_beside(1, &$first, is_same_share);
                let is_read_only = $first.access().is_read_only() || $second.access().is_read_only();
                let result = $call;
                if !is_same_share {
                    assert!(result.err() == Some(FileError::CrossDevice));
                    assert!(calls() == 0);
                    kani::cover!(true, "handles of different shares are refused");
                } else if $mutates && is_read_only {
                    assert!(result.err() == Some(FileError::ReadOnly));
                    assert!(calls() == 0);
                    kani::cover!(true, "a read-only handle of one share is refused");
                } else {
                    assert!(calls() == 1);
                    kani::cover!(calls() == 1, "two handles of one share reach the native call");
                }
            }
        }
    };
}

two_handle_proof!(
    /// `symlink_at` refuses a root and directory of different shares, or either read-only.
    symlink_refuses_other_shares_and_read_only,
    mutates: true,
    crate::filesystem::share::unix::symlink_at => symlink_at_model,
    |root, directory| root.symlink_at(&directory, "a", "b")
);
two_handle_proof!(
    /// `link_at` refuses directories of different shares, or either read-only.
    link_refuses_other_shares_and_read_only,
    mutates: true,
    crate::filesystem::share::unix::link_at => link_at_model,
    |source, destination| source.link_at("a", &destination, "b")
);
two_handle_proof!(
    /// `rename_at` refuses directories of different shares, or either read-only.
    rename_refuses_other_shares_and_read_only,
    mutates: true,
    crate::filesystem::share::unix::rename_at => link_at_model,
    |source, destination| source.rename_at("a", &destination, "b")
);
two_handle_proof!(
    /// `readlink_at` refuses a root and directory of different shares.
    readlink_refuses_other_shares,
    mutates: false,
    crate::filesystem::share::unix::readlink_at => readlink_at_model,
    |root, directory| root.readlink_at(&directory, "a")
);

share_proof! {
    /// Every handle an opening method returns carries its parent's access and share.
    stubs [crate::filesystem::share::unix::create_open_at => create_open_at_model, crate::filesystem::share::unix::open_directory_at => open_directory_at_model, crate::filesystem::share::unix::open_metadata_at => open_directory_at_model]
    unwind 5
    fn opened_handles_carry_their_parents_access() {
        let parent = handle(0, kani::any());
        let child = match kani::any_where(|choice: &u8| *choice < 4) {
            0 => parent.open_directory_at("a"),
            1 => parent.open_metadata_at("a"),
            2 => parent.open_at("a", any_access()).map(|(child, _)| child),
            _ => parent
                .create_open_at("a", any_access(), any_disposition(), kani::any())
                .map(|(child, _)| child),
        };
        if let Ok(child) = child {
            assert!(child.access() == parent.access());
            assert!(child.share == parent.share);
            kani::cover!(
                child.access() == AccessMode::ReadOnly,
                "a read-only parent opens a read-only child"
            );
            kani::cover!(
                child.access() == AccessMode::ReadWrite,
                "a writable parent opens a writable child"
            );
        }
    }
}

share_proof! {
    /// Every read-only call hands native code the handle's own file.
    stubs [crate::filesystem::share::unix::stat_file => stat_file_model, crate::filesystem::share::unix::stat_at => stat_at_model, crate::filesystem::share::unix::statfs => statfs_model, crate::filesystem::share::unix::readlink_at => readlink_at_model, crate::filesystem::share::unix::sync_data => sync_data_model, std::fs::File::sync_all => sync_all_model, crate::filesystem::share::unix::directory_reader => directory_reader_model, crate::filesystem::share::unix::open_directory_at => open_directory_at_model, crate::filesystem::share::unix::open_metadata_at => open_directory_at_model]
    unwind 5
    fn reading_calls_get_the_handles_own_file() {
        let first = handle(0, kani::any());
        let second = handle_beside(1, &first, true);
        let choice = kani::any_where(|choice: &u8| *choice < 7);
        match choice {
            0 => drop(first.stat()),
            1 => drop(first.stat_at("a")),
            2 => drop(first.statfs()),
            3 => drop(first.readlink_at(&second, "a")),
            4 => drop(first.directory_reader()),
            5 => drop(first.open_directory_at("a")),
            _ => drop(first.open_metadata_at("a")),
        }
        assert!(calls() == 1);
        kani::cover!(choice == 0, "stat reaches its own file");
        kani::cover!(choice == 6, "open_metadata_at reaches its own file");
    }
}

share_proof! {
    /// `sync_data` on a read-only handle succeeds without a native call, which could reopen
    /// the file for writing; a writable handle reaches native code with its own file.
    stubs [crate::filesystem::share::unix::sync_data => sync_data_model]
    unwind 5
    fn sync_data_skips_native_for_read_only() {
        assert!(handle(0, true).sync_data() == Ok(()));
        assert!(calls() == 0);
        let result = handle(0, false).sync_data();
        assert!(calls() == 1);
        kani::cover!(result.is_ok(), "a writable handle syncs");
    }
}

share_proof! {
    /// `sync_directory` on a read-only handle succeeds without calling `sync_all`; a writable
    /// handle calls `sync_all` on its own file.
    stubs [std::fs::File::sync_all => sync_all_model]
    unwind 5
    fn sync_directory_skips_native_for_read_only() {
        assert!(handle(0, true).sync_directory() == Ok(()));
        assert!(calls() == 0);
        let result = handle(0, false).sync_directory();
        assert!(calls() == 1);
        kani::cover!(result.is_ok(), "a writable handle syncs a directory");
    }
}

macro_rules! transfer_proof {
    ($(#[$meta:meta])* $name:ident, $native:path => $model:ident, $transfer:ident) => {
        share_proof! {
            $(#[$meta])*
            stubs [$native => $model]
            unwind 5
            fn $name() {
                let file = handle(0, false);
                let length = kani::any_where(|length: &usize| *length <= GUEST_BYTES.len());
                let offset: u64 = kani::any();
                let split = kani::any_where(|split: &usize| *split <= length);
                let guest = [&GUEST_BYTES[..split], &GUEST_BYTES[split..length]];
                let result = file.$transfer(offset, &guest);
                let is_overflow = offset.checked_add(length as u64).is_none();
                assert!(calls() == usize::from(!is_overflow));
                assert!(result.err() == is_overflow.then_some(FileError::Overflow));
                kani::cover!(!is_overflow && length > 0, "a transfer reaches the file");
                kani::cover!(is_overflow, "an overflowing offset");
            }
        }
    };
}

transfer_proof!(
    /// `read_at` refuses an offset overflow before any native call and passes on every other read.
    read_refuses_overflowing_requests,
    crate::filesystem::positional::read_at => read_at_model,
    read_at
);
transfer_proof!(
    /// `write_at` refuses an offset overflow before any native call and passes on every other
    /// write.
    write_refuses_overflowing_data,
    crate::filesystem::positional::write_all_at => write_all_at_model,
    write_at
);

/// Every share root is a share of its own and keeps the access it was given, and `reads` and
/// `writes` are exactly the read and write rights of each access.
#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(<std::os::fd::OwnedFd as std::ops::Drop>::drop, close_model)]
#[allow(unsafe_code)]
fn share_roots_are_distinct_shares_with_their_own_access() {
    let access = any_access();
    let mode = if kani::any() {
        AccessMode::ReadOnly
    } else {
        AccessMode::ReadWrite
    };
    let first = handle(0, kani::any());
    let second = ShareHandle::share_root(opened_file(), mode);
    let third = ShareHandle::share_root(opened_file(), mode);
    assert!(second.share != third.share && second.share != first.share);
    assert!(second.access() == mode && third.access() == mode);
    assert!(access.reads() == (access != Access::Write));
    assert!(access.writes() == (access != Access::Read));
    kani::cover!(mode == AccessMode::ReadOnly, "a read-only root is minted");
    kani::cover!(mode == AccessMode::ReadWrite, "a writable root is minted");
}
