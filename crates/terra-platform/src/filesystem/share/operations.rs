//! Operations on objects named by an untrusted path. Each path is resolved for one call only, and
//! finding another object than the expected one is a stale location.

use std::fs::File;
use std::ops::Deref;

use terra_limits::MAX_SHARE_PATH_BYTES;
use terra_limits::errno::{
    EACCES, EINVAL, EISDIR, ELOOP, ENAMETOOLONG, ENOENT, ENOTDIR, EOPNOTSUPP, EPERM, ESTALE,
};

use super::{
    Access, Disposition, EntryType, FileError, Kind, MetadataChanges, Object, ObjectId,
    PreparedMetadataChanges, ShareHandle, Stat, ensure_regular_file, native,
};
use crate::filesystem::FilesystemStat;

/// The longest path one native open gets: macOS takes the fewest bytes, 1,024 with the NUL.
/// Under Kani it is short, so that the proofs reach every cut.
const MAX_NATIVE_PATH_BYTES: usize = if cfg!(kani) { 7 } else { 1023 };

/// Where the device last saw an object: its path below the share root or a directory that is open.
/// An empty path is the handle it starts at, whose object is not checked again.
#[derive(Clone, Copy)]
pub struct Location<'a> {
    pub start: &'a ShareHandle,
    pub path: &'a str,
    pub object: ObjectId,
}

/// A directory to name entries in: one that stays open, or one opened for this call.
enum Directory<'a> {
    Kept(&'a File),
    Resolved(File),
}

impl Deref for Directory<'_> {
    type Target = File;

    fn deref(&self) -> &File {
        match self {
            Self::Kept(directory) => directory,
            Self::Resolved(directory) => directory,
        }
    }
}

/// What a rename moved, and what the new name held before.
#[derive(Debug, PartialEq, Eq)]
pub struct RenameOutcome {
    pub moved: ObjectId,
    pub replaced: Option<Stat>,
}

impl<'a> Location<'a> {
    /// The handle that is already open on the object here, if there is one.
    fn kept_handle(&self) -> Option<&'a ShareHandle> {
        self.path.is_empty().then_some(self.start)
    }

    /// The directory at `path` below where this location's own path starts.
    fn directory_at(&self, path: &str) -> Result<Directory<'a>, FileError> {
        let mut directory = Directory::Kept(self.start.directory()?);
        let mut remaining = (!path.is_empty()).then_some(path);
        while let Some(path) = remaining {
            let piece;
            (piece, remaining) = split_native_path(path);
            let opened =
                native::open_directory_beneath(&directory, piece).map_err(stale_if_gone)?;
            directory = Directory::Resolved(opened);
        }
        Ok(directory)
    }

    fn directory(&self) -> Result<Directory<'a>, FileError> {
        if self.object.kind != Kind::Directory {
            return Err(FileError(ENOTDIR));
        }
        self.ensure_path_fits()?;
        let directory = self.directory_at(self.path)?;
        if let Directory::Resolved(resolved) = &directory {
            native::stat_file(resolved)?.ensure_is(self.object)?;
        }
        Ok(directory)
    }

    fn writable_directory(&self) -> Result<Directory<'a>, FileError> {
        self.start.ensure_writable()?;
        self.directory()
    }

    /// The directory that holds this object, and its name there. No operation takes the empty name
    /// of a handle that is already open.
    fn parent(&self) -> Result<(Directory<'a>, &'a str), FileError> {
        self.ensure_path_fits()?;
        // The proofs run out of memory on `rsplit_once`.
        let (parent, name) = match self.path.as_bytes().iter().rposition(|byte| *byte == b'/') {
            Some(0) => return Err(FileError(EINVAL)),
            Some(end) => (&self.path[..end], &self.path[end + 1..]),
            None => ("", self.path),
        };
        Ok((self.directory_at(parent)?, name))
    }

    const fn ensure_path_fits(&self) -> Result<(), FileError> {
        if self.path.len() > MAX_SHARE_PATH_BYTES {
            return Err(FileError(ENAMETOOLONG));
        }
        Ok(())
    }

    /// The directory that holds this object, its name there and its state, if it is still there.
    fn current_entry(&self) -> Result<(Directory<'a>, &'a str, Stat), FileError> {
        let (directory, name) = self.parent()?;
        let stat = native::stat_at(&directory, name).map_err(stale_if_gone)?;
        stat.ensure_is(self.object)?;
        Ok((directory, name, stat))
    }

    pub fn stat(&self) -> Result<Stat, FileError> {
        match self.kept_handle() {
            Some(handle) => handle.stat(),
            None => self.current_entry().map(|(_, _, stat)| stat),
        }
    }

    pub fn statfs(&self) -> Result<FilesystemStat, FileError> {
        if let Some(handle) = self.kept_handle() {
            return native::statfs(&handle.object);
        }
        let directory = if self.object.kind == Kind::Directory {
            self.directory()?
        } else {
            self.current_entry()?.0
        };
        native::statfs(&directory)
    }

    pub fn lookup(&self, name: &str) -> Result<Stat, FileError> {
        native::stat_at(&*self.directory()?, name)
    }

    /// Opens the expected file before anything may change it, so a file that took its place stays
    /// untouched.
    fn open_file(&self, access: Access) -> Result<File, FileError> {
        ensure_regular_file(self.object.kind)?;
        if access.writes() {
            self.start.ensure_writable()?;
        }
        let (directory, name) = self.parent()?;
        let (file, stat) = native::create_open_at(&directory, name, access, Disposition::Open, 0)
            .map_err(stale_if_gone)?;
        stat.ensure_is(self.object)?;
        Ok(file)
    }

    /// Opens the file here, or the directory to list it.
    pub fn open(&self, access: Access, truncate: bool) -> Result<ShareHandle, FileError> {
        ensure_may_truncate(access, truncate)?;
        let object = if self.object.kind == Kind::Directory {
            if access.writes() {
                return Err(FileError(EISDIR));
            }
            Object::Directory(native::reopen_directory(&*self.directory()?)?)
        } else {
            let file = self.open_file(access)?;
            if truncate {
                file.set_len(0).map_err(native::map_io)?;
            }
            Object::File(file)
        };
        Ok(self.start.opened_below(object))
    }

    pub fn create(
        &self,
        name: &str,
        access: Access,
        disposition: Disposition,
        truncate: bool,
        mode: u32,
    ) -> Result<(Stat, ShareHandle), FileError> {
        ensure_may_truncate(access, truncate)?;
        let directory = self.writable_directory()?;
        let (file, mut stat) = native::create_open_at(&directory, name, access, disposition, mode)?;
        if truncate {
            file.set_len(0).map_err(native::map_io)?;
            stat = native::stat_file(&file)?;
        }
        Ok((stat, self.start.opened_below(Object::File(file))))
    }

    pub fn mkdir(&self, name: &str, mode: u32) -> Result<Stat, FileError> {
        native::create_directory_at(&*self.writable_directory()?, name, mode)
    }

    pub fn set_attributes(
        &self,
        size: Option<u64>,
        changes: &MetadataChanges,
    ) -> Result<Stat, FileError> {
        self.start.ensure_writable()?;
        let mut changes = changes.prepare()?;
        if size.is_some_and(|size| i64::try_from(size).is_err()) {
            return Err(FileError(EINVAL));
        }
        if let Some(handle) = self.kept_handle() {
            return change_opened(&handle.object, size, &changes);
        }
        if size.is_none() {
            return self.change_metadata(&changes);
        }
        let writer = match self.open_file(Access::Write) {
            Err(FileError(EACCES)) if changes.mode.is_some_and(is_owner_writable) => {
                let mode = changes.mode.take();
                self.change_metadata(&PreparedMetadataChanges { mode, times: None })?;
                self.open_file(Access::Write)?
            }
            opened => opened?,
        };
        change_opened(&Object::File(writer), size, &changes)
    }

    /// The caller has checked that the share is writable.
    fn change_metadata(&self, changes: &PreparedMetadataChanges) -> Result<Stat, FileError> {
        let (directory, name) = self.parent()?;
        native::change_metadata_at(&directory, name, self.object, changes).map_err(stale_if_missing)
    }

    pub fn readlink(&self) -> Result<String, FileError> {
        if self.object.kind != Kind::SymbolicLink {
            return Err(FileError(EINVAL));
        }
        let (directory, name) = self.parent()?;
        native::readlink_at(&directory, name, self.object).map_err(stale_if_missing)
    }

    pub fn symlink(&self, name: &str, link_target: &str) -> Result<Stat, FileError> {
        native::symlink_at(&*self.writable_directory()?, name, link_target)
    }

    /// Gives the object here the further name `name` in `parent`.
    pub fn link(&self, parent: &Self, name: &str) -> Result<Stat, FileError> {
        if self.object.kind == Kind::Directory {
            return Err(FileError(EPERM));
        }
        self.start.ensure_same_share(parent.start)?;
        let directory = parent.writable_directory()?;
        let (source_directory, source_name, _) = self.current_entry()?;
        native::link_at(&source_directory, source_name, &directory, name)?;
        // overlayfs gives a file it copies up for its first link another identity.
        native::stat_at(&directory, name)
    }

    /// Moves the entry `name` of this directory to `new_name` in `new_parent`.
    pub fn rename(
        &self,
        name: &str,
        new_parent: &Self,
        new_name: &str,
    ) -> Result<RenameOutcome, FileError> {
        self.start.ensure_same_share(new_parent.start)?;
        let directory = self.writable_directory()?;
        let resolved_new_parent = if std::ptr::eq(self.start, new_parent.start)
            && self.path == new_parent.path
            && self.object == new_parent.object
        {
            None
        } else {
            Some(new_parent.writable_directory()?)
        };
        let new_directory = resolved_new_parent.as_deref().unwrap_or(&directory);
        let moved = native::stat_at(&directory, name)?.object();
        let replaced = match native::stat_at(new_directory, new_name) {
            Ok(stat) => Some(stat),
            Err(FileError(ENOENT)) => None,
            Err(error) => return Err(error),
        };
        native::rename_at(&directory, name, new_directory, new_name)?;
        Ok(RenameOutcome { moved, replaced })
    }

    /// Returns what `name` held.
    pub fn remove(&self, name: &str, entry_type: EntryType) -> Result<Stat, FileError> {
        let directory = self.writable_directory()?;
        let removed = native::stat_at(&directory, name)?;
        native::remove_at(&directory, name, entry_type)?;
        Ok(removed)
    }
}

const fn ensure_may_truncate(access: Access, truncate: bool) -> Result<(), FileError> {
    if truncate && !access.writes() {
        return Err(FileError(EPERM));
    }
    Ok(())
}

/// The caller has checked that the share is writable.
fn change_opened(
    object: &Object,
    size: Option<u64>,
    changes: &PreparedMetadataChanges,
) -> Result<Stat, FileError> {
    if size.is_some() && matches!(object, Object::Directory(_)) {
        return Err(FileError(EISDIR));
    }
    if let Some(mode) = changes.mode {
        native::set_mode_file(object, mode)?;
    }
    if let Some(size) = size {
        object.set_len(size).map_err(native::map_io)?;
    }
    if let Some(times) = &changes.times {
        native::set_times_file(object, times)?;
    }
    native::stat_file(object)
}

const fn is_owner_writable(mode: u32) -> bool {
    mode & 0o200 != 0
}

const fn stale_if_missing(error: FileError) -> FileError {
    match error {
        FileError(ENOENT) => FileError(ESTALE),
        error => error,
    }
}

/// Maps a failure to reach an object at its recorded location, where an object that is gone or
/// replaced is stale.
const fn stale_if_gone(error: FileError) -> FileError {
    match error {
        FileError(ENOENT | ENOTDIR | ELOOP | EISDIR | EOPNOTSUPP) => FileError(ESTALE),
        error => error,
    }
}

/// Splits off the longest run of whole names that one native open takes.
fn split_native_path(path: &str) -> (&str, Option<&str>) {
    let Some(head) = path.as_bytes().get(..=MAX_NATIVE_PATH_BYTES) else {
        return (path, None);
    };
    match head.iter().rposition(|byte| *byte == b'/') {
        Some(end) => (&path[..end], Some(&path[end + 1..])),
        None => (path, None),
    }
}

#[cfg(all(kani, unix))]
mod proofs;

#[cfg(test)]
mod tests;
