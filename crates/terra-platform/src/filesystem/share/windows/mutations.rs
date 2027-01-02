use std::fs::File;
use std::os::windows::io::AsRawHandle as _;

use terra_limits::errno::ENAMETOOLONG;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_DISPOSITION_DELETE, FILE_DISPOSITION_IGNORE_READONLY_ATTRIBUTE,
    FILE_DISPOSITION_INFORMATION, FILE_DISPOSITION_INFORMATION_EX,
    FILE_DISPOSITION_POSIX_SEMANTICS, FILE_INFORMATION_CLASS,
    FILE_RENAME_IGNORE_READONLY_ATTRIBUTE, FILE_RENAME_INFORMATION, FILE_RENAME_INFORMATION_0,
    FILE_RENAME_POSIX_SEMANTICS, FILE_RENAME_REPLACE_IF_EXISTS, FileDispositionInformation,
    FileDispositionInformationEx, FileRenameInformation, FileRenameInformationEx,
    NtSetInformationFile,
};
use windows_sys::Win32::Foundation::{
    STATUS_INVALID_DEVICE_REQUEST, STATUS_INVALID_INFO_CLASS, STATUS_NOT_SUPPORTED,
};
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_READONLY;
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use super::{
    EntryType, FileError, NtError, NtOpen, RelativeName, attribute_tag, file_identity, map_io,
    nt_final_path, open_child,
};

const _: () = assert!(align_of::<FILE_RENAME_INFORMATION>() <= align_of::<u64>());

#[allow(unsafe_code)]
pub(super) fn rename_at(
    old_directory: &File,
    old_name: RelativeName<'_>,
    new_directory: &File,
    new_name: RelativeName<'_>,
) -> Result<(), FileError> {
    let file = open_child(old_directory, old_name, NtOpen::delete_entry())?;
    let mut flags = FILE_RENAME_REPLACE_IF_EXISTS | FILE_RENAME_POSIX_SEMANTICS;
    if let Ok(destination) = open_child(new_directory, new_name, NtOpen::read_attributes()) {
        if is_another_link(&file, &destination).map_err(map_io)? {
            return Ok(());
        }
        // The flag requires write-attributes access to the destination.
        if attribute_tag(&destination).map_err(map_io)?.FileAttributes & FILE_ATTRIBUTE_READONLY
            != 0
        {
            flags |= FILE_RENAME_IGNORE_READONLY_ATTRIBUTE;
        }
    }
    let name = new_name.as_str();
    let name_bytes = name.encode_utf16().count() * size_of::<u16>();
    let size = size_of::<FILE_RENAME_INFORMATION>() + name_bytes;
    let mut buffer = vec![0_u64; size.div_ceil(size_of::<u64>())];
    let information = buffer.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
    let name_length = u32::try_from(name_bytes).map_err(|_| FileError(ENAMETOOLONG))?;

    // SAFETY: the aligned buffer holds the fixed header and all UTF-16 units. The directory
    // remains open through both calls.
    unsafe {
        (&raw mut (*information).Anonymous).write(FILE_RENAME_INFORMATION_0 { Flags: flags });
        (&raw mut (*information).RootDirectory).write(new_directory.as_raw_handle());
        (&raw mut (*information).FileNameLength).write(name_length);
        let destination = (&raw mut (*information).FileName).cast::<u16>();
        for (index, unit) in name.encode_utf16().enumerate() {
            destination.add(index).write(unit);
        }
    }

    when_posix_is_unsupported(
        set_information(&file, FileRenameInformationEx, buffer.as_slice()),
        || {
            // SAFETY: the allocation is still live and the legacy class uses the same header.
            unsafe {
                (&raw mut (*information).Anonymous)
                    .write(FILE_RENAME_INFORMATION_0 { ReplaceIfExists: 1 });
            }
            set_information(&file, FileRenameInformation, buffer.as_slice())
        },
    )
}

/// POSIX keeps both names for the same file, where Windows would remove the old one.
/// A rename that only changes the case of a name finds the same link.
fn is_another_link(file: &File, destination: &File) -> std::io::Result<bool> {
    Ok(file_identity(file)? == file_identity(destination)?
        && nt_final_path(file)? != nt_final_path(destination)?)
}

pub(super) fn remove_at(
    directory: &File,
    name: RelativeName<'_>,
    entry_type: EntryType,
) -> Result<(), FileError> {
    let file = open_child(directory, name, NtOpen::delete_entry())?;
    let tag = attribute_tag(&file).map_err(map_io)?;
    entry_type.validate(tag.FileAttributes, tag.ReparseTag)?;
    delete(&file, entry_type)
}

/// Deletes the entry `file` was opened for, which needs the right to.
pub(super) fn delete(file: &File, entry_type: EntryType) -> Result<(), FileError> {
    let mut flags = FILE_DISPOSITION_DELETE | FILE_DISPOSITION_POSIX_SEMANTICS;
    if entry_type.may_unlink_readonly() {
        flags |= FILE_DISPOSITION_IGNORE_READONLY_ATTRIBUTE;
    }
    let disposition = FILE_DISPOSITION_INFORMATION_EX { Flags: flags };
    when_posix_is_unsupported(
        set_information(file, FileDispositionInformationEx, &disposition),
        || {
            set_information(
                file,
                FileDispositionInformation,
                &FILE_DISPOSITION_INFORMATION { DeleteFile: 1 },
            )
        },
    )
}

fn when_posix_is_unsupported(
    posix: Result<(), NtError>,
    legacy: impl FnOnce() -> Result<(), NtError>,
) -> Result<(), FileError> {
    match posix {
        Err(NtError(
            STATUS_INVALID_INFO_CLASS | STATUS_INVALID_DEVICE_REQUEST | STATUS_NOT_SUPPORTED,
        )) => legacy(),
        result => result,
    }
    .map_err(NtError::into_file_error)
}

#[allow(unsafe_code)]
pub(super) fn set_information<T: ?Sized>(
    file: &File,
    class: FILE_INFORMATION_CLASS,
    information: &T,
) -> Result<(), NtError> {
    use windows_sys::Win32::Foundation::STATUS_INVALID_PARAMETER;

    let mut status = IO_STATUS_BLOCK::default();
    let length =
        u32::try_from(size_of_val(information)).map_err(|_| NtError(STATUS_INVALID_PARAMETER))?;
    // SAFETY: the caller passes the buffer for class. The file is synchronous, so both buffers can
    // be released when NtSetInformationFile returns.
    let result = unsafe {
        NtSetInformationFile(
            file.as_raw_handle(),
            &raw mut status,
            std::ptr::from_ref(information).cast(),
            length,
            class,
        )
    };
    if result < 0 {
        return Err(NtError(result));
    }
    Ok(())
}
