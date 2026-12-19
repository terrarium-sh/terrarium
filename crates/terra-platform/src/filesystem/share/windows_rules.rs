//! The Windows share natives' decisions that need no system call, compiled on every target so
//! Kani can prove them; `windows.rs` only runs them against NT.

use std::ffi::OsString;
use std::io::{self, Read};
use std::num::TryFromIntError;
use std::time::{Duration, SystemTime};

use super::{
    Access, Disposition, FileError, FileId, Kind, LeafRules, MAX_TARGET_BYTES, Time,
    validate_leaf_for, validate_target,
};
use crate::filesystem::AccessMode;

#[cfg(kani)]
mod proofs;

// Windows constants, copied so this module builds off Windows;
// `constants_match_windows_sys` pins each against the SDK.
const FILE_OPEN: u32 = 1;
const FILE_CREATE: u32 = 2;
const FILE_DIRECTORY_FILE: u32 = 0x1;
const FILE_NON_DIRECTORY_FILE: u32 = 0x40;
const FILE_OPEN_REPARSE_POINT: u32 = 0x20_0000;
const FILE_OPEN_FOR_BACKUP_INTENT: u32 = 0x4000;

const FILE_LIST_DIRECTORY: u32 = 0x1;
const FILE_READ_DATA: u32 = 0x1;
const FILE_WRITE_DATA: u32 = 0x2;
const FILE_TRAVERSE: u32 = 0x20;
pub(super) const FILE_READ_ATTRIBUTES: u32 = 0x80;
pub(super) const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
const DELETE: u32 = 0x1_0000;

const FILE_SHARE_READ: u32 = 0x1;
const FILE_SHARE_WRITE: u32 = 0x2;
const FILE_SHARE_DELETE: u32 = 0x4;
const SHARE_READ_WRITE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE;
pub(super) const SHARE_READ_WRITE_DELETE: u32 = SHARE_READ_WRITE | FILE_SHARE_DELETE;

const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_DEVICE: u32 = 0x40;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

const IO_REPARSE_TAG_LX_SYMLINK: u32 = 0xA000_001D;
const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;

const STATUS_OBJECT_NAME_COLLISION: i32 = 0xC000_0035_u32.cast_signed();
const STATUS_FILE_IS_A_DIRECTORY: i32 = 0xC000_00BA_u32.cast_signed();

/// `IsReparseTagNameSurrogate`: the tag redirects the name (symlink, junction, WSL link) rather
/// than virtualising the content (cloud placeholders, dedup, WOF).
const REPARSE_TAG_NAME_SURROGATE: u32 = 0x2000_0000;
/// The version WSL writes ahead of the UTF-8 target in an `IO_REPARSE_TAG_LX_SYMLINK` buffer.
const WSL_SYMLINK_VERSION: u32 = 2;
/// `ReparseTag`, `ReparseDataLength` and `Reserved` precede the reparse data.
const REPARSE_HEADER_BYTES: usize = 8;
const WINDOWS_TO_UNIX_EPOCH_SECONDS: i64 = 11_644_473_600;

/// One child of a directory handle: a validated leaf name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RelativeName<'a>(&'a str);

impl<'a> RelativeName<'a> {
    pub(super) fn validated(name: &'a str) -> Result<Self, FileError> {
        validate_leaf_for(name, LeafRules::Windows)?;
        Ok(Self(name))
    }

    pub(super) const fn as_str(self) -> &'a str {
        self.0
    }
}

/// Everything `NtCreateFile` is told about a child except the handle and name, built only by the
/// constructors below; see `child_opens_never_follow_links`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct NtOpen {
    access: u32,
    share_mode: u32,
    disposition: u32,
    options: u32,
}

/// Whether an open makes a new file or takes an existing one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Opening {
    CreateNew,
    OpenExisting,
}

impl NtOpen {
    pub(super) const fn access(self) -> u32 {
        self.access
    }

    pub(super) const fn share_mode(self) -> u32 {
        self.share_mode
    }

    pub(super) const fn disposition(self) -> u32 {
        self.disposition
    }

    pub(super) const fn options(self) -> u32 {
        self.options
    }

    /// Opens the entry itself, never what it points to.
    const fn no_follow(access: u32, share_mode: u32) -> Self {
        Self {
            access,
            share_mode,
            disposition: FILE_OPEN,
            options: FILE_OPEN_REPARSE_POINT | FILE_OPEN_FOR_BACKUP_INTENT,
        }
    }

    /// Reopens the directory without delete sharing so it cannot be swapped for a junction;
    /// traverse access keeps Windows share-mode checks active.
    pub(super) const fn pin_directory() -> Self {
        Self {
            access: FILE_TRAVERSE | FILE_READ_ATTRIBUTES,
            share_mode: SHARE_READ_WRITE,
            disposition: FILE_OPEN,
            options: FILE_DIRECTORY_FILE,
        }
    }

    pub(super) const fn read_attributes() -> Self {
        Self::no_follow(FILE_READ_ATTRIBUTES, SHARE_READ_WRITE_DELETE)
    }

    pub(super) const fn write_attributes() -> Self {
        Self::no_follow(
            FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES,
            SHARE_READ_WRITE_DELETE,
        )
    }

    pub(super) const fn directory_metadata() -> Self {
        Self::no_follow(FILE_READ_ATTRIBUTES | FILE_TRAVERSE, SHARE_READ_WRITE)
    }

    pub(super) const fn directory_listing() -> Self {
        Self {
            access: FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES,
            share_mode: SHARE_READ_WRITE,
            disposition: FILE_OPEN,
            options: FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT,
        }
    }

    pub(super) const fn new_directory() -> Self {
        Self {
            access: FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES,
            share_mode: SHARE_READ_WRITE_DELETE,
            disposition: FILE_CREATE,
            options: FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT,
        }
    }

    /// A regular file with the data access `access` asks for and nothing more.
    pub(super) const fn file(access: Access, opening: Opening) -> Self {
        let mut desired = FILE_READ_ATTRIBUTES;
        if access.reads() {
            desired |= FILE_READ_DATA;
        }
        if access.writes() {
            desired |= FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES;
        }
        Self {
            access: desired,
            share_mode: SHARE_READ_WRITE_DELETE,
            disposition: match opening {
                Opening::CreateNew => FILE_CREATE,
                Opening::OpenExisting => FILE_OPEN,
            },
            options: FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT,
        }
    }

    /// A new entry that becomes a WSL symlink; `DELETE` lets a failed link be removed again.
    pub(super) const fn new_symlink() -> Self {
        Self {
            access: FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES | DELETE,
            share_mode: SHARE_READ_WRITE_DELETE,
            disposition: FILE_CREATE,
            options: FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT,
        }
    }
}

/// What `create_open_at` tries for a [`Disposition`]: `first`, then `after_collision` if `first`
/// made a new file and the name was taken. `None` there means the collision is the answer.
pub(super) struct OpenPlan {
    pub(super) first: Opening,
    pub(super) after_collision: Option<Opening>,
}

pub(super) const fn open_plan(disposition: Disposition) -> OpenPlan {
    match disposition {
        Disposition::Exclusive => OpenPlan {
            first: Opening::CreateNew,
            after_collision: None,
        },
        Disposition::Create => OpenPlan {
            first: Opening::CreateNew,
            after_collision: Some(Opening::OpenExisting),
        },
        Disposition::Open => OpenPlan {
            first: Opening::OpenExisting,
            after_collision: None,
        },
    }
}

pub(super) const fn is_create_collision(status: i32) -> bool {
    matches!(
        status,
        STATUS_OBJECT_NAME_COLLISION | STATUS_FILE_IS_A_DIRECTORY
    )
}

/// `STATUS_FILE_IS_A_DIRECTORY` reports `FileError::IsDirectory` on file opens.
pub(super) const fn is_directory_where_file_expected(status: i32) -> bool {
    status == STATUS_FILE_IS_A_DIRECTORY
}

const fn is_separator(character: char) -> bool {
    matches!(character, '/' | '\\')
}

/// Walks `path`'s validated directory names from `start` through `open_directory`, which must
/// refuse links, and returns the last directory with the validated leaf; the leaf is not touched.
pub(super) fn walk_to_parent<'a, D>(
    start: D,
    path: &'a str,
    mut open_directory: impl FnMut(&D, RelativeName<'a>) -> Result<D, FileError>,
) -> Result<(D, RelativeName<'a>), FileError> {
    let (parents, leaf) = path
        .rsplit_once(is_separator)
        .map_or((None, path), |(parents, leaf)| (Some(parents), leaf));
    let leaf = RelativeName::validated(leaf)?;
    let mut parent = start;
    for name in parents
        .into_iter()
        .flat_map(|parents| parents.split(is_separator))
    {
        parent = open_directory(&parent, RelativeName::validated(name)?)?;
    }
    Ok((parent, leaf))
}

/// Walks like [`walk_to_parent`] and refuses the first directory `open_directory` opens whose
/// identity is a read-only grant: the launcher's own token could create a link beneath it,
/// though the VM may not write there.
pub(super) fn walk_to_writable_parent<'a, D>(
    start: D,
    path: &'a str,
    is_read_only_grant: impl Fn(&FileId) -> bool,
    mut open_directory: impl FnMut(&D, RelativeName<'a>) -> Result<(D, FileId), FileError>,
) -> Result<(D, RelativeName<'a>), FileError> {
    walk_to_parent(start, path, |directory, name| {
        let (opened, identity) = open_directory(directory, name)?;
        if is_read_only_grant(&identity) {
            return Err(FileError::ReadOnly);
        }
        Ok(opened)
    })
}

pub(super) fn append_leaf(directory_path: OsString, leaf: RelativeName<'_>) -> OsString {
    let mut path = directory_path;
    if !matches!(path.as_encoded_bytes().last(), None | Some(b'\\' | b'/')) {
        path.push("\\");
    }
    path.push(leaf.as_str());
    path
}

pub(super) fn components_match_ignoring_ascii_case<'a>(
    left: impl Iterator<Item = &'a [u8]> + Clone,
    right: impl Iterator<Item = &'a [u8]> + Clone,
) -> bool {
    left.clone().count() == right.clone().count()
        && left
            .zip(right)
            .all(|(left, right)| left.eq_ignore_ascii_case(right))
}

/// The share root `request` may use: the first matching grant, allowing writes only when no
/// matching grant is read-only.
fn granted_root<'a, Identity: PartialEq, Root>(
    roots: &'a [(Identity, Root)],
    requested: &Identity,
    required: AccessMode,
    access: impl Fn(&Root) -> AccessMode,
) -> Option<&'a Root> {
    let mut matched = roots
        .iter()
        .filter(|(identity, _)| identity == requested)
        .map(|(_, root)| root);
    let first = matched.next()?;
    if required.is_read_only()
        || (!access(first).is_read_only() && matched.all(|root| !access(root).is_read_only()))
    {
        Some(first)
    } else {
        None
    }
}

const SYMLINK_CREATE: u8 = 1;
const SYMLINK_READ: u8 = 2;

/// One symlink request from the VM to the launcher, naming a share by identity and a path
/// beneath it; anything else ends the channel.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum SymlinkRequest {
    Create {
        root: FileId,
        path: String,
        target: String,
    },
    Read {
        root: FileId,
        path: String,
    },
}

impl SymlinkRequest {
    pub(super) fn encode(&self) -> io::Result<Vec<u8>> {
        let (kind, root, path, target) = match self {
            Self::Create { root, path, target } => (SYMLINK_CREATE, root, path, Some(target)),
            Self::Read { root, path } => (SYMLINK_READ, root, path, None),
        };
        let mut bytes = vec![kind];
        for part in [root.volume, root.high, root.low] {
            bytes.extend(part.to_le_bytes());
        }
        write_text(&mut bytes, path)?;
        if let Some(target) = target {
            write_text(&mut bytes, target)?;
        }
        Ok(bytes)
    }

    /// Reads one request; `Ok(None)` is the VM closing the channel.
    pub(super) fn read(channel: &mut impl Read) -> io::Result<Option<Self>> {
        let mut kind = [0];
        match channel.read_exact(&mut kind) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(error) => return Err(error),
        }
        let mut part = || {
            let mut bytes = [0; 8];
            channel
                .read_exact(&mut bytes)
                .map(|()| u64::from_le_bytes(bytes))
        };
        let root = FileId {
            volume: part()?,
            high: part()?,
            low: part()?,
        };
        let path = read_text(channel)?;
        match kind[0] {
            SYMLINK_CREATE => Ok(Some(Self::Create {
                root,
                path,
                target: read_text(channel)?,
            })),
            SYMLINK_READ => Ok(Some(Self::Read { root, path })),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }
}

pub(super) fn write_text(bytes: &mut Vec<u8>, text: &str) -> io::Result<()> {
    let length =
        u16::try_from(text.len()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    bytes.extend(length.to_le_bytes());
    bytes.extend(text.as_bytes());
    Ok(())
}

pub(super) fn read_text(channel: &mut impl Read) -> io::Result<String> {
    let mut length = [0; 2];
    channel.read_exact(&mut length)?;
    let mut text = vec![0; usize::from(u16::from_le_bytes(length))];
    channel.read_exact(&mut text)?;
    String::from_utf8(text).map_err(|_| io::ErrorKind::InvalidData.into())
}

/// A share root the launcher creates and reads guest symlinks beneath.
pub(super) trait SymlinkRoot {
    fn access(&self) -> AccessMode;
    /// `is_read_only_grant` says which identities are read-only shares; the walk to `path`'s
    /// parent must not enter one.
    fn create_symlink(
        &self,
        path: &str,
        target: &str,
        is_read_only_grant: &dyn Fn(&FileId) -> bool,
    ) -> io::Result<()>;
    /// `Ok(None)` means the entry is not a symlink the launcher created.
    fn read_symlink(&self, path: &str) -> io::Result<Option<String>>;
}

/// Why the launcher refused a symlink request.
#[derive(Debug)]
pub(super) enum SymlinkRefusal {
    NotGranted,
    NotASymlink,
    TargetRefused,
    InvalidTarget,
    Io(io::Error),
}

fn target_refusal(error: FileError) -> SymlinkRefusal {
    if error == FileError::NotPermitted {
        SymlinkRefusal::TargetRefused
    } else {
        SymlinkRefusal::InvalidTarget
    }
}

/// Answers `request` beneath the roots the launcher holds: creation only beneath a writable root,
/// and both creation and reads only with a target `validate_target` accepts, even from a VM that
/// skips its checks.
pub(super) fn answer_symlink_request<Root: SymlinkRoot>(
    roots: &[(FileId, Root)],
    request: &SymlinkRequest,
) -> Result<Option<String>, SymlinkRefusal> {
    match request {
        SymlinkRequest::Create { root, path, target } => {
            let share = granted_root(roots, root, AccessMode::ReadWrite, Root::access)
                .ok_or(SymlinkRefusal::NotGranted)?;
            validate_target(target).map_err(target_refusal)?;
            let is_read_only_grant = |identity: &FileId| {
                roots
                    .iter()
                    .any(|(grant, root)| grant == identity && root.access().is_read_only())
            };
            share
                .create_symlink(path, target, &is_read_only_grant)
                .map_err(SymlinkRefusal::Io)?;
            Ok(None)
        }
        SymlinkRequest::Read { root, path } => {
            let share = granted_root(roots, root, AccessMode::ReadOnly, Root::access)
                .ok_or(SymlinkRefusal::NotGranted)?;
            let target = share
                .read_symlink(path)
                .map_err(SymlinkRefusal::Io)?
                .ok_or(SymlinkRefusal::NotASymlink)?;
            validate_target(&target).map_err(|_| SymlinkRefusal::TargetRefused)?;
            Ok(Some(target))
        }
    }
}

pub(super) const fn is_reparse_point(attributes: u32) -> bool {
    attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

pub(super) const fn is_name_surrogate(attributes: u32, reparse_tag: u32) -> bool {
    is_reparse_point(attributes) && reparse_tag & REPARSE_TAG_NAME_SURROGATE != 0
}

pub(super) const fn is_wsl_symlink(attributes: u32, reparse_tag: u32) -> bool {
    is_reparse_point(attributes) && reparse_tag == IO_REPARSE_TAG_LX_SYMLINK
}

pub(super) const fn classify_kind(attributes: u32, reparse_tag: u32, is_directory: bool) -> Kind {
    if is_name_surrogate(attributes, reparse_tag) {
        Kind::SymbolicLink
    } else if is_directory {
        Kind::Directory
    } else if attributes & FILE_ATTRIBUTE_DEVICE != 0 {
        Kind::Other
    } else {
        Kind::RegularFile
    }
}

/// The kind of a find-data entry; `is_symlink` is std's verdict, which sees name surrogates.
pub(super) const fn kind_of_find_data(attributes: u32, is_symlink: bool) -> Kind {
    if is_symlink {
        Kind::SymbolicLink
    } else {
        classify_kind(attributes, 0, attributes & FILE_ATTRIBUTE_DIRECTORY != 0)
    }
}

/// The error for a metadata handle that is not a directory.
pub(super) const fn not_a_directory_error(attributes: u32) -> FileError {
    if attributes & FILE_ATTRIBUTE_DEVICE != 0 {
        FileError::Unsupported
    } else {
        FileError::NotDirectory
    }
}

pub(super) const fn mode_of(kind: Kind, attributes: u32) -> Option<u32> {
    Some(match kind {
        Kind::Directory => 0o040_755,
        Kind::RegularFile => {
            if attributes & FILE_ATTRIBUTE_READONLY != 0 {
                0o100_555
            } else {
                0o100_755
            }
        }
        Kind::SymbolicLink => 0o120_777,
        Kind::BlockDevice => 0o060_755,
        Kind::CharacterDevice => 0o020_755,
        Kind::Fifo => 0o010_755,
        Kind::Socket => 0o140_755,
        Kind::Other => return None,
    })
}

/// The read-only attribute a guest `chmod` sets; `Ok(None)` changes nothing. Only regular files
/// carry a mode Windows can store, and a directory accepts only the mode it already reports.
pub(super) const fn readonly_after_chmod(kind: Kind, mode: u32) -> Result<Option<bool>, FileError> {
    match kind {
        Kind::Directory => {
            if mode & 0o777 == 0o755 {
                Ok(None)
            } else {
                Err(FileError::Unsupported)
            }
        }
        Kind::RegularFile => Ok(Some(mode & 0o222 == 0)),
        Kind::SymbolicLink
        | Kind::BlockDevice
        | Kind::CharacterDevice
        | Kind::Fifo
        | Kind::Socket
        | Kind::Other => Err(FileError::Access),
    }
}

pub(super) fn time_from_filetime(ticks: i64) -> Time {
    let nanoseconds = ticks.rem_euclid(10_000_000) * 100;
    Time {
        seconds: ticks.div_euclid(10_000_000) - WINDOWS_TO_UNIX_EPOCH_SECONDS,
        nanoseconds: u32::try_from(nanoseconds).unwrap_or(0),
    }
}

pub(super) fn system_time_from_time(time: Time) -> Result<SystemTime, FileError> {
    if time.nanoseconds >= 1_000_000_000 {
        return Err(FileError::Invalid);
    }
    let seconds = Duration::from_secs(time.seconds.unsigned_abs());
    let whole_seconds = if time.seconds >= 0 {
        SystemTime::UNIX_EPOCH.checked_add(seconds)
    } else {
        SystemTime::UNIX_EPOCH.checked_sub(seconds)
    };
    whole_seconds
        .and_then(|moment| moment.checked_add(Duration::from_nanos(time.nanoseconds.into())))
        .ok_or(FileError::Invalid)
}

/// The `FSCTL_SET_REPARSE_POINT` buffer for a WSL symlink to `target`.
pub(super) fn wsl_symlink_buffer(target: &str) -> Result<Vec<u8>, TryFromIntError> {
    let data_length = u16::try_from(4 + target.len())?;
    let mut buffer = Vec::with_capacity(REPARSE_HEADER_BYTES + usize::from(data_length));
    buffer.extend(IO_REPARSE_TAG_LX_SYMLINK.to_le_bytes());
    buffer.extend(data_length.to_le_bytes());
    buffer.extend(0_u16.to_le_bytes());
    buffer.extend(WSL_SYMLINK_VERSION.to_le_bytes());
    buffer.extend(target.as_bytes());
    Ok(buffer)
}

fn parse_wsl_symlink_data(data: &[u8]) -> Result<String, FileError> {
    let (version, target) = data.split_first_chunk::<4>().ok_or(FileError::Invalid)?;
    if u32::from_le_bytes(*version) != WSL_SYMLINK_VERSION
        || target.is_empty()
        || target.len() > MAX_TARGET_BYTES
    {
        return Err(FileError::Invalid);
    }
    String::from_utf8(target.to_vec()).map_err(|_| FileError::Invalid)
}

/// The UTF-16 bytes a symlink or junction buffer's header points at, inside `data`.
fn reparse_path_bytes(data: &[u8], header_length: usize) -> Result<&[u8], FileError> {
    let header = data.get(..header_length).ok_or(FileError::Invalid)?;
    let offset = usize::from(u16::from_le_bytes([header[0], header[1]]));
    let length = usize::from(u16::from_le_bytes([header[2], header[3]]));
    if offset % 2 != 0 || length % 2 != 0 {
        return Err(FileError::Invalid);
    }
    let start = header_length
        .checked_add(offset)
        .ok_or(FileError::Invalid)?;
    let end = start.checked_add(length).ok_or(FileError::Invalid)?;
    data.get(start..end).ok_or(FileError::Invalid)
}

fn parse_reparse_path(data: &[u8], header_length: usize) -> Result<String, FileError> {
    let units = reparse_path_bytes(data, header_length)?
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect::<Vec<_>>();
    String::from_utf16(&units).map_err(|_| FileError::Invalid)
}

/// The reparse tags whose targets a guest may read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkTag {
    WslSymlink,
    Symlink,
    MountPoint,
}

const fn link_tag(reparse_tag: u32) -> Option<LinkTag> {
    match reparse_tag {
        IO_REPARSE_TAG_LX_SYMLINK => Some(LinkTag::WslSymlink),
        IO_REPARSE_TAG_SYMLINK => Some(LinkTag::Symlink),
        IO_REPARSE_TAG_MOUNT_POINT => Some(LinkTag::MountPoint),
        _ => None,
    }
}

/// The tag and the data a reparse buffer's header claims, which must lie inside the buffer.
fn reparse_data(buffer: &[u8]) -> Result<(u32, &[u8]), FileError> {
    let header = buffer
        .get(..REPARSE_HEADER_BYTES)
        .ok_or(FileError::Invalid)?;
    let tag = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let data_length = usize::from(u16::from_le_bytes([header[4], header[5]]));
    let end = REPARSE_HEADER_BYTES
        .checked_add(data_length)
        .ok_or(FileError::Invalid)?;
    let data = buffer
        .get(REPARSE_HEADER_BYTES..end)
        .ok_or(FileError::Invalid)?;
    Ok((tag, data))
}

/// The target a `FSCTL_GET_REPARSE_POINT` buffer holds; not yet checked by [`validate_target`].
pub(super) fn parse_reparse_target(buffer: &[u8]) -> Result<String, FileError> {
    let (tag, data) = reparse_data(buffer)?;
    match link_tag(tag).ok_or(FileError::Invalid)? {
        LinkTag::WslSymlink => parse_wsl_symlink_data(data),
        LinkTag::Symlink => parse_reparse_path(data, 12),
        LinkTag::MountPoint => parse_reparse_path(data, 8),
    }
}

pub(super) fn readlink_target(buffer: &[u8]) -> Result<String, FileError> {
    let target = parse_reparse_target(buffer)?;
    validate_target(&target)?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The launcher's symlink requests are a gate in `scripts/checks/boundary-gates.json`, keyed by
    /// the request type's name, and the record names no other symlink broker gate.
    #[test]
    fn symlink_requests_are_a_recorded_boundary_gate() {
        let request = std::any::type_name::<SymlinkRequest>().rsplit("::").next();
        let record: serde_json::Map<String, serde_json::Value> = serde_json::from_str(
            include_str!("../../../../../scripts/checks/boundary-gates.json"),
        )
        .unwrap();
        let recorded: Vec<_> = record
            .keys()
            .filter_map(|key| key.strip_prefix("message:symlink-broker/"))
            .collect();
        assert_eq!(recorded, request.into_iter().collect::<Vec<_>>());
    }

    /// A request re-reads from its own encoding as exactly itself, every strict prefix of it is
    /// refused (an empty one is the VM closing), and an unknown kind is refused.
    #[test]
    fn requests_round_trip_and_every_truncation_is_refused() {
        let root = FileId {
            volume: 7,
            high: 3,
            low: u64::MAX,
        };
        for request in [
            SymlinkRequest::Create {
                root,
                path: "nested/link".into(),
                target: "../base".into(),
            },
            SymlinkRequest::Read {
                root,
                path: "nested/link".into(),
            },
        ] {
            let bytes = request.encode().unwrap();
            assert_eq!(
                SymlinkRequest::read(&mut bytes.as_slice()).unwrap(),
                Some(request)
            );
            for cut in 1..bytes.len() {
                assert!(SymlinkRequest::read(&mut &bytes[..cut]).is_err(), "{cut}");
            }
        }
        assert_eq!(SymlinkRequest::read(&mut [].as_slice()).unwrap(), None);
        assert!(SymlinkRequest::read(&mut [9_u8; 32].as_slice()).is_err());
    }

    /// Seconds floor towards 1601 for ticks before the Unix epoch, and each tick is 100 ns.
    #[test]
    fn filetime_seconds_are_floored() {
        let epoch_ticks = WINDOWS_TO_UNIX_EPOCH_SECONDS * 10_000_000;
        for (ticks, seconds, nanoseconds) in [
            (epoch_ticks, 0, 0),
            (epoch_ticks + 1, 0, 100),
            (epoch_ticks - 1, -1, 999_999_900),
            (epoch_ticks + 15_000_000, 1, 500_000_000),
            (0, -WINDOWS_TO_UNIX_EPOCH_SECONDS, 0),
            (-1, -WINDOWS_TO_UNIX_EPOCH_SECONDS - 1, 999_999_900),
        ] {
            assert_eq!(
                time_from_filetime(ticks),
                Time {
                    seconds,
                    nanoseconds
                },
                "{ticks}"
            );
        }
    }

    /// When the same directory identity is granted both read-write and read-only, the read-only
    /// grant wins: symlink creation is refused while reading still succeeds.
    #[test]
    fn duplicate_read_only_grant_refuses_symlink_creation() {
        struct StubRoot(AccessMode);

        impl SymlinkRoot for StubRoot {
            fn access(&self) -> AccessMode {
                self.0
            }

            fn create_symlink(
                &self,
                _: &str,
                _: &str,
                _: &dyn Fn(&FileId) -> bool,
            ) -> io::Result<()> {
                Ok(())
            }

            fn read_symlink(&self, _path: &str) -> io::Result<Option<String>> {
                Ok(Some("target".into()))
            }
        }

        let root = FileId {
            volume: 1,
            high: 2,
            low: 3,
        };
        let roots = [
            (root, StubRoot(AccessMode::ReadWrite)),
            (root, StubRoot(AccessMode::ReadOnly)),
        ];
        assert!(matches!(
            answer_symlink_request(
                &roots,
                &SymlinkRequest::Create {
                    root,
                    path: "link".into(),
                    target: "target".into(),
                },
            ),
            Err(SymlinkRefusal::NotGranted)
        ));
        assert!(matches!(
            answer_symlink_request(
                &roots,
                &SymlinkRequest::Read {
                    root,
                    path: "link".into(),
                },
            ),
            Ok(Some(target)) if target == "target"
        ));
    }

    /// The copied values are the SDK's.
    #[cfg(windows)]
    #[test]
    fn constants_match_windows_sys() {
        use windows_sys::Wdk::Storage::FileSystem as nt;
        use windows_sys::Win32::Foundation as foundation;
        use windows_sys::Win32::Storage::FileSystem as fs;
        use windows_sys::Win32::System::SystemServices as services;

        assert_eq!(FILE_OPEN, nt::FILE_OPEN);
        assert_eq!(FILE_CREATE, nt::FILE_CREATE);
        assert_eq!(FILE_DIRECTORY_FILE, nt::FILE_DIRECTORY_FILE);
        assert_eq!(FILE_NON_DIRECTORY_FILE, nt::FILE_NON_DIRECTORY_FILE);
        assert_eq!(FILE_OPEN_REPARSE_POINT, nt::FILE_OPEN_REPARSE_POINT);
        assert_eq!(FILE_OPEN_FOR_BACKUP_INTENT, nt::FILE_OPEN_FOR_BACKUP_INTENT);
        assert_eq!(FILE_LIST_DIRECTORY, fs::FILE_LIST_DIRECTORY);
        assert_eq!(FILE_READ_DATA, fs::FILE_READ_DATA);
        assert_eq!(FILE_WRITE_DATA, fs::FILE_WRITE_DATA);
        assert_eq!(FILE_TRAVERSE, fs::FILE_TRAVERSE);
        assert_eq!(FILE_READ_ATTRIBUTES, fs::FILE_READ_ATTRIBUTES);
        assert_eq!(FILE_WRITE_ATTRIBUTES, fs::FILE_WRITE_ATTRIBUTES);
        assert_eq!(DELETE, fs::DELETE);
        assert_eq!(FILE_SHARE_READ, fs::FILE_SHARE_READ);
        assert_eq!(FILE_SHARE_WRITE, fs::FILE_SHARE_WRITE);
        assert_eq!(FILE_SHARE_DELETE, fs::FILE_SHARE_DELETE);
        assert_eq!(FILE_ATTRIBUTE_READONLY, fs::FILE_ATTRIBUTE_READONLY);
        assert_eq!(FILE_ATTRIBUTE_DIRECTORY, fs::FILE_ATTRIBUTE_DIRECTORY);
        assert_eq!(FILE_ATTRIBUTE_DEVICE, fs::FILE_ATTRIBUTE_DEVICE);
        assert_eq!(
            FILE_ATTRIBUTE_REPARSE_POINT,
            fs::FILE_ATTRIBUTE_REPARSE_POINT
        );
        assert_eq!(
            IO_REPARSE_TAG_LX_SYMLINK,
            nt::IO_REPARSE_TAG_LX_SYMLINK.cast_unsigned()
        );
        assert_eq!(IO_REPARSE_TAG_SYMLINK, services::IO_REPARSE_TAG_SYMLINK);
        assert_eq!(
            IO_REPARSE_TAG_MOUNT_POINT,
            services::IO_REPARSE_TAG_MOUNT_POINT
        );
        assert_eq!(
            STATUS_OBJECT_NAME_COLLISION,
            foundation::STATUS_OBJECT_NAME_COLLISION
        );
        assert_eq!(
            STATUS_FILE_IS_A_DIRECTORY,
            foundation::STATUS_FILE_IS_A_DIRECTORY
        );
    }
}
