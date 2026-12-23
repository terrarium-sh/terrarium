//! Test-only I/O stall gates for the share host.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use tokio::sync::{Notify, Semaphore};
use wasmtime::AsContextMut as _;
use wasmtime::component::{
    Access, FutureReader, HasSelf, LinkerInstance, Resource, ResourceType, StreamReader,
};

use super::ShareHost;
use super::ShareLinker;
use super::bindings::wit::share::host::{
    DirectoryEntry, Error as HostError, GuestRange, HostWithStore as _,
};
use super::bindings::{DescriptorEntry, OpenedEntry};
use crate::box_runtime::store::StoreState;

/// Bounds a wait for a gated host call to start; a gated sync first runs a real fdatasync,
/// which a busy disk can stretch past a few seconds.
const GATE_ARRIVAL: Duration = Duration::from_secs(30);

struct IoGate {
    stalls: AtomicUsize,
    drops_blocked: (Mutex<bool>, Condvar),
    drop_started: Semaphore,
    started: Semaphore,
    release: Arc<Notify>,
    dropped: Semaphore,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GateMode {
    Stall(Operation),
    RetireDrops,
}

struct DropBlocker(Arc<IoGate>);

impl Drop for DropBlocker {
    fn drop(&mut self) {
        let (blocked, changed) = &self.0.drops_blocked;
        *blocked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
        changed.notify_all();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Read,
    Write,
    Sync,
    Lookup,
    Stat,
    ReadDirectory,
    DirectoryRemoval,
}

/// Feeds `gate.dropped` when a stalled call is dropped, whether it finished or was cancelled.
struct StalledCall(Arc<IoGate>);

impl Drop for StalledCall {
    fn drop(&mut self) {
        self.0.dropped.add_permits(1);
    }
}

type ShareAccess<'a> = Access<'a, StoreState<ShareHost>, HasSelf<ShareHost>>;

const SHARE_HOST_INTERFACE: &str = "terra:share/host@0.1.0";

fn share_host(state: &mut StoreState<ShareHost>) -> &mut ShareHost {
    state.as_mut()
}

/// Wraps a host function so that, once the real call succeeds, an armed gate stalls it.
macro_rules! stall_after {
    ($host:expr, $gate:expr, $name:literal, $method:ident, ($($arg:ident: $type:ty),+)) => {{
        let gate = Arc::clone($gate);
        $host.func_wrap_concurrent($name, move |accessor, ($($arg,)+): ($($type,)+)| {
            let gate = Arc::clone(&gate);
            Box::pin(async move {
                let share = accessor.with_getter::<HasSelf<ShareHost>>(share_host);
                let result = HasSelf::<ShareHost>::$method(&share, $($arg),+).await;
                if result.is_ok() {
                    gate.stall_if_armed().await;
                }
                Ok((result,))
            })
        })
    }};
}

/// Re-registers the gated `terra:share/host` functions over the real ones.
fn install_io_gate(
    linker: &mut ShareLinker,
    gate: &Arc<IoGate>,
    mode: GateMode,
) -> wasmtime::Result<()> {
    linker.allow_shadowing(true);
    let mut host = linker.instance(SHARE_HOST_INTERFACE)?;
    let operation = match mode {
        GateMode::RetireDrops => return install_retiring_drop(&mut host, gate),
        GateMode::Stall(operation) => operation,
    };
    match operation {
        Operation::Read => stall_after!(
            host,
            gate,
            "read-into-guest",
            read_into_guest,
            (opened: Resource<OpenedEntry>, offset: u64, targets: Vec<GuestRange>)
        ),
        Operation::Write => {
            stall_after!(
                host,
                gate,
                "write-from-guest",
                write_from_guest,
                (opened: Resource<OpenedEntry>, offset: u64, sources: Vec<GuestRange>)
            )?;
            install_sync_gates(&mut host, gate)
        }
        Operation::Sync => install_sync_gates(&mut host, gate),
        Operation::Lookup => stall_after!(
            host,
            gate,
            "lookup",
            lookup,
            (parent: Resource<DescriptorEntry>, name: String)
        ),
        Operation::Stat => stall_after!(
            host,
            gate,
            "stat",
            stat,
            (descriptor: Resource<DescriptorEntry>)
        ),
        Operation::DirectoryRemoval => stall_after!(
            host,
            gate,
            "rmdir",
            rmdir,
            (parent: Resource<DescriptorEntry>, name: String)
        ),
        Operation::ReadDirectory => install_read_directory_gate(&mut host, gate),
    }
}

fn install_retiring_resource<T: Send + 'static>(
    host: &mut LinkerInstance<'_, StoreState<ShareHost>>,
    name: &str,
    gate: &Arc<IoGate>,
) -> wasmtime::Result<()> {
    let gate = Arc::clone(gate);
    host.resource(
        name,
        ResourceType::host::<T>(),
        move |mut store, representation| {
            let token = share_host(store.data_mut())
                .resources
                .delete(Resource::<T>::new_own(representation))?;
            gate.retire(token);
            Ok(())
        },
    )
}

fn install_retiring_drop(
    host: &mut LinkerInstance<'_, StoreState<ShareHost>>,
    gate: &Arc<IoGate>,
) -> wasmtime::Result<()> {
    install_retiring_resource::<DescriptorEntry>(host, "descriptor", gate)?;
    install_retiring_resource::<OpenedEntry>(host, "opened", gate)
}

fn install_sync_gates(
    host: &mut LinkerInstance<'_, StoreState<ShareHost>>,
    gate: &Arc<IoGate>,
) -> wasmtime::Result<()> {
    stall_after!(
        host,
        gate,
        "sync-data",
        sync_data,
        (opened: Resource<OpenedEntry>)
    )?;
    stall_after!(
        host,
        gate,
        "sync-directory",
        sync_directory,
        (opened: Resource<OpenedEntry>)
    )
}

fn install_read_directory_gate(
    host: &mut LinkerInstance<'_, StoreState<ShareHost>>,
    gate: &Arc<IoGate>,
) -> wasmtime::Result<()> {
    let gate = Arc::clone(gate);
    host.func_wrap(
        "read-directory",
        move |mut store, (opened,): (Resource<OpenedEntry>,)| {
            let access = ShareAccess::new(store.as_context_mut(), share_host);
            let (mut real_stream, mut real_completion) =
                match HasSelf::<ShareHost>::read_directory(access, opened)? {
                    Ok(streams) => streams,
                    Err(error) => {
                        return Ok((Err::<
                            (
                                StreamReader<DirectoryEntry>,
                                FutureReader<Result<(), HostError>>,
                            ),
                            _,
                        >(error),));
                    }
                };
            real_stream.close(&mut store)?;
            real_completion.close(&mut store)?;
            let released = gate.begin_release_wait();
            let stream = StreamReader::new(&mut store, Vec::<DirectoryEntry>::new())?;
            let completion = FutureReader::new(&mut store, async move {
                released.await;
                Ok::<Result<(), HostError>, wasmtime::Error>(Ok(()))
            })?;
            Ok((Ok((stream, completion)),))
        },
    )
}

impl IoGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            stalls: AtomicUsize::new(0),
            drops_blocked: (Mutex::new(false), Condvar::new()),
            drop_started: Semaphore::new(0),
            started: Semaphore::new(0),
            release: Arc::new(Notify::new()),
            dropped: Semaphore::new(0),
        })
    }

    /// Makes the next `count` successful gated calls stall.
    fn arm(&self, count: usize) {
        self.stalls.store(count, Ordering::Release);
    }

    /// Waits until `count` stalled calls have started.
    async fn wait_started(&self, count: u32) {
        tokio::time::timeout(GATE_ARRIVAL, self.started.acquire_many(count))
            .await
            .unwrap()
            .unwrap()
            .forget();
    }

    /// Holds every descriptor drop on a blocking thread until the returned guard is dropped.
    fn block_drops(self: &Arc<Self>) -> DropBlocker {
        let (blocked, _) = &self.drops_blocked;
        *blocked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        DropBlocker(Arc::clone(self))
    }

    fn begin_release_wait(&self) -> tokio::sync::futures::OwnedNotified {
        let released = self.release.clone().notified_owned();
        self.started.add_permits(1);
        released
    }

    fn retire<T: Send + 'static>(self: &Arc<Self>, value: T) {
        let gate = Arc::clone(self);
        let job = move || {
            gate.wait_on_descriptor_drop();
            drop(value);
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            drop(handle.spawn_blocking(job));
        } else {
            let _ = std::thread::Builder::new().spawn(job);
        }
    }

    fn wait_on_descriptor_drop(&self) {
        let (blocked, changed) = &self.drops_blocked;
        let mut is_blocked = blocked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !*is_blocked {
            return;
        }
        self.drop_started.add_permits(1);
        self.started.add_permits(1);
        while *is_blocked {
            is_blocked = changed
                .wait(is_blocked)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    async fn stall_if_armed(self: &Arc<Self>) {
        if self
            .stalls
            .try_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                left.checked_sub(1)
            })
            .is_ok()
        {
            let _stalled = StalledCall(Arc::clone(self));
            self.begin_release_wait().await;
        }
    }
}

mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use wasmtime::component::{Component, HasSelf};

    use super::super::{ShareGrant, SharePool, root_handles};
    use super::*;
    use crate::component::AccessMode;
    use crate::component::block::BlockHost;
    use crate::component::block::DiskHostWithStore as _;
    use crate::component::block::backing::{DiskGrant, FileDisk};
    use crate::engine::{device_engine, device_store};
    use crate::memory::GuestRam;
    use crate::test_support::fuse::{
        self, CANCEL_PRUNE, CREATE, ENFILE, ENODEV, FSYNC, GETATTR, LOOKUP, MountedShare, O_RDWR,
        OPEN, OPENDIR, PendingRequest, READ, READDIR, RECEIVE_PRUNE, RELEASEDIR, RMDIR, ROOT,
        ShareLayout, ShareLimits, WRITE,
    };
    use terra_platform::filesystem::share_pool::MIN_OPERATION_DESCRIPTORS;

    /// Reads the saturated blocking pool can hold at once.
    const CONCURRENT_READS: u32 = 32;

    type BodyForHandle = fn(u64) -> Vec<u8>;
    /// The `(opcode, node, body)` that a stalled metadata call is sent as, from the slow file's
    /// node and an open directory's handle.
    type MetadataRequest = fn(u64, u64) -> (u32, u64, Vec<u8>);

    struct Mounted {
        share: MountedShare,
        request_slot: u16,
    }

    impl Mounted {
        async fn new(
            pool: Arc<SharePool>,
            share_index: usize,
            gate: Option<(Arc<IoGate>, GateMode)>,
        ) -> Self {
            let engine = device_engine().unwrap();
            let component = Component::new(&engine, crate::test_fixtures::wasm::SHARE).unwrap();
            let share = MountedShare::mount_with_linker(
                &component,
                &engine,
                pool,
                share_index,
                "test",
                ShareLayout::RING_128,
                ShareLimits::UNLIMITED,
                move |linker| match &gate {
                    Some((gate, mode)) => install_io_gate(linker, gate, *mode),
                    None => Ok(()),
                },
            )
            .await
            .unwrap();
            let mut mounted = Self {
                share,
                request_slot: 1,
            };
            mounted.initialize_prune().await;
            mounted
        }

        fn initialize_transport(&mut self) {
            self.share.initialize_transport().unwrap();
        }

        async fn initialize_prune(&mut self) {
            let reply = self
                .request(fuse::INIT, ROOT, &fuse::init_prune_body())
                .await;
            assert_eq!(fuse::reply_u32(&reply, 48), fuse::INIT_PRUNE);
        }

        fn submit(&mut self, slot: u16, opcode: u32, node: u64, body: &[u8]) -> PendingRequest {
            self.share.submit(slot, opcode, node, body).unwrap()
        }

        async fn receive(&self, target: PendingRequest) -> Vec<u8> {
            self.share
                .try_receive(target, Duration::from_secs(3))
                .await
                .expect("a stalled operation must not block this request")
        }

        async fn request(&mut self, opcode: u32, node: u64, body: &[u8]) -> Vec<u8> {
            self.request_with_error(opcode, node, body, 0).await
        }

        async fn request_with_error(
            &mut self,
            opcode: u32,
            node: u64,
            body: &[u8],
            expected_error: i32,
        ) -> Vec<u8> {
            let target = self.submit(self.request_slot, opcode, node, body);
            let response = self.receive(target).await;
            assert_eq!(
                fuse::reply_error(&response),
                expected_error,
                "FUSE opcode {opcode} on node {node}"
            );
            response
        }

        async fn lookup(&mut self, name: &str) -> u64 {
            let entry = self.request(LOOKUP, ROOT, &fuse::name_body(name)).await;
            fuse::reply_u64(&entry, 16)
        }

        async fn open(&mut self, name: &str) -> (u64, u64) {
            self.open_with_flags(name, fuse::O_RDONLY).await
        }

        async fn open_with_flags(&mut self, name: &str, flags: u32) -> (u64, u64) {
            let node = self.lookup(name).await;
            let opened = self.request(OPEN, node, &fuse::open_body(flags)).await;
            (node, fuse::reply_u64(&opened, 16))
        }

        /// Looks `name` up in the root, then opens and releases it as a directory so the host
        /// keeps it cached.
        async fn cache_directory(&mut self, name: &str) -> u64 {
            let node = self.lookup(name).await;
            let opened = self.request(OPENDIR, node, &[0; 8]).await;
            let handle = fuse::reply_u64(&opened, 16);
            self.request(RELEASEDIR, node, &handle.to_le_bytes()).await;
            node
        }

        /// The memory a request's reply would fill, which stays zero until the reply is published.
        fn reply_header(&self, pending: PendingRequest) -> Vec<u8> {
            self.share.ram().memory().read(pending.output, 16).unwrap()
        }
    }

    /// A read of the first byte at `offset`.
    fn read_body(handle: u64, offset: u64) -> Vec<u8> {
        fuse::io_body(handle, offset, 1)
    }

    /// A share holding `slow`, `fast` and 64 `slot-N` files.
    fn fixture_root() -> (tempfile::TempDir, std::path::PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().canonicalize().unwrap();
        std::fs::write(path.join("slow"), "slow").unwrap();
        std::fs::write(path.join("fast"), "fast").unwrap();
        for index in 0..64 {
            std::fs::write(path.join(format!("slot-{index}")), "slot").unwrap();
        }
        (root, path)
    }

    async fn mount_gated(operation: Operation) -> (tempfile::TempDir, Mounted, Arc<IoGate>) {
        let (root, path) = fixture_root();
        let gate = IoGate::new();
        let access = if operation == Operation::Read {
            AccessMode::ReadOnly
        } else {
            AccessMode::ReadWrite
        };
        let grant = ShareGrant::new(&path, access).unwrap();
        let pool = SharePool::with_capacity(root_handles(&[grant]), 1024).unwrap();
        let mounted = Mounted::new(pool, 0, Some((gate.clone(), GateMode::Stall(operation)))).await;
        (root, mounted, gate)
    }

    /// Mounts a share whose descriptor drops the returned gate can hold, over a pool of
    /// `capacity` descriptors.
    async fn mount_with_blockable_drops(
        capacity: usize,
    ) -> (tempfile::TempDir, Mounted, Arc<IoGate>) {
        let (root, path) = fixture_root();
        let gate = IoGate::new();
        let grant = ShareGrant::new(&path, AccessMode::ReadWrite).unwrap();
        let pool = SharePool::with_capacity(root_handles(&[grant]), capacity).unwrap();
        let mounted = Mounted::new(pool, 0, Some((gate.clone(), GateMode::RetireDrops))).await;
        (root, mounted, gate)
    }

    async fn read_disk_bytes() {
        use crate::component::bindings::memory::GuestRange;
        let disk_root = tempfile::tempdir().unwrap();
        let disk_path = disk_root.path().join("disk");
        std::fs::write(&disk_path, b"disk contents").unwrap();
        let ram = GuestRam::new(4096).unwrap();
        let disk_host = BlockHost::new(
            ram.clone(),
            DiskGrant::File(FileDisk::open(&disk_path, AccessMode::ReadWrite).unwrap()),
        );
        let mut disk_store = device_store(&device_engine().unwrap(), disk_host);
        disk_store
            .run_concurrent(async |accessor| {
                let disk = accessor.with_getter::<HasSelf<BlockHost>>(|host| host);
                HasSelf::<BlockHost>::read_into_guest(
                    &disk,
                    0,
                    vec![GuestRange { offset: 0, len: 13 }],
                )
                .await
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ram.memory().read(0, 13).unwrap(), b"disk contents");
    }

    /// Native blocking reads may outlive their host readers; close must finish before the read is released.
    #[tokio::test(flavor = "multi_thread")]
    async fn stalled_read_allows_other_io_and_shutdown() {
        let (_root, mut mounted, gate) = mount_gated(Operation::Read).await;
        let (slow_node, slow_handle) = mounted.open("slow").await;
        let (fast_node, fast_handle) = mounted.open("fast").await;
        gate.arm(1);
        let slow = mounted.submit(0, READ, slow_node, &read_body(slow_handle, 0));
        gate.wait_started(1).await;
        let fast = mounted
            .request(READ, fast_node, &read_body(fast_handle, 1))
            .await;
        assert_eq!(&fast[16..], b"a");
        mounted.request(GETATTR, slow_node, &[]).await;
        mounted.lookup("slow").await;
        assert_eq!(mounted.reply_header(slow), vec![0; 16]);
        gate.release.notify_one();
        assert_eq!(&mounted.receive(slow).await[16..], b"s");
        gate.dropped.acquire().await.unwrap().forget();
        gate.arm(1);
        let _slow = mounted.submit(0, READ, slow_node, &read_body(slow_handle, 0));
        gate.wait_started(1).await;
        let shutdown = Instant::now();
        mounted.share.channel().close().unwrap();
        assert!(shutdown.elapsed() < Duration::from_secs(3));
        gate.release.notify_one();
        tokio::time::timeout(GATE_ARRIVAL, gate.dropped.acquire())
            .await
            .expect("the abandoned host read eventually releases its resources")
            .unwrap()
            .forget();
        mounted.share.abort_and_join().await;
    }

    /// The host moves bytes into guest buffers itself, so a reset that returned earlier would let
    /// a running read land in memory that the guest has reused.
    #[tokio::test(flavor = "multi_thread")]
    async fn reset_waits_for_running_reads_and_drops_their_replies() {
        let (_root, mut mounted, gate) = mount_gated(Operation::Read).await;
        let (node, handle) = mounted.open("slow").await;
        gate.arm(1);
        let slow = mounted.submit(0, READ, node, &read_body(handle, 0));
        gate.wait_started(1).await;
        let channel = mounted.share.channel().clone();
        let reset = tokio::task::spawn_blocking(move || channel.reset());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!reset.is_finished());
        gate.release.notify_one();
        reset.await.unwrap().unwrap();
        mounted.initialize_transport();
        mounted.initialize_prune().await;
        let (reopened_node, reopened_handle) = mounted.open("fast").await;
        assert_eq!(reopened_node, node);
        assert_eq!(
            &mounted
                .request(READ, reopened_node, &read_body(reopened_handle, 1))
                .await[16..],
            b"a"
        );
        assert_eq!(mounted.reply_header(slow), vec![0; 16]);
        mounted.share.channel().close().unwrap();
        mounted.share.abort_and_join().await;
    }

    /// A blocked write or fsync must permit unrelated I/O, and close must
    /// return the component's I/O error before the MMIO bridge's two-second timeout.
    #[tokio::test(flavor = "multi_thread")]
    async fn stalled_writes_and_flushes_do_not_block_shutdown() {
        fn write_one_byte(handle: u64) -> Vec<u8> {
            fuse::write_body(handle, 0, &[42])
        }
        let cases: [(Operation, u32, BodyForHandle); 2] = [
            (Operation::Write, WRITE, write_one_byte),
            (Operation::Sync, FSYNC, fuse::fsync_body),
        ];
        for (operation, opcode, body) in cases {
            let (_root, mut mounted, gate) = mount_gated(operation).await;
            let (node, handle) = mounted.open_with_flags("slow", O_RDWR).await;
            let (fast_node, fast_handle) = mounted.open("fast").await;
            // The close that follows flushes the open file, which stalls too.
            gate.arm(2);
            let pending = mounted.submit(0, opcode, node, &body(handle));
            gate.wait_started(1).await;
            assert_eq!(
                &mounted
                    .request(READ, fast_node, &read_body(fast_handle, 0))
                    .await[16..],
                b"f"
            );
            let start = Instant::now();
            let error = mounted.share.channel().close().unwrap_err();
            assert!(
                format!("{error:#}").contains("MMIO filesystem device error"),
                "{error:#}"
            );
            assert!(start.elapsed() < Duration::from_secs(2));
            assert!(
                gate.started.available_permits() > 0,
                "close did not attempt a flush"
            );
            assert_eq!(mounted.reply_header(pending), vec![0; 16]);
            mounted.share.channel().close().unwrap();
            gate.release.notify_waiters();
            mounted.share.abort_and_join().await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn close_waits_for_responsive_flush() {
        let (_root, mut mounted, gate) = mount_gated(Operation::Sync).await;
        mounted.open_with_flags("slow", O_RDWR).await;
        mounted.open_with_flags("fast", O_RDWR).await;
        gate.arm(2);
        let channel = mounted.share.channel().clone();
        let close = tokio::task::spawn_blocking(move || channel.close());
        gate.wait_started(2).await;
        assert!(!close.is_finished());
        gate.release.notify_waiters();
        close.await.unwrap().unwrap();
        mounted.share.abort_and_join().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stalled_metadata_preserves_other_io_reset_and_close() {
        let requests: [(Operation, MetadataRequest); 3] = [
            (Operation::Lookup, |_, _| {
                (LOOKUP, ROOT, fuse::name_body("slow"))
            }),
            (Operation::Stat, |slow_node, _| {
                (GETATTR, slow_node, Vec::new())
            }),
            (Operation::ReadDirectory, |_, directory| {
                (READDIR, ROOT, read_body(directory, 0))
            }),
        ];
        for (operation, stalled_request) in requests {
            let (_root, mut mounted, gate) = mount_gated(operation).await;
            let (slow_node, _) = mounted.open("slow").await;
            let (fast_node, fast_handle) = mounted.open("fast").await;
            let directory = mounted.request(OPENDIR, ROOT, &[0; 8]).await;
            let (opcode, node, body) = stalled_request(slow_node, fuse::reply_u64(&directory, 16));
            gate.arm(1);
            let pending = mounted.submit(0, opcode, node, &body);
            gate.wait_started(1).await;
            assert_eq!(
                &mounted
                    .request(READ, fast_node, &read_body(fast_handle, 0))
                    .await[16..],
                b"f"
            );
            mounted.share.channel().reset().unwrap();
            mounted.initialize_transport();
            mounted.initialize_prune().await;
            mounted.share.channel().close().unwrap();
            gate.release.notify_waiters();
            let ram = mounted.share.ram().clone();
            mounted.share.abort_and_join().await;
            assert_eq!(ram.memory().read(pending.output, 16).unwrap(), vec![0; 16]);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn saturated_io_preserves_cancellation_and_close() {
        let (_root, mut mounted, gate) = mount_gated(Operation::Read).await;
        let mut handles = Vec::new();
        for index in 0..CONCURRENT_READS {
            handles.push(mounted.open(&format!("slot-{index}")).await);
        }
        mounted.request_slot = 33;
        gate.arm(handles.len());
        for (index, (node, handle)) in handles.into_iter().enumerate() {
            mounted.submit(
                u16::try_from(index).unwrap(),
                READ,
                node,
                &read_body(handle, 0),
            );
        }
        gate.wait_started(CONCURRENT_READS).await;
        mounted.request(CANCEL_PRUNE, ROOT, &[]).await;
        mounted.share.channel().close().unwrap();
        gate.release.notify_waiters();
        mounted.share.abort_and_join().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stalled_directory_removal_waits_without_stalling_requests() {
        let (root, mut mounted, gate) = mount_gated(Operation::DirectoryRemoval).await;
        std::fs::create_dir(root.path().join("directory")).unwrap();
        mounted.cache_directory("directory").await;
        gate.arm(1);
        let removal = mounted.submit(0, RMDIR, ROOT, &fuse::name_body("directory"));
        gate.wait_started(1).await;
        let getattr = mounted.submit(2, GETATTR, ROOT, &[]);
        assert_eq!(fuse::reply_error(&mounted.receive(getattr).await), 0);
        assert!(
            removal
                .try_read_reply(mounted.share.ram())
                .unwrap()
                .is_none()
        );
        gate.release.notify_waiters();
        assert_eq!(fuse::reply_error(&mounted.receive(removal).await), 0);
        assert!(!root.path().join("directory").exists());
        mounted.share.channel().close().unwrap();
        mounted.share.abort_and_join().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stalled_descriptor_drops_remain_bounded_and_do_not_block_reset_or_close() {
        let (root, mut mounted, gate) =
            mount_with_blockable_drops(1 + MIN_OPERATION_DESCRIPTORS).await;
        for _ in 0..2 {
            mounted.open("slow").await;
        }
        for index in 0..MIN_OPERATION_DESCRIPTORS - 2 {
            mounted.open(&format!("slot-{index}")).await;
        }
        let release = gate.block_drops();
        mounted.share.channel().reset().unwrap();
        mounted.initialize_transport();
        mounted.initialize_prune().await;
        gate.wait_started(1).await;
        let create = fuse::create_body("fast");
        let denied = mounted.submit(1, CREATE, ROOT, &create);
        assert_eq!(fuse::reply_error(&mounted.receive(denied).await), ENFILE);
        mounted.request(CANCEL_PRUNE, ROOT, &[]).await;
        drop(release);
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let attempt = mounted.submit(1, CREATE, ROOT, &create);
                if fuse::reply_error(&mounted.receive(attempt).await) == 0 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let release = gate.block_drops();
        mounted.share.channel().close().unwrap();
        drop(release);
        mounted.share.abort_and_join().await;
        drop(root);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cancellation_uses_the_reserved_descriptors_on_a_full_request_ring() {
        let (_root, mut mounted, gate) = mount_gated(Operation::Read).await;
        let mut handles = Vec::new();
        for index in 0..62 {
            handles.push(mounted.open(&format!("slot-{index}")).await);
        }
        gate.arm(CONCURRENT_READS as usize);
        for (index, (node, handle)) in handles.into_iter().enumerate() {
            mounted.submit(
                u16::try_from(index).unwrap(),
                READ,
                node,
                &read_body(handle, 0),
            );
        }
        gate.wait_started(CONCURRENT_READS).await;
        let receive = mounted.submit(62, RECEIVE_PRUNE, ROOT, &[]);
        let cancel = mounted.submit(63, CANCEL_PRUNE, ROOT, &[]);
        assert_eq!(fuse::reply_error(&mounted.receive(cancel).await), 0);
        assert_eq!(fuse::reply_error(&mounted.receive(receive).await), ENODEV);
        mounted.share.channel().close().unwrap();
        gate.release.notify_waiters();
        mounted.share.abort_and_join().await;
    }

    #[test]
    fn saturated_mount_cleanup_does_not_starve_another_mount_or_guest_disk() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (_stalled_root, stalled_path) = fixture_root();
            let (_healthy_root, healthy_path) = fixture_root();
            let stalled_grant = ShareGrant::new(&stalled_path, AccessMode::ReadWrite).unwrap();
            let healthy_grant = ShareGrant::new(&healthy_path, AccessMode::ReadWrite).unwrap();
            let pool = SharePool::with_capacity(root_handles(&[stalled_grant, healthy_grant]), 128)
                .unwrap();
            let gate = IoGate::new();
            let mut stalled = Mounted::new(
                Arc::clone(&pool),
                0,
                Some((gate.clone(), GateMode::RetireDrops)),
            )
            .await;
            let mut healthy = Mounted::new(Arc::clone(&pool), 1, None).await;
            for index in 0..40 {
                stalled.open(&format!("slot-{index}")).await;
            }

            let release = gate.block_drops();
            stalled.share.channel().reset().unwrap();
            tokio::time::timeout(
                Duration::from_secs(3),
                gate.drop_started.acquire_many(
                    u32::try_from(crate::component::share::MAX_BLOCKING_THREADS).unwrap(),
                ),
            )
            .await
            .unwrap()
            .unwrap()
            .forget();

            tokio::time::timeout(Duration::from_secs(3), async {
                let (node, handle) = healthy.open("fast").await;
                let read = healthy.submit(0, READ, node, &fuse::io_body(handle, 0, 4));
                assert_eq!(&healthy.receive(read).await[16..], b"fast");
                read_disk_bytes().await;
            })
            .await
            .unwrap();
            stalled.share.channel().close().unwrap();
            stalled.share.abort_and_join().await;
            healthy.share.channel().close().unwrap();
            healthy.share.abort_and_join().await;
            drop(release);
        });
        runtime.shutdown_timeout(Duration::from_secs(1));
    }

    /// Two mounts share a pool with two descriptors to spare; one holds drops blocked across its
    /// reset while the other and a guest disk keep working, and its close does not wait for them.
    async fn stalled_cleanup_tiny_pool_case(
        same_root: bool,
        access_a: AccessMode,
        access_b: AccessMode,
    ) {
        let (_root_a, base_a) = fixture_root();
        let root_b = (!same_root).then(fixture_root);
        let base_b = root_b
            .as_ref()
            .map_or_else(|| base_a.clone(), |(_, path)| path.clone());
        let grants = vec![
            ShareGrant::new(&base_a, access_a).unwrap(),
            ShareGrant::new(&base_b, access_b).unwrap(),
        ];
        let pool =
            SharePool::with_capacity(root_handles(&grants), 2 + MIN_OPERATION_DESCRIPTORS).unwrap();
        let gate = IoGate::new();
        let mut mounted_a = Mounted::new(
            Arc::clone(&pool),
            0,
            Some((gate.clone(), GateMode::RetireDrops)),
        )
        .await;
        let mut mounted_b = Mounted::new(Arc::clone(&pool), 1, None).await;
        for name in ["slot-0", "slot-1"] {
            mounted_a.open(name).await;
        }
        let release = gate.block_drops();
        mounted_a.share.channel().reset().unwrap();
        mounted_a.initialize_transport();
        mounted_a.initialize_prune().await;
        tokio::time::timeout(Duration::from_secs(3), gate.drop_started.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();

        let (node, handle) = mounted_b.open("fast").await;
        assert_eq!(
            &mounted_b.request(READ, node, &read_body(handle, 0)).await[16..],
            b"f"
        );
        read_disk_bytes().await;
        let start = Instant::now();
        mounted_a.share.channel().close().unwrap();
        assert!(start.elapsed() < Duration::from_secs(3));
        drop(release);
        mounted_a.share.abort_and_join().await;
        mounted_b.share.channel().close().unwrap();
        mounted_b.share.abort_and_join().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stalled_store_cleanup_keeps_other_store_and_disk_progressing() {
        stalled_cleanup_tiny_pool_case(false, AccessMode::ReadWrite, AccessMode::ReadWrite).await;
        stalled_cleanup_tiny_pool_case(true, AccessMode::ReadWrite, AccessMode::ReadOnly).await;
        stalled_cleanup_tiny_pool_case(true, AccessMode::ReadOnly, AccessMode::ReadWrite).await;
    }
}
