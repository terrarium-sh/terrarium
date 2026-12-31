//! Virtual share descriptors, reopened by name within one VM-wide budget of host descriptors.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use super::share::{
    Access, DirectoryEntry, Disposition, FileError, FileId, Kind, ShareHandle, Stat, Time,
};
use crate::filesystem::FilesystemStat;
use terra_limits::MAX_DIRECTORY_LISTING_BYTES;

/// Host descriptors one operation holds at once: two resolved parents and the next walk step.
pub const MIN_OPERATION_DESCRIPTORS: usize = 3;
/// Sweeps a resident may go unused before it closes.
const IDLE_EXPIRY_SWEEPS: u64 = 3;
const SWEEP_INTERVAL: Duration = Duration::from_secs(1);
/// Live descriptors per share, counting ancestors that only their children keep alive.
const MAX_LIVE_DESCRIPTORS: usize = 4 * terra_limits::MAX_SHARE_NODES;

/// One VM's shares and the budget of host descriptors they all draw on. Directories stay open
/// after use until they idle out or another share needs their descriptor.
pub struct SharePool {
    roots: Vec<(Arc<ShareHandle>, FileId)>,
    budget: usize,
    open: Arc<AtomicUsize>,
    residents: Mutex<HashMap<u64, Resident>>,
    next_id: AtomicU64,
    sweeps: AtomicU64,
    is_sweeping: AtomicBool,
}

/// A directory kept open for later walks; any other holder of `file` pins it.
struct Resident {
    file: Arc<HostFile>,
    last_used_sweep: u64,
}

/// One unit of the pool's budget, returned when dropped.
struct Charge(Arc<AtomicUsize>);

impl Drop for Charge {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A host descriptor: a share root, counted once when the pool starts, or one that holds its
/// charge until it closes (fields drop in order, so the file closes first).
enum HostFile {
    Root(Arc<ShareHandle>),
    Charged(ShareHandle, Charge),
}

impl std::ops::Deref for HostFile {
    type Target = ShareHandle;

    fn deref(&self) -> &ShareHandle {
        match self {
            Self::Root(file) => file,
            Self::Charged(file, _) => file,
        }
    }
}

/// The pool's part of the VM's descriptor limit: 128 plus a quarter stay outside it for disks
/// and the short-lived handles platform calls open themselves.
#[must_use]
fn capacity_for_limit(limit: u64) -> usize {
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    limit
        .min(terra_limits::MAX_VM_OPEN_FILES)
        .saturating_sub(128)
        / 4
        * 3
}

impl SharePool {
    pub fn new(roots: Vec<Arc<ShareHandle>>) -> Result<Arc<Self>, String> {
        let limit =
            crate::filesystem::open_file_limit().unwrap_or(terra_limits::MAX_VM_OPEN_FILES as u64);
        Self::with_capacity(roots, capacity_for_limit(limit))
    }

    pub fn with_capacity(
        roots: Vec<Arc<ShareHandle>>,
        capacity: usize,
    ) -> Result<Arc<Self>, String> {
        let needed = roots.len() + MIN_OPERATION_DESCRIPTORS;
        if capacity < needed {
            return Err(format!(
                "the host open-file limit leaves {capacity} share descriptors, but {} shares need {needed}; raise the limit or mount fewer shares",
                roots.len()
            ));
        }
        let roots = roots
            .into_iter()
            .enumerate()
            .map(|(index, root)| {
                let stat = root
                    .stat()
                    .map_err(|error| format!("share {index}: {error:?}"))?;
                Ok((root, stat.identity))
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(Arc::new(Self {
            open: Arc::new(AtomicUsize::new(roots.len())),
            roots,
            budget: capacity,
            residents: Mutex::default(),
            next_id: AtomicU64::new(0),
            sweeps: AtomicU64::new(0),
            is_sweeping: AtomicBool::new(false),
        }))
    }

    /// The root of share `share_index`, the first descriptor of its device.
    pub fn root(self: Arc<Self>, share_index: usize) -> Arc<Descriptor> {
        let (root_file, identity) = self.roots[share_index].clone();
        let share = Arc::new(Share {
            pool: Arc::clone(&self),
            root: Arc::new(HostFile::Root(root_file)),
            descriptors: Mutex::default(),
        });
        let root = Arc::new(Descriptor {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            identity,
            kind: Kind::Directory,
            generation: AtomicU64::new(0),
            location: Mutex::new(None),
            open_files: Mutex::default(),
            share: Arc::clone(&share),
        });
        lock(&share.descriptors)
            .0
            .insert(identity, Arc::downgrade(&root));
        root
    }

    /// Charges one host descriptor. A spent budget closes the least recently used sixteenth of the
    /// idle directories, so a walk past the budget scans them once per batch, not once per step.
    fn charge(&self) -> Result<Charge, FileError> {
        let is_reserved = self
            .open
            .try_update(Ordering::AcqRel, Ordering::Acquire, |open| {
                (open < self.budget).then_some(open + 1)
            })
            .is_ok();
        if is_reserved {
            return Ok(Charge(Arc::clone(&self.open)));
        }
        self.evict_idle_resident()
            .ok_or(FileError::DescriptorBudget)
    }

    fn evict_idle_resident(&self) -> Option<Charge> {
        let evicted = {
            let mut residents = lock(&self.residents);
            let mut idle = residents
                .iter()
                .filter(|(_, resident)| is_idle(resident))
                .map(|(&id, resident)| (resident.last_used_sweep, id))
                .collect::<Vec<_>>();
            idle.sort_unstable();
            idle.truncate(idle.len().div_ceil(16));
            idle.into_iter()
                .filter_map(|(_, id)| residents.remove(&id))
                .collect::<Vec<_>>()
        };
        evicted
            .into_iter()
            .find_map(|resident| match Arc::into_inner(resident.file)? {
                HostFile::Charged(file, charge) => {
                    drop(file);
                    Some(charge)
                }
                HostFile::Root(_) => None,
            })
    }

    fn borrow_resident(&self, id: u64) -> Option<Arc<HostFile>> {
        let mut residents = lock(&self.residents);
        let resident = residents.get_mut(&id)?;
        resident.last_used_sweep = self.sweeps.load(Ordering::Relaxed);
        Some(Arc::clone(&resident.file))
    }

    /// Keeps a reopened directory for later walks; if another walk kept one first or
    /// `descriptor`'s generation changed meanwhile, `file` closes.
    fn keep_resident(
        self: &Arc<Self>,
        descriptor: &Descriptor,
        expected_generation: u64,
        file: HostFile,
    ) -> Arc<HostFile> {
        let file = Arc::new(file);
        let mut residents = lock(&self.residents);
        if descriptor.generation.load(Ordering::Acquire) != expected_generation {
            drop(residents);
            return file;
        }
        let kept = Arc::clone(
            &residents
                .entry(descriptor.id)
                .or_insert_with(|| Resident {
                    file: Arc::clone(&file),
                    last_used_sweep: self.sweeps.load(Ordering::Relaxed),
                })
                .file,
        );
        drop(residents);
        self.start_sweeping();
        kept
    }

    /// Starts the sweeper unless one runs; outside a runtime, a later call starts it.
    fn start_sweeping(self: &Arc<Self>) {
        if !self.is_sweeping.swap(true, Ordering::AcqRel) {
            match tokio::runtime::Handle::try_current() {
                Ok(runtime) => drop(runtime.spawn(sweep_idle_residents(Arc::downgrade(self)))),
                Err(_) => self.is_sweeping.store(false, Ordering::Release),
            }
        }
    }

    /// Counts one sweep and takes out the residents idle for [`IDLE_EXPIRY_SWEEPS`] of them. The
    /// flag is true once none remain, which also stops the sweeping.
    fn expire_idle_residents(&self) -> (Vec<Resident>, bool) {
        let sweeps = self.sweeps.fetch_add(1, Ordering::Relaxed) + 1;
        let mut residents = lock(&self.residents);
        let expired = residents
            .extract_if(|_, resident| {
                is_idle(resident)
                    && sweeps.saturating_sub(resident.last_used_sweep) >= IDLE_EXPIRY_SWEEPS
            })
            .map(|(_, resident)| resident)
            .collect::<Vec<_>>();
        let is_empty = residents.is_empty();
        if is_empty {
            self.is_sweeping.store(false, Ordering::Release);
        }
        (expired, is_empty)
    }

    /// Drops `descriptor` from the residents now; [`Closing::IdleOnly`] spares one something
    /// else holds open. Bumping `generation` under the lock keeps a walk that started earlier
    /// from re-inserting it.
    fn close_resident(&self, descriptor: &Descriptor, closing: Closing) {
        let mut residents = lock(&self.residents);
        descriptor.generation.fetch_add(1, Ordering::Release);
        let closed = match closing {
            Closing::IdleOnly if !residents.get(&descriptor.id).is_some_and(is_idle) => None,
            Closing::IdleOnly | Closing::Evict => residents.remove(&descriptor.id),
        };
        drop(residents);
        drop(closed);
    }
}

#[derive(Clone, Copy)]
enum Closing {
    IdleOnly,
    Evict,
}

fn is_idle(resident: &Resident) -> bool {
    Arc::strong_count(&resident.file) == 1
}

/// Closes directories left idle for [`IDLE_EXPIRY_SWEEPS`] sweeps, sweeping only while any stay
/// open.
async fn sweep_idle_residents(pool: Weak<SharePool>) {
    loop {
        tokio::time::sleep(SWEEP_INTERVAL).await;
        let Some(pool) = pool.upgrade() else {
            return;
        };
        let (expired, is_empty) = pool.expire_idle_residents();
        if !expired.is_empty() {
            drop(tokio::task::spawn_blocking(move || drop(expired)));
        }
        if is_empty {
            return;
        }
    }
}

/// One mounted grant.
struct Share {
    pool: Arc<SharePool>,
    root: Arc<HostFile>,
    descriptors: Mutex<Descriptors>,
}

/// A share's live descriptors by host identity; holding its lock serializes relocations.
#[derive(Default)]
struct Descriptors(HashMap<FileId, Weak<Descriptor>>);

impl Descriptors {
    fn find(&self, identity: FileId) -> Option<Arc<Descriptor>> {
        self.0.get(&identity).and_then(Weak::upgrade)
    }

    /// Refuses an operation that may add a descriptor past [`MAX_LIVE_DESCRIPTORS`], before it
    /// changes the host. Operations running side by side can each still add one.
    fn ensure_room(&mut self) -> Result<(), FileError> {
        if self.0.len() >= MAX_LIVE_DESCRIPTORS {
            self.0.retain(|_, entry| entry.strong_count() > 0);
            if self.0.len() >= MAX_LIVE_DESCRIPTORS {
                return Err(FileError::LogicalCapacity);
            }
        }
        Ok(())
    }

    /// Records `parent`/`name` as where `identity` lives, unless that makes it its own ancestor.
    fn relocate(&mut self, identity: FileId, parent: &Arc<Descriptor>, name: &str) {
        let Some(descriptor) = self.find(identity) else {
            return;
        };
        if lock(&descriptor.location)
            .as_ref()
            .is_some_and(|location| Arc::ptr_eq(&location.parent, parent) && location.name == name)
        {
            return;
        }
        if descriptor.kind == Kind::Directory && lies_at_or_below(parent, &descriptor) {
            return;
        }
        *lock(&descriptor.location) = Some(Location {
            parent: Arc::clone(parent),
            name: name.to_owned(),
        });
    }
}

fn lies_at_or_below(start: &Arc<Descriptor>, ancestor: &Arc<Descriptor>) -> bool {
    let mut current = Some(Arc::clone(start));
    while let Some(descriptor) = current {
        if Arc::ptr_eq(&descriptor, ancestor) {
            return true;
        }
        current = lock(&descriptor.location)
            .as_ref()
            .map(|location| Arc::clone(&location.parent));
    }
    false
}

/// A host object the guest names, reopened from its recorded location whenever no open host
/// descriptor holds it.
pub struct Descriptor {
    share: Arc<Share>,
    id: u64,
    identity: FileId,
    kind: Kind,
    generation: AtomicU64,
    /// `None` marks the share root.
    location: Mutex<Option<Location>>,
    open_files: Mutex<Vec<Weak<Opened>>>,
}

struct Location {
    parent: Arc<Descriptor>,
    name: String,
}

impl Drop for Descriptor {
    /// Releases a deep chain of otherwise unreferenced parents one at a time, not recursively.
    fn drop(&mut self) {
        if self.kind == Kind::Directory {
            self.share.pool.close_resident(self, Closing::Evict);
        }
        let mut location = take_location(self);
        while let Some(Location { parent, .. }) = location {
            location = Arc::into_inner(parent).and_then(|mut parent| take_location(&mut parent));
        }
    }
}

fn take_location(descriptor: &mut Descriptor) -> Option<Location> {
    descriptor
        .location
        .get_mut()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
}

/// One open of a descriptor: a file open owns its host descriptor, a directory open pins the
/// resident one.
pub struct Opened {
    descriptor: Arc<Descriptor>,
    access: Access,
    file: Arc<HostFile>,
}

impl Descriptor {
    pub fn lookup(self: &Arc<Self>, name: &str) -> Result<(Arc<Self>, Stat), FileError> {
        let directory = self.resolve_directory()?;
        let stat = self.size_link(&directory, name, directory.stat_at(name)?);
        lock(&self.share.descriptors).ensure_room()?;
        Ok((self.intern_child(&stat, name), stat))
    }

    pub fn stat(self: &Arc<Self>) -> Result<Stat, FileError> {
        if let Some(file) = self.held_file() {
            return file.stat();
        }
        let (directory, name, stat) = self.locate()?;
        Ok(self.size_link(&directory, &name, stat))
    }

    /// Windows reports links without a size; the guest sizes readlink buffers from it, and Git
    /// takes a link of size 0 for an empty one. A link whose target cannot be read keeps size 0.
    fn size_link(&self, directory: &ShareHandle, name: &str, mut stat: Stat) -> Stat {
        if stat.kind == Kind::SymbolicLink
            && stat.size == 0
            && let Ok(target) = self.share.root.readlink_at(directory, name)
        {
            stat.size = target.len() as u64;
        }
        stat
    }

    pub fn open(
        self: &Arc<Self>,
        access: Access,
        truncate: bool,
    ) -> Result<Arc<Opened>, FileError> {
        if truncate && !access.writes() {
            return Err(FileError::NotPermitted);
        }
        let file = self.reopen(access)?;
        if truncate {
            file.set_size(0)?;
        }
        Ok(self.track_open(access, Arc::new(file)))
    }

    pub fn open_directory(self: &Arc<Self>) -> Result<Arc<Opened>, FileError> {
        let file = self.resolve_directory()?;
        Ok(self.track_open(Access::Read, file))
    }

    pub fn create(
        self: &Arc<Self>,
        name: &str,
        access: Access,
        disposition: Disposition,
        truncate: bool,
        mode: u32,
    ) -> Result<(Arc<Self>, Stat, Arc<Opened>), FileError> {
        if truncate && !access.writes() {
            return Err(FileError::NotPermitted);
        }
        let directory = self.resolve_directory()?;
        lock(&self.share.descriptors).ensure_room()?;
        let charge = self.share.pool.charge()?;
        let (file, mut stat) = directory.create_open_at(name, access, disposition, mode)?;
        if truncate {
            file.set_size(0)?;
            stat = file.stat()?;
        }
        let created = self.intern_child(&stat, name);
        let opened = created.track_open(access, Arc::new(HostFile::Charged(file, charge)));
        Ok((created, stat, opened))
    }

    pub fn mkdir(self: &Arc<Self>, name: &str, mode: u32) -> Result<(Arc<Self>, Stat), FileError> {
        let directory = self.resolve_directory()?;
        lock(&self.share.descriptors).ensure_room()?;
        let charge = self.share.pool.charge()?;
        directory.create_directory_at(name, mode)?;
        let file = open_walkable_directory(&directory, name)?;
        // mkdirat applied the host umask; the guest already applied its own. A host filesystem
        // that cannot hold modes refuses the change and leaves the directory as made.
        match file.set_mode(mode) {
            Ok(()) | Err(FileError::Unsupported | FileError::NotPermitted) => {}
            Err(error) => return Err(error),
        }
        let stat = file.stat()?;
        if stat.kind != Kind::Directory {
            return Err(FileError::Stale);
        }
        let created = self.intern_child(&stat, name);
        self.share
            .pool
            .keep_resident(&created, 0, HostFile::Charged(file, charge));
        Ok((created, stat))
    }

    /// Applies whichever of mode, size and times are given, in that order.
    pub fn set_attributes(
        self: &Arc<Self>,
        mode: Option<u32>,
        size: Option<u64>,
        accessed: Option<Time>,
        modified: Option<Time>,
    ) -> Result<Stat, FileError> {
        if let Some(mode) = mode {
            self.set_mode(mode)?;
        }
        if let Some(size) = size {
            self.set_size(size)?;
        }
        if accessed.is_some() || modified.is_some() {
            self.set_times(accessed, modified)?;
        }
        self.stat()
    }

    fn set_mode(self: &Arc<Self>, mode: u32) -> Result<(), FileError> {
        match self.kind {
            Kind::RegularFile | Kind::Directory => {}
            Kind::SymbolicLink => return Err(FileError::Access),
            Kind::BlockDevice | Kind::CharacterDevice | Kind::Fifo | Kind::Socket | Kind::Other => {
                return Err(FileError::Unsupported);
            }
        }
        if let Some(file) = self.held_file() {
            match file.set_mode(mode) {
                Err(FileError::Access | FileError::Unsupported) => {}
                result => return result,
            }
        }
        let (directory, name, _) = self.locate()?;
        directory.set_mode_at(&name, mode)
    }

    fn set_size(self: &Arc<Self>, size: u64) -> Result<(), FileError> {
        if self.kind != Kind::RegularFile {
            return Err(FileError::Unsupported);
        }
        let file = match self.find_open_file(Access::writes) {
            Some(file) => file,
            None => Arc::new(self.reopen(Access::Write)?),
        };
        file.set_size(size)
    }

    fn set_times(
        self: &Arc<Self>,
        accessed: Option<Time>,
        modified: Option<Time>,
    ) -> Result<(), FileError> {
        if let Some(file) = self.held_file() {
            match file.set_times(accessed, modified) {
                Err(FileError::Access | FileError::Unsupported) => {}
                result => return result,
            }
        }
        let (directory, name, _) = self.locate()?;
        directory.set_times_at(&name, accessed, modified)
    }

    pub fn readlink(self: &Arc<Self>) -> Result<String, FileError> {
        if self.kind != Kind::SymbolicLink {
            return Err(FileError::Invalid);
        }
        let (directory, name, _) = self.locate()?;
        self.share.root.readlink_at(&directory, &name)
    }

    pub fn symlink(
        self: &Arc<Self>,
        name: &str,
        target: &str,
    ) -> Result<(Arc<Self>, Stat), FileError> {
        let directory = self.resolve_directory()?;
        lock(&self.share.descriptors).ensure_room()?;
        self.share.root.symlink_at(&directory, name, target)?;
        let stat = directory.stat_at(name).map_err(map_record_error)?;
        if stat.kind != Kind::SymbolicLink {
            return Err(FileError::Stale);
        }
        let stat = self.size_link(&directory, name, stat);
        Ok((self.intern_child(&stat, name), stat))
    }

    /// Links this object under `parent` as `name`, where it is then looked for first.
    pub fn link(self: &Arc<Self>, parent: &Arc<Self>, name: &str) -> Result<Stat, FileError> {
        if self.kind == Kind::Directory {
            return Err(FileError::NotPermitted);
        }
        let (source, source_name, _) = self.locate()?;
        let directory = parent.resolve_directory()?;
        source.link_at(&source_name, &directory, name)?;
        let stat = directory.stat_at(name).map_err(map_record_error)?;
        self.verify(&stat)?;
        lock(&self.share.descriptors).relocate(self.identity, parent, name);
        Ok(self.size_link(&directory, name, stat))
    }

    pub fn rename(
        self: &Arc<Self>,
        name: &str,
        new_parent: &Arc<Self>,
        new_name: &str,
    ) -> Result<(), FileError> {
        let directory = self.resolve_directory()?;
        let new_directory = new_parent.resolve_directory()?;
        let moved = directory.stat_at(name)?;
        let overwritten = self
            .cached_directory_at(&new_directory, new_name)
            .filter(|overwritten| overwritten.identity != moved.identity);
        self.close_idle_residents_below(Some(moved.identity), overwritten.as_ref());
        directory.rename_at(name, &new_directory, new_name)?;
        lock(&self.share.descriptors).relocate(moved.identity, new_parent, new_name);
        if let Some(overwritten) = overwritten {
            self.evict_removed_directory(&overwritten);
        }
        Ok(())
    }

    pub fn unlink(self: &Arc<Self>, name: &str) -> Result<(), FileError> {
        let directory = self.resolve_directory()?;
        directory.unlink_file_at(name)
    }

    pub fn rmdir(self: &Arc<Self>, name: &str) -> Result<(), FileError> {
        let directory = self.resolve_directory()?;
        let removed = self.cached_directory_at(&directory, name);
        self.close_idle_residents_below(None, removed.as_ref());
        directory.remove_directory_at(name)?;
        if let Some(removed) = removed {
            self.evict_removed_directory(&removed);
        }
        Ok(())
    }

    pub fn statfs(self: &Arc<Self>) -> Result<FilesystemStat, FileError> {
        let file = match self.held_file() {
            Some(file) => file,
            None if self.kind == Kind::Directory => self.resolve_directory()?,
            None => self.locate()?.0,
        };
        file.statfs()
    }

    fn cached_directory_at(&self, directory: &ShareHandle, name: &str) -> Option<Arc<Self>> {
        let stat = directory.stat_at(name).ok()?;
        lock(&self.share.descriptors)
            .find(stat.identity)
            .filter(|descriptor| descriptor.kind == Kind::Directory)
    }

    /// On Windows, open directory handles can block a rename or removal of an ancestor.
    fn close_idle_residents_below(&self, moved: Option<FileId>, removed: Option<&Arc<Self>>) {
        if !cfg!(windows) {
            return;
        }
        let descriptors = lock(&self.share.descriptors);
        let moved_directory = moved
            .and_then(|id| descriptors.find(id))
            .filter(|descriptor| descriptor.kind == Kind::Directory);
        let roots = [moved_directory.as_ref(), removed];
        if roots.iter().all(Option::is_none) {
            return;
        }
        let candidates = descriptors
            .0
            .values()
            .filter_map(Weak::upgrade)
            .collect::<Vec<_>>();
        let matching = candidates
            .iter()
            .filter(|descriptor| {
                descriptor.kind == Kind::Directory
                    && roots
                        .iter()
                        .flatten()
                        .any(|root| lies_at_or_below(descriptor, root))
            })
            .collect::<Vec<_>>();
        drop(descriptors);
        for descriptor in matching {
            self.share
                .pool
                .close_resident(descriptor, Closing::IdleOnly);
        }
    }

    /// Forgets a directory the host just removed or overwrote, so its name can be reused and no
    /// walk reaches the unlinked handle. The descriptor keeps its location, so resolving it later
    /// re-verifies whatever is at that name by identity.
    fn evict_removed_directory(&self, removed: &Self) {
        let mut descriptors = lock(&self.share.descriptors);
        if descriptors
            .0
            .get(&removed.identity)
            .is_some_and(|entry| std::ptr::eq(entry.as_ptr(), removed))
        {
            descriptors.0.remove(&removed.identity);
        }
        drop(descriptors);
        self.share.pool.close_resident(removed, Closing::Evict);
    }

    fn location(&self) -> Option<(Arc<Self>, String)> {
        lock(&self.location)
            .as_ref()
            .map(|location| (Arc::clone(&location.parent), location.name.clone()))
    }

    fn verify(&self, stat: &Stat) -> Result<(), FileError> {
        if stat.identity == self.identity && stat.kind == self.kind {
            Ok(())
        } else {
            Err(FileError::Stale)
        }
    }

    /// A host descriptor already open on this object: the share root, its resident directory or
    /// a file open, which still reaches the file once it is unlinked.
    fn held_file(&self) -> Option<Arc<HostFile>> {
        if lock(&self.location).is_none() {
            return Some(Arc::clone(&self.share.root));
        }
        self.share
            .pool
            .borrow_resident(self.id)
            .or_else(|| self.find_open_file(|_| true))
    }

    fn find_open_file(&self, suits: impl Fn(Access) -> bool) -> Option<Arc<HostFile>> {
        lock(&self.open_files)
            .iter()
            .filter_map(Weak::upgrade)
            .find(|opened| suits(opened.access))
            .map(|opened| Arc::clone(&opened.file))
    }

    /// This object's parent directory and name, checked to still hold this object.
    fn locate(&self) -> Result<(Arc<HostFile>, String, Stat), FileError> {
        let (parent, name) = self.location().ok_or(FileError::Access)?;
        let directory = parent.resolve_directory()?;
        let stat = directory.stat_at(&name).map_err(map_record_error)?;
        self.verify(&stat)?;
        Ok((directory, name, stat))
    }

    /// A fresh open of this regular file at its recorded location.
    fn reopen(&self, access: Access) -> Result<HostFile, FileError> {
        match self.kind {
            Kind::RegularFile => {}
            Kind::Directory => return Err(FileError::IsDirectory),
            Kind::SymbolicLink
            | Kind::BlockDevice
            | Kind::CharacterDevice
            | Kind::Fifo
            | Kind::Socket
            | Kind::Other => return Err(FileError::Unsupported),
        }
        let (parent, name) = self.location().ok_or(FileError::IsDirectory)?;
        let directory = parent.resolve_directory()?;
        let charge = self.share.pool.charge()?;
        let (file, stat) = directory.open_at(&name, access).map_err(map_record_error)?;
        let file = HostFile::Charged(file, charge);
        self.verify(&stat)?;
        Ok(file)
    }

    /// This directory's host descriptor, reopened one step at a time below its nearest open
    /// ancestor.
    fn resolve_directory(self: &Arc<Self>) -> Result<Arc<HostFile>, FileError> {
        if self.kind != Kind::Directory {
            return Err(FileError::NotDirectory);
        }
        let pool = &self.share.pool;
        let mut closed = Vec::new();
        let mut descriptor = Arc::clone(self);
        let mut file = loop {
            let Some((parent, name)) = descriptor.location() else {
                break Arc::clone(&self.share.root);
            };
            if let Some(file) = pool.borrow_resident(descriptor.id) {
                break file;
            }
            closed.push((descriptor, name));
            descriptor = parent;
        };
        while let Some((descriptor, name)) = closed.pop() {
            let generation = descriptor.generation.load(Ordering::Acquire);
            let charge = pool.charge()?;
            let reopened = open_walkable_directory(&file, &name).map_err(map_record_error)?;
            let reopened = HostFile::Charged(reopened, charge);
            descriptor.verify(&reopened.stat()?)?;
            file = pool.keep_resident(&descriptor, generation, reopened);
        }
        Ok(file)
    }

    /// The descriptor of the object `stat` found at `name`; a live one moves here, so its
    /// children follow it. Callers check [`Descriptors::ensure_room`] first.
    fn intern_child(self: &Arc<Self>, stat: &Stat, name: &str) -> Arc<Self> {
        let mut descriptors = lock(&self.share.descriptors);
        if let Some(child) = descriptors
            .find(stat.identity)
            .filter(|child| child.kind == stat.kind)
        {
            descriptors.relocate(stat.identity, self, name);
            return child;
        }
        let child = Arc::new(Self {
            share: Arc::clone(&self.share),
            id: self.share.pool.next_id.fetch_add(1, Ordering::Relaxed),
            identity: stat.identity,
            kind: stat.kind,
            generation: AtomicU64::new(0),
            location: Mutex::new(Some(Location {
                parent: Arc::clone(self),
                name: name.to_owned(),
            })),
            open_files: Mutex::default(),
        });
        descriptors.0.insert(child.identity, Arc::downgrade(&child));
        child
    }

    fn track_open(self: &Arc<Self>, access: Access, file: Arc<HostFile>) -> Arc<Opened> {
        let opened = Arc::new(Opened {
            descriptor: Arc::clone(self),
            access,
            file,
        });
        let mut open_files = lock(&self.open_files);
        open_files.retain(|open| open.strong_count() > 0);
        open_files.push(Arc::downgrade(&opened));
        opened
    }
}

impl Opened {
    /// Refuses a transfer this open cannot carry: wrong rights or not a file.
    fn ensure_rights(&self, rights: fn(Access) -> bool) -> Result<(), FileError> {
        if !rights(self.access) {
            Err(FileError::BadDescriptor)
        } else if self.descriptor.kind != Kind::RegularFile {
            Err(FileError::IsDirectory)
        } else {
            Ok(())
        }
    }

    pub fn read_at(&self, offset: u64, guest: &[&[AtomicU8]]) -> Result<usize, FileError> {
        self.ensure_rights(Access::reads)?;
        self.file.read_at(offset, guest)
    }

    pub fn write_at(&self, offset: u64, guest: &[&[AtomicU8]]) -> Result<(), FileError> {
        self.ensure_rights(Access::writes)?;
        self.file.write_at(offset, guest)
    }

    pub fn sync_data(&self) -> Result<(), FileError> {
        if self.descriptor.kind != Kind::RegularFile {
            return Err(FileError::IsDirectory);
        }
        self.file.sync_data()
    }

    pub fn sync_directory(&self) -> Result<(), FileError> {
        if self.descriptor.kind != Kind::Directory {
            return Err(FileError::NotDirectory);
        }
        self.file.sync_directory()
    }

    pub fn identity_at(&self, name: &str) -> Result<FileId, FileError> {
        if self.descriptor.kind != Kind::Directory {
            return Err(FileError::NotDirectory);
        }
        Ok(self.file.stat_at(name)?.identity)
    }

    /// Lists the directory through its own cursor; one past [`MAX_DIRECTORY_LISTING_BYTES`] is refused.
    pub fn read_directory(&self) -> Result<Vec<DirectoryEntry>, FileError> {
        self.read_directory_up_to(MAX_DIRECTORY_LISTING_BYTES)
    }

    fn read_directory_up_to(&self, max_bytes: usize) -> Result<Vec<DirectoryEntry>, FileError> {
        if self.descriptor.kind != Kind::Directory {
            return Err(FileError::NotDirectory);
        }
        let _cursor = self.descriptor.share.pool.charge()?;
        let mut entries = self.file.directory_reader()?;
        let mut listing = Vec::new();
        let mut remaining_bytes = max_bytes;
        while let Some(entry) = entries.next()? {
            remaining_bytes = remaining_bytes
                .checked_sub(size_of_val(&entry) + entry.name.len())
                .ok_or(FileError::LogicalCapacity)?;
            listing.push(entry);
        }
        Ok(listing)
    }
}

/// Opens a directory for listing, or only for walking beneath it when listing is denied.
fn open_walkable_directory(directory: &ShareHandle, name: &str) -> Result<ShareHandle, FileError> {
    match directory.open_directory_at(name) {
        Err(FileError::Access | FileError::NotPermitted) => directory
            .open_metadata_at(name)
            .map_err(|error| match error {
                FileError::Unsupported => FileError::Access,
                error => error,
            }),
        result => result,
    }
}

/// Maps a failure to reach an object at its recorded location, where an object that is gone or
/// replaced is stale.
fn map_record_error(error: FileError) -> FileError {
    match error {
        FileError::Missing
        | FileError::NotDirectory
        | FileError::Loop
        | FileError::IsDirectory
        | FileError::Unsupported => FileError::Stale,
        FileError::Access
        | FileError::NotPermitted
        | FileError::ReadOnly
        | FileError::Exists
        | FileError::NotEmpty
        | FileError::Invalid
        | FileError::NameTooLong
        | FileError::CrossDevice
        | FileError::Busy
        | FileError::NoSpace
        | FileError::TooManyLinks
        | FileError::BadDescriptor
        | FileError::Overflow
        | FileError::DescriptorBudget
        | FileError::OutOfMemory
        | FileError::FileTooLarge
        | FileError::TextFileBusy
        | FileError::Stale
        | FileError::LogicalCapacity
        | FileError::Io => error,
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests;
