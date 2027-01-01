use std::sync::{Arc, atomic::AtomicU8};

use terra_limits::errno::{EBADF, EINVAL, EIO, EMFILE};
use terra_platform::filesystem::FilesystemStat;
use terra_platform::filesystem::share::{
    self as platform, DirectoryEntry, FileError, FileId, Kind, Location, MetadataChanges, ObjectId,
    OpenFiles, Opened, RenameOutcome, ShareHandle, Stat, Time,
};
use tokio_util::task::AbortOnDropHandle;
use wasmtime::component::{Accessor, HasSelf, Resource, ResourceTable};
use wasmtime_wasi::{WasiCtxView, WasiView};

use super::ShareGrant;
use super::bindings::wit::share::host as wit;
use crate::component::bindings::memory::GuestRange;
use crate::component::context::DeviceContext;

pub struct ShareHost {
    pub device: DeviceContext,
    root: Arc<ShareHandle>,
    open_files: OpenFiles,
    pub(super) resources: ResourceTable,
}

/// The directory or file a [`HeldLocation`] keeps open while an operation runs on another thread.
enum HeldStart {
    Root(Arc<ShareHandle>),
    Opened(Arc<Opened>),
}

/// A [`Location`] that keeps its handle open while an operation runs on another thread.
struct HeldLocation {
    start: HeldStart,
    path: String,
    object: ObjectId,
}

impl HeldLocation {
    fn at(&self) -> Location<'_> {
        let start = match &self.start {
            HeldStart::Root(root) => &**root,
            HeldStart::Opened(opened) => &**opened,
        };
        Location {
            start,
            path: &self.path,
            object: self.object,
        }
    }
}

impl crate::box_runtime::store::StoreHost for ShareHost {
    fn retire(self) {
        let _ = std::thread::Builder::new()
            .name("terra-share-drop".into())
            .spawn(move || drop(self));
    }
}

impl ShareHost {
    /// Every share of one VM draws on the same `open_files`.
    #[must_use]
    pub fn new(device: DeviceContext, share: &ShareGrant, open_files: OpenFiles) -> Self {
        let mut resources = ResourceTable::new();
        // Every entry holds an open file, so the descriptor budget refuses first.
        resources.set_max_capacity(terra_limits::MAX_VM_OPEN_FILES);
        Self {
            device,
            root: Arc::clone(&share.root),
            open_files,
            resources,
        }
    }

    fn opened(&self, resource: &Resource<Arc<Opened>>) -> Result<Arc<Opened>, i32> {
        let opened = self.resources.get(resource);
        opened.map(Arc::clone).map_err(|_| EBADF)
    }

    fn hold(&self, at: wit::Location) -> Result<HeldLocation, i32> {
        let start = match at.base {
            Some(base) => HeldStart::Opened(self.opened(&base)?),
            None => HeldStart::Root(Arc::clone(&self.root)),
        };
        Ok(HeldLocation {
            start,
            path: at.path,
            object: at.object.into(),
        })
    }
}

impl wit::Host for ShareHost {}

impl wit::HostOpened for ShareHost {
    /// Closes a file's host descriptor off the device worker, since a close can block.
    fn drop(&mut self, resource: Resource<Arc<Opened>>) -> wasmtime::Result<()> {
        let opened = self.resources.delete(resource)?;
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            drop(runtime.spawn_blocking(move || drop(opened)));
        }
        Ok(())
    }
}

impl WasiView for ShareHost {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        self.device.ctx()
    }
}

impl crate::component::context::DeviceHost for ShareHost {
    fn context(&mut self) -> &mut DeviceContext {
        &mut self.device
    }
}

impl AsMut<ShareHost> for ShareHost {
    fn as_mut(&mut self) -> &mut Self {
        self
    }
}

type ShareAccessor<T> = Accessor<T, HasSelf<ShareHost>>;

/// Runs `operation` on a blocking thread, unless its request is dropped before it starts.
async fn run_blocking<R: Send + 'static>(
    operation: impl FnOnce() -> Result<R, FileError> + Send + 'static,
) -> Result<R, i32> {
    AbortOnDropHandle::new(tokio::task::spawn_blocking(operation))
        .await
        .unwrap_or(Err(FileError(EIO)))
        .map_err(|FileError(errno)| errno)
}

/// Runs `operation` on a blocking thread with a location in the share.
async fn run_at<T: Send + 'static, R: Send + 'static, W: From<R>>(
    accessor: &ShareAccessor<T>,
    at: wit::Location,
    operation: impl FnOnce(Location<'_>) -> Result<R, FileError> + Send + 'static,
) -> Result<W, i32> {
    let held = accessor.with(|mut access| access.get().hold(at))?;
    run_blocking(move || operation(held.at()))
        .await
        .map(W::from)
}

/// Like [`run_at`], with a second location.
async fn run_between<T: Send + 'static, R: Send + 'static, W: From<R>>(
    accessor: &ShareAccessor<T>,
    at: wit::Location,
    other: wit::Location,
    operation: impl FnOnce(Location<'_>, &Location<'_>) -> Result<R, FileError> + Send + 'static,
) -> Result<W, i32> {
    let other = accessor.with(|mut access| access.get().hold(other))?;
    run_at(accessor, at, move |at| operation(at, &other.at())).await
}

/// Runs `open` on a blocking thread if the handle it returns has a place in the budget.
async fn run_open<T: Send + 'static, R: Send + 'static>(
    accessor: &ShareAccessor<T>,
    at: wit::Location,
    open: impl FnOnce(Location<'_>) -> Result<(R, ShareHandle), FileError> + Send + 'static,
) -> Result<(R, Resource<Arc<Opened>>), i32> {
    let open_files = accessor.with(|mut access| access.get().open_files.clone());
    let opened = run_at(accessor, at, move |at| open_files.open(|| open(at))).await;
    let (result, opened): (R, Opened) = opened?;
    accessor.with(|mut access| {
        let resource = access.get().resources.push(Arc::new(opened));
        Ok((result, resource.map_err(|_| EMFILE)?))
    })
}

/// Runs `operation` on a blocking thread with the open file or directory `resource` names.
async fn run_on_opened<T: Send + 'static, R: Send + 'static>(
    accessor: &ShareAccessor<T>,
    resource: Resource<Arc<Opened>>,
    operation: impl FnOnce(&ShareHandle) -> Result<R, FileError> + Send + 'static,
) -> Result<R, i32> {
    let opened = accessor.with(|mut access| access.get().opened(&resource))?;
    run_blocking(move || operation(&opened)).await
}

/// Runs `operation` on a blocking thread with an open file and the guest bytes it moves.
async fn run_transfer<T: Send + 'static, R: Send + 'static>(
    accessor: &ShareAccessor<T>,
    opened: Resource<Arc<Opened>>,
    ranges: Vec<GuestRange>,
    operation: impl FnOnce(&ShareHandle, &[&[AtomicU8]]) -> Result<R, FileError> + Send + 'static,
) -> Result<R, i32> {
    let ram = accessor.with(|mut access| access.get().device.guest_ram().clone());
    run_on_opened(accessor, opened, move |opened| {
        let guest = ram.resolve_runs(&ranges).ok_or(FileError(EINVAL))?;
        operation(opened, &guest)
    })
    .await
}

impl<T: Send + 'static> wit::HostWithStore<T> for HasSelf<ShareHost> {
    async fn root(accessor: &Accessor<T, Self>) -> Result<wit::Object, i32> {
        let root = accessor.with(|mut access| Arc::clone(&access.get().root));
        let stat = run_blocking(move || root.stat()).await?;
        Ok(stat.object().into())
    }

    async fn lookup(
        accessor: &Accessor<T, Self>,
        parent: wit::Location,
        name: String,
    ) -> Result<wit::FileStat, i32> {
        run_at(accessor, parent, move |parent| parent.lookup(&name)).await
    }

    async fn stat(accessor: &Accessor<T, Self>, at: wit::Location) -> Result<wit::FileStat, i32> {
        run_at(accessor, at, |at| at.stat()).await
    }

    async fn stats_at(
        accessor: &Accessor<T, Self>,
        opened: Resource<Arc<Opened>>,
        names: Vec<String>,
    ) -> Result<Vec<Result<wit::FileStat, i32>>, i32> {
        run_on_opened(accessor, opened, move |opened| {
            let stat_at = |name: &String| {
                opened
                    .stat_at(name)
                    .map(wit::FileStat::from)
                    .map_err(|FileError(errno)| errno)
            };
            Ok(names.iter().map(stat_at).collect())
        })
        .await
    }

    async fn open(
        accessor: &Accessor<T, Self>,
        at: wit::Location,
        access: wit::Access,
        truncate: bool,
    ) -> Result<Resource<Arc<Opened>>, i32> {
        let open = move |at: Location<'_>| Ok(((), at.open(access.into(), truncate)?));
        let ((), opened) = run_open(accessor, at, open).await?;
        Ok(opened)
    }

    async fn create(
        accessor: &Accessor<T, Self>,
        parent: wit::Location,
        name: String,
        access: wit::Access,
        disposition: wit::Disposition,
        truncate: bool,
        mode: u32,
    ) -> Result<(wit::FileStat, Resource<Arc<Opened>>), i32> {
        let (stat, opened) = run_open(accessor, parent, move |parent| {
            parent.create(&name, access.into(), disposition.into(), truncate, mode)
        })
        .await?;
        Ok((stat.into(), opened))
    }

    async fn mkdir(
        accessor: &Accessor<T, Self>,
        parent: wit::Location,
        name: String,
        mode: u32,
    ) -> Result<wit::FileStat, i32> {
        run_at(accessor, parent, move |parent| parent.mkdir(&name, mode)).await
    }

    async fn set_attributes(
        accessor: &Accessor<T, Self>,
        at: wit::Location,
        changes: wit::AttributeChanges,
    ) -> Result<wit::FileStat, i32> {
        let metadata = MetadataChanges {
            mode: changes.mode,
            accessed: changes.accessed.map(Time::from),
            modified: changes.modified.map(Time::from),
        };
        let size = changes.size;
        run_at(accessor, at, move |at| at.set_attributes(size, &metadata)).await
    }

    async fn readlink(accessor: &Accessor<T, Self>, at: wit::Location) -> Result<String, i32> {
        run_at(accessor, at, |at| at.readlink()).await
    }

    async fn symlink(
        accessor: &Accessor<T, Self>,
        parent: wit::Location,
        name: String,
        target: String,
    ) -> Result<wit::FileStat, i32> {
        run_at(accessor, parent, move |parent| {
            parent.symlink(&name, &target)
        })
        .await
    }

    async fn link(
        accessor: &Accessor<T, Self>,
        source: wit::Location,
        parent: wit::Location,
        name: String,
    ) -> Result<wit::FileStat, i32> {
        let link = move |source: Location<'_>, parent: &Location<'_>| source.link(parent, &name);
        run_between(accessor, source, parent, link).await
    }

    async fn rename(
        accessor: &Accessor<T, Self>,
        old_parent: wit::Location,
        old_name: String,
        new_parent: wit::Location,
        new_name: String,
    ) -> Result<wit::RenameOutcome, i32> {
        run_between(
            accessor,
            old_parent,
            new_parent,
            move |old_parent, new_parent| old_parent.rename(&old_name, new_parent, &new_name),
        )
        .await
    }

    async fn remove(
        accessor: &Accessor<T, Self>,
        parent: wit::Location,
        name: String,
        entry_type: wit::EntryType,
    ) -> Result<wit::FileStat, i32> {
        let remove = move |parent: Location<'_>| parent.remove(&name, entry_type.into());
        run_at(accessor, parent, remove).await
    }

    async fn sync(accessor: &Accessor<T, Self>, opened: Resource<Arc<Opened>>) -> Result<(), i32> {
        run_on_opened(accessor, opened, ShareHandle::sync).await
    }

    async fn statfs(
        accessor: &Accessor<T, Self>,
        at: wit::Location,
    ) -> Result<wit::FilesystemStat, i32> {
        run_at(accessor, at, |at| at.statfs()).await
    }

    async fn read_into_guest(
        accessor: &Accessor<T, Self>,
        opened: Resource<Arc<Opened>>,
        offset: u64,
        targets: Vec<GuestRange>,
    ) -> Result<u64, i32> {
        run_transfer(accessor, opened, targets, move |opened, guest| {
            opened.read_at(offset, guest).map(|read| read as u64)
        })
        .await
    }

    async fn write_from_guest(
        accessor: &Accessor<T, Self>,
        opened: Resource<Arc<Opened>>,
        offset: u64,
        sources: Vec<GuestRange>,
    ) -> Result<(), i32> {
        run_transfer(accessor, opened, sources, move |opened, guest| {
            opened.write_at(offset, guest)
        })
        .await
    }

    async fn read_directory(
        accessor: &Accessor<T, Self>,
        opened: Resource<Arc<Opened>>,
    ) -> Result<Vec<wit::DirectoryEntry>, i32> {
        run_on_opened(accessor, opened, |opened| {
            let entries = opened.read_directory()?;
            Ok(entries.into_iter().map(DirectoryEntry::into).collect())
        })
        .await
    }
}

macro_rules! convert_enum {
    ($from:path => $to:path { $($variant:ident),+ $(,)? }) => {
        impl From<$from> for $to {
            fn from(value: $from) -> Self {
                match value {
                    $(<$from>::$variant => Self::$variant,)+
                }
            }
        }
    };
}

convert_enum!(Kind => wit::FileKind {
    Directory, RegularFile, SymbolicLink, BlockDevice, CharacterDevice, Fifo, Socket, Other,
});

convert_enum!(wit::FileKind => Kind {
    Directory, RegularFile, SymbolicLink, BlockDevice, CharacterDevice, Fifo, Socket, Other,
});

convert_enum!(wit::Access => platform::Access { Read, Write, ReadWrite });

convert_enum!(wit::Disposition => platform::Disposition { Create, Exclusive });

convert_enum!(wit::EntryType => platform::EntryType { NonDirectory, Directory });

impl From<wit::Object> for ObjectId {
    fn from(object: wit::Object) -> Self {
        let wit::Identity { volume, high, low } = object.identity;
        Self {
            file: FileId { volume, high, low },
            generation: object.generation,
            kind: object.kind.into(),
        }
    }
}

impl From<FileId> for wit::Identity {
    fn from(FileId { volume, high, low }: FileId) -> Self {
        Self { volume, high, low }
    }
}

impl From<ObjectId> for wit::Object {
    fn from(object: ObjectId) -> Self {
        Self {
            identity: object.file.into(),
            generation: object.generation,
            kind: object.kind.into(),
        }
    }
}

impl From<Stat> for wit::FileStat {
    fn from(stat: Stat) -> Self {
        Self {
            object: stat.object().into(),
            mode: stat.mode,
            link_count: stat.link_count,
            size: stat.size,
            accessed: stat.accessed.map(Into::into),
            modified: stat.modified.map(Into::into),
            changed: stat.changed.map(Into::into),
        }
    }
}

impl From<RenameOutcome> for wit::RenameOutcome {
    fn from(outcome: RenameOutcome) -> Self {
        Self {
            moved: outcome.moved.into(),
            replaced: outcome.replaced.map(Into::into),
        }
    }
}

impl From<DirectoryEntry> for wit::DirectoryEntry {
    fn from(entry: DirectoryEntry) -> Self {
        Self {
            name: entry.name,
            kind: entry.kind.into(),
        }
    }
}

impl From<FilesystemStat> for wit::FilesystemStat {
    fn from(stat: FilesystemStat) -> Self {
        Self {
            blocks: stat.blocks,
            blocks_free: stat.blocks_free,
            blocks_available: stat.blocks_available,
            files: stat.files,
            files_free: stat.files_free,
            block_size: stat.block_size,
            name_max: stat.name_max,
        }
    }
}

impl From<Time> for wit::Instant {
    fn from(time: Time) -> Self {
        Self {
            seconds: time.seconds,
            nanoseconds: time.nanoseconds,
        }
    }
}

impl From<wit::Instant> for Time {
    fn from(instant: wit::Instant) -> Self {
        Self {
            seconds: instant.seconds,
            nanoseconds: instant.nanoseconds,
        }
    }
}

#[cfg(kani)]
mod proofs;
