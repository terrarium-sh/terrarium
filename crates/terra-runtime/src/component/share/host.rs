use std::sync::{
    Arc,
    atomic::{AtomicU8, AtomicUsize, Ordering},
};

use terra_platform::filesystem::share::{self as platform, FileError, FileId, Kind, Stat, Time};
use terra_platform::filesystem::share_pool::{Descriptor, Opened, SharePool};
use tokio::sync::{mpsc, oneshot};
use wasmtime::component::{
    Access, Accessor, FutureReader, HasSelf, Resource, ResourceTable, StreamReader,
};
use wasmtime_wasi::{WasiCtxView, WasiView};

use super::bindings::wit::share::host::{self as wit, Error};
use crate::component::bindings::memory::GuestRange;
use crate::component::context::DeviceContext;
use crate::component::relay;

const RESOURCE_TABLE_CAPACITY: usize = 16_384;
const DIRECTORY_STREAM_BUFFER: usize = 8;
const MAX_CONCURRENT_DIRECTORY_READS: usize = 32;

pub struct ShareHost {
    pub device: DeviceContext,
    root: Arc<Descriptor>,
    pub(super) resources: ResourceTable,
    active_directory_reads: Arc<AtomicUsize>,
}

impl crate::box_runtime::store::StoreHost for ShareHost {
    fn retire(self) {
        let _ = std::thread::Builder::new()
            .name("terra-share-drop".into())
            .spawn(move || drop(self));
    }
}

impl ShareHost {
    #[must_use]
    pub fn new(device: DeviceContext, pool: Arc<SharePool>, share: usize) -> Self {
        Self::with_resource_capacity(device, pool, share, RESOURCE_TABLE_CAPACITY)
    }

    #[must_use]
    pub fn with_resource_capacity(
        device: DeviceContext,
        pool: Arc<SharePool>,
        share: usize,
        capacity: usize,
    ) -> Self {
        let mut resources = ResourceTable::new();
        resources.set_max_capacity(capacity);
        Self {
            device,
            root: pool.root(share),
            resources,
            active_directory_reads: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Refuses a call when its `new_resources` would not fit in the resource table.
    fn ensure_room(&self, new_resources: usize) -> Result<(), Error> {
        if fits(
            self.resources.len(),
            new_resources,
            self.resources.max_capacity(),
        ) {
            Ok(())
        } else {
            Err(Error::LogicalCapacity)
        }
    }

    fn resource<T: Send + Sync + 'static>(
        &self,
        resource: &Resource<Arc<T>>,
    ) -> Result<Arc<T>, Error> {
        self.resources
            .get(resource)
            .map(Arc::clone)
            .map_err(|_| Error::BadDescriptor)
    }

    /// Returns the descriptor after refusing the call if `new_resources` would not fit.
    fn descriptor_with_room(
        &self,
        descriptor: &Resource<Arc<Descriptor>>,
        new_resources: usize,
    ) -> Result<Arc<Descriptor>, Error> {
        self.ensure_room(new_resources)?;
        self.resource(descriptor)
    }

    fn push<T: Send + 'static>(&mut self, value: T) -> Result<Resource<T>, Error> {
        self.resources
            .push(value)
            .map_err(|_| Error::LogicalCapacity)
    }

    fn push_entry(
        &mut self,
        descriptor: Arc<Descriptor>,
        stat: &Stat,
    ) -> Result<wit::Entry, Error> {
        Ok(wit::Entry {
            descriptor: self.push(descriptor)?,
            stat: file_stat(stat),
        })
    }
}

/// Whether `new` more resources fit beside `held` in a table of `capacity`.
const fn fits(held: usize, new: usize, capacity: usize) -> bool {
    held <= capacity && new <= capacity - held
}

impl wit::Host for ShareHost {}

fn drop_blocking<T: Send + 'static>(value: T) {
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => drop(runtime.spawn_blocking(move || drop(value))),
        Err(_) => drop(value),
    }
}

impl wit::HostDescriptor for ShareHost {
    /// Releases the descriptor off the device worker so evicting a cached directory cannot block it.
    fn drop(&mut self, resource: Resource<Arc<Descriptor>>) -> wasmtime::Result<()> {
        drop_blocking(self.resources.delete(resource)?);
        Ok(())
    }
}

impl wit::HostOpened for ShareHost {
    /// Closes a file's host descriptor off the device worker, since a close can block.
    fn drop(&mut self, resource: Resource<Arc<Opened>>) -> wasmtime::Result<()> {
        drop_blocking(self.resources.delete(resource)?);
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

async fn run_blocking<R: Send + 'static>(
    operation: impl FnOnce() -> Result<R, FileError> + Send + 'static,
) -> Result<R, Error> {
    tokio::task::spawn_blocking(operation)
        .await
        .unwrap_or(Err(FileError::Io))
        .map_err(share_error)
}

/// Runs `operation` on a blocking thread with the entry `resource` names.
async fn run_on<T: Send + 'static, E: Send + Sync + 'static, R: Send + 'static>(
    accessor: &Accessor<T, HasSelf<ShareHost>>,
    resource: Resource<Arc<E>>,
    operation: impl FnOnce(Arc<E>) -> Result<R, FileError> + Send + 'static,
) -> Result<R, Error> {
    let entry = accessor.with(|mut access| access.get().resource(&resource))?;
    run_blocking(move || operation(entry)).await
}

/// Runs `operation` on a blocking thread with an open file and the guest bytes it moves.
async fn run_transfer<T: Send + 'static, R: Send + 'static>(
    accessor: &Accessor<T, HasSelf<ShareHost>>,
    opened: Resource<Arc<Opened>>,
    ranges: Vec<GuestRange>,
    operation: impl FnOnce(&Opened, &[&[AtomicU8]]) -> Result<R, FileError> + Send + 'static,
) -> Result<R, Error> {
    let ram = accessor.with(|mut access| access.get().device.guest_ram().clone());
    run_on(accessor, opened, move |opened| {
        let guest = ram.resolve_runs(&ranges).ok_or(FileError::Invalid)?;
        operation(&opened, &guest)
    })
    .await
}

fn share_error(error: FileError) -> Error {
    match error {
        FileError::Access => Error::Access,
        FileError::NotPermitted => Error::NotPermitted,
        FileError::ReadOnly => Error::ReadOnly,
        FileError::Missing => Error::Missing,
        FileError::Stale => Error::Stale,
        FileError::NotDirectory => Error::NotDirectory,
        FileError::IsDirectory => Error::IsDirectory,
        FileError::Exists => Error::Exists,
        FileError::NotEmpty => Error::NotEmpty,
        FileError::Loop => Error::Loop,
        FileError::Invalid => Error::Invalid,
        FileError::NameTooLong => Error::NameTooLong,
        FileError::Unsupported => Error::Unsupported,
        FileError::CrossDevice => Error::CrossDevice,
        FileError::Busy => Error::Busy,
        FileError::NoSpace => Error::NoSpace,
        FileError::TooManyLinks => Error::TooManyLinks,
        FileError::BadDescriptor => Error::BadDescriptor,
        FileError::Overflow => Error::Overflow,
        FileError::MessageSize => Error::MessageSize,
        FileError::DescriptorBudget => Error::DescriptorBudget,
        FileError::LogicalCapacity => Error::LogicalCapacity,
        FileError::OutOfMemory => Error::OutOfMemory,
        FileError::FileTooLarge => Error::FileTooLarge,
        FileError::TextFileBusy => Error::TextFileBusy,
        FileError::Io => Error::Io,
    }
}

struct Offloaded<T: Send + 'static>(Option<T>);

impl<T: Send + 'static> Offloaded<T> {
    fn new(value: T) -> Self {
        Self(Some(value))
    }

    fn take(&mut self) -> Result<T, Error> {
        self.0.take().ok_or(Error::Io)
    }
}

impl<T: Send + 'static> Drop for Offloaded<T> {
    fn drop(&mut self) {
        if let Some(value) = self.0.take() {
            drop_blocking(value);
        }
    }
}

struct ActiveDirectoryRead(Arc<AtomicUsize>);

impl ActiveDirectoryRead {
    fn acquire(active: &Arc<AtomicUsize>) -> Result<Self, Error> {
        active
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                current
                    .checked_add(1)
                    .filter(|next| *next <= MAX_CONCURRENT_DIRECTORY_READS)
            })
            .map(|_| Self(Arc::clone(active)))
            .map_err(|_| Error::LogicalCapacity)
    }
}

impl Drop for ActiveDirectoryRead {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

type Completion = FutureReader<Result<(), Error>>;

async fn push_entry_from<T: Send + 'static>(
    accessor: &Accessor<T, HasSelf<ShareHost>>,
    parent: Resource<Arc<Descriptor>>,
    operation: impl FnOnce(Arc<Descriptor>) -> Result<(Arc<Descriptor>, Stat), FileError>
    + Send
    + 'static,
) -> Result<wit::Entry, Error> {
    let parent = accessor.with(|mut access| access.get().descriptor_with_room(&parent, 1))?;
    let (descriptor, stat) = run_blocking(move || operation(parent)).await?;
    let mut descriptor = Offloaded::new(descriptor);
    accessor.with(|mut access| {
        let host = access.get();
        host.ensure_room(1)?;
        host.push_entry(descriptor.take()?, &stat)
    })
}

async fn push_opened_from<T: Send + 'static>(
    accessor: &Accessor<T, HasSelf<ShareHost>>,
    descriptor: Resource<Arc<Descriptor>>,
    operation: impl FnOnce(Arc<Descriptor>) -> Result<Arc<Opened>, FileError> + Send + 'static,
) -> Result<Resource<Arc<Opened>>, Error> {
    let descriptor =
        accessor.with(|mut access| access.get().descriptor_with_room(&descriptor, 1))?;
    let opened = run_blocking(move || operation(descriptor)).await?;
    let mut opened = Offloaded::new(opened);
    accessor.with(|mut access| {
        let host = access.get();
        host.ensure_room(1)?;
        host.push(opened.take()?)
    })
}

impl<T: Send + 'static> wit::HostWithStore<T> for HasSelf<ShareHost> {
    async fn root(accessor: &Accessor<T, Self>) -> Result<wit::Entry, Error> {
        let root = accessor.with(|mut access| {
            let host = access.get();
            host.ensure_room(1).map(|()| Arc::clone(&host.root))
        })?;
        let stat = run_blocking({
            let root = Arc::clone(&root);
            move || root.stat()
        })
        .await?;
        accessor.with(|mut access| access.get().push_entry(root, &stat))
    }

    async fn lookup(
        accessor: &Accessor<T, Self>,
        parent: Resource<Arc<Descriptor>>,
        name: String,
    ) -> Result<wit::Entry, Error> {
        push_entry_from(accessor, parent, move |parent| parent.lookup(&name)).await
    }

    async fn stat(
        accessor: &Accessor<T, Self>,
        descriptor: Resource<Arc<Descriptor>>,
    ) -> Result<wit::FileStat, Error> {
        let stat = run_on(accessor, descriptor, |descriptor| descriptor.stat()).await?;
        Ok(file_stat(&stat))
    }

    async fn identity_at(
        accessor: &Accessor<T, Self>,
        parent: Resource<Arc<Descriptor>>,
        name: String,
    ) -> Result<wit::Identity, Error> {
        let identity = run_on(accessor, parent, move |parent| parent.identity_at(&name)).await?;
        Ok(wit_identity(identity))
    }

    async fn open(
        accessor: &Accessor<T, Self>,
        descriptor: Resource<Arc<Descriptor>>,
        access: wit::Access,
        truncate: bool,
    ) -> Result<Resource<Arc<Opened>>, Error> {
        push_opened_from(accessor, descriptor, move |descriptor| {
            descriptor.open(file_access(access), truncate)
        })
        .await
    }

    async fn open_directory(
        accessor: &Accessor<T, Self>,
        descriptor: Resource<Arc<Descriptor>>,
    ) -> Result<Resource<Arc<Opened>>, Error> {
        push_opened_from(accessor, descriptor, move |descriptor| {
            descriptor.open_directory()
        })
        .await
    }

    async fn create(
        accessor: &Accessor<T, Self>,
        parent: Resource<Arc<Descriptor>>,
        name: String,
        access: wit::Access,
        disposition: wit::Disposition,
        truncate: bool,
        mode: u32,
    ) -> Result<(wit::Entry, Resource<Arc<Opened>>), Error> {
        let parent = accessor.with(|mut store| store.get().descriptor_with_room(&parent, 2))?;
        let disposition = match disposition {
            wit::Disposition::Create => platform::Disposition::Create,
            wit::Disposition::Exclusive => platform::Disposition::Exclusive,
        };
        let (descriptor, stat, opened) = run_blocking(move || {
            parent.create(&name, file_access(access), disposition, truncate, mode)
        })
        .await?;
        let mut descriptor = Offloaded::new(descriptor);
        let mut opened = Offloaded::new(opened);
        accessor.with(|mut store| {
            let host = store.get();
            // Concurrent calls may have filled the table since the first check; one check
            // here keeps the second push from failing after the first.
            host.ensure_room(2)?;
            let entry = host.push_entry(descriptor.take()?, &stat)?;
            Ok((entry, host.push(opened.take()?)?))
        })
    }

    async fn mkdir(
        accessor: &Accessor<T, Self>,
        parent: Resource<Arc<Descriptor>>,
        name: String,
        mode: u32,
    ) -> Result<wit::Entry, Error> {
        push_entry_from(accessor, parent, move |parent| parent.mkdir(&name, mode)).await
    }

    async fn set_attributes(
        accessor: &Accessor<T, Self>,
        descriptor: Resource<Arc<Descriptor>>,
        changes: wit::AttributeChanges,
    ) -> Result<wit::FileStat, Error> {
        let stat = run_on(accessor, descriptor, move |descriptor| {
            descriptor.set_attributes(
                changes.mode,
                changes.size,
                changes.accessed.map(time),
                changes.modified.map(time),
            )
        })
        .await?;
        Ok(file_stat(&stat))
    }

    async fn readlink(
        accessor: &Accessor<T, Self>,
        descriptor: Resource<Arc<Descriptor>>,
    ) -> Result<String, Error> {
        run_on(accessor, descriptor, |descriptor| descriptor.readlink()).await
    }

    async fn symlink(
        accessor: &Accessor<T, Self>,
        parent: Resource<Arc<Descriptor>>,
        name: String,
        target: String,
    ) -> Result<wit::Entry, Error> {
        push_entry_from(accessor, parent, move |parent| {
            parent.symlink(&name, &target)
        })
        .await
    }

    async fn link(
        accessor: &Accessor<T, Self>,
        source: Resource<Arc<Descriptor>>,
        parent: Resource<Arc<Descriptor>>,
        name: String,
    ) -> Result<wit::FileStat, Error> {
        let (source, parent) = accessor.with(|mut access| {
            let host = access.get();
            Ok::<_, Error>((host.resource(&source)?, host.resource(&parent)?))
        })?;
        let stat = run_blocking(move || source.link(&parent, &name)).await?;
        Ok(file_stat(&stat))
    }

    async fn rename(
        accessor: &Accessor<T, Self>,
        old_parent: Resource<Arc<Descriptor>>,
        old_name: String,
        new_parent: Resource<Arc<Descriptor>>,
        new_name: String,
    ) -> Result<(), Error> {
        let (old_parent, new_parent) = accessor.with(|mut access| {
            let host = access.get();
            Ok::<_, Error>((host.resource(&old_parent)?, host.resource(&new_parent)?))
        })?;
        run_blocking(move || old_parent.rename(&old_name, &new_parent, &new_name)).await
    }

    async fn unlink(
        accessor: &Accessor<T, Self>,
        parent: Resource<Arc<Descriptor>>,
        name: String,
    ) -> Result<(), Error> {
        run_on(accessor, parent, move |parent| parent.unlink(&name)).await
    }

    async fn rmdir(
        accessor: &Accessor<T, Self>,
        parent: Resource<Arc<Descriptor>>,
        name: String,
    ) -> Result<(), Error> {
        run_on(accessor, parent, move |parent| parent.rmdir(&name)).await
    }

    async fn sync_data(
        accessor: &Accessor<T, Self>,
        opened: Resource<Arc<Opened>>,
    ) -> Result<(), Error> {
        run_on(accessor, opened, |opened| opened.sync_data()).await
    }

    async fn sync_directory(
        accessor: &Accessor<T, Self>,
        opened: Resource<Arc<Opened>>,
    ) -> Result<(), Error> {
        run_on(accessor, opened, |opened| opened.sync_directory()).await
    }

    async fn statfs(
        accessor: &Accessor<T, Self>,
        descriptor: Resource<Arc<Descriptor>>,
    ) -> Result<wit::FilesystemStat, Error> {
        let stat = run_on(accessor, descriptor, |descriptor| descriptor.statfs()).await?;
        Ok(wit::FilesystemStat {
            blocks: stat.blocks,
            blocks_free: stat.blocks_free,
            blocks_available: stat.blocks_available,
            files: stat.files,
            files_free: stat.files_free,
            block_size: stat.block_size,
            name_max: stat.name_max,
        })
    }

    async fn read_into_guest(
        accessor: &Accessor<T, Self>,
        opened: Resource<Arc<Opened>>,
        offset: u64,
        targets: Vec<GuestRange>,
    ) -> Result<u64, Error> {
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
    ) -> Result<(), Error> {
        run_transfer(accessor, opened, sources, move |opened, guest| {
            opened.write_at(offset, guest)
        })
        .await
    }

    fn read_directory(
        mut store: Access<'_, T, Self>,
        opened: Resource<Arc<Opened>>,
    ) -> wasmtime::Result<Result<(StreamReader<wit::DirectoryEntry>, Completion), Error>> {
        let (opened, active_read) = {
            let host = store.get();
            let opened = match host.resource(&opened) {
                Ok(opened) => opened,
                Err(error) => return Ok(Err(error)),
            };
            let active_read = match ActiveDirectoryRead::acquire(&host.active_directory_reads) {
                Ok(active_read) => active_read,
                Err(error) => return Ok(Err(error)),
            };
            (opened, active_read)
        };
        let (entries, receiver) = mpsc::channel(DIRECTORY_STREAM_BUFFER);
        let (done, completion) = oneshot::channel();
        drop(tokio::task::spawn_blocking(move || {
            let _active_read = active_read;
            let result = opened.read_directory(|entry| {
                let entry = wit::DirectoryEntry {
                    name: entry.name,
                    kind: file_kind(entry.kind),
                };
                entries.blocking_send(entry).is_ok()
            });
            let _ = done.send(result.map_err(share_error));
        }));
        let stream =
            StreamReader::new(&mut store, relay::Stream::new(relay::receive_all(receiver)))?;
        Ok(Ok((stream, completion_reader(&mut store, completion)?)))
    }
}

fn completion_reader<T: Send + 'static>(
    store: &mut Access<'_, T, HasSelf<ShareHost>>,
    done: oneshot::Receiver<Result<(), Error>>,
) -> wasmtime::Result<Completion> {
    FutureReader::new(store, async move {
        Ok::<_, wasmtime::Error>(done.await.unwrap_or(Err(Error::Io)))
    })
}

fn file_stat(stat: &Stat) -> wit::FileStat {
    wit::FileStat {
        identity: wit_identity(stat.identity),
        kind: file_kind(stat.kind),
        mode: stat.mode,
        link_count: stat.link_count,
        size: stat.size,
        accessed: stat.accessed.map(instant),
        modified: stat.modified.map(instant),
        changed: stat.changed.map(instant),
    }
}

fn wit_identity(identity: FileId) -> wit::Identity {
    wit::Identity {
        volume: identity.volume,
        high: identity.high,
        low: identity.low,
    }
}

fn file_kind(kind: Kind) -> wit::FileKind {
    match kind {
        Kind::Directory => wit::FileKind::Directory,
        Kind::RegularFile => wit::FileKind::RegularFile,
        Kind::SymbolicLink => wit::FileKind::SymbolicLink,
        Kind::BlockDevice => wit::FileKind::BlockDevice,
        Kind::CharacterDevice => wit::FileKind::CharacterDevice,
        Kind::Fifo => wit::FileKind::Fifo,
        Kind::Socket => wit::FileKind::Socket,
        Kind::Other => wit::FileKind::Other,
    }
}

fn file_access(access: wit::Access) -> platform::Access {
    match access {
        wit::Access::Read => platform::Access::Read,
        wit::Access::Write => platform::Access::Write,
        wit::Access::ReadWrite => platform::Access::ReadWrite,
    }
}

fn instant(time: Time) -> wit::Instant {
    wit::Instant {
        seconds: time.seconds,
        nanoseconds: time.nanoseconds,
    }
}

fn time(instant: wit::Instant) -> Time {
    Time {
        seconds: instant.seconds,
        nanoseconds: instant.nanoseconds,
    }
}
