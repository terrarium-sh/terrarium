//! The files and directories of one share, which a guest reaches only through [`ShareHandle`].

use std::fs::File;
use std::ops::Deref;
use std::path::{Component, Path};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::{io, io::Error};

use super::{AccessMode, positional};
use crate::guest_runs::total_len;
use names::{LeafRules, validate_leaf_for, validate_path_for, validate_target};
use terra_limits::MAX_DIRECTORY_LISTING_BYTES;
use terra_limits::errno::{
    EINVAL, EISDIR, ELOOP, EMFILE, ENOTDIR, EOPNOTSUPP, EOVERFLOW, EROFS, ESTALE, EXDEV,
};

/// Opens the directory at `root`, and refuses a path that is relative or has `..`, and any link on
/// the way.
pub fn open_share_root(root: &Path) -> io::Result<File> {
    if !root.is_absolute() || root.components().any(|name| name == Component::ParentDir) {
        return Err(Error::other("mount source is not an absolute path"));
    }
    native::open_share_root(root)
}

/// Opens the share root the launcher pinned as `expected`, refusing whatever else is at `root`
/// by now.
pub fn open_granted_share_root(root: &Path, expected: FileId) -> io::Result<File> {
    let directory = native::open_granted_directory(root)?;
    if file_identity(&directory)? != expected {
        return Err(Error::other("granted share root changed while opening it"));
    }
    Ok(directory)
}

mod names;
mod open_files;
mod operations;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
pub mod windows;
#[cfg_attr(not(windows), allow(dead_code))]
mod windows_rules;
#[cfg(unix)]
use unix as native;
#[cfg(windows)]
use windows as native;

pub use native::file_identity;
pub use open_files::{MIN_OPEN_FILES, OpenFiles, Opened};
pub use operations::{Location, RenameOutcome};

/// A file's identity on its host: the volume and the file's number on it. On Linux, where numbers
/// are reused, `high` is a file's or directory's birth time, or 0 if that is no steady sign.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileId {
    pub volume: u64,
    pub high: u64,
    pub low: u64,
}

impl std::fmt::Display for FileId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}:{}:{}", self.volume, self.high, self.low)
    }
}

impl std::str::FromStr for FileId {
    type Err = io::Error;

    fn from_str(value: &str) -> io::Result<Self> {
        let invalid = || Error::new(io::ErrorKind::InvalidInput, "invalid share file identity");
        let mut parts = value.split(':').map(str::parse);
        match (parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some(Ok(volume)), Some(Ok(high)), Some(Ok(low)), None) => {
                Ok(Self { volume, high, low })
            }
            _ => Err(invalid()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Time {
    pub seconds: i64,
    pub nanoseconds: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Directory,
    RegularFile,
    SymbolicLink,
    BlockDevice,
    CharacterDevice,
    Fifo,
    Socket,
    Other,
}

/// The object a caller expects to find under a name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectId {
    pub file: FileId,
    pub kind: Kind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stat {
    pub identity: FileId,
    pub kind: Kind,
    pub mode: Option<u32>,
    pub link_count: u64,
    pub size: u64,
    pub accessed: Option<Time>,
    pub modified: Option<Time>,
    pub changed: Option<Time>,
}

impl Stat {
    #[must_use]
    pub const fn object(&self) -> ObjectId {
        ObjectId {
            file: self.identity,
            kind: self.kind,
        }
    }

    fn ensure_is(&self, expected: ObjectId) -> Result<(), FileError> {
        if self.object() == expected {
            Ok(())
        } else {
            Err(FileError(ESTALE))
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MetadataChanges {
    pub mode: Option<u32>,
    pub accessed: Option<Time>,
    pub modified: Option<Time>,
}

impl MetadataChanges {
    fn prepare(&self) -> Result<PreparedMetadataChanges, FileError> {
        let times = match (self.accessed, self.modified) {
            (None, None) => None,
            (accessed, modified) => {
                // Two values past a second are the kernel's `UTIME_NOW` and `UTIME_OMIT` markers,
                // which would silently change what the guest asked for.
                for time in [accessed, modified].into_iter().flatten() {
                    if time.nanoseconds >= 1_000_000_000 {
                        return Err(FileError(EINVAL));
                    }
                }
                Some(native::prepare_file_times(accessed, modified)?)
            }
        };
        Ok(PreparedMetadataChanges {
            mode: self.mode,
            times,
        })
    }
}

struct PreparedMetadataChanges {
    mode: Option<u32>,
    times: Option<native::FileTimes>,
}

impl PreparedMetadataChanges {
    const fn is_empty(&self) -> bool {
        self.mode.is_none() && self.times.is_none()
    }
}

/// Why a file operation failed, as the Linux error number that the guest gets on every host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileError(pub i32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
    ReadWrite,
}

impl Access {
    #[cfg_attr(not(windows), allow(dead_code))]
    const fn reads(self) -> bool {
        matches!(self, Self::Read | Self::ReadWrite)
    }

    const fn writes(self) -> bool {
        matches!(self, Self::Write | Self::ReadWrite)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    Open,
    Create,
    Exclusive,
}

/// What a caller removes: a directory, or anything else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryType {
    NonDirectory,
    Directory,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryEntry {
    pub name: String,
    pub kind: Kind,
}

/// Which share root a handle descends from; every root gets its own, even over the same directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ShareId(u64);

impl ShareId {
    fn mint() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// The capability behind a handle: names are resolved only below a directory, and contents are
/// reached only through a file.
#[derive(Debug)]
enum Object {
    Directory(File),
    File(File),
}

impl Deref for Object {
    type Target = File;

    fn deref(&self) -> &File {
        match self {
            Self::Directory(handle) | Self::File(handle) => handle,
        }
    }
}

/// A share root, or a file or directory opened below one without following a link. A handle of a
/// read-only share changes nothing, and no operation mixes handles of two shares.
#[derive(Debug)]
pub struct ShareHandle {
    object: Object,
    access: AccessMode,
    share: ShareId,
}

impl ShareHandle {
    /// The caller designates `directory` as a share root; every handle opened below it inherits
    /// `access`.
    #[must_use]
    pub fn share_root(directory: File, access: AccessMode) -> Self {
        Self {
            object: Object::Directory(directory),
            access,
            share: ShareId::mint(),
        }
    }

    #[must_use]
    pub const fn access(&self) -> AccessMode {
        self.access
    }

    const fn opened_below(&self, object: Object) -> Self {
        Self {
            object,
            access: self.access,
            share: self.share,
        }
    }

    const fn directory(&self) -> Result<&File, FileError> {
        match &self.object {
            Object::Directory(directory) => Ok(directory),
            Object::File(_) => Err(FileError(ENOTDIR)),
        }
    }

    const fn file(&self) -> Result<&File, FileError> {
        match &self.object {
            Object::File(file) => Ok(file),
            Object::Directory(_) => Err(FileError(EISDIR)),
        }
    }

    fn ensure_same_share(&self, other: &Self) -> Result<(), FileError> {
        if self.share == other.share {
            Ok(())
        } else {
            Err(FileError(EXDEV))
        }
    }

    const fn ensure_writable(&self) -> Result<(), FileError> {
        if self.access.is_read_only() {
            Err(FileError(EROFS))
        } else {
            Ok(())
        }
    }

    pub fn stat(&self) -> Result<Stat, FileError> {
        native::stat_file(&self.object)
    }

    pub fn stat_at(&self, name: &str) -> Result<Stat, FileError> {
        native::stat_at(self.directory()?, name)
    }

    pub fn read_at(&self, offset: u64, guest: &[&[AtomicU8]]) -> Result<usize, FileError> {
        check_end(offset, total_len(guest))?;
        positional::read_at(self.file()?, offset, guest).map_err(native::map_io)
    }

    pub fn write_at(&self, offset: u64, guest: &[&[AtomicU8]]) -> Result<(), FileError> {
        self.ensure_writable()?;
        check_end(offset, total_len(guest))?;
        positional::write_all_at(self.file()?, offset, guest).map_err(native::map_io)
    }

    /// A read-only share has nothing of its own to flush, and a native sync may reopen the file
    /// for writing.
    pub fn sync(&self) -> Result<(), FileError> {
        if self.access.is_read_only() {
            return Ok(());
        }
        match &self.object {
            Object::File(file) => native::sync_data(file),
            Object::Directory(directory) => native::sync_directory(directory),
        }
    }

    /// Lists names and file types up to [`MAX_DIRECTORY_LISTING_BYTES`].
    pub fn read_directory(&self) -> Result<Vec<DirectoryEntry>, FileError> {
        collect_listing(
            native::entries(self.directory()?)?,
            MAX_DIRECTORY_LISTING_BYTES,
        )
    }
}

fn collect_listing(
    entries: impl Iterator<Item = Result<DirectoryEntry, FileError>>,
    max_bytes: usize,
) -> Result<Vec<DirectoryEntry>, FileError> {
    let mut listing = Vec::new();
    let mut remaining_bytes = max_bytes;
    for entry in entries {
        let entry = entry?;
        remaining_bytes = remaining_bytes
            .checked_sub(size_of_val(&entry) + entry.name.len())
            .ok_or(FileError(EMFILE))?;
        listing.push(entry);
    }
    Ok(listing)
}

const fn ensure_regular_file(kind: Kind) -> Result<(), FileError> {
    match kind {
        Kind::RegularFile => Ok(()),
        Kind::Directory => Err(FileError(EISDIR)),
        Kind::SymbolicLink => Err(FileError(ELOOP)),
        Kind::BlockDevice | Kind::CharacterDevice | Kind::Fifo | Kind::Socket | Kind::Other => {
            Err(FileError(EOPNOTSUPP))
        }
    }
}

fn check_end(offset: u64, length: usize) -> Result<(), FileError> {
    let end = offset.checked_add(length as u64);
    end.map(drop).ok_or(FileError(EOVERFLOW))
}

#[cfg(all(kani, unix))]
mod proofs;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_identity_round_trips_through_text() {
        let identity = FileId {
            volume: 0x0102_0304_0506_0708,
            high: 0x0123_4567_89ab_cdef,
            low: u64::MAX,
        };
        assert_eq!(identity.to_string().parse::<FileId>().unwrap(), identity);
        for text in ["not-an-identity", "1:2", "1:2:3:4", "1:2:x"] {
            assert!(text.parse::<FileId>().is_err(), "{text}");
        }
    }

    #[cfg(unix)]
    fn symlink_dir(target: &Path, link: &Path) {
        std::os::unix::fs::symlink(target, link).expect("symlink parent");
    }

    #[cfg(windows)]
    fn symlink_dir(target: &Path, link: &Path) {
        use std::os::windows::process::CommandExt as _;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

        let output = std::process::Command::new("cmd")
            .creation_flags(CREATE_NO_WINDOW)
            .args(["/D", "/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "creating test junction: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn share_root_rejects_a_redirected_ancestor() {
        let root = tempfile::tempdir().expect("root");
        let base = root.path().canonicalize().expect("canonical root");
        let expected_parent = base.join("expected");
        let private_parent = base.join("private");
        std::fs::create_dir_all(expected_parent.join("share")).expect("expected share");
        std::fs::create_dir_all(private_parent.join("share")).expect("private share");
        let expected = expected_parent.join("share");
        assert!(open_share_root(&expected).is_ok());
        std::fs::rename(&expected_parent, base.join("moved")).expect("move expected");
        symlink_dir(&private_parent, &expected_parent);
        assert!(open_share_root(&expected).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn open_handles_retain_the_opened_file() {
        let root = tempfile::tempdir().expect("root");
        let root_path = root.path().canonicalize().expect("canonical root");
        let original = root_path.join("original");
        std::fs::write(&original, b"original").expect("write original");
        let directory = open_share_root(&root_path).expect("open root");
        let root = ShareHandle::share_root(directory, AccessMode::ReadWrite);
        let root = Location {
            start: &root,
            path: "",
            object: root.stat().expect("stat root").object(),
        };
        let at = Location {
            path: "original",
            object: root.lookup("original").expect("look up original").object(),
            ..root
        };
        let file = at.open(Access::ReadWrite, false).expect("open file");
        let file_at = Location {
            start: &file,
            path: "",
            ..at
        };
        let moved = root_path.join("moved");
        std::fs::rename(&original, &moved).expect("rename original");
        std::fs::write(&original, b"replacement").expect("replace original");
        let readonly = MetadataChanges {
            mode: Some(0o444),
            ..MetadataChanges::default()
        };
        file_at
            .set_attributes(None, &readonly)
            .expect("set readonly");
        assert!(
            moved
                .metadata()
                .expect("moved metadata")
                .permissions()
                .readonly()
        );
        assert!(
            !original
                .metadata()
                .expect("replacement metadata")
                .permissions()
                .readonly()
        );
        assert_eq!(file.stat().expect("retained metadata").size, 8);
        let writable = MetadataChanges {
            mode: Some(0o644),
            ..MetadataChanges::default()
        };
        file_at
            .set_attributes(None, &writable)
            .expect("clear readonly");
    }
}
