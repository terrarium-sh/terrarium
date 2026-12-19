//! Share-root opening and handle-relative operations for the file-sharing device.

use std::sync::atomic::{AtomicU64, Ordering};
use std::{fs::File, io, path::Path};

use terra_limits::MAX_COMPONENT_HOSTCALL_BYTES;

use super::{AccessMode, FilesystemStat};

pub fn open_share_root(root: &Path) -> io::Result<File> {
    native::open_share_root(root)
}

/// Opens the share root the launcher pinned as `expected`, refusing whatever else is at `root`
/// by now.
pub fn open_granted_share_root(root: &Path, expected: FileId) -> io::Result<File> {
    let directory = native::open_granted_directory(root)?;
    if file_identity(&directory)? != expected {
        return Err(io::Error::other(
            "granted share root changed while opening it",
        ));
    }
    Ok(directory)
}

mod names;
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

pub use native::{DirectoryReader, file_identity};

/// A file's identity on its host: the volume and the file's number on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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
        let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid share file identity");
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileError {
    Access,
    NotPermitted,
    ReadOnly,
    Missing,
    Stale,
    NotDirectory,
    IsDirectory,
    Exists,
    NotEmpty,
    Loop,
    Invalid,
    NameTooLong,
    Unsupported,
    CrossDevice,
    Busy,
    NoSpace,
    TooManyLinks,
    BadDescriptor,
    Overflow,
    MessageSize,
    DescriptorBudget,
    LogicalCapacity,
    OutOfMemory,
    FileTooLarge,
    TextFileBusy,
    Io,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
    ReadWrite,
}

impl Access {
    #[must_use]
    pub const fn reads(self) -> bool {
        matches!(self, Self::Read | Self::ReadWrite)
    }

    #[must_use]
    pub const fn writes(self) -> bool {
        matches!(self, Self::Write | Self::ReadWrite)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    Open,
    Create,
    Exclusive,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryEntry {
    pub name: String,
    pub kind: Kind,
}

pub use names::{LeafRules, MAX_LEAF_BYTES, MAX_TARGET_BYTES, validate_leaf_for, validate_target};

/// Which share root a handle descends from; every root gets its own, even over the same directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ShareId(u64);

impl ShareId {
    fn mint() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// A handle on a share root or an object opened below one through link-refusing opens.
/// Read-only roots reject mutating native calls, and no call mixes handles from two roots.
#[derive(Debug)]
pub struct ShareHandle {
    file: File,
    access: AccessMode,
    share: ShareId,
}

impl ShareHandle {
    /// The caller designates `file` as a share root; every handle opened below it inherits `access`.
    #[must_use]
    pub fn share_root(file: File, access: AccessMode) -> Self {
        Self {
            file,
            access,
            share: ShareId::mint(),
        }
    }

    #[must_use]
    pub const fn access(&self) -> AccessMode {
        self.access
    }

    fn child(&self, file: File) -> Self {
        Self {
            file,
            access: self.access,
            share: self.share,
        }
    }

    fn ensure_same_share(&self, other: &Self) -> Result<(), FileError> {
        if self.share == other.share {
            Ok(())
        } else {
            Err(FileError::CrossDevice)
        }
    }

    const fn ensure_writable(&self) -> Result<(), FileError> {
        if self.access.is_read_only() {
            Err(FileError::ReadOnly)
        } else {
            Ok(())
        }
    }

    fn ensure_writable_in_one_share(&self, other: &Self) -> Result<(), FileError> {
        self.ensure_same_share(other)?;
        self.ensure_writable()?;
        other.ensure_writable()
    }

    pub fn stat(&self) -> Result<Stat, FileError> {
        native::stat_file(&self.file)
    }

    pub fn stat_at(&self, name: &str) -> Result<Stat, FileError> {
        native::stat_at(&self.file, name)
    }

    pub fn create_open_at(
        &self,
        name: &str,
        access: Access,
        disposition: Disposition,
        mode: u32,
    ) -> Result<(Self, Stat), FileError> {
        if access.writes() || disposition != Disposition::Open {
            self.ensure_writable()?;
        }
        let (file, stat) = native::create_open_at(&self.file, name, access, disposition, mode)?;
        Ok((self.child(file), stat))
    }

    pub fn open_at(&self, name: &str, access: Access) -> Result<(Self, Stat), FileError> {
        self.create_open_at(name, access, Disposition::Open, 0)
    }

    pub fn open_directory_at(&self, name: &str) -> Result<Self, FileError> {
        native::open_directory_at(&self.file, name).map(|file| self.child(file))
    }

    pub fn open_metadata_at(&self, name: &str) -> Result<Self, FileError> {
        native::open_metadata_at(&self.file, name).map(|file| self.child(file))
    }

    pub fn create_directory_at(&self, name: &str, mode: u32) -> Result<(), FileError> {
        self.ensure_writable()?;
        native::create_directory_at(&self.file, name, mode)
    }

    pub fn set_mode(&self, mode: u32) -> Result<(), FileError> {
        self.ensure_writable()?;
        native::set_mode_file(&self.file, mode)
    }

    pub fn set_mode_at(&self, name: &str, mode: u32) -> Result<(), FileError> {
        self.ensure_writable()?;
        native::set_mode_at(&self.file, name, mode)
    }

    pub fn statfs(&self) -> Result<FilesystemStat, FileError> {
        native::statfs(&self.file)
    }

    pub fn set_times(
        &self,
        accessed: Option<Time>,
        modified: Option<Time>,
    ) -> Result<(), FileError> {
        self.ensure_writable()?;
        native::set_times_file(&self.file, accessed, modified)
    }

    pub fn set_times_at(
        &self,
        name: &str,
        accessed: Option<Time>,
        modified: Option<Time>,
    ) -> Result<(), FileError> {
        self.ensure_writable()?;
        native::set_times_at(&self.file, name, accessed, modified)
    }

    /// Reads the link `name` below `directory`; `self` is the share root.
    pub fn readlink_at(&self, directory: &Self, name: &str) -> Result<String, FileError> {
        self.ensure_same_share(directory)?;
        native::readlink_at(&self.file, &directory.file, name)
    }

    /// Creates the link `name` below `directory`; `self` is the share root.
    pub fn symlink_at(&self, directory: &Self, name: &str, target: &str) -> Result<(), FileError> {
        self.ensure_writable_in_one_share(directory)?;
        native::symlink_at(&self.file, &directory.file, name, target)
    }

    pub fn link_at(
        &self,
        name: &str,
        destination: &Self,
        destination_name: &str,
    ) -> Result<(), FileError> {
        self.ensure_writable_in_one_share(destination)?;
        native::link_at(&self.file, name, &destination.file, destination_name)
    }

    pub fn rename_at(
        &self,
        name: &str,
        destination: &Self,
        destination_name: &str,
    ) -> Result<(), FileError> {
        self.ensure_writable_in_one_share(destination)?;
        native::rename_at(&self.file, name, &destination.file, destination_name)
    }

    pub fn unlink_file_at(&self, name: &str) -> Result<(), FileError> {
        self.ensure_writable()?;
        native::unlink_file_at(&self.file, name)
    }

    pub fn remove_directory_at(&self, name: &str) -> Result<(), FileError> {
        self.ensure_writable()?;
        native::remove_directory_at(&self.file, name)
    }

    /// Reads up to `length` bytes at `offset`; fewer only at the end of the file.
    pub fn read_at(&self, offset: u64, length: u64) -> Result<Vec<u8>, FileError> {
        let mut buffer = vec![0; transfer_length(offset, length)?];
        let mut filled = 0;
        while filled < buffer.len() {
            let read = native::read_at(&self.file, offset + filled as u64, &mut buffer[filled..])?;
            if read == 0 {
                break;
            }
            filled += read;
        }
        buffer.truncate(filled);
        Ok(buffer)
    }

    pub fn write_at(&self, offset: u64, bytes: &[u8]) -> Result<(), FileError> {
        self.ensure_writable()?;
        transfer_length(offset, bytes.len() as u64)?;
        crate::filesystem::disk::write_all_at(&self.file, offset, bytes).map_err(native::map_io)
    }

    pub fn set_size(&self, size: u64) -> Result<(), FileError> {
        self.ensure_writable()?;
        self.file.set_len(size).map_err(native::map_io)
    }

    /// A read-only handle has nothing of its own to flush, and a native sync may reopen the file
    /// for writing.
    pub fn sync_data(&self) -> Result<(), FileError> {
        if self.access.is_read_only() {
            return Ok(());
        }
        native::sync_data(&self.file)
    }

    pub fn sync_directory(&self) -> Result<(), FileError> {
        if self.access.is_read_only() {
            return Ok(());
        }
        self.file.sync_all().map_err(native::map_io)
    }

    pub fn directory_reader(&self) -> Result<DirectoryReader, FileError> {
        native::directory_reader(&self.file)
    }
}

fn ensure_regular_file(kind: Kind) -> Result<(), FileError> {
    match kind {
        Kind::RegularFile => Ok(()),
        Kind::Directory => Err(FileError::IsDirectory),
        Kind::SymbolicLink => Err(FileError::Loop),
        Kind::BlockDevice | Kind::CharacterDevice | Kind::Fifo | Kind::Socket | Kind::Other => {
            Err(FileError::Unsupported)
        }
    }
}

fn transfer_length(offset: u64, length: u64) -> Result<usize, FileError> {
    if offset.checked_add(length).is_none() {
        return Err(FileError::Overflow);
    }
    usize::try_from(length)
        .ok()
        .filter(|&length| length <= MAX_COMPONENT_HOSTCALL_BYTES)
        .ok_or(FileError::MessageSize)
}

#[cfg(all(kani, unix))]
mod proofs;

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "linux", windows))]
    fn writable_root(path: &Path) -> ShareHandle {
        ShareHandle::share_root(
            open_share_root(path).expect("open root"),
            AccessMode::ReadWrite,
        )
    }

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

    #[cfg(target_os = "linux")]
    #[test]
    fn share_root_and_metadata_handles_reject_symlinks_and_retain_inodes() {
        use std::assert_matches;
        use std::io::{Read as _, Write as _};
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let root = tempfile::tempdir().expect("root");
        let root_path = root.path().canonicalize().expect("canonical root");
        let original = root_path.join("original");
        std::fs::write(&original, b"original").expect("write original");
        std::fs::set_permissions(&original, std::fs::Permissions::from_mode(0o000))
            .expect("remove permissions");
        let directory = writable_root(&root_path);
        let mut metadata = directory
            .open_metadata_at("original")
            .expect("open metadata");
        assert_eq!(metadata.file.metadata().expect("metadata").len(), 8);
        assert!(metadata.file.read(&mut [0; 1]).is_err());
        let moved = root_path.join("moved");
        std::fs::rename(&original, &moved).expect("rename original");
        std::fs::write(&original, b"replacement").expect("replace original");
        metadata.set_mode(0o600).expect("set mode");
        assert!(metadata.file.read(&mut [0; 1]).is_err());
        assert!(metadata.file.write(b"changed").is_err());
        assert_eq!(std::fs::read(&moved).expect("read moved"), b"original");
        assert_eq!(
            std::fs::read(&original).expect("read replacement"),
            b"replacement"
        );
        for name in ["../original", "original/child", "original\0"] {
            assert_matches!(directory.open_metadata_at(name), Err(FileError::Invalid));
        }
        symlink(&original, root_path.join("link")).expect("symlink");
        let link = directory
            .open_metadata_at("link")
            .expect("open link itself");
        assert_eq!(link.stat().expect("stat link").kind, Kind::SymbolicLink);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn metadata_only_directory_times_and_link_targets_are_validated() {
        let root = tempfile::tempdir().expect("root");
        let base = root.path().canonicalize().expect("canonical root");
        std::fs::create_dir(base.join("dir")).expect("directory");
        let directory = writable_root(&base);
        let metadata = directory
            .open_metadata_at("dir")
            .expect("open metadata-only directory");
        let time = Time {
            seconds: 1_700_000_000,
            nanoseconds: 0,
        };
        metadata
            .set_times(Some(time), Some(time))
            .expect("set metadata times");
        let stat = metadata.stat().expect("stat metadata directory");
        assert_eq!(stat.accessed.expect("atime").seconds, time.seconds);
        assert_eq!(stat.modified.expect("mtime").seconds, time.seconds);

        std::os::unix::fs::symlink("\\absolute", base.join("link")).expect("host symlink");
        assert_eq!(
            directory.readlink_at(&directory, "link"),
            Err(FileError::NotPermitted)
        );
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

    #[test]
    fn granted_root_rejects_a_different_directory_identity() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let share = base.join("share");
        std::fs::create_dir_all(&share).unwrap();
        let pinned = open_share_root(&share).unwrap();
        let identity = file_identity(&pinned).unwrap();
        assert!(open_granted_share_root(&share, identity).is_ok());

        let other = base.join("other");
        std::fs::create_dir(&other).unwrap();
        assert!(open_granted_share_root(&other, identity).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn open_handles_retain_the_opened_file() {
        let root = tempfile::tempdir().expect("root");
        let root_path = root.path().canonicalize().expect("canonical root");
        let original = root_path.join("original");
        std::fs::write(&original, b"original").expect("write original");
        let directory = writable_root(&root_path);
        let file = directory
            .open_at("original", Access::ReadWrite)
            .expect("open file")
            .0;
        let moved = root_path.join("moved");
        std::fs::rename(&original, &moved).expect("rename original");
        std::fs::write(&original, b"replacement").expect("replace original");
        file.set_mode(0o444).expect("set readonly");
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
        assert_eq!(file.file.metadata().expect("retained metadata").len(), 8);
        file.set_mode(0o644).expect("clear readonly");
    }
}
