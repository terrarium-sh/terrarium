//! Every native call is a model asserting what it receives: the handle's own descriptor, and a
//! handle that was writable for every mutation.
use super::*;
use std::os::fd::{AsFd, AsRawFd as _, FromRawFd as _, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use terra_limits::errno::EIO;

const DESCRIPTOR: i32 = 3;

static IS_READ_ONLY: AtomicBool = AtomicBool::new(false);
static NATIVE_CALLS: AtomicUsize = AtomicUsize::new(0);
static GUEST_BYTES: [AtomicU8; 4] = [const { AtomicU8::new(0) }; 4];

#[allow(unsafe_code)]
fn handle(access: AccessMode, is_file: bool) -> ShareHandle {
    IS_READ_ONLY.store(access.is_read_only(), Ordering::Relaxed);
    // SAFETY: the models never use the descriptor, and the closing drop is stubbed out.
    let file = unsafe { File::from_raw_fd(DESCRIPTOR) };
    ShareHandle {
        object: if is_file {
            Object::File(file)
        } else {
            Object::Directory(file)
        },
        access,
        share: ShareId::mint(),
    }
}

pub(super) fn close_model(_descriptor: &mut OwnedFd) {}

fn calls() -> usize {
    NATIVE_CALLS.load(Ordering::Relaxed)
}

fn reach(file: impl AsFd) {
    assert!(
        file.as_fd().as_raw_fd() == DESCRIPTOR,
        "a native call gets the handle's own descriptor"
    );
    NATIVE_CALLS.fetch_add(1, Ordering::Relaxed);
}

fn mutate(file: impl AsFd) {
    reach(file);
    assert!(
        !IS_READ_ONLY.load(Ordering::Relaxed),
        "a mutating native call never gets a read-only handle"
    );
}

fn any_error() -> FileError {
    FileError(kani::any_where(|errno: &i32| (1..134).contains(errno)))
}

pub(super) fn outcome<T>(value: T) -> Result<T, FileError> {
    if kani::any() {
        Ok(value)
    } else {
        Err(any_error())
    }
}

pub(super) fn kind_from(choice: u8) -> Kind {
    match choice {
        0 => Kind::Directory,
        1 => Kind::RegularFile,
        2 => Kind::SymbolicLink,
        3 => Kind::BlockDevice,
        4 => Kind::CharacterDevice,
        5 => Kind::Fifo,
        6 => Kind::Socket,
        _ => Kind::Other,
    }
}

fn any_kind() -> Kind {
    kind_from(kani::any_where(|choice: &u8| *choice < 8))
}

fn any_identity() -> FileId {
    FileId {
        volume: kani::any(),
        high: kani::any(),
        low: kani::any(),
    }
}

fn any_stat() -> Stat {
    Stat {
        identity: any_identity(),
        generation: kani::any(),
        kind: any_kind(),
        mode: None,
        link_count: kani::any(),
        size: kani::any(),
        accessed: None,
        modified: None,
        changed: None,
    }
}

pub(super) fn any_access_mode() -> AccessMode {
    if kani::any() {
        AccessMode::ReadOnly
    } else {
        AccessMode::ReadWrite
    }
}

pub(super) fn any_access() -> Access {
    match kani::any_where(|choice: &u8| *choice < 3) {
        0 => Access::Read,
        1 => Access::Write,
        _ => Access::ReadWrite,
    }
}

fn stat_file_model(file: &File) -> Result<Stat, FileError> {
    reach(file);
    outcome(any_stat())
}

fn stat_at_model(directory: &File, _name: &str) -> Result<Stat, FileError> {
    reach(directory);
    outcome(any_stat())
}

fn read_at_model(file: &File, _offset: u64, guest: &[&[AtomicU8]]) -> io::Result<usize> {
    reach(file);
    Ok(guest[0].len() + guest[1].len())
}

fn write_all_at_model(file: &File, _offset: u64, _guest: &[&[AtomicU8]]) -> io::Result<()> {
    mutate(file);
    Ok(())
}

fn sync_model(file: &File) -> Result<(), FileError> {
    mutate(file);
    outcome(())
}

fn read_from_model<Fd: AsFd>(directory: Fd) -> rustix::io::Result<rustix::fs::Dir> {
    reach(directory);
    Err(rustix::io::Errno::IO)
}

macro_rules! handle_proof {
    (
        $(#[$meta:meta])*
        fn $name:ident() $body:block
    ) => {
        $(#[$meta])*
        #[kani::proof]
        #[kani::unwind(5)]
        #[kani::stub(<std::os::fd::OwnedFd as std::ops::Drop>::drop, close_model)]
        #[kani::stub(crate::filesystem::share::unix::stat_file, stat_file_model)]
        #[kani::stub(crate::filesystem::share::unix::stat_at, stat_at_model)]
        #[kani::stub(crate::filesystem::share::unix::sync_data, sync_model)]
        #[kani::stub(crate::filesystem::share::unix::sync_directory, sync_model)]
        #[kani::stub(crate::filesystem::positional::read_at, read_at_model)]
        #[kani::stub(crate::filesystem::positional::write_all_at, write_all_at_model)]
        #[kani::stub(rustix::fs::Dir::read_from, read_from_model)]
        fn $name() $body
    };
}

handle_proof! {
    /// A stat reaches either kind of handle, and a listing or a name lookup only a directory; on a
    /// file they reach no native call and return `ENOTDIR`.
    fn reading_calls_get_the_handles_own_file() {
        let is_file: bool = kani::any();
        let handle = handle(any_access_mode(), is_file);
        let choice = kani::any_where(|choice: &u8| *choice < 3);
        let error = match choice {
            0 => handle.stat().err(),
            1 => handle.stat_at("a").err(),
            _ => handle.read_directory().err(),
        };
        if is_file && choice != 0 {
            assert!(error == Some(FileError(ENOTDIR)) && calls() == 0);
        } else {
            assert!(calls() == 1);
        }
        kani::cover!(choice == 0 && is_file && error.is_none(), "a file is statted");
        kani::cover!(choice == 1 && error.is_none(), "a name is looked up");
        kani::cover!(choice == 2 && calls() == 1, "a directory is listed");
        kani::cover!(choice == 2 && is_file, "a file is not listed");
    }
}

handle_proof! {
    /// A transfer reaches the handle's own file unless the share is read-only and it writes
    /// (`EROFS`), its end overflows (`EOVERFLOW`), or the handle is a directory (`EISDIR`).
    fn transfers_refuse_read_only_shares_overflows_and_directories() {
        let is_write: bool = kani::any();
        let is_file: bool = kani::any();
        let handle = handle(any_access_mode(), is_file);
        let length = kani::any_where(|length: &usize| *length <= GUEST_BYTES.len());
        let offset: u64 = kani::any();
        let split = kani::any_where(|split: &usize| *split <= length);
        let guest = [&GUEST_BYTES[..split], &GUEST_BYTES[split..length]];
        let error = if is_write {
            handle.write_at(offset, &guest).err()
        } else {
            handle.read_at(offset, &guest).err()
        };
        let refusal = if is_write && handle.access().is_read_only() {
            Some(FileError(EROFS))
        } else if offset.checked_add(length as u64).is_none() {
            Some(FileError(EOVERFLOW))
        } else if !is_file {
            Some(FileError(EISDIR))
        } else {
            None
        };
        assert!(error == refusal);
        assert!(calls() == usize::from(refusal.is_none()));
        kani::cover!(error.is_none() && length > 0 && !is_write, "a read reaches the file");
        kani::cover!(error.is_none() && length > 0 && is_write, "a write reaches the file");
        kani::cover!(error == Some(FileError(EROFS)), "a read-only share is not written");
        kani::cover!(error == Some(FileError(EOVERFLOW)), "an overflowing offset");
        kani::cover!(error == Some(FileError(EISDIR)), "a directory has no contents");
    }
}

handle_proof! {
    /// `sync` skips native code on a read-only share and reaches the handle's own file or
    /// directory on a writable one.
    fn sync_skips_native_for_read_only() {
        let is_file: bool = kani::any();
        let handle = handle(any_access_mode(), is_file);
        let result = handle.sync();
        if handle.access().is_read_only() {
            assert!(result == Ok(()) && calls() == 0);
            kani::cover!(result.is_ok(), "a read-only share has nothing to sync");
        } else {
            assert!(calls() == 1);
            kani::cover!(is_file && result.is_ok(), "a file syncs");
            kani::cover!(!is_file && result.is_ok(), "a directory syncs");
        }
    }
}

const LISTED_NAMES: [&str; 2] = ["a", "bcd"];

/// Lists a directory that fails after `listed` entries, or never if it has no more.
fn check_listing(listed: usize, max_bytes: usize) {
    let entries = (0..LISTED_NAMES.len()).map(|index| {
        if index == listed {
            return Err(FileError(EIO));
        }
        Ok(DirectoryEntry {
            name: LISTED_NAMES[index].to_owned(),
            kind: Kind::Other,
        })
    });
    let used_bytes = LISTED_NAMES[..listed]
        .iter()
        .map(|name| size_of::<DirectoryEntry>() + name.len())
        .sum();
    let result = collect_listing(entries, max_bytes);
    if max_bytes < used_bytes {
        assert!(matches!(&result, Err(FileError(EMFILE))));
        kani::cover!(max_bytes + 1 == used_bytes, "one byte too many");
    } else if listed < LISTED_NAMES.len() {
        assert!(matches!(&result, Err(FileError(EIO))));
    } else {
        let listing = result.as_deref().unwrap_or_default();
        assert!(listing.len() == LISTED_NAMES.len());
        assert!(listing[0].name == LISTED_NAMES[0] && listing[1].name == LISTED_NAMES[1]);
        kani::cover!(max_bytes == used_bytes, "a listing fills its limit");
    }
}

/// A listing holds every entry the directory yields, in order. The first error, or the entry that
/// would take it past the limit, refuses it whole.
#[kani::proof]
#[kani::unwind(5)]
fn a_listing_is_complete_and_within_its_limit_or_refused() {
    let max_bytes = kani::any();
    check_listing(0, max_bytes);
    check_listing(1, max_bytes);
    check_listing(2, max_bytes);
}

const PINNED: FileId = FileId {
    volume: 1,
    high: 2,
    low: 3,
};
static IS_PINNED: AtomicBool = AtomicBool::new(false);

#[allow(unsafe_code)]
fn open_root_model(_root: &Path) -> io::Result<File> {
    if kani::any() {
        // SAFETY: as in `handle`.
        Ok(unsafe { File::from_raw_fd(DESCRIPTOR) })
    } else {
        Err(io::ErrorKind::NotFound.into())
    }
}

fn file_identity_model(file: &File) -> io::Result<FileId> {
    reach(file);
    if kani::any() {
        let identity = any_identity();
        IS_PINNED.store(identity == PINNED, Ordering::Relaxed);
        Ok(identity)
    } else {
        Err(io::ErrorKind::Other.into())
    }
}

/// The worker opens a granted share root only if it is the directory that the launcher pinned.
#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(<std::os::fd::OwnedFd as std::ops::Drop>::drop, close_model)]
#[kani::stub(crate::filesystem::share::unix::open_share_root, open_root_model)]
#[kani::stub(crate::filesystem::share::unix::file_identity, file_identity_model)]
fn a_granted_share_root_is_the_pinned_directory() {
    let result = open_granted_share_root(Path::new("/"), PINNED);
    let is_pinned = IS_PINNED.load(Ordering::Relaxed);
    assert!(result.is_ok() == is_pinned);
    if let Ok(directory) = &result {
        assert!(directory.as_raw_fd() == DESCRIPTOR);
    }
    kani::cover!(is_pinned, "the pinned directory opens");
    kani::cover!(calls() == 1 && !is_pinned, "another directory is refused");
}

/// `ensure_is` accepts a stat exactly when identity, generation and kind all equal the
/// expected object's, and answers `ESTALE` otherwise.
#[kani::proof]
#[kani::unwind(2)]
fn ensure_is_accepts_exactly_the_same_object() {
    let stat = any_stat();
    let expected = ObjectId {
        file: any_identity(),
        generation: kani::any(),
        kind: any_kind(),
    };
    let is_same = stat.identity.volume == expected.file.volume
        && stat.identity.high == expected.file.high
        && stat.identity.low == expected.file.low
        && stat.generation == expected.generation
        && stat.kind == expected.kind;
    let answer = if is_same {
        Ok(())
    } else {
        Err(FileError(ESTALE))
    };
    assert!(stat.ensure_is(expected) == answer);
    kani::cover!(is_same, "the expected object");
    kani::cover!(
        stat.identity == expected.file && stat.generation != expected.generation,
        "a reused identity is stale"
    );
}

/// Every share root is a share of its own and keeps the access it was given, a handle opened below
/// one keeps both, and `reads` and `writes` are exactly the read and write rights of each access.
#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(<std::os::fd::OwnedFd as std::ops::Drop>::drop, close_model)]
#[allow(unsafe_code)]
fn share_roots_are_distinct_shares_with_their_own_access() {
    let access = any_access();
    let mode = any_access_mode();
    // SAFETY: as in `handle`.
    let file = || unsafe { File::from_raw_fd(DESCRIPTOR) };
    let first = ShareHandle::share_root(file(), mode);
    let second = ShareHandle::share_root(file(), mode);
    assert!(matches!(first.object, Object::Directory(_)));
    assert!(first.object.as_raw_fd() == DESCRIPTOR);
    assert!(first.share != second.share);
    assert!(first.ensure_same_share(&second) == Err(FileError(EXDEV)));
    assert!(first.access() == mode && second.access() == mode);
    let below = first.opened_below(Object::File(file()));
    assert!(below.access() == mode && first.ensure_same_share(&below) == Ok(()));
    assert!(access.reads() == (access != Access::Write));
    assert!(access.writes() == (access != Access::Read));
    kani::cover!(mode == AccessMode::ReadOnly, "a read-only root is minted");
    kani::cover!(mode == AccessMode::ReadWrite, "a writable root is minted");
}
