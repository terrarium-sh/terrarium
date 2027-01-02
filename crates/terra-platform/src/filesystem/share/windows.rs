use std::{fs::File, io, os::windows::io::AsRawHandle as _, ptr::null_mut};

use std::os::windows::io::{FromRawHandle as _, OwnedHandle};
use std::path::{Component, Path, PathBuf};
use windows_sys::Win32::Foundation::{
    STATUS_ACCESS_DENIED, STATUS_DELETE_PENDING, STATUS_FILE_DELETED,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_ATTRIBUTE_TAG_INFO, FILE_BASIC_INFO, FILE_STANDARD_INFO, FileAttributeTagInfo,
    FileBasicInfo, FileStandardInfo,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use crate::filesystem::FilesystemStat;
use terra_limits::errno::{
    EACCES, EBADF, EBUSY, EDQUOT, EEXIST, EFBIG, EINVAL, EIO, EISDIR, ELOOP, EMLINK, ENAMETOOLONG,
    ENOENT, ENOMEM, ENOSPC, ENOTDIR, ENOTEMPTY, EOPNOTSUPP, EOVERFLOW, EPERM, ESTALE, EXDEV,
};

use self::symlink_broker::SymlinkBroker;
use super::windows_rules::{
    NtOpen, ObjectName, Opening, RelativeName, RelativePath, append_leaf, classify_kind,
    is_create_collision, is_directory_where_file_expected, is_name_surrogate, is_wsl_symlink,
    kind_of_find_data, mode_of, object_attributes, open_plan, readlink_target,
    readonly_after_chmod, system_time_from_time, time_from_filetime, wsl_symlink_buffer,
};
use super::{
    Access, DirectoryEntry, Disposition, EntryType, FileError, FileId, Kind, Object, ObjectId,
    PreparedMetadataChanges, Stat, Time, validate_target,
};

mod mutations;
pub mod symlink_broker;

/// See [`NtOpen::pin_directory`]; `ReOpenFile` would refuse a directory with access denied.
fn pin_directory(directory: &File) -> io::Result<File> {
    nt_open_child(directory, None, NtOpen::pin_directory())
}

/// Pins `directory` and names `name` beneath it, so std can act on the leaf while the pin holds.
fn leaf_path(directory: &File, name: RelativeName<'_>) -> io::Result<(File, PathBuf)> {
    let pin = pin_directory(directory)?;
    let path = PathBuf::from(append_leaf(nt_final_path(&pin)?.into_os_string(), name));
    Ok((pin, path))
}

const FIRST_NT_PATH_UNITS: usize = 512;

#[allow(unsafe_code)]
fn nt_final_path(directory: &File) -> io::Result<PathBuf> {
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
                u32::try_from(path.len()).map_err(io::Error::other)?,
                VOLUME_NAME_NT,
            )
        };
        if length == 0 {
            return Err(io::Error::last_os_error());
        }
        let length = length as usize;
        if length < path.len() {
            break length;
        }
        if length > MAX_NT_PATH_UNITS || path.len() >= MAX_NT_PATH_UNITS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "resolved path is too long",
            ));
        }
        path.resize(length.max(path.len() * 2).min(MAX_NT_PATH_UNITS), 0);
    };
    let nt_path = OsString::from_wide(&path[..length]);
    if !Path::new(&nt_path).starts_with(OsStr::new(r"\Device")) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "resolved path is not a device path",
        ));
    }
    let mut global_root = OsString::from(r"\\?\GLOBALROOT");
    global_root.push(nt_path);
    Ok(PathBuf::from(global_root))
}

fn read_base_dir(directory: &File) -> io::Result<std::fs::ReadDir> {
    let pinned = pin_directory(directory)?;
    std::fs::read_dir(nt_final_path(&pinned)?)
}

/// Opens everything below the volume in one call, which refuses a link anywhere on the way.
pub(super) fn open_share_root(root: &Path) -> io::Result<File> {
    let mut components = root.components();
    let mut volume = components
        .next()
        .map_or_default(|prefix| prefix.as_os_str().to_owned());
    volume.push(r"\");
    let volume = open_granted_directory(Path::new(&volume))?;
    let below = components
        .filter(|name| *name != Component::RootDir)
        .collect::<PathBuf>();
    if below.as_os_str().is_empty() {
        return Ok(volume);
    }
    let directory = nt_open_child(
        &volume,
        Some(ObjectName::ShareRoot(below.as_os_str())),
        NtOpen::share_root(),
    )?;
    ensure_not_link(directory)
        .map_err(|_| io::Error::other("mount source must be a regular directory"))
}

/// Follows links: the sandboxed worker cannot read a granted root's ancestors to refuse them, so
/// the identity that the launcher pinned stands in for it.
pub(super) fn open_granted_directory(root: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt as _;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;

    File::options()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(root)
}

pub fn file_identity(file: &File) -> io::Result<FileId> {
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
    fn from_open(parent: &File, status: i32) -> Self {
        // A relative open can report access denied after the directory was unlinked.
        if status == STATUS_ACCESS_DENIED
            && standard_info(parent).is_ok_and(|info| {
                info.Directory != 0 && (info.DeletePending != 0 || info.NumberOfLinks == 0)
            })
        {
            return Self(STATUS_DELETE_PENDING);
        }
        Self(status)
    }

    fn into_io(self) -> io::Error {
        io::Error::from_raw_os_error(i32::try_from(dos_error(self.0)).unwrap_or(i32::MAX))
    }

    fn into_file_error(self) -> FileError {
        if matches!(self.0, STATUS_DELETE_PENDING | STATUS_FILE_DELETED) {
            return FileError(ENOENT);
        }
        map_win32_error_code(dos_error(self.0))
    }
}

#[allow(unsafe_code)]
fn dos_error(status: i32) -> u32 {
    use windows_sys::Win32::Foundation::RtlNtStatusToDosError;
    // SAFETY: RtlNtStatusToDosError only translates the status value.
    unsafe { RtlNtStatusToDosError(status) }
}

/// Opens `name` relative to `parent` without resolving a DOS path; `None` reopens `parent`.
#[allow(unsafe_code)]
fn nt_open_child_raw(
    parent: &File,
    name: Option<ObjectName<'_>>,
    open: NtOpen,
) -> Result<File, NtError> {
    use std::os::windows::ffi::OsStrExt as _;
    use std::ptr::null;
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile};
    use windows_sys::Win32::Foundation::UNICODE_STRING;
    use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
    let attributes_of_name = object_attributes(name);
    let mut encoded = name
        .map_or_default(ObjectName::as_os_str)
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
        Attributes: attributes_of_name,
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
        return Err(NtError::from_open(parent, result));
    }
    // SAFETY: a successful NtCreateFile returns one owned handle.
    Ok(File::from(unsafe { OwnedHandle::from_raw_handle(handle) }))
}

fn nt_open_child(parent: &File, name: Option<ObjectName<'_>>, open: NtOpen) -> io::Result<File> {
    nt_open_child_raw(parent, name, open).map_err(NtError::into_io)
}

fn open_child(directory: &File, name: RelativeName<'_>, open: NtOpen) -> Result<File, FileError> {
    nt_open_child_raw(directory, Some(ObjectName::Leaf(name)), open)
        .map_err(NtError::into_file_error)
}

fn attribute_tag(file: &File) -> io::Result<FILE_ATTRIBUTE_TAG_INFO> {
    query_file_info(file, FileAttributeTagInfo)
}

/// Runs a control call on a reparse point and returns how many bytes it put into `output`. The call
/// has its own completion event, because the launcher gets the file from the VM, which could have
/// opened it for asynchronous calls.
#[allow(unsafe_code)]
fn control_reparse_point(
    file: &File,
    code: u32,
    input: &[u8],
    output: &mut [u8],
) -> io::Result<usize> {
    use std::ptr::null;
    use windows_sys::Win32::Foundation::ERROR_IO_PENDING;
    use windows_sys::Win32::System::IO::{DeviceIoControl, GetOverlappedResult, OVERLAPPED};
    use windows_sys::Win32::System::Threading::CreateEventW;

    // SAFETY: an event without a name or security attributes needs no live arguments.
    let event = unsafe { CreateEventW(null(), 1, 0, null()) };
    if event.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateEventW returned one owned handle.
    let event = unsafe { OwnedHandle::from_raw_handle(event) };
    let input_length = u32::try_from(input.len()).map_err(io::Error::other)?;
    let output_length = u32::try_from(output.len()).map_err(io::Error::other)?;
    let mut call = OVERLAPPED {
        // The low bit keeps the completion, which names this address, out of a port that the VM
        // bound to the file.
        hEvent: event.as_raw_handle().map_addr(|address| address | 1),
        ..Default::default()
    };
    // SAFETY: the buffers and the call outlive it, as the wait below ends only when it has.
    let is_done = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            code,
            input.as_ptr().cast(),
            input_length,
            output.as_mut_ptr().cast(),
            output_length,
            null_mut(),
            &raw mut call,
        )
    } != 0;
    if !is_done {
        let error = io::Error::last_os_error();
        if win32_error_code(&error) != Some(ERROR_IO_PENDING) {
            return Err(error);
        }
    }
    let mut returned = 0;
    // SAFETY: the call was started on this file and is still live.
    if unsafe { GetOverlappedResult(file.as_raw_handle(), &raw const call, &raw mut returned, 1) }
        == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(returned as usize)
}

/// Makes the new file `link` a symlink to `target`.
fn set_link_target(link: &File, target: &str) -> Result<(), FileError> {
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_REPARSE_POINT;

    let buffer = wsl_symlink_buffer(target)?;
    control_reparse_point(link, FSCTL_SET_REPARSE_POINT, &buffer, &mut [])
        .map(drop)
        .map_err(map_io)
}

fn link_target(link: &File) -> Result<String, FileError> {
    use windows_sys::Win32::Storage::FileSystem::MAXIMUM_REPARSE_DATA_BUFFER_SIZE;
    use windows_sys::Win32::System::Ioctl::FSCTL_GET_REPARSE_POINT;

    let mut buffer = vec![0; MAXIMUM_REPARSE_DATA_BUFFER_SIZE as usize];
    let length =
        control_reparse_point(link, FSCTL_GET_REPARSE_POINT, &[], &mut buffer).map_err(map_io)?;
    readlink_target(&buffer[..length.min(buffer.len())])
}

/// An `AppContainer` may neither set nor read reparse points, so a sandboxed VM asks the launcher.
fn read_link(link: &File) -> Result<String, FileError> {
    match SymlinkBroker::inherited() {
        Some(broker) => broker.ask(link, None),
        None => link_target(link),
    }
}

/// Whether `link`, opened without following it, is a symlink stored for a guest.
pub fn is_wsl_symlink_file(link: &File) -> io::Result<bool> {
    let tag = attribute_tag(link)?;
    Ok(is_wsl_symlink(tag.FileAttributes, tag.ReparseTag))
}

fn win32_error_code(error: &io::Error) -> Option<u32> {
    error
        .raw_os_error()
        .and_then(|code| u32::try_from(code).ok())
}

fn map_win32_error_code(code: u32) -> FileError {
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_BAD_PATHNAME, ERROR_BUFFER_OVERFLOW,
        ERROR_CANNOT_MAKE, ERROR_CANT_ACCESS_FILE, ERROR_CURRENT_DIRECTORY, ERROR_DELETE_PENDING,
        ERROR_DIR_NOT_EMPTY, ERROR_DIRECTORY, ERROR_DISK_FULL, ERROR_DISK_QUOTA_EXCEEDED,
        ERROR_FILE_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_FILE_TOO_LARGE, ERROR_FILENAME_EXCED_RANGE,
        ERROR_FS_DRIVER_REQUIRED, ERROR_HANDLE_DISK_FULL, ERROR_INSUFFICIENT_BUFFER,
        ERROR_INVALID_DATA, ERROR_INVALID_FUNCTION, ERROR_INVALID_HANDLE, ERROR_INVALID_NAME,
        ERROR_INVALID_PARAMETER, ERROR_LOCK_VIOLATION, ERROR_NOT_A_REPARSE_POINT,
        ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_SAME_DEVICE, ERROR_NOT_SUPPORTED,
        ERROR_NOT_SUPPORTED_IN_APPCONTAINER, ERROR_OUTOFMEMORY, ERROR_PATH_NOT_FOUND,
        ERROR_PRIVILEGE_NOT_HELD, ERROR_REPARSE_POINT_ENCOUNTERED, ERROR_REPARSE_TAG_INVALID,
        ERROR_SHARING_VIOLATION, ERROR_TOO_MANY_LINKS, ERROR_WRITE_PROTECT,
    };
    FileError(match code {
        ERROR_ACCESS_DENIED | ERROR_CANNOT_MAKE | ERROR_CURRENT_DIRECTORY | ERROR_WRITE_PROTECT => {
            EACCES
        }
        ERROR_PRIVILEGE_NOT_HELD => EPERM,
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND | ERROR_DELETE_PENDING => ENOENT,
        ERROR_DIRECTORY => ENOTDIR,
        ERROR_FILE_EXISTS | ERROR_ALREADY_EXISTS => EEXIST,
        ERROR_DIR_NOT_EMPTY => ENOTEMPTY,
        ERROR_NOT_SAME_DEVICE => EXDEV,
        ERROR_DISK_FULL | ERROR_HANDLE_DISK_FULL => ENOSPC,
        ERROR_DISK_QUOTA_EXCEEDED => EDQUOT,
        ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION => EBUSY,
        ERROR_INVALID_PARAMETER
        | ERROR_INVALID_NAME
        | ERROR_BAD_PATHNAME
        | ERROR_INVALID_DATA
        | ERROR_NOT_A_REPARSE_POINT
        | ERROR_REPARSE_TAG_INVALID => EINVAL,
        ERROR_FILENAME_EXCED_RANGE => ENAMETOOLONG,
        ERROR_NOT_SUPPORTED
        | ERROR_INVALID_FUNCTION
        | ERROR_FS_DRIVER_REQUIRED
        | ERROR_NOT_SUPPORTED_IN_APPCONTAINER => EOPNOTSUPP,
        ERROR_TOO_MANY_LINKS => EMLINK,
        ERROR_INVALID_HANDLE => EBADF,
        ERROR_BUFFER_OVERFLOW | ERROR_INSUFFICIENT_BUFFER => EOVERFLOW,
        ERROR_NOT_ENOUGH_MEMORY | ERROR_OUTOFMEMORY => ENOMEM,
        ERROR_FILE_TOO_LARGE => EFBIG,
        ERROR_CANT_ACCESS_FILE | ERROR_REPARSE_POINT_ENCOUNTERED => ELOOP,
        _ => EIO,
    })
}

#[allow(clippy::needless_pass_by_value)]
pub(super) fn map_io(error: io::Error) -> FileError {
    win32_error_code(&error).map_or(FileError(EIO), map_win32_error_code)
}

fn map_open_error(error: NtError) -> FileError {
    if is_directory_where_file_expected(error.0) {
        FileError(EISDIR)
    } else {
        error.into_file_error()
    }
}

#[allow(unsafe_code)]
fn query_file_info<T: Default>(
    file: &File,
    class: windows_sys::Win32::Storage::FileSystem::FILE_INFO_BY_HANDLE_CLASS,
) -> io::Result<T> {
    use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandleEx;
    let mut information = T::default();
    let length = u32::try_from(std::mem::size_of::<T>()).map_err(io::Error::other)?;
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
        return Err(io::Error::last_os_error());
    }
    Ok(information)
}

/// Windows reports links without a size. The guest sizes readlink buffers from it, and Git takes a
/// link of size 0 for an empty one. A link whose target cannot be read keeps size 0.
pub(super) fn stat_file(file: &File) -> Result<Stat, FileError> {
    let mut stat = stat_without_link_size(file)?;
    if stat.kind == Kind::SymbolicLink {
        stat.size = read_link(file).map_or(0, |target| target.len() as u64);
    }
    Ok(stat)
}

fn stat_without_link_size(file: &File) -> Result<Stat, FileError> {
    stat_with_basic_info(file, &file_basic_info(file)?)
}

fn file_basic_info(file: &File) -> Result<FILE_BASIC_INFO, FileError> {
    query_file_info(file, FileBasicInfo).map_err(map_io)
}

fn standard_info(file: &File) -> io::Result<FILE_STANDARD_INFO> {
    query_file_info(file, FileStandardInfo)
}

fn stat_with_basic_info(file: &File, basic: &FILE_BASIC_INFO) -> Result<Stat, FileError> {
    let standard = standard_info(file).map_err(map_io)?;
    let attributes = basic.FileAttributes;
    let tag = if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        attribute_tag(file).map_err(map_io)?.ReparseTag
    } else {
        0
    };
    let identity = file_identity(file).map_err(map_io)?;
    let kind = classify_kind(attributes, tag, standard.Directory != 0);
    Ok(Stat {
        identity,
        kind,
        mode: mode_of(kind, attributes),
        link_count: u64::from(standard.NumberOfLinks),
        size: u64::try_from(standard.EndOfFile).unwrap_or(0),
        accessed: Some(time_from_filetime(basic.LastAccessTime)),
        modified: Some(time_from_filetime(basic.LastWriteTime)),
        changed: Some(time_from_filetime(basic.ChangeTime)),
    })
}

pub(super) fn stat_at(directory: &File, name: &str) -> Result<Stat, FileError> {
    let name = RelativeName::validated(name)?;
    stat_file(&open_child(directory, name, NtOpen::read_attributes())?)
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
    let open = |opening| {
        nt_open_child_raw(
            directory,
            Some(ObjectName::Leaf(name)),
            NtOpen::file(access, opening),
        )
    };
    let (file, created) = match open(plan.first) {
        Ok(file) => (file, plan.first == Opening::CreateNew),
        Err(error) if plan.first == Opening::CreateNew && is_create_collision(error.0) => {
            match plan.after_collision {
                None => return Err(FileError(EEXIST)),
                Some(opening) => (open(opening).map_err(map_open_error)?, false),
            }
        }
        Err(error) => return Err(map_open_error(error)),
    };
    let basic = file_basic_info(&file)?;
    let mut stat = stat_with_basic_info(&file, &basic)?;
    super::ensure_regular_file(stat.kind)?;
    if created && readonly_after_chmod(stat.kind, mode)? == Some(true) {
        let reopened = (!access.writes())
            .then(|| reopen_attributes(&file))
            .transpose()?;
        let writer = reopened.as_ref().unwrap_or(&file);
        set_readonly(writer, basic.FileAttributes, true).map_err(map_io)?;
        stat = stat_without_link_size(&file)?;
    }
    Ok((file, stat))
}

pub(super) fn open_directory_beneath(directory: &File, path: &str) -> Result<File, FileError> {
    let path = RelativePath::validated(path)?;
    let opened = nt_open_child_raw(
        directory,
        Some(ObjectName::Path(&path)),
        NtOpen::directory_beneath(),
    )
    .map_err(NtError::into_file_error)?;
    ensure_not_link(opened)
}

pub(super) fn reopen_directory(directory: &File) -> Result<File, FileError> {
    nt_open_child_raw(directory, None, NtOpen::directory_listing())
        .map_err(NtError::into_file_error)
}

fn ensure_not_link(file: File) -> Result<File, FileError> {
    let tag = attribute_tag(&file).map_err(map_io)?;
    if is_name_surrogate(tag.FileAttributes, tag.ReparseTag) {
        return Err(FileError(ELOOP));
    }
    Ok(file)
}

pub(super) fn create_directory_at(
    directory: &File,
    name: &str,
    _mode: u32,
) -> Result<Stat, FileError> {
    let created = open_child(
        directory,
        RelativeName::validated(name)?,
        NtOpen::new_directory(),
    )?;
    stat_without_link_size(&created)
}

fn set_readonly(file: &File, attributes: u32, is_readonly: bool) -> io::Result<()> {
    use windows_sys::Wdk::Storage::FileSystem::{FILE_BASIC_INFORMATION, FileBasicInformation};
    let attributes = attributes & !(FILE_ATTRIBUTE_NORMAL | FILE_ATTRIBUTE_READONLY);
    let attributes = match (is_readonly, attributes) {
        (true, attributes) => attributes | FILE_ATTRIBUTE_READONLY,
        (false, 0) => FILE_ATTRIBUTE_NORMAL,
        (false, attributes) => attributes,
    };
    let info = FILE_BASIC_INFORMATION {
        FileAttributes: attributes,
        ..Default::default()
    };
    mutations::set_information(file, FileBasicInformation, &info).map_err(NtError::into_io)
}

pub(super) fn set_mode_file(object: &Object, mode: u32) -> Result<(), FileError> {
    let kind = match object {
        Object::Directory(_) => Kind::Directory,
        Object::File(_) => Kind::RegularFile,
    };
    if let Some(is_readonly) = readonly_after_chmod(kind, mode)? {
        let attributes = file_basic_info(object)?.FileAttributes;
        with_reopen_on_access_denied(object, reopen_attributes, |handle| {
            set_readonly(handle, attributes, is_readonly)
        })?;
    }
    Ok(())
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
            u32::try_from(size_of_val(&size)).map_err(|_| FileError(EIO))?,
            FileFsFullSizeInformation,
        )
    };
    if result != 0 || status.Information < size_of_val(&size) {
        return Err(FileError(EIO));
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
        return Err(FileError(EIO));
    }
    let block_size = size
        .SectorsPerAllocationUnit
        .checked_mul(size.BytesPerSector)
        .filter(|bytes| *bytes != 0)
        .ok_or(FileError(EIO))?;
    Ok(FilesystemStat {
        blocks: u64::try_from(size.TotalAllocationUnits).map_err(|_| FileError(EIO))?,
        blocks_free: u64::try_from(size.ActualAvailableAllocationUnits)
            .map_err(|_| FileError(EIO))?,
        blocks_available: u64::try_from(size.CallerAvailableAllocationUnits)
            .map_err(|_| FileError(EIO))?,
        files: 0,
        files_free: 0,
        block_size,
        name_max,
    })
}

fn with_reopen_on_access_denied(
    file: &File,
    reopen: impl FnOnce(&File) -> Result<File, FileError>,
    operation: impl Fn(&File) -> io::Result<()>,
) -> Result<(), FileError> {
    use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
    match operation(file) {
        Err(error) if win32_error_code(&error) == Some(ERROR_ACCESS_DENIED) => {
            operation(&reopen(file)?).map_err(map_io)
        }
        result => result.map_err(map_io),
    }
}

fn reopen_attributes(file: &File) -> Result<File, FileError> {
    nt_open_child_raw(file, None, NtOpen::write_attributes()).map_err(NtError::into_file_error)
}

pub(super) type FileTimes = std::fs::FileTimes;

pub(super) fn set_times_file(object: &Object, times: &FileTimes) -> Result<(), FileError> {
    with_reopen_on_access_denied(object, reopen_attributes, |handle| handle.set_times(*times))
}

pub(super) fn prepare_file_times(
    accessed: Option<Time>,
    modified: Option<Time>,
) -> Result<FileTimes, FileError> {
    let mut times = FileTimes::new();
    if let Some(accessed) = accessed {
        times = times.set_accessed(system_time_from_time(accessed)?);
    }
    if let Some(modified) = modified {
        times = times.set_modified(system_time_from_time(modified)?);
    }
    Ok(times)
}

/// Checks and changes the entry through one handle, so a swapped name cannot redirect a change.
pub(super) fn change_metadata_at(
    directory: &File,
    name: &str,
    expected: ObjectId,
    changes: &PreparedMetadataChanges,
) -> Result<Stat, FileError> {
    if changes.is_empty() {
        let stat = stat_at(directory, name)?;
        stat.ensure_is(expected)?;
        return Ok(stat);
    }
    let name = RelativeName::validated(name)?;
    let file = open_child(directory, name, NtOpen::write_attributes())?;
    let basic = file_basic_info(&file)?;
    let stat = stat_with_basic_info(&file, &basic)?;
    stat.ensure_is(expected)?;
    let is_readonly = changes
        .mode
        .map(|mode| readonly_after_chmod(stat.kind, mode))
        .transpose()?
        .flatten();
    if let Some(is_readonly) = is_readonly {
        set_readonly(&file, basic.FileAttributes, is_readonly).map_err(map_io)?;
    }
    if let Some(times) = changes.times {
        if expected.kind == Kind::SymbolicLink {
            return Err(FileError(EACCES));
        }
        file.set_times(times).map_err(map_io)?;
    } else if is_readonly.is_none() {
        return Ok(stat);
    }
    stat_without_link_size(&file)
}

pub(super) fn readlink_at(
    directory: &File,
    name: &str,
    expected: ObjectId,
) -> Result<String, FileError> {
    let name = RelativeName::validated(name)?;
    let link = open_child(directory, name, NtOpen::read_attributes())?;
    let tag = attribute_tag(&link).map_err(map_io)?;
    if expected.kind != Kind::SymbolicLink
        || !is_name_surrogate(tag.FileAttributes, tag.ReparseTag)
        || file_identity(&link).map_err(map_io)? != expected.file
    {
        return Err(FileError(ESTALE));
    }
    read_link(&link)
}

pub(super) fn symlink_at(directory: &File, name: &str, target: &str) -> Result<Stat, FileError> {
    let name = RelativeName::validated(name)?;
    validate_target(target)?;
    let link = open_child(directory, name, NtOpen::new_symlink())?;
    let result = match SymlinkBroker::inherited() {
        Some(broker) => broker.ask(&link, Some(target)).map(drop),
        None => set_link_target(&link, target),
    };
    if let Err(error) = result {
        let _ = mutations::delete(&link, EntryType::NonDirectory);
        return Err(error);
    }
    let mut stat = stat_without_link_size(&link)?;
    stat.size = target.len() as u64;
    Ok(stat)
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
    mutations::rename_at(old_directory, old_name, new_directory, new_name)
}

pub(super) fn remove_at(
    directory: &File,
    name: &str,
    entry_type: EntryType,
) -> Result<(), FileError> {
    mutations::remove_at(directory, RelativeName::validated(name)?, entry_type)
}

pub(super) fn sync_data(file: &File) -> Result<(), FileError> {
    with_reopen_on_access_denied(
        file,
        |handle| {
            nt_open_child_raw(
                handle,
                None,
                NtOpen::file(Access::Write, Opening::OpenExisting),
            )
            .map_err(NtError::into_file_error)
        },
        File::sync_data,
    )
}

/// A removed directory has nothing to flush. See [`NtOpen::directory_flush`].
pub(super) fn sync_directory(directory: &File) -> Result<(), FileError> {
    match nt_open_child_raw(directory, None, NtOpen::directory_flush()) {
        Ok(flushable) => flushable.sync_all().map_err(map_io),
        Err(NtError(STATUS_DELETE_PENDING | STATUS_FILE_DELETED)) => Ok(()),
        Err(error) => Err(error.into_file_error()),
    }
}

/// Lists the directory from its start, without names that are not UTF-8.
pub(super) fn entries(
    directory: &File,
) -> Result<impl Iterator<Item = Result<DirectoryEntry, FileError>>, FileError> {
    let entries = read_base_dir(directory).map_err(map_io)?;
    Ok(entries.filter_map(|entry| match entry {
        Ok(entry) => {
            use std::os::windows::fs::MetadataExt as _;
            let name = entry.file_name().into_string().ok()?;
            let kind = entry.metadata().map_or(Kind::Other, |metadata| {
                kind_of_find_data(
                    metadata.file_attributes(),
                    metadata.file_type().is_symlink(),
                )
            });
            Some(Ok(DirectoryEntry { name, kind }))
        }
        Err(error) => Some(Err(map_io(error))),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filesystem::positional::{
        self,
        tests::{guest_bytes, host_bytes},
    };
    use crate::filesystem::share::MetadataChanges;

    fn open_at(directory: &File, name: &str, access: Access) -> Result<(File, Stat), FileError> {
        create_open_at(directory, name, access, Disposition::Open, 0)
    }

    fn open_entry(directory: &File, name: &str) -> File {
        let name = RelativeName::validated(name).unwrap();
        open_child(directory, name, NtOpen::read_attributes()).unwrap()
    }

    #[test]
    fn access_denied_only_means_missing_after_directory_removal() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("directory");
        std::fs::create_dir(&path).unwrap();
        let root = open_share_root(&temp.path().canonicalize().unwrap()).unwrap();
        let directory = open_directory_beneath(&root, "directory").unwrap();
        let denied = || NtError::from_open(&directory, STATUS_ACCESS_DENIED).into_file_error();
        assert_eq!(denied(), FileError(EACCES));
        std::fs::remove_dir(path).unwrap();
        assert_eq!(denied(), FileError(ENOENT));
        assert_eq!(
            NtError(STATUS_FILE_DELETED).into_file_error(),
            FileError(ENOENT)
        );
    }

    fn make_junction(link: &Path, target: &Path) {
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

    /// The kernel, not a walk, refuses a junction on the way, and the last name is checked on the
    /// opened handle. NT reports a file on the way as a missing path.
    #[test]
    fn directories_beneath_are_opened_without_following_junctions() {
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(outside.path().join("child")).unwrap();
        std::fs::create_dir_all(temp.path().join("nested/child")).unwrap();
        std::fs::write(temp.path().join("nested/file"), b"").unwrap();
        make_junction(&temp.path().join("nested").join("junction"), outside.path());
        let root = open_share_root(&temp.path().canonicalize().unwrap()).unwrap();

        let child = open_directory_beneath(&root, "nested/child").unwrap();
        assert_eq!(stat_file(&child).unwrap().kind, Kind::Directory);
        for (path, error) in [
            ("nested/junction/child", FileError(ELOOP)),
            ("nested/junction", FileError(ELOOP)),
            ("nested/absent", FileError(ENOENT)),
            ("absent/child", FileError(ENOENT)),
            ("nested/file", FileError(ENOTDIR)),
            ("nested/file/child", FileError(ENOENT)),
            ("nested/../nested", FileError(EINVAL)),
        ] {
            assert_eq!(
                open_directory_beneath(&root, path).map(drop),
                Err(error),
                "{path}"
            );
        }
    }

    fn link_target_at(directory: &File, name: &str) -> Result<String, FileError> {
        readlink_at(directory, name, stat_at(directory, name)?.object())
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
        let nested = open_directory_beneath(&directory, "nested").unwrap();
        symlink_at(&nested, "link", "../base").unwrap();
        assert_eq!(link_target_at(&nested, "link").unwrap(), "../base");
        let metadata = std::fs::symlink_metadata(temp.path().join("nested/link")).unwrap();
        assert!(metadata.file_type().is_symlink());
        assert!(std::fs::read(temp.path().join("nested/link")).is_err());
        assert_eq!(symlink_at(&nested, "link", "other"), Err(FileError(EEXIST)));
        assert_eq!(link_target_at(&directory, "base"), Err(FileError(EINVAL)));
        rename_at(&nested, "link", &directory, "moved").unwrap();
        assert_eq!(link_target_at(&directory, "moved").unwrap(), "../base");
        remove_at(&directory, "moved", EntryType::NonDirectory).unwrap();
        assert!(!temp.path().join("moved").exists());
        assert_eq!(std::fs::read(temp.path().join("base")).unwrap(), b"target");
    }

    #[test]
    fn wsl_symlinks_reject_escapes_and_invalid_targets() {
        let temp = tempfile::tempdir().unwrap();
        let directory = open_share_root(&temp.path().canonicalize().unwrap()).unwrap();
        let too_long = "x".repeat(4096);
        for (name, target) in [
            ("../escape", "target"),
            ("link/", "target"),
            ("link", ""),
            ("link", "nul\0byte"),
            ("link", "/absolute"),
            ("link", &too_long),
        ] {
            assert!(symlink_at(&directory, name, target).is_err(), "{name}");
        }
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

    /// Windows itself resolves the root below its volume: any casing and the plain spelling name the
    /// same directory, and a junction on the way or at the end is refused.
    #[test]
    fn share_roots_open_in_any_casing_but_not_through_junctions() {
        let temp = tempfile::tempdir().unwrap();
        let canonical = temp.path().canonicalize().unwrap();
        let plain = canonical
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
            .to_owned();
        let identity = file_identity(&open_share_root(&canonical).unwrap()).unwrap();
        for root in [
            plain.clone(),
            plain.to_ascii_lowercase(),
            plain.to_ascii_uppercase(),
        ] {
            let opened = open_share_root(Path::new(&root)).unwrap();
            assert_eq!(file_identity(&opened).unwrap(), identity, "{root}");
        }

        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(outside.path().join("child")).unwrap();
        make_junction(&canonical.join("junction"), outside.path());
        for name in ["junction", "junction/child"] {
            assert!(open_share_root(&canonical.join(name)).is_err(), "{name}");
        }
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
        remove_at(&directory, ".. ", EntryType::Directory).unwrap();
        assert!(temp.path().is_dir());
    }

    #[test]
    fn retaining_metadata_and_data_handles_does_not_delay_namespace_mutations() {
        let temp = tempfile::tempdir().unwrap();
        let root = open_granted_directory(temp.path()).unwrap();
        std::fs::write(temp.path().join("first"), b"new").unwrap();
        std::fs::write(temp.path().join("second"), b"old").unwrap();
        let old_metadata = open_entry(&root, "second");
        let old_stat = stat_file(&old_metadata).unwrap();
        let (old_data, _) = open_at(&root, "second", Access::Read).unwrap();
        let new_stat = stat_at(&root, "first").unwrap();

        assert!(positional::read_at(&old_metadata, 0, &[&guest_bytes(&[0; 3])]).is_err());
        rename_at(&root, "first", &root, "second").unwrap();
        assert_eq!(
            stat_at(&root, "second").unwrap().identity,
            new_stat.identity
        );
        assert_eq!(
            stat_file(&old_metadata).unwrap().identity,
            old_stat.identity
        );
        assert_eq!(stat_file(&old_metadata).unwrap().link_count, 0);

        let guest = guest_bytes(&[0; 3]);
        assert_eq!(positional::read_at(&old_data, 0, &[&guest]).unwrap(), 3);
        assert_eq!(host_bytes(&guest), b"old");
        let new_metadata = open_entry(&root, "second");
        remove_at(&root, "second", EntryType::NonDirectory).unwrap();
        assert!(matches!(stat_at(&root, "second"), Err(FileError(ENOENT))));
        assert_eq!(stat_file(&new_metadata).unwrap().link_count, 0);
    }

    #[test]
    fn rename_replaces_an_open_readonly_file() {
        let temp = tempfile::tempdir().unwrap();
        let root = open_granted_directory(temp.path()).unwrap();
        std::fs::write(temp.path().join("source"), b"new").unwrap();
        std::fs::write(temp.path().join("destination"), b"old").unwrap();
        let (destination, _) = open_at(&root, "destination", Access::ReadWrite).unwrap();
        let attributes = file_basic_info(&destination).unwrap().FileAttributes;
        set_readonly(&destination, attributes, true).unwrap();
        assert_eq!(stat_file(&destination).unwrap().mode, Some(0o100_555));

        rename_at(&root, "source", &root, "destination").unwrap();

        assert!(matches!(stat_at(&root, "source"), Err(FileError(ENOENT))));
        assert_eq!(
            std::fs::read(temp.path().join("destination")).unwrap(),
            b"new"
        );
        let replaced = stat_file(&destination).unwrap();
        assert_eq!((replaced.link_count, replaced.mode), (0, Some(0o100_555)));
        let guest = guest_bytes(&[0; 3]);
        assert_eq!(positional::read_at(&destination, 0, &[&guest]).unwrap(), 3);
        assert_eq!(host_bytes(&guest), b"old");
    }

    /// Mutations act on the entry a plain name holds: no stream or DOS device names, no
    /// separators, and a link itself instead of what it names.
    #[test]
    fn leaf_mutations_act_on_plain_names_and_on_links_themselves() {
        let temp = tempfile::tempdir().unwrap();
        let directory = open_share_root(&temp.path().canonicalize().unwrap()).unwrap();
        create_directory_at(&directory, "nested", 0o755).unwrap();
        std::fs::write(temp.path().join("nested/source"), b"content").unwrap();
        let nested = open_directory_beneath(&directory, "nested").unwrap();
        rename_at(&nested, "source", &nested, "renamed").unwrap();
        link_at(&nested, "renamed", &nested, "linked").unwrap();
        remove_at(&nested, "renamed", EntryType::NonDirectory).unwrap();
        assert_eq!(
            std::fs::read(temp.path().join("nested/linked")).unwrap(),
            b"content"
        );
        remove_at(&nested, "linked", EntryType::NonDirectory).unwrap();
        drop(nested);
        remove_at(&directory, "nested", EntryType::Directory).unwrap();
        assert!(!temp.path().join("nested").exists());

        std::fs::write(temp.path().join("trailing"), b"preserved").unwrap();
        for name in [
            "../escape",
            "\\escape",
            "stream:name",
            "CON",
            ".",
            "trailing/",
            "trailing/.",
        ] {
            assert!(
                create_directory_at(&directory, name, 0o755).is_err(),
                "{name}"
            );
            assert!(
                remove_at(&directory, name, EntryType::NonDirectory).is_err(),
                "{name}"
            );
        }
        assert!(!temp.path().join("stream").exists());
        assert_eq!(
            std::fs::read(temp.path().join("trailing")).unwrap(),
            b"preserved"
        );

        let outside = tempfile::tempdir().unwrap();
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
            Err(FileError(EEXIST))
        ));
        let (opened, opened_stat) =
            create_open_at(&root, "file", Access::Read, Disposition::Create, 0o644).unwrap();
        assert_eq!(opened_stat.identity, stat.identity);
        drop(opened);

        positional::write_all_at(&file, 0, &[&guest_bytes(b"hello")]).unwrap();
        let guest = guest_bytes(&[0; 5]);
        assert_eq!(positional::read_at(&file, 0, &[&guest]).unwrap(), 5);
        assert_eq!(host_bytes(&guest), b"hello");
        set_size(&file, 2).unwrap();
        assert_eq!(stat_file(&file).unwrap().size, 2);

        let file = Object::File(file);
        let accessed = Time {
            seconds: 1_700_000_000,
            nanoseconds: 123_456_700,
        };
        let modified = Time {
            seconds: 1_700_000_100,
            nanoseconds: 0,
        };
        let times = prepare_file_times(Some(accessed), Some(modified)).unwrap();
        set_times_file(&file, &times).unwrap();
        let after_times = stat_file(&file).unwrap();
        assert_eq!(after_times.accessed.unwrap().seconds, accessed.seconds);
        assert_eq!(after_times.modified.unwrap().seconds, modified.seconds);
        let accessed_at = Time {
            seconds: 1_700_000_200,
            nanoseconds: 0,
        };
        let times = MetadataChanges {
            accessed: Some(accessed_at),
            ..MetadataChanges::default()
        };
        let prepared = times.prepare().unwrap();
        let after_times_at = change_metadata_at(&root, "file", stat.object(), &prepared).unwrap();
        assert_eq!(
            after_times_at.accessed.unwrap().seconds,
            accessed_at.seconds
        );
        assert_eq!(after_times_at.modified.unwrap().seconds, modified.seconds);

        let read_open = open_at(&root, "file", Access::Read).unwrap().0;
        sync_data(&read_open).unwrap();
        drop(read_open);

        create_directory_at(&root, "dir ", 0o755).unwrap();
        let metadata = Object::Directory(open_directory_beneath(&root, "dir ").unwrap());
        assert_eq!(stat_file(&metadata).unwrap().kind, Kind::Directory);
        let times = prepare_file_times(None, Some(modified)).unwrap();
        set_times_file(&metadata, &times).unwrap();
        assert_eq!(stat_file(&metadata).unwrap().modified, Some(modified));
        sync_directory(&metadata).unwrap();
        let inside = create_open_at(
            &metadata,
            "inside",
            Access::Write,
            Disposition::Exclusive,
            0o644,
        )
        .unwrap()
        .0;
        positional::write_all_at(&inside, 0, &[&guest_bytes(b"x")]).unwrap();
        drop(inside);

        link_at(&root, "file", &root, "linked").unwrap();
        let linked = stat_at(&root, "linked").unwrap();
        assert_eq!(linked.identity, stat.identity);
        rename_at(&root, "file", &root, "renamed").unwrap();
        assert!(matches!(stat_at(&root, "file"), Err(FileError(ENOENT))));
        remove_at(&root, "linked", EntryType::NonDirectory).unwrap();
        remove_at(&root, "renamed", EntryType::NonDirectory).unwrap();

        symlink_at(&root, "link", "target").unwrap();
        let link_stat = stat_at(&root, "link").unwrap();
        assert_eq!(link_stat.kind, Kind::SymbolicLink);
        assert_eq!(link_target_at(&root, "link").unwrap(), "target");
        assert!(matches!(
            open_at(&root, "link", Access::Read),
            Err(FileError(ELOOP))
        ));
        assert!(matches!(
            symlink_at(&root, "absolute", "/target"),
            Err(FileError(EPERM))
        ));
        remove_at(&root, "link", EntryType::NonDirectory).unwrap();

        create_open_at(
            &root,
            "readonly",
            Access::ReadWrite,
            Disposition::Exclusive,
            0o444,
        )
        .unwrap();
        assert_eq!(stat_at(&root, "readonly").unwrap().mode, Some(0o100_555));
        let writable = MetadataChanges {
            mode: Some(0o644),
            ..MetadataChanges::default()
        }
        .prepare()
        .unwrap();
        let readonly = stat_at(&root, "readonly").unwrap().object();
        assert_eq!(
            change_metadata_at(&root, "readonly", stat.object(), &writable),
            Err(FileError(ESTALE))
        );
        assert_eq!(stat_at(&root, "readonly").unwrap().mode, Some(0o100_555));
        let changed = change_metadata_at(&root, "readonly", readonly, &writable).unwrap();
        assert_eq!(changed.mode, Some(0o100_755));

        let listing = reopen_directory(&metadata).unwrap();
        let names: Vec<_> = entries(&listing)
            .unwrap()
            .map(|entry| entry.unwrap().name)
            .collect();
        assert_eq!(names, ["inside"]);
        drop(listing);
        rename_at(&root, "dir ", &root, "moved ").unwrap();
        assert_eq!(stat_at(&metadata, "inside").unwrap().size, 1);
        remove_at(&metadata, "inside", EntryType::NonDirectory).unwrap();
        remove_at(&root, "moved ", EntryType::Directory).unwrap();
        assert_eq!(stat_file(&metadata).unwrap().link_count, 0);
        sync_directory(&metadata).unwrap();
        remove_at(&root, "readonly", EntryType::NonDirectory).unwrap();
        assert!(statfs(&root).unwrap().block_size > 0);
    }
}
