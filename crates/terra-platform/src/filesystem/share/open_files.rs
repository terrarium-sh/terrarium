//! The VM's budget for the files and directories its guest holds open across all shares.

use std::ops::Deref;
use std::sync::Arc;

use terra_limits::MAX_VM_OPEN_FILES;
use terra_limits::errno::ENFILE;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::{FileError, ShareHandle};

/// Open files and directories every VM must be able to hold beside its share roots.
pub const MIN_OPEN_FILES: usize = 3;

#[derive(Clone)]
pub struct OpenFiles(Arc<Semaphore>);

/// A file or directory the guest holds open. Fields drop in order, so the handle closes before its
/// place in the budget is free.
pub struct Opened {
    handle: ShareHandle,
    _permit: Option<OwnedSemaphorePermit>,
}

impl Opened {
    /// A share root, whose place [`OpenFiles`] has set aside from the start.
    #[must_use]
    pub const fn root(handle: ShareHandle) -> Self {
        Self {
            handle,
            _permit: None,
        }
    }
}

impl Deref for Opened {
    type Target = ShareHandle;

    fn deref(&self) -> &ShareHandle {
        &self.handle
    }
}

/// The guest's part of the VM's descriptor limit: 128 plus a quarter stay outside it for disks and
/// the handles an operation opens for itself.
fn capacity_for_limit(limit: u64) -> usize {
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    limit.min(MAX_VM_OPEN_FILES).saturating_sub(128) / 4 * 3
}

/// How many of `capacity` descriptors the roots of `shares` shares leave, if that is enough.
fn places_beside_roots(shares: usize, capacity: usize) -> Option<usize> {
    let places = capacity.checked_sub(shares)?;
    (places >= MIN_OPEN_FILES).then_some(places.min(Semaphore::MAX_PERMITS))
}

impl OpenFiles {
    /// The budget of a VM with `shares` shares, as large as its descriptor limit allows.
    pub fn for_shares(shares: usize) -> Result<Self, String> {
        let limit = crate::filesystem::open_file_limit().unwrap_or(MAX_VM_OPEN_FILES as u64);
        Self::with_capacity(shares, capacity_for_limit(limit))
    }

    /// Each share's root takes one of the `capacity` descriptors.
    pub fn with_capacity(shares: usize, capacity: usize) -> Result<Self, String> {
        let Some(places) = places_beside_roots(shares, capacity) else {
            return Err(format!(
                "the host open-file limit leaves {capacity} descriptors for {shares} share roots and at least {MIN_OPEN_FILES} open files. Raise the limit or mount fewer shares"
            ));
        };
        Ok(Self(Arc::new(Semaphore::new(places))))
    }

    /// Runs `open` if the handle it returns has a place in the budget.
    pub fn open<R>(
        &self,
        open: impl FnOnce() -> Result<(R, ShareHandle), FileError>,
    ) -> Result<(R, Opened), FileError> {
        let permit = Arc::clone(&self.0).try_acquire_owned();
        let permit = permit.map_err(|_| FileError(ENFILE))?;
        let (result, handle) = open()?;
        let opened = Opened {
            handle,
            _permit: Some(permit),
        };
        Ok((result, opened))
    }
}

#[cfg(kani)]
mod proofs;

#[cfg(test)]
mod tests {
    use terra_limits::errno::ENOENT;

    use super::*;
    use crate::filesystem::AccessMode;
    use crate::filesystem::share::{Access, Kind, Location, open_share_root};

    fn open_root(root: &ShareHandle) -> Result<((), ShareHandle), FileError> {
        let location = Location {
            start: root,
            path: "",
            object: root.stat()?.object(),
        };
        assert_eq!(location.object.kind, Kind::Directory);
        Ok(((), location.open(Access::Read, false)?))
    }

    #[test]
    fn reporting_too_many_roots_does_not_overflow() {
        assert!(OpenFiles::with_capacity(usize::MAX, usize::MAX).is_err());
    }

    /// Clones draw on one budget, as the shares of one VM do. Without room nothing is opened, and
    /// a failed open gives its place back.
    #[test]
    fn each_open_file_takes_one_place_until_dropped() {
        let directory = tempfile::tempdir().unwrap();
        let root = open_share_root(&directory.path().canonicalize().unwrap()).unwrap();
        let root = ShareHandle::share_root(root, AccessMode::ReadWrite);
        let open_files = OpenFiles::with_capacity(2, 2 + MIN_OPEN_FILES).unwrap();
        let other_share = open_files.clone();
        let free_places = || open_files.0.available_permits();

        let failed = open_files.open(|| Err::<((), _), _>(FileError(ENOENT)));
        assert_eq!(failed.err(), Some(FileError(ENOENT)));
        assert_eq!(free_places(), MIN_OPEN_FILES);

        let mut held: Vec<_> = (0..MIN_OPEN_FILES)
            .map(|_| open_files.open(|| open_root(&root)).unwrap())
            .collect();
        assert_eq!(free_places(), 0);
        let refused = other_share.open(|| -> Result<((), ShareHandle), _> {
            panic!("opened a file without a place for it")
        });
        assert_eq!(refused.err(), Some(FileError(ENFILE)));
        held.pop();
        other_share.open(|| open_root(&root)).unwrap();
        drop(held);
        assert_eq!(free_places(), MIN_OPEN_FILES);
    }
}
