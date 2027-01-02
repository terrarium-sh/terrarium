//! Every native call is a model that asserts what it receives: a descriptor of this call's own,
//! of an object that showed itself as the expected one, and of a writable share where it changes
//! something. So an operation acts on the object it names or on none, whatever its path leads to.
use super::super::proofs::{any_access, any_access_mode, close_model, kind_from, outcome};
use super::super::{FileId, ShareId, Time};
use super::*;
use crate::filesystem::AccessMode;
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use terra_limits::errno::{EROFS, EXDEV};

const FIRST_DESCRIPTOR: i32 = 3;
/// The handles two locations start at come before the ones an operation opens.
const STARTS: usize = 2;
const MAX_HANDLES: usize = 8;

static IS_READ_ONLY: AtomicBool = AtomicBool::new(false);
static NATIVE_CALLS: AtomicUsize = AtomicUsize::new(0);
static HANDLES: AtomicUsize = AtomicUsize::new(STARTS);
/// Whether the object behind each handle is the one the caller expects, or one the call made.
static IS_EXPECTED: [AtomicBool; MAX_HANDLES] = [const { AtomicBool::new(false) }; MAX_HANDLES];
static EXPECTED_KIND: AtomicU8 = AtomicU8::new(0);
static LAST_ENTRY_HANDLE: AtomicUsize = AtomicUsize::new(MAX_HANDLES);
static LAST_ENTRY_KIND: AtomicU8 = AtomicU8::new(0);
static LAST_ENTRY_LOW: AtomicU64 = AtomicU64::new(0);
static IS_LAST_ENTRY_MISSING: AtomicBool = AtomicBool::new(false);

const EXPECTED_LOW: u64 = 3;

fn object_of(low: u64, kind: Kind) -> ObjectId {
    ObjectId {
        file: FileId {
            volume: 1,
            high: 2,
            low,
        },
        kind,
    }
}

fn expected() -> ObjectId {
    object_of(
        EXPECTED_LOW,
        kind_from(EXPECTED_KIND.load(Ordering::Relaxed)),
    )
}

/// `ensure_is_accepts_exactly_the_same_object` covers the parts that stay fixed here.
fn stat_of(object: ObjectId) -> Stat {
    Stat {
        identity: object.file,
        kind: object.kind,
        mode: kani::any(),
        link_count: 1,
        size: 0,
        accessed: None,
        modified: None,
        changed: None,
    }
}

fn calls() -> usize {
    NATIVE_CALLS.load(Ordering::Relaxed)
}

fn reach(file: &File) -> usize {
    NATIVE_CALLS.fetch_add(1, Ordering::Relaxed);
    let handle = (file.as_raw_fd() - FIRST_DESCRIPTOR) as usize;
    assert!(
        handle < HANDLES.load(Ordering::Relaxed),
        "a native call gets a location's own handle or one opened below it"
    );
    handle
}

fn mutate(file: &File) -> usize {
    assert!(
        !IS_READ_ONLY.load(Ordering::Relaxed),
        "nothing changes in a read-only share"
    );
    reach(file)
}

fn change_expected(file: &File) {
    assert!(
        IS_EXPECTED[mutate(file)].load(Ordering::Relaxed),
        "a change reaches only the expected object"
    );
}

fn assert_expected_entry(directory: usize) {
    assert!(
        LAST_ENTRY_HANDLE.load(Ordering::Relaxed) == directory && last_entry() == expected(),
        "a name is used only after it showed the expected object"
    );
}

fn last_entry() -> ObjectId {
    object_of(
        LAST_ENTRY_LOW.load(Ordering::Relaxed),
        kind_from(LAST_ENTRY_KIND.load(Ordering::Relaxed)),
    )
}

#[allow(unsafe_code)]
fn open_handle(is_expected: bool) -> File {
    let handle = HANDLES.fetch_add(1, Ordering::Relaxed);
    IS_EXPECTED[handle].store(is_expected, Ordering::Relaxed);
    // SAFETY: the models never use the descriptor, and the closing drop is stubbed out.
    unsafe { File::from_raw_fd(FIRST_DESCRIPTOR + handle as i32) }
}

/// The outcome of a call on an open handle alone: it names nothing that could be missing.
fn handle_outcome<T>(value: T) -> Result<T, FileError> {
    let outcome = outcome(value);
    kani::assume(!matches!(&outcome, Err(FileError(ENOENT))));
    outcome
}

/// A resolved directory is the expected one only after this stat of its handle.
fn stat_file_model(file: &File) -> Result<Stat, FileError> {
    let handle = reach(file);
    let low = kani::any();
    let kind = kind_from(kani::any_where(|kind: &u8| *kind < 8));
    if handle >= STARTS && low == EXPECTED_LOW && kind == Kind::Directory {
        IS_EXPECTED[handle].store(true, Ordering::Relaxed);
    }
    handle_outcome(stat_of(object_of(low, kind)))
}

fn stat_at_model(directory: &File, _name: &str) -> Result<Stat, FileError> {
    let handle = reach(directory);
    let low = kani::any();
    let kind = kani::any_where(|kind: &u8| *kind < 8);
    LAST_ENTRY_HANDLE.store(handle, Ordering::Relaxed);
    LAST_ENTRY_LOW.store(low, Ordering::Relaxed);
    LAST_ENTRY_KIND.store(kind, Ordering::Relaxed);
    let outcome = outcome(stat_of(object_of(low, kind_from(kind))));
    let is_missing = matches!(&outcome, Err(FileError(ENOENT)));
    IS_LAST_ENTRY_MISSING.store(is_missing, Ordering::Relaxed);
    outcome
}

fn open_directory_beneath_model(directory: &File, _path: &str) -> Result<File, FileError> {
    reach(directory);
    outcome(open_handle(false))
}

fn reopen_directory_model(directory: &File) -> Result<File, FileError> {
    let handle = reach(directory);
    assert!(
        IS_EXPECTED[handle].load(Ordering::Relaxed),
        "only the expected directory is opened to list it"
    );
    handle_outcome(open_handle(true))
}

fn create_open_at_model(
    directory: &File,
    _name: &str,
    access: Access,
    disposition: Disposition,
    _mode: u32,
) -> Result<(File, Stat), FileError> {
    let may_create = disposition != Disposition::Open;
    if may_create {
        change_expected(directory);
    } else if access.writes() {
        mutate(directory);
    } else {
        reach(directory);
    }
    let low = kani::any();
    let is_expected = may_create || object_of(low, Kind::RegularFile) == expected();
    let stat = stat_of(object_of(low, Kind::RegularFile));
    outcome((open_handle(is_expected), stat))
}

fn change_directory_model(directory: &File, _name: &str, _mode: u32) -> Result<Stat, FileError> {
    change_expected(directory);
    outcome(stat_of(object_of(kani::any(), Kind::Directory)))
}

fn symlink_at_model(directory: &File, _name: &str, _target: &str) -> Result<Stat, FileError> {
    change_expected(directory);
    outcome(stat_of(object_of(kani::any(), Kind::SymbolicLink)))
}

fn remove_at_model(directory: &File, _name: &str, _entry_type: EntryType) -> Result<(), FileError> {
    change_expected(directory);
    outcome(())
}

fn change_metadata_at_model(
    directory: &File,
    _name: &str,
    changed: ObjectId,
    _changes: &PreparedMetadataChanges,
) -> Result<Stat, FileError> {
    mutate(directory);
    assert!(
        changed == expected(),
        "the change names the object it is meant for"
    );
    outcome(stat_of(changed))
}

fn readlink_at_model(directory: &File, _name: &str, object: ObjectId) -> Result<String, FileError> {
    reach(directory);
    assert!(
        object == expected(),
        "a link is read only as the expected object"
    );
    outcome(String::new())
}

fn link_at_model(
    source_directory: &File,
    _source_name: &str,
    destination_directory: &File,
    _destination_name: &str,
) -> Result<(), FileError> {
    assert_expected_entry(reach(source_directory));
    change_expected(destination_directory);
    outcome(())
}

fn rename_at_model(
    old_directory: &File,
    _old_name: &str,
    new_directory: &File,
    _new_name: &str,
) -> Result<(), FileError> {
    change_expected(old_directory);
    change_expected(new_directory);
    outcome(())
}

fn set_mode_file_model(object: &Object, _mode: u32) -> Result<(), FileError> {
    change_expected(object);
    handle_outcome(())
}

fn set_times_file_model(object: &Object, _times: &native::FileTimes) -> Result<(), FileError> {
    change_expected(object);
    handle_outcome(())
}

fn set_len_model(file: &File, _size: u64) -> std::io::Result<()> {
    change_expected(file);
    Ok(())
}

fn statfs_model(file: &File) -> Result<FilesystemStat, FileError> {
    reach(file);
    handle_outcome(FilesystemStat {
        blocks: 0,
        blocks_free: 0,
        blocks_available: 0,
        files: 0,
        files_free: 0,
        block_size: 0,
        name_max: 0,
    })
}

#[allow(unsafe_code)]
fn start(index: usize, access: AccessMode, share: ShareId, is_file: bool) -> ShareHandle {
    // SAFETY: as in `open_handle`.
    let file = unsafe { File::from_raw_fd(FIRST_DESCRIPTOR + index as i32) };
    ShareHandle {
        object: if is_file {
            Object::File(file)
        } else {
            Object::Directory(file)
        },
        access,
        share,
    }
}

/// A location without a path is the handle itself, whatever object the caller says that is.
fn locate<'a>(start: &'a ShareHandle, path: &'a str, object: ObjectId) -> Location<'a> {
    let index = (start.object.as_raw_fd() - FIRST_DESCRIPTOR) as usize;
    IS_EXPECTED[index].store(path.is_empty(), Ordering::Relaxed);
    Location {
        start,
        path,
        object,
    }
}

fn is_refused<T>(result: &Result<T, FileError>, errno: i32) -> bool {
    calls() == 0 && matches!(result, Err(FileError(refusal)) if *refusal == errno)
}

/// Linux drops a node whose object is missing, but looks a stale one up again.
fn assert_gone_is_stale<T>(result: &Result<T, FileError>) {
    assert!(
        !matches!(result, Err(FileError(ENOENT))),
        "an object that is gone is stale, not missing"
    );
}

fn assert_opened_below(opened: &ShareHandle, start: &ShareHandle) {
    let handle = (opened.object.as_raw_fd() - FIRST_DESCRIPTOR) as usize;
    assert!(handle >= STARTS && IS_EXPECTED[handle].load(Ordering::Relaxed));
    assert!(opened.access() == start.access() && opened.share == start.share);
}

fn any_changes() -> MetadataChanges {
    let any_time = || {
        kani::any::<bool>().then(|| Time {
            seconds: kani::any(),
            nanoseconds: kani::any(),
        })
    };
    MetadataChanges {
        mode: kani::any(),
        accessed: any_time(),
        modified: any_time(),
    }
}

macro_rules! native_models_proof {
    ($(#[$meta:meta])* fn $name:ident() $body:block) => {
        $(#[$meta])*
        #[kani::proof]
        #[kani::stub(<std::os::fd::OwnedFd as std::ops::Drop>::drop, close_model)]
        #[kani::stub(crate::filesystem::share::unix::stat_file, stat_file_model)]
        #[kani::stub(crate::filesystem::share::unix::stat_at, stat_at_model)]
        #[kani::stub(
            crate::filesystem::share::unix::open_directory_beneath,
            open_directory_beneath_model
        )]
        #[kani::stub(crate::filesystem::share::unix::reopen_directory, reopen_directory_model)]
        #[kani::stub(crate::filesystem::share::unix::create_open_at, create_open_at_model)]
        #[kani::stub(crate::filesystem::share::unix::create_directory_at, change_directory_model)]
        #[kani::stub(crate::filesystem::share::unix::symlink_at, symlink_at_model)]
        #[kani::stub(crate::filesystem::share::unix::remove_at, remove_at_model)]
        #[kani::stub(
            crate::filesystem::share::unix::change_metadata_at,
            change_metadata_at_model
        )]
        #[kani::stub(crate::filesystem::share::unix::readlink_at, readlink_at_model)]
        #[kani::stub(crate::filesystem::share::unix::link_at, link_at_model)]
        #[kani::stub(crate::filesystem::share::unix::rename_at, rename_at_model)]
        #[kani::stub(crate::filesystem::share::unix::set_mode_file, set_mode_file_model)]
        #[kani::stub(crate::filesystem::share::unix::set_times_file, set_times_file_model)]
        #[kani::stub(crate::filesystem::share::unix::statfs, statfs_model)]
        #[kani::stub(std::fs::File::set_len, set_len_model)]
        fn $name() $body
    };
}

/// Runs `$body` on a location of any kind of object at any depth, in a share of any access. Each
/// path is a case of its own, which keeps the searches in it concrete.
macro_rules! location_proof {
    ($(#[$meta:meta])* fn $name:ident($at:ident) $body:block) => {
        native_models_proof! {
            $(#[$meta])*
            #[kani::unwind(8)]
            fn $name() {
                fn check($at: Location<'_>) $body

                let access = any_access_mode();
                IS_READ_ONLY.store(access.is_read_only(), Ordering::Relaxed);
                EXPECTED_KIND.store(kani::any_where(|kind: &u8| *kind < 8), Ordering::Relaxed);
                let start = start(0, access, ShareId::mint(), kani::any());
                match kani::any_where(|depth: &u8| *depth < 3) {
                    0 => check(locate(&start, "", expected())),
                    1 => check(locate(&start, "a", expected())),
                    _ => check(locate(&start, "a/b", expected())),
                }
            }
        }
    };
}

location_proof! {
    /// A stat describes only the expected object, and one that is gone is stale.
    fn a_stat_describes_only_the_expected_object(at) {
        let result = at.stat();
        assert_gone_is_stale(&result);
        if let Ok(stat) = &result {
            assert!(at.path.is_empty() || stat.object() == expected());
            kani::cover!(at.path.len() == 3, "a nested object is statted");
        }
    }
}

location_proof! {
    /// A name is looked up only in the expected directory. It is missing only if that directory
    /// lacks it, which the guest remembers; a directory that is gone is stale.
    fn a_lookup_answers_only_for_the_expected_directory(at) {
        let result = at.lookup("n");
        let is_missing = matches!(&result, Err(FileError(ENOENT)));
        if matches!(at.start.object, Object::File(_)) || expected().kind != Kind::Directory {
            assert!(is_refused(&result, ENOTDIR));
            kani::cover!(expected().kind == Kind::Directory, "a file holds no names");
        }
        if result.is_ok() || is_missing {
            let directory = LAST_ENTRY_HANDLE.load(Ordering::Relaxed);
            assert!(IS_EXPECTED[directory].load(Ordering::Relaxed));
            assert!(IS_LAST_ENTRY_MISSING.load(Ordering::Relaxed) == is_missing);
        }
        kani::cover!(result.is_ok() && at.path.is_empty(), "a name is looked up");
        kani::cover!(is_missing && at.path.len() == 3, "a name is missing");
    }
}

location_proof! {
    /// A link target is read only as the expected object, and only an object that is still there
    /// has its filesystem described.
    fn links_and_filesystems_are_read_only_at_the_expected_object(at) {
        let is_link = kani::any();
        let result = if is_link {
            at.readlink().map(drop)
        } else {
            at.statfs().map(drop)
        };
        assert_gone_is_stale(&result);
        kani::cover!(is_link && result.is_ok(), "a link is read");
        kani::cover!(!is_link && result.is_ok(), "a filesystem is described");
    }
}

location_proof! {
    /// An open returns only the expected object, in its own share. It changes nothing when it
    /// fails to match, refuses to write a read-only share or a directory, and truncates only what
    /// it may write.
    fn an_open_returns_only_the_expected_object(at) {
        let access = any_access();
        let truncate = kani::any();
        let result = at.open(access, truncate);
        assert_gone_is_stale(&result);
        if truncate && !access.writes() {
            assert!(is_refused(&result, EPERM));
        } else if access.writes()
            && (at.start.access().is_read_only() || expected().kind != Kind::RegularFile)
        {
            assert!(result.is_err() && calls() == 0);
        }
        if let Ok(opened) = &result {
            assert_opened_below(opened, at.start);
            let is_directory = expected().kind == Kind::Directory;
            assert!(matches!(opened.object, Object::Directory(_)) == is_directory);
            kani::cover!(is_directory && at.path.is_empty(), "an open directory is opened again");
            kani::cover!(is_directory && at.path.len() == 3, "a nested directory is opened");
            kani::cover!(truncate, "a file is opened and truncated");
            kani::cover!(opened.access().is_read_only(), "a read-only share opens a file to read");
        }
    }
}

location_proof! {
    /// A file is created, or an existing one opened in its place, only in the expected directory
    /// of a writable share, and its handle stays in that share.
    fn a_create_names_a_file_only_in_the_expected_directory(at) {
        let access = any_access();
        let truncate = kani::any();
        let disposition = if kani::any() {
            Disposition::Create
        } else {
            Disposition::Exclusive
        };
        let result = at.create("n", access, disposition, truncate, kani::any());
        if truncate && !access.writes() {
            assert!(is_refused(&result, EPERM));
        } else if at.start.access().is_read_only() {
            assert!(is_refused(&result, EROFS));
            kani::cover!(result.is_err(), "a read-only share gets no file");
        }
        if let Ok((_, opened)) = &result {
            assert_opened_below(opened, at.start);
            assert!(matches!(opened.object, Object::File(_)));
            kani::cover!(truncate && at.path.len() == 3, "a nested file is created");
            kani::cover!(at.path.is_empty(), "a file is created in an open directory");
        }
    }
}

location_proof! {
    /// Entries are made and removed only in the expected directory of a writable share, and what a
    /// call says it removed is what the name held.
    fn entries_change_only_in_the_expected_directory(at) {
        let choice = kani::any_where(|choice: &u8| *choice < 3);
        let result = match choice {
            0 => at.mkdir("n", kani::any()),
            1 => at.symlink("n", "t"),
            _ => at.remove("n", EntryType::NonDirectory),
        };
        if at.start.access().is_read_only() {
            assert!(is_refused(&result, EROFS));
            kani::cover!(result.is_err(), "a read-only share keeps its entries");
        }
        if let Ok(stat) = &result {
            assert!(choice != 2 || stat.object() == last_entry());
        }
        kani::cover!(choice == 0 && result.is_ok(), "a directory is made");
        kani::cover!(choice == 1 && result.is_ok(), "a link is made");
        kani::cover!(choice == 2 && result.is_ok(), "an entry is removed");
    }
}

location_proof! {
    /// A mode and times change only on the expected object of a writable share.
    fn modes_and_times_change_only_on_the_expected_object(at) {
        let result = at.set_attributes(None, &any_changes());
        assert_gone_is_stale(&result);
        if at.start.access().is_read_only() {
            assert!(is_refused(&result, EROFS));
            kani::cover!(result.is_err(), "a read-only share keeps its attributes");
        }
        kani::cover!(result.is_ok() && at.path.len() == 1, "a mode changes");
    }
}

location_proof! {
    /// A size changes only on the expected object of a writable share. Malformed timestamps, sizes
    /// no host can set and attempts to size directories with a kept handle change nothing.
    fn a_size_changes_only_on_the_expected_object(at) {
        let changes = any_changes();
        let invalid = |time: Option<Time>| time.is_some_and(|time| time.nanoseconds >= 1_000_000_000);
        let size: u64 = kani::any();
        let result = at.set_attributes(Some(size), &changes);
        assert_gone_is_stale(&result);
        if at.start.access().is_read_only() {
            assert!(is_refused(&result, EROFS));
            kani::cover!(result.is_err(), "a read-only share keeps its sizes");
        } else if invalid(changes.accessed) || invalid(changes.modified) {
            assert!(is_refused(&result, EINVAL));
            kani::cover!(changes.mode.is_some(), "invalid timestamps prevent an attribute change");
        } else if size > i64::MAX.cast_unsigned() {
            assert!(is_refused(&result, EINVAL));
            kani::cover!(changes.mode.is_some(), "an impossible size changes no mode");
        } else if at.path.is_empty() && matches!(at.start.object, Object::Directory(_)) {
            assert!(is_refused(&result, EISDIR));
            kani::cover!(changes.mode.is_some(), "sizing a directory changes no mode");
        }
        kani::cover!(result.is_ok() && at.path.is_empty(), "an open file is sized");
        kani::cover!(result.is_ok() && size == i64::MAX.cast_unsigned(), "the largest size is set");
        kani::cover!(result.is_ok() && at.path.len() == 3, "a file is sized");
    }
}

native_models_proof! {
    /// A link or a rename reaches native code only inside one writable share: the linked name
    /// showed the expected object, and every other name lies in an expected directory.
    #[kani::unwind(8)]
    fn links_and_renames_stay_in_one_writable_share() {
        fn check(at: Location<'_>, other: &Location<'_>, is_link: bool) {
            let result = if is_link {
                at.link(other, "n").map(drop)
            } else {
                at.rename("m", other, "n").map(drop)
            };
            let is_same_share = at.start.share == other.start.share;
            if is_link && expected().kind == Kind::Directory {
                assert!(is_refused(&result, EPERM));
            } else if !is_same_share {
                assert!(is_refused(&result, EXDEV));
                kani::cover!(result.is_err(), "another share is refused");
            } else if at.start.access().is_read_only() {
                assert!(is_refused(&result, EROFS));
                kani::cover!(result.is_err(), "a read-only share is refused");
            }
            kani::cover!(is_link && result.is_ok(), "a name is linked");
            kani::cover!(!is_link && result.is_ok(), "a name is moved");
        }

        let access = any_access_mode();
        IS_READ_ONLY.store(access.is_read_only(), Ordering::Relaxed);
        EXPECTED_KIND.store(kani::any_where(|kind: &u8| *kind < 8), Ordering::Relaxed);
        let share = ShareId::mint();
        let first = start(0, access, share, kani::any());
        let second = if kani::any() {
            start(1, access, share, kani::any())
        } else {
            start(1, any_access_mode(), ShareId::mint(), kani::any())
        };
        let directory = object_of(EXPECTED_LOW, Kind::Directory);
        let is_link = kani::any();
        match kani::any_where(|case: &u8| *case < 5) {
            0 => check(locate(&first, "", expected()), &locate(&second, "", directory), is_link),
            1 => check(locate(&first, "a", expected()), &locate(&second, "", directory), is_link),
            2 => check(locate(&first, "a", expected()), &locate(&second, "b", directory), is_link),
            3 => check(locate(&first, "a/b", expected()), &locate(&second, "c/d", directory), is_link),
            _ => {
                let parent = locate(&first, "a/b", directory);
                let result = parent.rename("m", &parent, "n");
                assert!(HANDLES.load(Ordering::Relaxed) <= STARTS + 1);
                kani::cover!(result.is_ok(), "a same-parent rename resolves the parent once");
            }
        }
    }
}

/// Two pieces of exactly `MAX_NATIVE_PATH_BYTES` and a rest.
const THREE_PIECE_PATH: &str = "aaa/aaa/bbb/bbb/cc";
const _: () = assert!(MAX_NATIVE_PATH_BYTES == "aaa/aaa".len());
static OVERLONG_PATH: [u8; MAX_SHARE_PATH_BYTES + 1] = [b'a'; MAX_SHARE_PATH_BYTES + 1];

#[allow(unsafe_code)]
fn ascii(bytes: &[u8]) -> &str {
    // SAFETY: every caller passes ASCII only.
    unsafe { std::str::from_utf8_unchecked(bytes) }
}

static NEXT_PIECE_OFFSET: AtomicUsize = AtomicUsize::new(0);

fn piece_model(directory: &File, piece: &str) -> Result<File, FileError> {
    let opened = NATIVE_CALLS.load(Ordering::Relaxed);
    let parent = if opened == 0 { 0 } else { STARTS + opened - 1 };
    assert!(
        reach(directory) == parent,
        "each piece opens below the one before it"
    );
    let offset = NEXT_PIECE_OFFSET.load(Ordering::Relaxed);
    assert!(piece.as_ptr() == THREE_PIECE_PATH[offset..].as_ptr());
    assert!(!piece.is_empty() && piece.len() <= MAX_NATIVE_PATH_BYTES);
    let end = offset + piece.len();
    assert!(
        end == THREE_PIECE_PATH.len() || THREE_PIECE_PATH.as_bytes()[end] == b'/',
        "a piece ends where a name does"
    );
    NEXT_PIECE_OFFSET.store(end + 1, Ordering::Relaxed);
    outcome(open_handle(false))
}

/// A path of three native pieces is opened piece by piece with the real split, each below
/// the handle the last one returned, the pieces joined by `/` being the whole path.
#[kani::proof]
#[kani::unwind(10)]
#[kani::stub(<std::os::fd::OwnedFd as std::ops::Drop>::drop, close_model)]
#[kani::stub(crate::filesystem::share::unix::open_directory_beneath, piece_model)]
fn a_long_path_opens_piece_by_piece_below_the_previous_one() {
    let start = start(0, any_access_mode(), ShareId::mint(), false);
    let result = locate(&start, THREE_PIECE_PATH, expected()).directory_at(THREE_PIECE_PATH);
    if let Ok(directory) = &result {
        assert!(calls() == 3);
        assert!(NEXT_PIECE_OFFSET.load(Ordering::Relaxed) == THREE_PIECE_PATH.len() + 1);
        assert!(directory.as_raw_fd() == FIRST_DESCRIPTOR + (STARTS + 2) as i32);
    }
    kani::cover!(result.is_ok(), "every piece opens");
    kani::cover!(
        result.is_err() && calls() == 2,
        "a refused piece ends the walk"
    );
}

fn whole_path_model(path: &str) -> (&str, Option<&str>) {
    (path, None)
}

/// A path of more than `MAX_SHARE_PATH_BYTES` bytes is refused before any native call, by an
/// operation on the object itself as by one on a name in it.
#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(<std::os::fd::OwnedFd as std::ops::Drop>::drop, close_model)]
#[kani::stub(
    crate::filesystem::share::unix::open_directory_beneath,
    open_directory_beneath_model
)]
#[kani::stub(crate::filesystem::share::unix::stat_file, stat_file_model)]
#[kani::stub(
    crate::filesystem::share::operations::split_native_path,
    whole_path_model
)]
fn an_overlong_path_is_refused_before_any_open() {
    let start = start(0, any_access_mode(), ShareId::mint(), false);
    let is_overlong: bool = kani::any();
    let length = MAX_SHARE_PATH_BYTES + usize::from(is_overlong);
    let at = locate(&start, ascii(&OVERLONG_PATH[..length]), expected());
    let error = at.directory().err();
    if is_overlong {
        assert!(error == Some(FileError(ENAMETOOLONG)) && calls() == 0);
        assert!(at.parent().err() == Some(FileError(ENAMETOOLONG)) && calls() == 0);
    } else {
        assert!(calls() > 0);
    }
    kani::cover!(
        !is_overlong && error.is_none(),
        "the longest path is opened"
    );
    kani::cover!(is_overlong, "a longer path is refused");
}

/// A path of up to `MAX_NATIVE_PATH_BYTES` stays whole, and a longer one is cut at its last `/`
/// that leaves a first piece within the limit, or not at all without one.
#[kani::proof]
#[kani::unwind(13)]
fn native_path_pieces_are_cut_only_at_a_separator_within_the_limit() {
    const LIMIT: usize = MAX_NATIVE_PATH_BYTES;
    let is_separator: [bool; LIMIT + 4] = kani::any();
    let bytes = is_separator.map(|is_separator| if is_separator { b'/' } else { b'a' });
    let length = kani::any_where(|length: &usize| *length <= bytes.len());
    let path = ascii(&bytes[..length]);
    let cut = (0..=LIMIT).rev().find(|at| is_separator[*at]);
    let (piece, rest) = split_native_path(path);
    assert!(piece.as_ptr() == path.as_ptr());
    match cut {
        Some(cut) if length > LIMIT => {
            let rest = rest.unwrap_or("none");
            assert!(piece.len() == cut && rest.len() == length - cut - 1);
            assert!(rest.as_ptr() as usize == path.as_ptr() as usize + cut + 1);
            kani::cover!(cut == LIMIT, "the longest piece");
            kani::cover!(rest.is_empty(), "a separator at the end");
        }
        _ => {
            assert!(piece.len() == length && rest.is_none());
            kani::cover!(length == LIMIT, "the longest whole path");
            kani::cover!(length > LIMIT, "a name past the limit stays whole");
        }
    }
}
