use std::{fs::File, os::windows::io::AsRawHandle as _, ptr::null_mut};

use std::os::windows::io::{FromRawHandle as _, OwnedHandle};
use std::path::{Component, Path, PathBuf};
use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_TAG_INFO, FileAttributeTagInfo};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use crate::filesystem::FilesystemStat;

use super::windows_rules::{
    NtOpen, Opening, RelativeName, SHARE_READ_WRITE_DELETE, append_leaf, classify_kind,
    components_match_ignoring_ascii_case, is_create_collision, is_directory_where_file_expected,
    is_name_surrogate, is_reparse_point, is_wsl_symlink, kind_of_find_data, mode_of,
    not_a_directory_error, open_plan, parse_reparse_target, readlink_target, readonly_after_chmod,
    system_time_from_time, time_from_filetime, walk_to_parent, walk_to_writable_parent,
    wsl_symlink_buffer,
};
use super::{
    Access, DirectoryEntry, Disposition, FileError, FileId, Kind, Stat, Time, validate_target,
};

pub mod symlink_broker;

/// See [`NtOpen::pin_directory`]; `ReOpenFile` would refuse a directory with access denied.
fn pin_directory(directory: &File) -> std::io::Result<File> {
    nt_open_child(directory, None, NtOpen::pin_directory())
}

#[allow(unsafe_code)]
fn reopen(file: &File, desired_access: u32, share_mode: u32, flags: u32) -> std::io::Result<File> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::ReOpenFile;

    // SAFETY: reopening the retained handle preserves the granted object without resolving a path.
    let reopened = unsafe { ReOpenFile(file.as_raw_handle(), desired_access, share_mode, flags) };
    if reopened == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: ReOpenFile returned a new owned handle, consumed exactly once here.
    Ok(File::from(unsafe {
        OwnedHandle::from_raw_handle(reopened)
    }))
}

/// Pins `directory` and names `name` beneath it, so std can act on the leaf while the pin holds.
fn leaf_path(directory: &File, name: RelativeName<'_>) -> std::io::Result<(File, PathBuf)> {
    let pin = pin_directory(directory)?;
    let path = PathBuf::from(append_leaf(nt_final_path(&pin)?.into_os_string(), name));
    Ok((pin, path))
}

/// Opens the parent of `path`'s last component, walking validated names without following links;
/// the leaf itself is not touched. An invalid name or a link on the way is an access refusal.
fn open_parent<'a>(root: &File, path: &'a str) -> std::io::Result<(File, RelativeName<'a>)> {
    walk_to_parent(root.try_clone()?, path, open_directory_named)
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::PermissionDenied))
}

const FIRST_NT_PATH_UNITS: usize = 512;

#[allow(unsafe_code)]
fn nt_final_path(directory: &File) -> std::io::Result<PathBuf> {
    use std::ffi::{OsStr, OsString};
    use std::os::windows::ffi::OsStringExt as _;
    use windows_sys::Win32::Storage::FileSystem::{GetFinalPathNameByHandleW, VOLUME_NAME_NT};

    const MAX_NT_PATH_UNITS: usize = 32_768;
    let mut path = vec![0_u16; FIRST_NT_PATH_UNITS];
    let length = loop {
        // AppContainer denies DOS-volume translation even for granted directory handles.
        // SAFETY: the directory handle remains live and the buffer is writable for its full length.
        let length = unsafe {
            GetFinalPathNameByHandleW(
                directory.as_raw_handle(),
                path.as_mut_ptr(),
                u32::try_from(path.len()).map_err(std::io::Error::other)?,
                VOLUME_NAME_NT,
            )
        };
        if length == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let length = length as usize;
        if length < path.len() {
            break length;
        }
        if length > MAX_NT_PATH_UNITS || path.len() >= MAX_NT_PATH_UNITS {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "resolved path is too long",
            ));
        }
        path.resize(length.max(path.len() * 2).min(MAX_NT_PATH_UNITS), 0);
    };
    let nt_path = OsString::from_wide(&path[..length]);
    if !Path::new(&nt_path).starts_with(OsStr::new(r"\Device")) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "resolved path is not a device path",
        ));
    }
    let mut global_root = OsString::from(r"\\?\GLOBALROOT");
    global_root.push(nt_path);
    Ok(PathBuf::from(global_root))
}

fn matches_canonical_root(directory: &File, root: &Path) -> std::io::Result<bool> {
    use std::ffi::OsString;
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::path::Prefix;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;

    let mut components = root.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return Ok(false);
    };
    if !matches!(
        prefix.kind(),
        Prefix::Disk(_) | Prefix::VerbatimDisk(_) | Prefix::UNC(_, _) | Prefix::VerbatimUNC(_, _)
    ) || !matches!(components.next(), Some(Component::RootDir))
    {
        return Ok(false);
    }
    let mut volume_root = OsString::from(prefix.as_os_str());
    volume_root.push(r"\");
    let volume_root = File::options()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(PathBuf::from(volume_root))?;
    let mut expected = nt_final_path(&volume_root)?;
    for component in components {
        let Component::Normal(name) = component else {
            return Ok(false);
        };
        expected.push(name);
    }
    Ok(paths_match_ignoring_ascii_case(
        &nt_final_path(directory)?,
        &expected,
    ))
}

/// NTFS names compare case-insensitively, so `root` as typed matches the on-disk casing the final
/// path reports. A symlink-free walk is kept: `root` is not canonicalized, which would also accept
/// a junction on the way.
fn paths_match_ignoring_ascii_case(left: &Path, right: &Path) -> bool {
    components_match_ignoring_ascii_case(
        left.components()
            .map(|component| component.as_os_str().as_encoded_bytes()),
        right
            .components()
            .map(|component| component.as_os_str().as_encoded_bytes()),
    )
}

fn read_base_dir(directory: &File) -> std::io::Result<std::fs::ReadDir> {
    let pinned = pin_directory(directory)?;
    std::fs::read_dir(nt_final_path(&pinned)?)
}

pub(super) fn open_share_root(root: &Path) -> std::io::Result<File> {
    let directory = open_regular_directory(root, "mount source")?;
    if !matches_canonical_root(&directory, root)? {
        return Err(std::io::Error::other(
            "mount source changed while opening it",
        ));
    }
    Ok(directory)
}

fn open_regular_directory(root: &Path, label: &str) -> std::io::Result<File> {
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };

    let directory = File::options()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(root)?;
    let metadata = directory.metadata()?;
    if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(std::io::Error::other(format!(
            "{label} must be a regular directory"
        )));
    }
    Ok(directory)
}

/// The sandboxed worker cannot read a granted root's ancestors to repeat the canonical check, so
/// the launcher's pinned identity stands in for it.
pub(super) fn open_granted_directory(root: &Path) -> std::io::Result<File> {
    open_regular_directory(root, "granted share root")
}

pub fn file_identity(file: &File) -> std::io::Result<FileId> {
    use windows_sys::Win32::Storage::FileSystem::{FILE_ID_INFO, FileIdInfo};

    let information = query_file_info::<FILE_ID_INFO>(file, FileIdInfo)?;
    let id = u128::from_le_bytes(information.FileId.Identifier);
    #[allow(clippy::cast_possible_truncation)]
    let low = id as u64;
    Ok(FileId {
        volume: information.VolumeSerialNumber,
        high: (id >> 64) as u64,
        low,
    })
}

#[derive(Clone, Copy)]
struct NtError(i32);

impl NtError {
    fn into_io(self) -> std::io::Error {
        std::io::Error::from_raw_os_error(i32::try_from(dos_error(self.0)).unwrap_or(i32::MAX))
    }

    fn into_file_error(self) -> FileError {
        map_win32_error_code(dos_error(self.0))
    }
}

#[allow(unsafe_code)]
fn dos_error(status: i32) -> u32 {
    use windows_sys::Win32::Foundation::RtlNtStatusToDosError;
    // SAFETY: RtlNtStatusToDosError only translates the status value.
    unsafe { RtlNtStatusToDosError(status) }
}

/// Opens `name` relative to `parent` without resolving a path; `None` reopens `parent`.
#[allow(unsafe_code)]
fn nt_open_child_raw(
    parent: &File,
    name: Option<RelativeName<'_>>,
    open: NtOpen,
) -> Result<File, NtError> {
    use std::os::windows::ffi::OsStrExt as _;
    use std::ptr::null;
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile};
    use windows_sys::Win32::Foundation::UNICODE_STRING;
    use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
    let mut encoded = std::ffi::OsStr::new(name.map_or("", RelativeName::as_str))
        .encode_wide()
        .collect::<Vec<_>>();
    let length = u16::try_from(encoded.len() * 2)
        .map_err(|_| NtError(windows_sys::Win32::Foundation::STATUS_NAME_TOO_LONG))?;
    let name = UNICODE_STRING {
        Length: length,
        MaximumLength: length,
        Buffer: encoded.as_mut_ptr(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: u32::try_from(size_of::<OBJECT_ATTRIBUTES>()).unwrap_or(0),
        RootDirectory: parent.as_raw_handle(),
        ObjectName: &raw const name,
        ..Default::default()
    };
    let mut status = IO_STATUS_BLOCK::default();
    let mut handle = null_mut();
    // SAFETY: the child name and parent handle remain live for the synchronous call.
    let result = unsafe {
        NtCreateFile(
            &raw mut handle,
            open.access() | SYNCHRONIZE,
            &raw const attributes,
            &raw mut status,
            null(),
            0,
            open.share_mode(),
            open.disposition(),
            open.options() | FILE_SYNCHRONOUS_IO_NONALERT,
            null(),
            0,
        )
    };
    if result < 0 {
        return Err(NtError(result));
    }
    // SAFETY: a successful NtCreateFile returns one owned handle.
    Ok(File::from(unsafe { OwnedHandle::from_raw_handle(handle) }))
}

fn nt_open_child(
    parent: &File,
    name: Option<RelativeName<'_>>,
    open: NtOpen,
) -> std::io::Result<File> {
    nt_open_child_raw(parent, name, open).map_err(NtError::into_io)
}

fn open_child(directory: &File, name: RelativeName<'_>, open: NtOpen) -> Result<File, FileError> {
    nt_open_child_raw(directory, Some(name), open).map_err(NtError::into_file_error)
}

fn attribute_tag(file: &File) -> std::io::Result<FILE_ATTRIBUTE_TAG_INFO> {
    query_file_info(file, FileAttributeTagInfo)
}

/// Creates a Linux symlink the way WSL stores one, which Windows itself never follows; an
/// `AppContainer` may not set reparse points, so a sandboxed VM goes through [`symlink_broker`].
fn symlink_path_at(
    directory: &File,
    path: &str,
    target: &str,
    is_read_only_grant: &dyn Fn(&FileId) -> bool,
) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};

    // The raw code keeps the guest's EPERM across the broker.
    validate_target(target).map_err(|error| {
        if error == FileError::NotPermitted {
            Error::from_raw_os_error(
                windows_sys::Win32::Foundation::ERROR_PRIVILEGE_NOT_HELD.cast_signed(),
            )
        } else {
            Error::new(ErrorKind::InvalidInput, "invalid symlink target")
        }
    })?;
    let (parent, leaf) = walk_to_writable_parent(
        directory.try_clone()?,
        path,
        is_read_only_grant,
        |directory, name| {
            let opened = open_directory_named(directory, name)?;
            let identity = file_identity(&opened).map_err(map_io)?;
            Ok((opened, identity))
        },
    )
    .map_err(|_| std::io::Error::from(std::io::ErrorKind::PermissionDenied))?;
    write_wsl_symlink(&parent, leaf, target)
}

#[allow(unsafe_code)]
fn write_wsl_symlink(parent: &File, name: RelativeName<'_>, target: &str) -> std::io::Result<()> {
    use std::io::Error;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_REPARSE_POINT;

    let buffer = wsl_symlink_buffer(target).map_err(Error::other)?;
    let link = nt_open_child(parent, Some(name), NtOpen::new_symlink())?;
    let mut returned = 0;
    // SAFETY: link is live and buffer holds the complete reparse data for the call.
    let is_set = unsafe {
        DeviceIoControl(
            link.as_raw_handle(),
            FSCTL_SET_REPARSE_POINT,
            buffer.as_ptr().cast(),
            u32::try_from(buffer.len()).map_err(Error::other)?,
            null_mut(),
            0,
            &raw mut returned,
            null_mut(),
        )
    } != 0;
    if is_set {
        return Ok(());
    }
    let error = Error::last_os_error();
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    if let Ok(length) = u32::try_from(size_of::<FILE_DISPOSITION_INFO>()) {
        // SAFETY: link was opened with DELETE and disposition has the layout FileDispositionInfo expects.
        unsafe {
            SetFileInformationByHandle(
                link.as_raw_handle(),
                FileDispositionInfo,
                (&raw const disposition).cast(),
                length,
            );
        }
    }
    Err(error)
}

/// Reads a symlink [`symlink_path_at`] created; `Ok(None)` means the entry is not such a link.
fn read_wsl_symlink_at(directory: &File, path: &str) -> std::io::Result<Option<String>> {
    let (parent, leaf) = open_parent(directory, path)?;
    let link = nt_open_child(&parent, Some(leaf), NtOpen::read_attributes())?;
    let tag = attribute_tag(&link)?;
    if !is_wsl_symlink(tag.FileAttributes, tag.ReparseTag) {
        return Ok(None);
    }
    parse_reparse_target(&read_reparse_data(&link)?)
        .map(Some)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "malformed WSL symlink"))
}

fn win32_error_code(error: &std::io::Error) -> Option<u32> {
    error
        .raw_os_error()
        .and_then(|code| u32::try_from(code).ok())
}

fn map_win32_error_code(code: u32) -> FileError {
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_BAD_PATHNAME, ERROR_BUFFER_OVERFLOW,
        ERROR_CANNOT_MAKE, ERROR_CANT_ACCESS_FILE, ERROR_CURRENT_DIRECTORY, ERROR_DIR_NOT_EMPTY,
        ERROR_DIRECTORY, ERROR_DISK_FULL, ERROR_DISK_QUOTA_EXCEEDED, ERROR_FILE_EXISTS,
        ERROR_FILE_NOT_FOUND, ERROR_FILE_TOO_LARGE, ERROR_FILENAME_EXCED_RANGE,
        ERROR_FS_DRIVER_REQUIRED, ERROR_HANDLE_DISK_FULL, ERROR_INSUFFICIENT_BUFFER,
        ERROR_INVALID_DATA, ERROR_INVALID_FUNCTION, ERROR_INVALID_HANDLE, ERROR_INVALID_NAME,
        ERROR_INVALID_PARAMETER, ERROR_LOCK_VIOLATION, ERROR_NOT_A_REPARSE_POINT,
        ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_SAME_DEVICE, ERROR_NOT_SUPPORTED,
        ERROR_NOT_SUPPORTED_IN_APPCONTAINER, ERROR_OUTOFMEMORY, ERROR_PATH_NOT_FOUND,
        ERROR_PRIVILEGE_NOT_HELD, ERROR_REPARSE_TAG_INVALID, ERROR_SHARING_VIOLATION,
        ERROR_TOO_MANY_LINKS, ERROR_WRITE_PROTECT,
    };
    match code {
        ERROR_ACCESS_DENIED | ERROR_CANNOT_MAKE | ERROR_CURRENT_DIRECTORY | ERROR_WRITE_PROTECT => {
            FileError::Access
        }
        ERROR_PRIVILEGE_NOT_HELD => FileError::NotPermitted,
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => FileError::Missing,
        ERROR_DIRECTORY => FileError::NotDirectory,
        ERROR_FILE_EXISTS | ERROR_ALREADY_EXISTS => FileError::Exists,
        ERROR_DIR_NOT_EMPTY => FileError::NotEmpty,
        ERROR_NOT_SAME_DEVICE => FileError::CrossDevice,
        ERROR_DISK_FULL | ERROR_HANDLE_DISK_FULL | ERROR_DISK_QUOTA_EXCEEDED => FileError::NoSpace,
        ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION => FileError::Busy,
        ERROR_INVALID_PARAMETER
        | ERROR_INVALID_NAME
        | ERROR_BAD_PATHNAME
        | ERROR_INVALID_DATA
        | ERROR_NOT_A_REPARSE_POINT
        | ERROR_REPARSE_TAG_INVALID => FileError::Invalid,
        ERROR_FILENAME_EXCED_RANGE => FileError::NameTooLong,
        ERROR_NOT_SUPPORTED
        | ERROR_INVALID_FUNCTION
        | ERROR_FS_DRIVER_REQUIRED
        | ERROR_NOT_SUPPORTED_IN_APPCONTAINER => FileError::Unsupported,
        ERROR_TOO_MANY_LINKS => FileError::TooManyLinks,
        ERROR_INVALID_HANDLE => FileError::BadDescriptor,
        ERROR_BUFFER_OVERFLOW | ERROR_INSUFFICIENT_BUFFER => FileError::Overflow,
        ERROR_NOT_ENOUGH_MEMORY | ERROR_OUTOFMEMORY => FileError::OutOfMemory,
        ERROR_FILE_TOO_LARGE => FileError::FileTooLarge,
        ERROR_CANT_ACCESS_FILE => FileError::Loop,
        _ => FileError::Io,
    }
}

#[allow(clippy::needless_pass_by_value)]
pub(super) fn map_io(error: std::io::Error) -> FileError {
    if let Some(code) = win32_error_code(&error) {
        return map_win32_error_code(code);
    }
    match error.kind() {
        std::io::ErrorKind::PermissionDenied => FileError::Access,
        std::io::ErrorKind::NotFound => FileError::Missing,
        std::io::ErrorKind::AlreadyExists => FileError::Exists,
        std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidData => FileError::Invalid,
        _ => FileError::Io,
    }
}

fn map_open_error(error: NtError) -> FileError {
    if is_directory_where_file_expected(error.0) {
        FileError::IsDirectory
    } else {
        error.into_file_error()
    }
}

#[allow(unsafe_code)]
fn query_file_info<T: Default>(
    file: &File,
    class: windows_sys::Win32::Storage::FileSystem::FILE_INFO_BY_HANDLE_CLASS,
) -> std::io::Result<T> {
    use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandleEx;
    let mut information = T::default();
    let length = u32::try_from(std::mem::size_of::<T>()).map_err(std::io::Error::other)?;
    // SAFETY: file is live and information has the layout and size requested by class.
    let status = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            class,
            (&raw mut information).cast(),
            length,
        )
    };
    if status == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(information)
}

#[allow(unsafe_code)]
fn read_reparse_data(file: &File) -> std::io::Result<Vec<u8>> {
    use windows_sys::Win32::Storage::FileSystem::MAXIMUM_REPARSE_DATA_BUFFER_SIZE;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::FSCTL_GET_REPARSE_POINT;
    let mut buffer = vec![0_u8; MAXIMUM_REPARSE_DATA_BUFFER_SIZE as usize];
    let mut returned = 0_u32;
    // SAFETY: file is live and buffer is writable for its full length.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_GET_REPARSE_POINT,
            std::ptr::null(),
            0,
            buffer.as_mut_ptr().cast(),
            MAXIMUM_REPARSE_DATA_BUFFER_SIZE,
            &raw mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    buffer.truncate(returned as usize);
    Ok(buffer)
}

pub(super) fn stat_file(file: &File) -> Result<Stat, FileError> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_BASIC_INFO, FILE_STANDARD_INFO, FileBasicInfo, FileStandardInfo,
    };
    let standard = query_file_info::<FILE_STANDARD_INFO>(file, FileStandardInfo).map_err(map_io)?;
    let basic = query_file_info::<FILE_BASIC_INFO>(file, FileBasicInfo).map_err(map_io)?;
    let tag = attribute_tag(file).map_err(map_io)?;
    let identity = file_identity(file).map_err(map_io)?;
    let kind = classify_kind(tag.FileAttributes, tag.ReparseTag, standard.Directory != 0);
    let mut size = u64::try_from(standard.EndOfFile).unwrap_or(0);
    if kind == Kind::SymbolicLink
        && size == 0
        && let Ok(data) = read_reparse_data(file)
        && let Ok(target) = parse_reparse_target(&data)
    {
        size = u64::try_from(target.len()).unwrap_or(0);
    }
    Ok(Stat {
        identity,
        kind,
        mode: mode_of(kind, tag.FileAttributes),
        link_count: u64::from(standard.NumberOfLinks),
        size,
        accessed: Some(time_from_filetime(basic.LastAccessTime)),
        modified: Some(time_from_filetime(basic.LastWriteTime)),
        changed: Some(time_from_filetime(basic.ChangeTime)),
    })
}

fn is_link(file: &File) -> std::io::Result<bool> {
    let tag = attribute_tag(file)?;
    Ok(is_name_surrogate(tag.FileAttributes, tag.ReparseTag))
}

pub(super) fn stat_at(directory: &File, name: &str) -> Result<Stat, FileError> {
    let name = RelativeName::validated(name)?;
    let file = open_child(directory, name, NtOpen::read_attributes())?;
    stat_file(&file)
}

pub(super) fn create_open_at(
    directory: &File,
    name: &str,
    access: Access,
    disposition: Disposition,
    mode: u32,
) -> Result<(File, Stat), FileError> {
    let name = RelativeName::validated(name)?;
    let plan = open_plan(disposition);
    let open = |opening| nt_open_child_raw(directory, Some(name), NtOpen::file(access, opening));
    let (file, created) = match open(plan.first) {
        Ok(file) => (file, plan.first == Opening::CreateNew),
        Err(error) if plan.first == Opening::CreateNew && is_create_collision(error.0) => {
            match plan.after_collision {
                None => return Err(FileError::Exists),
                Some(opening) => (open(opening).map_err(map_open_error)?, false),
            }
        }
        Err(error) => return Err(map_open_error(error)),
    };
    let mut stat = stat_file(&file)?;
    let attributes = if access.writes() {
        HandleAttributes::Writable
    } else {
        HandleAttributes::ReadOnly
    };
    if created && set_mode_with_kind(&file, stat.kind, mode, attributes)? {
        stat = stat_file(&file)?;
    }
    super::ensure_regular_file(stat.kind)?;
    Ok((file, stat))
}

pub(super) fn open_directory_at(directory: &File, name: &str) -> Result<File, FileError> {
    open_directory_named(directory, RelativeName::validated(name)?)
}

fn open_directory_named(directory: &File, name: RelativeName<'_>) -> Result<File, FileError> {
    let file = open_child(directory, name, NtOpen::directory_listing())?;
    if is_link(&file).map_err(map_io)? {
        return Err(FileError::Loop);
    }
    Ok(file)
}

pub(super) fn open_metadata_at(directory: &File, name: &str) -> Result<File, FileError> {
    use windows_sys::Win32::Storage::FileSystem::{FILE_STANDARD_INFO, FileStandardInfo};
    let name = RelativeName::validated(name)?;
    let file = open_child(directory, name, NtOpen::directory_metadata())?;
    if is_link(&file).map_err(map_io)? {
        return Err(FileError::Unsupported);
    }
    let standard =
        query_file_info::<FILE_STANDARD_INFO>(&file, FileStandardInfo).map_err(map_io)?;
    if standard.Directory == 0 {
        let tag = attribute_tag(&file).map_err(map_io)?;
        return Err(not_a_directory_error(tag.FileAttributes));
    }
    Ok(file)
}

pub(super) fn create_directory_at(
    directory: &File,
    name: &str,
    _mode: u32,
) -> Result<(), FileError> {
    open_child(
        directory,
        RelativeName::validated(name)?,
        NtOpen::new_directory(),
    )
    .map(drop)
}

#[derive(Clone, Copy)]
enum HandleAttributes {
    ReadOnly,
    Writable,
}

pub(super) fn set_mode_file(file: &File, mode: u32) -> Result<(), FileError> {
    set_mode_with_kind(
        file,
        stat_file(file)?.kind,
        mode,
        HandleAttributes::ReadOnly,
    )
    .map(drop)
}

fn set_mode_with_kind(
    file: &File,
    kind: Kind,
    mode: u32,
    attributes: HandleAttributes,
) -> Result<bool, FileError> {
    use super::windows_rules::{FILE_READ_ATTRIBUTES, FILE_WRITE_ATTRIBUTES};
    let Some(is_readonly) = readonly_after_chmod(kind, mode)? else {
        return Ok(false);
    };
    let reopened;
    let writable = match attributes {
        HandleAttributes::Writable => file,
        HandleAttributes::ReadOnly => {
            reopened = reopen(
                file,
                FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES,
                SHARE_READ_WRITE_DELETE,
                0,
            )
            .map_err(|_| FileError::Access)?;
            &reopened
        }
    };
    let mut permissions = writable
        .metadata()
        .map_err(|_| FileError::Io)?
        .permissions();
    permissions.set_readonly(is_readonly);
    writable
        .set_permissions(permissions)
        .map_err(|_| FileError::Io)?;
    Ok(true)
}

pub(super) fn set_mode_at(directory: &File, name: &str, mode: u32) -> Result<(), FileError> {
    let name = RelativeName::validated(name)?;
    let file = open_child(directory, name, NtOpen::write_attributes())?;
    set_mode_with_kind(
        &file,
        stat_file(&file)?.kind,
        mode,
        HandleAttributes::Writable,
    )
    .map(drop)
}

#[allow(unsafe_code)]
pub(super) fn statfs(file: &File) -> Result<FilesystemStat, FileError> {
    use windows_sys::Wdk::Storage::FileSystem::{
        FileFsFullSizeInformation, NtQueryVolumeInformationFile,
    };
    use windows_sys::Wdk::System::SystemServices::FILE_FS_FULL_SIZE_INFORMATION;
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationByHandleW;

    let mut status = IO_STATUS_BLOCK::default();
    let mut size = FILE_FS_FULL_SIZE_INFORMATION::default();
    // SAFETY: no share handle is opened overlapped, so the query completes before returning, and
    // both output buffers stay live for it.
    let result = unsafe {
        NtQueryVolumeInformationFile(
            file.as_raw_handle(),
            &raw mut status,
            (&raw mut size).cast(),
            u32::try_from(size_of_val(&size)).map_err(|_| FileError::Io)?,
            FileFsFullSizeInformation,
        )
    };
    if result != 0 || status.Information < size_of_val(&size) {
        return Err(FileError::Io);
    }
    let mut name_max = 0;
    // SAFETY: the handle stays open, name_max is writable, and the unused outputs are optional.
    let result = unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            &raw mut name_max,
            null_mut(),
            null_mut(),
            0,
        )
    };
    if result == 0 {
        return Err(FileError::Io);
    }
    let block_size = size
        .SectorsPerAllocationUnit
        .checked_mul(size.BytesPerSector)
        .filter(|bytes| *bytes != 0)
        .ok_or(FileError::Io)?;
    Ok(FilesystemStat {
        blocks: u64::try_from(size.TotalAllocationUnits).map_err(|_| FileError::Io)?,
        blocks_free: u64::try_from(size.ActualAvailableAllocationUnits)
            .map_err(|_| FileError::Io)?,
        blocks_available: u64::try_from(size.CallerAvailableAllocationUnits)
            .map_err(|_| FileError::Io)?,
        files: 0,
        files_free: 0,
        block_size,
        name_max,
    })
}

pub(super) fn set_times_file(
    file: &File,
    accessed: Option<Time>,
    modified: Option<Time>,
) -> Result<(), FileError> {
    let mut times = std::fs::FileTimes::new();
    if let Some(accessed) = accessed {
        times = times.set_accessed(system_time_from_time(accessed)?);
    }
    if let Some(modified) = modified {
        times = times.set_modified(system_time_from_time(modified)?);
    }
    file.set_times(times).map_err(map_io)
}

pub(super) fn set_times_at(
    directory: &File,
    name: &str,
    accessed: Option<Time>,
    modified: Option<Time>,
) -> Result<(), FileError> {
    let name = RelativeName::validated(name)?;
    let file = open_child(directory, name, NtOpen::write_attributes())?;
    if is_link(&file).map_err(map_io)? {
        return Err(FileError::Access);
    }
    set_times_file(&file, accessed, modified)
}

fn native_readlink(directory: &File, name: RelativeName<'_>) -> Result<String, FileError> {
    let link = open_child(directory, name, NtOpen::read_attributes())?;
    let tag = attribute_tag(&link).map_err(map_io)?;
    if !is_reparse_point(tag.FileAttributes) {
        return Err(FileError::Invalid);
    }
    readlink_target(&read_reparse_data(&link).map_err(map_io)?)
}

pub(super) fn readlink_at(root: &File, directory: &File, name: &str) -> Result<String, FileError> {
    let name = RelativeName::validated(name)?;
    if let Some(broker) = symlink_broker::SymlinkBroker::inherited()
        && let Some(target) = broker
            .readlink_at(root, directory, Path::new(name.as_str()))
            .map_err(map_io)?
    {
        validate_target(&target)?;
        return Ok(target);
    }
    native_readlink(directory, name)
}

pub(super) fn symlink_at(
    root: &File,
    directory: &File,
    name: &str,
    target: &str,
) -> Result<(), FileError> {
    let name = RelativeName::validated(name)?;
    validate_target(target)?;
    if let Some(broker) = symlink_broker::SymlinkBroker::inherited() {
        return broker
            .symlink_at(root, directory, Path::new(name.as_str()), target)
            .map_err(map_io);
    }
    write_wsl_symlink(directory, name, target).map_err(map_io)
}

pub(super) fn link_at(
    source_directory: &File,
    source_name: &str,
    destination_directory: &File,
    destination_name: &str,
) -> Result<(), FileError> {
    let source_name = RelativeName::validated(source_name)?;
    let destination_name = RelativeName::validated(destination_name)?;
    let (_source_pin, source) = leaf_path(source_directory, source_name).map_err(map_io)?;
    let (_destination_pin, destination) =
        leaf_path(destination_directory, destination_name).map_err(map_io)?;
    std::fs::hard_link(source, destination).map_err(map_io)
}

pub(super) fn rename_at(
    old_directory: &File,
    old_name: &str,
    new_directory: &File,
    new_name: &str,
) -> Result<(), FileError> {
    let old_name = RelativeName::validated(old_name)?;
    let new_name = RelativeName::validated(new_name)?;
    let (_old_pin, old) = leaf_path(old_directory, old_name).map_err(map_io)?;
    let (_new_pin, new) = leaf_path(new_directory, new_name).map_err(map_io)?;
    std::fs::rename(old, new).map_err(map_io)
}

pub(super) fn unlink_file_at(directory: &File, name: &str) -> Result<(), FileError> {
    let name = RelativeName::validated(name)?;
    let (_pin, path) = leaf_path(directory, name).map_err(map_io)?;
    std::fs::remove_file(path).map_err(map_io)
}

pub(super) fn remove_directory_at(directory: &File, name: &str) -> Result<(), FileError> {
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};
    let name = RelativeName::validated(name)?;
    let (_pin, path) = leaf_path(directory, name).map_err(map_io)?;
    std::fs::remove_dir(path).map_err(|error| {
        if matches!(
            win32_error_code(&error),
            Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
        ) {
            FileError::Access
        } else {
            map_io(error)
        }
    })
}

pub(super) fn read_at(file: &File, offset: u64, buffer: &mut [u8]) -> Result<usize, FileError> {
    use std::os::windows::fs::FileExt as _;
    loop {
        match file.seek_read(buffer, offset) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            result => return result.map_err(map_io),
        }
    }
}

pub(super) fn sync_data(file: &File) -> Result<(), FileError> {
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, GENERIC_WRITE};
    match file.sync_data() {
        Ok(()) => Ok(()),
        Err(error) if win32_error_code(&error) == Some(ERROR_ACCESS_DENIED) => {
            let writable =
                reopen(file, GENERIC_WRITE, SHARE_READ_WRITE_DELETE, 0).map_err(map_io)?;
            writable.sync_data().map_err(map_io)
        }
        Err(error) => Err(map_io(error)),
    }
}

/// See [`NtOpen::directory_flush`]; `ReOpenFile` would refuse a directory with access denied. A
/// removed directory has nothing to flush and syncs as on Linux; access denied stays an error,
/// since rights other than the flush's may have changed the directory.
pub(super) fn sync_directory(directory: &File) -> Result<(), FileError> {
    use windows_sys::Win32::Foundation::{STATUS_DELETE_PENDING, STATUS_FILE_DELETED};
    match nt_open_child_raw(directory, None, NtOpen::directory_flush()) {
        Ok(flushable) => flushable.sync_all().map_err(map_io),
        Err(NtError(STATUS_DELETE_PENDING | STATUS_FILE_DELETED)) => Ok(()),
        Err(error) => Err(error.into_file_error()),
    }
}

pub struct DirectoryReader {
    entries: std::fs::ReadDir,
}

pub(super) fn directory_reader(file: &File) -> Result<DirectoryReader, FileError> {
    let entries = read_base_dir(file).map_err(map_io)?;
    Ok(DirectoryReader { entries })
}

impl DirectoryReader {
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<DirectoryEntry>, FileError> {
        loop {
            let entry = match self.entries.next() {
                None => return Ok(None),
                Some(Ok(entry)) => entry,
                Some(Err(error)) => return Err(map_io(error)),
            };
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if matches!(name.as_str(), "." | "..") {
                continue;
            }
            let kind = match entry.metadata() {
                Ok(metadata) => {
                    use std::os::windows::fs::MetadataExt as _;
                    kind_of_find_data(
                        metadata.file_attributes(),
                        metadata.file_type().is_symlink(),
                    )
                }
                Err(error) => {
                    let error = map_io(error);
                    if error == FileError::Missing {
                        continue;
                    }
                    return Err(error);
                }
            };
            return Ok(Some(DirectoryEntry { name, kind }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filesystem::share::open_share_root;

    fn open_at(directory: &File, name: &str, access: Access) -> Result<(File, Stat), FileError> {
        create_open_at(directory, name, access, Disposition::Open, 0)
    }

    fn write_at_all(file: &File, offset: u64, bytes: &[u8]) -> Result<(), FileError> {
        crate::filesystem::disk::write_all_at(file, offset, bytes).map_err(map_io)
    }

    fn set_size(file: &File, size: u64) -> Result<(), FileError> {
        file.set_len(size).map_err(map_io)
    }

    /// A WSL-style link round-trips its target, reads as a symlink to std, is never followed by
    /// Windows, and is renamed and removed like any other entry.
    #[test]
    fn wsl_symlinks_round_trip_and_windows_never_follows_them() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("base"), b"target").unwrap();
        std::fs::create_dir(temp.path().join("nested")).unwrap();
        let directory = open_share_root(&temp.path().canonicalize().unwrap()).unwrap();
        symlink_path_at(&directory, "nested/link", "../base", &|_| false).unwrap();
        assert_eq!(
            read_wsl_symlink_at(&directory, "nested/link").unwrap(),
            Some("../base".into())
        );
        let metadata = std::fs::symlink_metadata(temp.path().join("nested/link")).unwrap();
        assert!(metadata.file_type().is_symlink());
        assert!(std::fs::read(temp.path().join("nested/link")).is_err());
        assert_eq!(
            symlink_path_at(&directory, "nested/link", "other", &|_| false)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert_eq!(read_wsl_symlink_at(&directory, "base").unwrap(), None);
        let nested = open_directory_at(&directory, "nested").unwrap();
        rename_at(&nested, "link", &directory, "moved").unwrap();
        assert_eq!(
            read_wsl_symlink_at(&directory, "moved").unwrap(),
            Some("../base".into())
        );
        assert_eq!(
            readlink_at(&directory, &directory, "moved").unwrap(),
            "../base"
        );
        unlink_file_at(&directory, "moved").unwrap();
        assert!(!temp.path().join("moved").exists());
        assert_eq!(std::fs::read(temp.path().join("base")).unwrap(), b"target");
    }

    #[test]
    fn wsl_symlinks_reject_escapes_and_invalid_targets() {
        let temp = tempfile::tempdir().unwrap();
        let directory = open_share_root(&temp.path().canonicalize().unwrap()).unwrap();
        for (path, target) in [
            ("../escape", "target"),
            ("link/", "target"),
            ("link", ""),
            ("link", "nul\0byte"),
        ] {
            assert!(symlink_path_at(&directory, path, target, &|_| false).is_err());
        }
        assert!(symlink_path_at(&directory, "link", &"x".repeat(4096), &|_| false).is_err());
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    }

    /// A directory handle that shares delete, such as the share root, does not stop a rename.
    /// Holding a clone of it while acting on the path built from it would let the guest rename the
    /// directory and swap in a host-made junction that points outside the share.
    #[test]
    fn leaf_path_pins_a_delete_sharing_directory() {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };

        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("held")).unwrap();
        let metadata_handle = File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(temp.path().join("held"))
            .unwrap();
        let (pin, _) =
            leaf_path(&metadata_handle, RelativeName::validated("child").unwrap()).unwrap();
        assert!(std::fs::rename(temp.path().join("held"), temp.path().join("moved")).is_err());
        assert!(std::fs::remove_dir(temp.path().join("held")).is_err());
        drop(pin);
        std::fs::rename(temp.path().join("held"), temp.path().join("moved")).unwrap();
    }

    /// `matches_canonical_root` accepts the root in any ASCII casing (drive letter and names) but
    /// not another directory.
    #[test]
    fn canonical_root_matches_in_any_ascii_casing() {
        let temp = tempfile::tempdir().unwrap();
        let canonical = temp.path().canonicalize().unwrap();
        let plain = canonical
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
            .to_owned();
        let directory = open_share_root(&canonical).unwrap();
        for root in [
            plain.clone(),
            plain.to_ascii_lowercase(),
            plain.to_ascii_uppercase(),
        ] {
            assert!(
                matches_canonical_root(&directory, Path::new(&root)).unwrap(),
                "{root}"
            );
        }
        let sibling = temp.path().join("sibling");
        std::fs::create_dir(&sibling).unwrap();
        assert!(!matches_canonical_root(&directory, &sibling).unwrap());
    }

    /// A share root whose NT path outgrows `nt_final_path`'s first buffer still opens, matches its
    /// canonical path, and lists, so the retry returns the whole path.
    #[test]
    fn final_paths_longer_than_the_first_buffer_resolve_whole() {
        let temp = tempfile::tempdir().unwrap();
        let mut deep = temp.path().canonicalize().unwrap();
        for _ in 0..6 {
            deep.push("d".repeat(100));
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("file"), b"").unwrap();
        let directory = open_share_root(&deep).unwrap();
        assert!(nt_final_path(&directory).unwrap().as_os_str().len() > FIRST_NT_PATH_UNITS);
        let names = read_base_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(names, ["file"]);
    }

    #[test]
    fn leaf_mutations_preserve_names_with_trailing_spaces() {
        let temp = tempfile::tempdir().unwrap();
        let directory = open_share_root(&temp.path().canonicalize().unwrap()).unwrap();
        create_directory_at(&directory, ".. ", 0o755).unwrap();
        let names = read_base_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(names, [std::ffi::OsString::from(".. ")]);
        remove_directory_at(&directory, ".. ").unwrap();
        assert!(temp.path().is_dir());
    }

    /// `symlink_path_at` is the one nested-path entry point (the broker's), so it carries the
    /// parent-resolution cases: no escape, no stream or DOS device names, no empty or `.`
    /// components, no trailing separators, no junctions.
    #[test]
    fn confined_parent_resolution_and_leaf_mutations() {
        use std::os::windows::process::CommandExt as _;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

        let temp = tempfile::tempdir().unwrap();
        let directory = open_share_root(&temp.path().canonicalize().unwrap()).unwrap();
        create_directory_at(&directory, "nested", 0o755).unwrap();
        std::fs::write(temp.path().join("nested/source"), b"content").unwrap();
        let nested = open_directory_at(&directory, "nested").unwrap();
        rename_at(&nested, "source", &nested, "renamed").unwrap();
        link_at(&nested, "renamed", &nested, "linked").unwrap();
        unlink_file_at(&nested, "renamed").unwrap();
        assert_eq!(
            std::fs::read(temp.path().join("nested/linked")).unwrap(),
            b"content"
        );
        unlink_file_at(&nested, "linked").unwrap();
        drop(nested);
        remove_directory_at(&directory, "nested").unwrap();
        assert!(!temp.path().join("nested").exists());

        std::fs::create_dir(temp.path().join("streams")).unwrap();
        for path in [
            "../escape",
            "\\escape",
            "stream:name",
            "streams/file::$DATA",
            "streams:hidden/child",
            "streams/CON",
            "streams/./child",
            "streams//child",
        ] {
            assert!(
                symlink_path_at(&directory, path, "target", &|_| false).is_err(),
                "{path}"
            );
        }
        assert!(!temp.path().join("stream").exists());
        std::fs::write(temp.path().join("trailing"), b"preserved").unwrap();
        assert!(symlink_path_at(&directory, "trailing/", "target", &|_| false).is_err());
        assert!(symlink_path_at(&directory, "trailing/.", "target", &|_| false).is_err());
        assert_eq!(
            std::fs::read(temp.path().join("trailing")).unwrap(),
            b"preserved"
        );

        let outside = tempfile::tempdir().unwrap();
        if std::os::windows::fs::symlink_dir(outside.path(), temp.path().join("redirect")).is_ok() {
            assert!(symlink_path_at(&directory, "redirect/escape", "target", &|_| false).is_err());
            assert!(!outside.path().join("escape").exists());
        }
        let junction = std::process::Command::new("cmd")
            .creation_flags(CREATE_NO_WINDOW)
            .args(["/D", "/C", "mklink", "/J"])
            .arg(temp.path().join("junction"))
            .arg(outside.path())
            .output()
            .unwrap();
        assert!(
            junction.status.success(),
            "creating test junction: {}",
            String::from_utf8_lossy(&junction.stderr)
        );
        assert!(symlink_path_at(&directory, "junction/escape", "target", &|_| false).is_err());
        assert!(!outside.path().join("escape").exists());
        std::fs::write(outside.path().join("target"), b"outside").unwrap();
        if std::os::windows::fs::symlink_file(
            outside.path().join("target"),
            temp.path().join("source-link"),
        )
        .is_ok()
        {
            link_at(&directory, "source-link", &directory, "linked-symlink").unwrap();
            assert!(
                std::fs::symlink_metadata(temp.path().join("linked-symlink"))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn relative_share_handles_cover_file_and_directory_operations() {
        let temp = tempfile::tempdir().unwrap();
        let root = open_share_root(&temp.path().canonicalize().unwrap()).unwrap();
        let root_stat = stat_file(&root).unwrap();
        assert_eq!(root_stat.kind, Kind::Directory);
        assert_eq!(root_stat.mode, Some(0o040_755));

        let (file, stat) = create_open_at(
            &root,
            "file",
            Access::ReadWrite,
            Disposition::Exclusive,
            0o644,
        )
        .unwrap();
        assert_eq!(stat.kind, Kind::RegularFile);
        assert_eq!(stat.mode, Some(0o100_755));
        assert!(matches!(
            create_open_at(&root, "file", Access::Read, Disposition::Exclusive, 0o644),
            Err(FileError::Exists)
        ));
        let (opened, opened_stat) =
            create_open_at(&root, "file", Access::Read, Disposition::Create, 0o644).unwrap();
        assert_eq!(opened_stat.identity, stat.identity);
        drop(opened);

        write_at_all(&file, 0, b"hello").unwrap();
        let mut buffer = [0_u8; 5];
        assert_eq!(read_at(&file, 0, &mut buffer).unwrap(), 5);
        assert_eq!(&buffer, b"hello");
        set_size(&file, 2).unwrap();
        assert_eq!(stat_file(&file).unwrap().size, 2);

        let accessed = Time {
            seconds: 1_700_000_000,
            nanoseconds: 123_456_700,
        };
        let modified = Time {
            seconds: 1_700_000_100,
            nanoseconds: 0,
        };
        set_times_file(&file, Some(accessed), Some(modified)).unwrap();
        let after_times = stat_file(&file).unwrap();
        assert_eq!(after_times.accessed.unwrap().seconds, accessed.seconds);
        assert_eq!(after_times.modified.unwrap().seconds, modified.seconds);
        let accessed_at = Time {
            seconds: 1_700_000_200,
            nanoseconds: 0,
        };
        set_times_at(&root, "file", Some(accessed_at), None).unwrap();
        let after_times_at = stat_file(&file).unwrap();
        assert_eq!(
            after_times_at.accessed.unwrap().seconds,
            accessed_at.seconds
        );
        assert_eq!(after_times_at.modified.unwrap().seconds, modified.seconds);

        let read_open = open_at(&root, "file", Access::Read).unwrap().0;
        sync_data(&read_open).unwrap();
        drop(read_open);

        create_directory_at(&root, "dir ", 0o755).unwrap();
        let metadata = open_metadata_at(&root, "dir ").unwrap();
        assert_eq!(stat_file(&metadata).unwrap().kind, Kind::Directory);
        let inside = create_open_at(
            &metadata,
            "inside",
            Access::Write,
            Disposition::Exclusive,
            0o644,
        )
        .unwrap()
        .0;
        write_at_all(&inside, 0, b"x").unwrap();
        drop(inside);

        link_at(&root, "file", &root, "linked").unwrap();
        let linked = stat_at(&root, "linked").unwrap();
        assert_eq!(linked.identity, stat.identity);
        rename_at(&root, "file", &root, "renamed").unwrap();
        assert!(matches!(stat_at(&root, "file"), Err(FileError::Missing)));
        unlink_file_at(&root, "linked").unwrap();
        unlink_file_at(&root, "renamed").unwrap();

        symlink_at(&root, &root, "link", "target").unwrap();
        let link_stat = stat_at(&root, "link").unwrap();
        assert_eq!(link_stat.kind, Kind::SymbolicLink);
        assert_eq!(link_stat.size, 6);
        assert_eq!(readlink_at(&root, &root, "link").unwrap(), "target");
        assert!(matches!(
            open_at(&root, "link", Access::Read),
            Err(FileError::Loop)
        ));
        assert!(matches!(
            symlink_at(&root, &root, "absolute", "/target"),
            Err(FileError::NotPermitted)
        ));
        unlink_file_at(&root, "link").unwrap();

        create_open_at(
            &root,
            "readonly",
            Access::ReadWrite,
            Disposition::Exclusive,
            0o444,
        )
        .unwrap();
        assert_eq!(stat_at(&root, "readonly").unwrap().mode, Some(0o100_555));
        set_mode_at(&root, "readonly", 0o644).unwrap();
        assert_eq!(stat_at(&root, "readonly").unwrap().mode, Some(0o100_755));

        let directory = open_directory_at(&root, "dir ").unwrap();
        let mut reader = directory_reader(&directory).unwrap();
        let mut names = Vec::new();
        while let Some(entry) = reader.next().unwrap() {
            names.push(entry.name);
        }
        assert_eq!(names, [String::from("inside")]);
        drop(reader);
        drop(directory);
        unlink_file_at(&metadata, "inside").unwrap();
        drop(metadata);
        remove_directory_at(&root, "dir ").unwrap();
        unlink_file_at(&root, "readonly").unwrap();
        assert!(statfs(&root).unwrap().block_size > 0);
    }
}
