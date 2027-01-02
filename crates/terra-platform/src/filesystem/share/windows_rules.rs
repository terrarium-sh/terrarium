//! The Windows share natives' decisions that need no system call, compiled on every target so
//! Kani can prove them; `windows.rs` only runs them against NT.

use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::time::{Duration, SystemTime};

use super::{
    Access, Disposition, EntryType, FileError, Kind, LeafRules, Time, validate_leaf_for,
    validate_path_for, validate_target,
};
use terra_limits::MAX_LINK_TARGET_BYTES;
use terra_limits::errno::{EACCES, EINVAL, EISDIR, ENOTDIR, EOPNOTSUPP};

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
const OBJ_DONT_REPARSE: u32 = 0x1000;
const OBJ_CASE_INSENSITIVE: u32 = 0x40;

const FILE_LIST_DIRECTORY: u32 = 0x1;
const FILE_ADD_FILE: u32 = 0x2;
const FILE_READ_DATA: u32 = 0x1;
const FILE_WRITE_DATA: u32 = 0x2;
const FILE_TRAVERSE: u32 = 0x20;
const FILE_READ_ATTRIBUTES: u32 = 0x80;
const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
const DELETE: u32 = 0x1_0000;
const GENERIC_READ: u32 = 0x8000_0000;

const FILE_SHARE_READ: u32 = 0x1;
const FILE_SHARE_WRITE: u32 = 0x2;
const FILE_SHARE_DELETE: u32 = 0x4;
const SHARE_READ_WRITE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE;
const SHARE_READ_WRITE_DELETE: u32 = SHARE_READ_WRITE | FILE_SHARE_DELETE;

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
const _: () = assert!(MAX_LINK_TARGET_BYTES <= u16::MAX as usize);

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

/// Validated leaf names joined by `\`, the form NT walks beneath a directory handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RelativePath(String);

impl RelativePath {
    /// Takes leaf names joined by `/`.
    pub(super) fn validated(path: &str) -> Result<Self, FileError> {
        validate_path_for(path, LeafRules::Windows)?;
        // `str::replace` searches with `memchr`, whose loops Kani cannot bound here.
        let to_separator = |character| if character == '/' { '\\' } else { character };
        Ok(Self(path.chars().map(to_separator).collect()))
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

/// A name for `NtCreateFile` to resolve beneath a handle.
#[derive(Debug, Clone, Copy)]
pub(super) enum ObjectName<'a> {
    Leaf(RelativeName<'a>),
    Path(&'a RelativePath),
    /// The path of a share root below its volume, which the host's user gives.
    ShareRoot(&'a OsStr),
}

impl<'a> ObjectName<'a> {
    pub(super) fn as_os_str(self) -> &'a OsStr {
        match self {
            Self::Leaf(name) => OsStr::new(name.as_str()),
            Self::Path(path) => OsStr::new(path.as_str()),
            Self::ShareRoot(path) => path,
        }
    }
}

/// `FILE_OPEN_REPARSE_POINT` covers only the last name, so the kernel must refuse a reparse point
/// before it. A reopen names nothing, and [`NtOpen::pin_directory`] lacks that flag.
pub(super) const fn object_attributes(name: Option<ObjectName<'_>>) -> u32 {
    match name {
        Some(ObjectName::Leaf(_) | ObjectName::Path(_)) => OBJ_DONT_REPARSE,
        Some(ObjectName::ShareRoot(_)) => OBJ_DONT_REPARSE | OBJ_CASE_INSENSITIVE,
        None => 0,
    }
}

/// Everything `NtCreateFile` is told about a child except the handle and name, built only by the
/// constructors below.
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

    const fn open(access: u32, options: u32) -> Self {
        Self {
            access,
            share_mode: SHARE_READ_WRITE_DELETE,
            disposition: FILE_OPEN,
            options: options | FILE_OPEN_REPARSE_POINT,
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

    pub(super) const fn share_root() -> Self {
        Self::open(
            GENERIC_READ,
            FILE_DIRECTORY_FILE | FILE_OPEN_FOR_BACKUP_INTENT,
        )
    }

    pub(super) const fn read_attributes() -> Self {
        Self::open(FILE_READ_ATTRIBUTES, FILE_OPEN_FOR_BACKUP_INTENT)
    }

    pub(super) const fn write_attributes() -> Self {
        Self::open(
            FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES,
            FILE_OPEN_FOR_BACKUP_INTENT,
        )
    }

    pub(super) const fn delete_entry() -> Self {
        Self::open(DELETE | FILE_READ_ATTRIBUTES, 0)
    }

    /// A directory to name entries in, without the right to list it.
    pub(super) const fn directory_beneath() -> Self {
        Self::open(FILE_TRAVERSE | FILE_READ_ATTRIBUTES, FILE_DIRECTORY_FILE)
    }

    pub(super) const fn directory_listing() -> Self {
        Self::open(
            FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES,
            FILE_DIRECTORY_FILE,
        )
    }

    /// Reopens a directory with only a write right, which `FlushFileBuffers` demands of its handle.
    pub(super) const fn directory_flush() -> Self {
        Self::open(FILE_ADD_FILE, FILE_DIRECTORY_FILE)
    }

    pub(super) const fn new_directory() -> Self {
        Self {
            disposition: FILE_CREATE,
            ..Self::directory_listing()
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
            disposition: match opening {
                Opening::CreateNew => FILE_CREATE,
                Opening::OpenExisting => FILE_OPEN,
            },
            ..Self::open(desired, FILE_NON_DIRECTORY_FILE)
        }
    }

    /// A new entry that becomes a WSL symlink; `DELETE` lets a failed link be removed again.
    pub(super) const fn new_symlink() -> Self {
        Self {
            disposition: FILE_CREATE,
            ..Self::open(
                FILE_READ_ATTRIBUTES | FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES | DELETE,
                FILE_NON_DIRECTORY_FILE,
            )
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

/// `STATUS_FILE_IS_A_DIRECTORY` reports `EISDIR` on file opens.
pub(super) const fn is_directory_where_file_expected(status: i32) -> bool {
    status == STATUS_FILE_IS_A_DIRECTORY
}

pub(super) fn append_leaf(directory_path: OsString, leaf: RelativeName<'_>) -> OsString {
    let mut path = directory_path;
    if !matches!(path.as_encoded_bytes().last(), None | Some(b'\\' | b'/')) {
        path.push("\\");
    }
    path.push(leaf.as_str());
    path
}

/// What the VM asks the launcher to do with a link that the VM has open; anything else ends the
/// channel.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct SymlinkRequest {
    /// The VM's own handle.
    pub(super) link: u64,
    /// What the new, empty file becomes a link to. Without one, the launcher reads the link.
    pub(super) target: Option<String>,
}

impl SymlinkRequest {
    /// The rights the launcher needs on the link. Windows gives a duplicated file handle none that
    /// the VM's own lacks, so the launcher changes no file that the VM may not write.
    pub(super) const fn link_access(&self) -> u32 {
        match self.target {
            Some(_) => FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES,
            None => FILE_READ_ATTRIBUTES,
        }
    }

    pub(super) fn encode(&self) -> io::Result<Vec<u8>> {
        let mut bytes = self.link.to_le_bytes().to_vec();
        write_text(&mut bytes, self.target.as_deref().unwrap_or_default())?;
        Ok(bytes)
    }

    pub(super) fn read(channel: &mut impl Read) -> io::Result<Self> {
        let mut link = [0; 8];
        channel.read_exact(&mut link)?;
        let target = read_text(channel)?;
        Ok(Self {
            link: u64::from_le_bytes(link),
            target: (!target.is_empty()).then_some(target),
        })
    }
}

pub(super) fn write_text(bytes: &mut Vec<u8>, text: &str) -> io::Result<()> {
    if text.len() > MAX_LINK_TARGET_BYTES {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let length =
        u16::try_from(text.len()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    bytes.extend(length.to_le_bytes());
    bytes.extend(text.as_bytes());
    Ok(())
}

pub(super) fn read_text(channel: &mut impl Read) -> io::Result<String> {
    let mut length = [0; 2];
    channel.read_exact(&mut length)?;
    let length = usize::from(u16::from_le_bytes(length));
    if length > MAX_LINK_TARGET_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut text = vec![0; length];
    channel.read_exact(&mut text)?;
    String::from_utf8(text).map_err(|_| io::ErrorKind::InvalidData.into())
}

const fn is_reparse_point(attributes: u32) -> bool {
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

impl EntryType {
    pub(super) const fn may_unlink_readonly(self) -> bool {
        matches!(self, Self::NonDirectory)
    }

    pub(super) const fn validate(self, attributes: u32, reparse_tag: u32) -> Result<(), FileError> {
        let is_directory = attributes & FILE_ATTRIBUTE_DIRECTORY != 0
            && !is_name_surrogate(attributes, reparse_tag);
        match (self, is_directory) {
            (Self::NonDirectory, true) => Err(FileError(EISDIR)),
            (Self::Directory, false) => Err(FileError(ENOTDIR)),
            (Self::NonDirectory, false) | (Self::Directory, true) => Ok(()),
        }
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
                Err(FileError(EOPNOTSUPP))
            }
        }
        Kind::RegularFile => Ok(Some(mode & 0o222 == 0)),
        Kind::SymbolicLink
        | Kind::BlockDevice
        | Kind::CharacterDevice
        | Kind::Fifo
        | Kind::Socket
        | Kind::Other => Err(FileError(EACCES)),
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
    // SetFileTime reserves zero; the first representable timestamp is one 100 ns tick later.
    if (time.seconds, time.nanoseconds) < (-WINDOWS_TO_UNIX_EPOCH_SECONDS, 100) {
        return Err(FileError(EINVAL));
    }
    let seconds = Duration::from_secs(time.seconds.unsigned_abs());
    let whole_seconds = if time.seconds >= 0 {
        SystemTime::UNIX_EPOCH.checked_add(seconds)
    } else {
        SystemTime::UNIX_EPOCH.checked_sub(seconds)
    };
    whole_seconds
        .and_then(|moment| moment.checked_add(Duration::from_nanos(time.nanoseconds.into())))
        .ok_or(FileError(EINVAL))
}

/// The `FSCTL_SET_REPARSE_POINT` buffer for a symlink to `target` the way WSL stores one, which
/// Windows itself never follows.
pub(super) fn wsl_symlink_buffer(target: &str) -> Result<Vec<u8>, FileError> {
    validate_target(target)?;
    let data_length = u16::try_from(4 + target.len()).map_err(|_| FileError(EINVAL))?;
    let mut buffer = Vec::with_capacity(REPARSE_HEADER_BYTES + usize::from(data_length));
    buffer.extend(IO_REPARSE_TAG_LX_SYMLINK.to_le_bytes());
    buffer.extend(data_length.to_le_bytes());
    buffer.extend(0_u16.to_le_bytes());
    buffer.extend(WSL_SYMLINK_VERSION.to_le_bytes());
    buffer.extend(target.as_bytes());
    Ok(buffer)
}

fn parse_wsl_symlink_data(data: &[u8]) -> Result<String, FileError> {
    let (version, target) = data.split_first_chunk::<4>().ok_or(FileError(EINVAL))?;
    if u32::from_le_bytes(*version) != WSL_SYMLINK_VERSION
        || target.is_empty()
        || target.len() > MAX_LINK_TARGET_BYTES
    {
        return Err(FileError(EINVAL));
    }
    String::from_utf8(target.to_vec()).map_err(|_| FileError(EINVAL))
}

/// The UTF-16 bytes a symlink or junction buffer's header points at, inside `data`.
fn reparse_path_bytes(data: &[u8], header_length: usize) -> Result<&[u8], FileError> {
    let header = data.get(..header_length).ok_or(FileError(EINVAL))?;
    let offset = usize::from(u16::from_le_bytes([header[0], header[1]]));
    let length = usize::from(u16::from_le_bytes([header[2], header[3]]));
    if offset % 2 != 0 || length % 2 != 0 {
        return Err(FileError(EINVAL));
    }
    let start = header_length.checked_add(offset).ok_or(FileError(EINVAL))?;
    let end = start.checked_add(length).ok_or(FileError(EINVAL))?;
    data.get(start..end).ok_or(FileError(EINVAL))
}

fn parse_reparse_path(data: &[u8], header_length: usize) -> Result<String, FileError> {
    let units = reparse_path_bytes(data, header_length)?
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect::<Vec<_>>();
    String::from_utf16(&units).map_err(|_| FileError(EINVAL))
}

/// The tag and the data a reparse buffer's header claims, which must lie inside the buffer.
fn reparse_data(buffer: &[u8]) -> Result<(u32, &[u8]), FileError> {
    let header = buffer
        .get(..REPARSE_HEADER_BYTES)
        .ok_or(FileError(EINVAL))?;
    let tag = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let data_length = usize::from(u16::from_le_bytes([header[4], header[5]]));
    let end = REPARSE_HEADER_BYTES
        .checked_add(data_length)
        .ok_or(FileError(EINVAL))?;
    let data = buffer
        .get(REPARSE_HEADER_BYTES..end)
        .ok_or(FileError(EINVAL))?;
    Ok((tag, data))
}

/// The target a `FSCTL_GET_REPARSE_POINT` buffer holds; not yet checked by [`validate_target`].
fn parse_reparse_target(buffer: &[u8]) -> Result<String, FileError> {
    let (tag, data) = reparse_data(buffer)?;
    match tag {
        IO_REPARSE_TAG_LX_SYMLINK => parse_wsl_symlink_data(data),
        IO_REPARSE_TAG_SYMLINK => parse_reparse_path(data, 12),
        IO_REPARSE_TAG_MOUNT_POINT => parse_reparse_path(data, 8),
        _ => Err(FileError(EINVAL)),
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

    #[test]
    fn symlink_text_frames_fit_the_target_limit() {
        let target = "a".repeat(MAX_LINK_TARGET_BYTES);
        let mut frame = Vec::new();
        write_text(&mut frame, &target).unwrap();
        assert_eq!(read_text(&mut frame.as_slice()).unwrap(), target);

        let too_long = u16::try_from(MAX_LINK_TARGET_BYTES + 1)
            .unwrap()
            .to_le_bytes();
        let error = read_text(&mut too_long.as_slice()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(write_text(&mut Vec::new(), &format!("{target}a")).is_err());
    }

    #[test]
    fn a_settable_filetime_starts_one_tick_after_the_windows_epoch() {
        let epoch = -WINDOWS_TO_UNIX_EPOCH_SECONDS;
        for (seconds, nanoseconds) in [(epoch - 1, 999_999_999), (epoch, 0), (epoch, 99)] {
            assert_eq!(
                system_time_from_time(Time {
                    seconds,
                    nanoseconds
                }),
                Err(FileError(EINVAL))
            );
        }
        assert!(
            system_time_from_time(Time {
                seconds: epoch,
                nanoseconds: 100
            })
            .is_ok()
        );
    }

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
        assert_eq!(FILE_ADD_FILE, fs::FILE_ADD_FILE);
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
        assert_eq!(OBJ_DONT_REPARSE, foundation::OBJ_DONT_REPARSE);
        assert_eq!(OBJ_CASE_INSENSITIVE, foundation::OBJ_CASE_INSENSITIVE);
        assert_eq!(GENERIC_READ, foundation::GENERIC_READ);
    }
}
