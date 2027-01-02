//! Test-only I/O stall gates for the share host.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use tokio::sync::{Notify, Semaphore};
use wasmtime::component::{HasSelf, LinkerInstance, Resource, ResourceType};

use super::ShareHost;
use super::ShareLinker;
use super::bindings::OpenedEntry;
use super::bindings::wit::share::host::{Access, EntryType, HostWithStore as _, Location};
use crate::box_runtime::store::StoreState;
use crate::component::bindings::memory::GuestRange;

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
    /// Stalls before the real call, which then sees whatever changed meanwhile.
    StallBefore(Operation),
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
    Open,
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

const SHARE_HOST_INTERFACE: &str = "terra:share/host@0.1.0";

fn share_host(state: &mut StoreState<ShareHost>) -> &mut ShareHost {
    state.as_mut()
}

/// Wraps a host function so that an armed gate stalls it, before the real call or once that
/// call succeeds.
macro_rules! stalled {
    ($host:expr, $gate:expr, $is_before:expr, $name:literal, $method:ident, ($($arg:ident: $type:ty),+)) => {{
        let gate = Arc::clone($gate);
        let is_before: bool = $is_before;
        $host.func_wrap_concurrent($name, move |accessor, ($($arg,)+): ($($type,)+)| {
            let gate = Arc::clone(&gate);
            Box::pin(async move {
                if is_before {
                    gate.stall_if_armed().await;
                }
                let share = accessor.with_getter::<HasSelf<ShareHost>>(share_host);
                let result = HasSelf::<ShareHost>::$method(&share, $($arg),+).await;
                if !is_before && result.is_ok() {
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
    let (operation, is_before) = match mode {
        GateMode::RetireDrops => return install_retiring_drop(&mut host, gate),
        GateMode::Stall(operation) => (operation, false),
        GateMode::StallBefore(operation) => (operation, true),
    };
    match operation {
        Operation::Open => stalled!(
            host,
            gate,
            is_before,
            "open",
            open,
            (at: Location, access: Access, truncate: bool)
        ),
        Operation::Read => stalled!(
            host,
            gate,
            is_before,
            "read-into-guest",
            read_into_guest,
            (opened: Resource<OpenedEntry>, offset: u64, targets: Vec<GuestRange>)
        ),
        Operation::Write => {
            stalled!(
                host,
                gate,
                is_before,
                "write-from-guest",
                write_from_guest,
                (opened: Resource<OpenedEntry>, offset: u64, sources: Vec<GuestRange>)
            )?;
            stalled!(
                host,
                gate,
                false,
                "sync",
                sync,
                (opened: Resource<OpenedEntry>)
            )
        }
        Operation::Sync => stalled!(
            host,
            gate,
            is_before,
            "sync",
            sync,
            (opened: Resource<OpenedEntry>)
        ),
        Operation::Lookup => stalled!(
            host,
            gate,
            is_before,
            "lookup",
            lookup,
            (parent: Location, name: String)
        ),
        Operation::Stat => {
            stalled!(host, gate, is_before, "stat", stat, (at: Location))
        }
        Operation::DirectoryRemoval => stalled!(
            host,
            gate,
            is_before,
            "remove",
            remove,
            (parent: Location, name: String, entry_type: EntryType)
        ),
        Operation::ReadDirectory => stalled!(
            host,
            gate,
            is_before,
            "read-directory",
            read_directory,
            (opened: Resource<OpenedEntry>)
        ),
    }
}

fn install_retiring_drop(
    host: &mut LinkerInstance<'_, StoreState<ShareHost>>,
    gate: &Arc<IoGate>,
) -> wasmtime::Result<()> {
    let gate = Arc::clone(gate);
    host.resource(
        "opened",
        ResourceType::host::<OpenedEntry>(),
        move |mut store, representation| {
            let token = share_host(store.data_mut())
                .resources
                .delete(Resource::<OpenedEntry>::new_own(representation))?;
            gate.retire(token);
            Ok(())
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
    use std::sync::{Arc, OnceLock};
    use std::time::{Duration, Instant};

    use wasmtime::Engine;
    use wasmtime::component::{Component, HasSelf};

    use super::super::ShareGrant;
    use super::*;
    use crate::component::AccessMode;
    use crate::component::block::BlockHost;
    use crate::component::block::DiskHostWithStore as _;
    use crate::component::block::backing::{DiskGrant, DiskHandle};
    use crate::engine::{device_engine, device_store};
    use crate::memory::GuestRam;
    use crate::test_support::fuse::{
        self, CREATE, ENFILE, ENODEV, ENOENT, FORGET, FSYNC, GETATTR, LOOKUP, MountedShare,
        O_RDONLY, O_RDWR, OPEN, OPENDIR, PendingRequest, READ, READDIR, RENAME, RMDIR, ROOT, Share,
        ShareLayout, WRITE, open_shares,
    };
    use terra_platform::filesystem::share::MIN_OPEN_FILES;

    type BodyForHandle = fn(u64) -> Vec<u8>;
    /// The `(opcode, node, body)` that a stalled metadata call is sent as, from the slow file's
    /// node and an open directory's handle.
    type MetadataRequest = fn(u64, u64) -> (u32, u64, Vec<u8>);

    async fn mount(share: Share, gate: Option<(Arc<IoGate>, GateMode)>) -> MountedShare {
        static SHARE_COMPONENT: OnceLock<(Engine, Component)> = OnceLock::new();
        let (engine, component) = SHARE_COMPONENT.get_or_init(|| {
            let engine = device_engine().unwrap();
            let component = Component::new(&engine, crate::test_fixtures::wasm::SHARE).unwrap();
            (engine, component)
        });
        let mut mounted = MountedShare::mount_with_linker(
            component,
            engine,
            share,
            "test",
            ShareLayout::RING_128,
            128,
            move |linker| match &gate {
                Some((gate, mode)) => install_io_gate(linker, gate, *mode),
                None => Ok(()),
            },
        )
        .await
        .unwrap();
        mounted.initialize().await;
        mounted
    }

    /// The node of `name` in the root, and a handle on it.
    async fn open_file(mounted: &mut MountedShare, name: &str, flags: u32) -> (u64, u64) {
        let node = mounted.lookup(ROOT, name).await;
        (node, mounted.open(node, flags).await)
    }

    /// The memory a request's reply would fill, which stays zero until the reply is published.
    fn reply_header(mounted: &MountedShare, pending: PendingRequest) -> Vec<u8> {
        mounted.ram().memory().read(pending.output, 16).unwrap()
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

    async fn mount_gated(operation: Operation) -> (tempfile::TempDir, MountedShare, Arc<IoGate>) {
        mount_with_gate(operation, GateMode::Stall(operation)).await
    }

    async fn mount_with_gate(
        operation: Operation,
        mode: GateMode,
    ) -> (tempfile::TempDir, MountedShare, Arc<IoGate>) {
        let (root, path) = fixture_root();
        let gate = IoGate::new();
        let access = if operation == Operation::Read {
            AccessMode::ReadOnly
        } else {
            AccessMode::ReadWrite
        };
        let grant = ShareGrant::new(&path, access).unwrap();
        let share = open_shares(&[grant], Some(1024)).remove(0);
        let mounted = mount(share, Some((gate.clone(), mode))).await;
        (root, mounted, gate)
    }

    /// Mounts a share whose descriptor drops the returned gate can hold, over a budget of
    /// `capacity` descriptors.
    async fn mount_with_blockable_drops(
        capacity: usize,
    ) -> (tempfile::TempDir, MountedShare, Arc<IoGate>) {
        let (root, path) = fixture_root();
        let gate = IoGate::new();
        let grant = ShareGrant::new(&path, AccessMode::ReadWrite).unwrap();
        let share = open_shares(&[grant], Some(capacity)).remove(0);
        let mounted = mount(share, Some((gate.clone(), GateMode::RetireDrops))).await;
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
            DiskGrant::File(DiskHandle::open(&disk_path, AccessMode::ReadWrite).unwrap()),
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
        let (slow_node, slow_handle) = open_file(&mut mounted, "slow", O_RDONLY).await;
        let (fast_node, fast_handle) = open_file(&mut mounted, "fast", O_RDONLY).await;
        gate.arm(1);
        let slow = mounted.submit(0, READ, slow_node, &read_body(slow_handle, 0));
        gate.wait_started(1).await;
        let fast = mounted
            .request(READ, fast_node, &read_body(fast_handle, 1), 0)
            .await;
        assert_eq!(&fast[16..], b"a");
        mounted.request(GETATTR, slow_node, &[], 0).await;
        mounted.lookup(ROOT, "slow").await;
        assert_eq!(reply_header(&mounted, slow), vec![0; 16]);
        gate.release.notify_one();
        assert_eq!(&mounted.receive(slow).await[16..], b"s");
        gate.dropped.acquire().await.unwrap().forget();
        gate.arm(1);
        let _slow = mounted.submit(0, READ, slow_node, &read_body(slow_handle, 0));
        gate.wait_started(1).await;
        let shutdown = Instant::now();
        mounted.close();
        assert!(shutdown.elapsed() < Duration::from_secs(3));
        gate.release.notify_one();
        tokio::time::timeout(GATE_ARRIVAL, gate.dropped.acquire())
            .await
            .expect("the abandoned host read eventually releases its resources")
            .unwrap()
            .forget();
        mounted.abort_and_join().await;
    }

    /// The host moves bytes into guest buffers itself, so a reset that returned earlier would let
    /// a running read land in memory that the guest has reused.
    #[tokio::test(flavor = "multi_thread")]
    async fn reset_waits_for_running_reads_and_drops_their_replies() {
        let (_root, mut mounted, gate) = mount_gated(Operation::Read).await;
        let (node, handle) = open_file(&mut mounted, "slow", O_RDONLY).await;
        gate.arm(1);
        let slow = mounted.submit(0, READ, node, &read_body(handle, 0));
        gate.wait_started(1).await;
        let channel = mounted.channel().clone();
        let reset = tokio::task::spawn_blocking(move || {
            channel.write(crate::test_support::virtio::STATUS, &[0; 4])
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!reset.is_finished());
        gate.release.notify_one();
        reset.await.unwrap().unwrap();
        assert_eq!(reply_header(&mounted, slow), vec![0; 16]);
        mounted.close();
        mounted.abort_and_join().await;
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
            let (node, handle) = open_file(&mut mounted, "slow", O_RDWR).await;
            let (fast_node, fast_handle) = open_file(&mut mounted, "fast", O_RDONLY).await;
            // The close that follows flushes the open file, which stalls too.
            gate.arm(2);
            let pending = mounted.submit(0, opcode, node, &body(handle));
            gate.wait_started(1).await;
            assert_eq!(
                &mounted
                    .request(READ, fast_node, &read_body(fast_handle, 0), 0)
                    .await[16..],
                b"f"
            );
            let start = Instant::now();
            let error = mounted.channel().close().unwrap_err();
            assert!(
                format!("{error:#}").contains("MMIO filesystem device error"),
                "{error:#}"
            );
            assert!(start.elapsed() < Duration::from_secs(2));
            assert!(
                gate.started.available_permits() > 0,
                "close did not attempt a flush"
            );
            assert_eq!(reply_header(&mounted, pending), vec![0; 16]);
            mounted.close();
            gate.release.notify_waiters();
            mounted.abort_and_join().await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn close_waits_for_responsive_flush() {
        let (_root, mut mounted, gate) = mount_gated(Operation::Sync).await;
        open_file(&mut mounted, "slow", O_RDWR).await;
        open_file(&mut mounted, "fast", O_RDWR).await;
        gate.arm(2);
        let channel = mounted.channel().clone();
        let close = tokio::task::spawn_blocking(move || channel.close());
        gate.wait_started(2).await;
        assert!(!close.is_finished());
        gate.release.notify_waiters();
        close.await.unwrap().unwrap();
        mounted.abort_and_join().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stalled_metadata_preserves_other_io_init_and_close() {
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
            let (slow_node, _) = open_file(&mut mounted, "slow", O_RDONLY).await;
            let (fast_node, fast_handle) = open_file(&mut mounted, "fast", O_RDONLY).await;
            let directory = mounted.request(OPENDIR, ROOT, &[0; 8], 0).await;
            let (opcode, node, body) = stalled_request(slow_node, fuse::reply_u64(&directory, 16));
            gate.arm(1);
            let pending = mounted.submit(0, opcode, node, &body);
            gate.wait_started(1).await;
            assert_eq!(
                &mounted
                    .request(READ, fast_node, &read_body(fast_handle, 0), 0)
                    .await[16..],
                b"f"
            );
            mounted.initialize().await;
            mounted.close();
            gate.release.notify_waiters();
            let ram = mounted.ram().clone();
            mounted.abort_and_join().await;
            assert_eq!(ram.memory().read(pending.output, 16).unwrap(), vec![0; 16]);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stalled_open_cannot_change_the_new_mount_after_init() {
        let (_root, mut mounted, gate) = mount_gated(Operation::Open).await;
        let slow_node = mounted.lookup(ROOT, "slow").await;
        let open = fuse::open_body(O_RDONLY);
        gate.arm(1);
        let old_open = mounted.submit(0, OPEN, slow_node, &open);
        gate.wait_started(1).await;

        mounted.initialize().await;
        let fast_node = mounted.lookup(ROOT, "fast").await;
        assert_eq!(fast_node, slow_node);
        gate.arm(1);
        let new_open = mounted.submit(2, OPEN, fast_node, &open);
        gate.wait_started(1).await;

        gate.release.notify_one();
        assert_eq!(fuse::reply_error(&mounted.receive(old_open).await), ENODEV);
        gate.release.notify_one();
        let reply = mounted.receive(new_open).await;
        assert_eq!(fuse::reply_error(&reply), 0);
        let handle = fuse::reply_u64(&reply, 16);
        let read = mounted
            .request(READ, fast_node, &read_body(handle, 0), 0)
            .await;
        assert_eq!(&read[16..], b"f");
        mounted.close();
        mounted.abort_and_join().await;
    }

    /// Linux never forgets a node it is opening.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_node_forgotten_during_its_open_is_gone() {
        let (_root, mut mounted, gate) = mount_gated(Operation::Open).await;
        let node = mounted.lookup(ROOT, "slow").await;
        gate.arm(1);
        let open = mounted.submit(0, OPEN, node, &fuse::open_body(O_RDONLY));
        gate.wait_started(1).await;
        let forget = mounted.submit_forget(FORGET, node, &1_u64.to_le_bytes());
        assert_eq!(mounted.receive(forget.unwrap()).await, b"");
        gate.release.notify_one();
        let reply = mounted.receive(open).await;
        assert_eq!(fuse::reply_error(&reply), ENOENT);
        mounted.close();
        mounted.abort_and_join().await;
    }

    /// The component counts a listing only once all of it arrived, so several at once would run it
    /// out of memory.
    #[tokio::test(flavor = "multi_thread")]
    async fn directories_are_listed_one_at_a_time() {
        let (_root, mut mounted, gate) = mount_gated(Operation::ReadDirectory).await;
        let mut listings = Vec::new();
        gate.arm(2);
        for slot in [2, 3] {
            let directory = mounted.request(OPENDIR, ROOT, &[0; 8], 0).await;
            let body = fuse::io_body(fuse::reply_u64(&directory, 16), 0, 256);
            listings.push(mounted.submit(slot, READDIR, ROOT, &body));
        }
        gate.wait_started(1).await;
        let second = tokio::time::timeout(Duration::from_millis(50), gate.started.acquire()).await;
        assert!(second.is_err(), "the second listing waits for the first");
        gate.release.notify_one();
        gate.wait_started(1).await;
        gate.release.notify_one();
        for listing in listings {
            assert_eq!(fuse::reply_error(&mounted.receive(listing).await), 0);
        }
        mounted.close();
        mounted.abort_and_join().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stalled_directory_removal_waits_without_stalling_requests() {
        let (root, mut mounted, gate) = mount_gated(Operation::DirectoryRemoval).await;
        std::fs::create_dir(root.path().join("directory")).unwrap();
        mounted.lookup(ROOT, "directory").await;
        gate.arm(1);
        let removal = mounted.submit(0, RMDIR, ROOT, &fuse::name_body("directory"));
        gate.wait_started(1).await;
        let getattr = mounted.submit(2, GETATTR, ROOT, &[]);
        assert_eq!(fuse::reply_error(&mounted.receive(getattr).await), 0);
        assert!(removal.try_read_reply(mounted.ram()).unwrap().is_none());
        gate.release.notify_waiters();
        assert_eq!(fuse::reply_error(&mounted.receive(removal).await), 0);
        assert!(!root.path().join("directory").exists());
        mounted.close();
        mounted.abort_and_join().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stalled_descriptor_drops_remain_bounded_and_do_not_block_init_or_close() {
        let (root, mut mounted, gate) = mount_with_blockable_drops(1 + MIN_OPEN_FILES).await;
        let node = mounted.lookup(ROOT, "slow").await;
        for _ in 0..MIN_OPEN_FILES {
            mounted
                .request(OPEN, node, &fuse::open_body(O_RDONLY), 0)
                .await;
        }
        let release = gate.block_drops();
        mounted.initialize().await;
        gate.wait_started(1).await;
        let create = fuse::create_body("fast");
        let denied = mounted.submit(1, CREATE, ROOT, &create);
        assert_eq!(fuse::reply_error(&mounted.receive(denied).await), ENFILE);
        mounted.request(GETATTR, ROOT, &[], 0).await;
        drop(release);
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let attempt = mounted.submit(1, CREATE, ROOT, &create);
                if fuse::reply_error(&mounted.receive(attempt).await) == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let release = gate.block_drops();
        mounted.close();
        drop(release);
        mounted.abort_and_join().await;
        drop(root);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn forget_uses_the_hiprio_queue_when_the_request_ring_is_full() {
        let (_root, mut mounted, gate) = mount_gated(Operation::Read).await;
        let mut handles = Vec::new();
        for index in 0..64 {
            handles.push(open_file(&mut mounted, &format!("slot-{index}"), O_RDONLY).await);
        }
        gate.arm(handles.len());
        let mut pending = Vec::new();
        let first = handles[0].0;
        for (index, (node, handle)) in handles.into_iter().enumerate() {
            pending.push(mounted.submit(
                u16::try_from(index).unwrap(),
                READ,
                node,
                &read_body(handle, 0),
            ));
        }
        gate.wait_started(64).await;
        let forget = mounted
            .submit_forget(FORGET, first, &1_u64.to_le_bytes())
            .unwrap();
        assert_eq!(mounted.receive(forget).await, Vec::<u8>::new());
        gate.release.notify_waiters();
        for read in pending {
            assert_eq!(&mounted.receive(read).await[16..], b"s");
        }
        mounted.close();
        mounted.abort_and_join().await;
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
            let mut shares = open_shares(&[stalled_grant, healthy_grant], Some(128));
            let gate = IoGate::new();
            let mut healthy = mount(shares.remove(1), None).await;
            let mut stalled = mount(
                shares.remove(0),
                Some((gate.clone(), GateMode::RetireDrops)),
            )
            .await;
            for index in 0..40 {
                open_file(&mut stalled, &format!("slot-{index}"), O_RDONLY).await;
            }

            let release = gate.block_drops();
            stalled.initialize().await;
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
                let (node, handle) = open_file(&mut healthy, "fast", O_RDONLY).await;
                let read = healthy.submit(0, READ, node, &fuse::io_body(handle, 0, 4));
                assert_eq!(&healthy.receive(read).await[16..], b"fast");
                read_disk_bytes().await;
            })
            .await
            .unwrap();
            stalled.close();
            stalled.abort_and_join().await;
            healthy.close();
            healthy.abort_and_join().await;
            drop(release);
        });
        runtime.shutdown_timeout(Duration::from_secs(1));
    }

    /// Two mounts share a budget of [`MIN_OPEN_FILES`] open files; one holds drops blocked across its
    /// INIT while the other and a guest disk keep working, and its close does not wait for them.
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
        let mut shares = open_shares(&grants, Some(2 + MIN_OPEN_FILES));
        let gate = IoGate::new();
        let mut mounted_b = mount(shares.remove(1), None).await;
        let mut mounted_a = mount(
            shares.remove(0),
            Some((gate.clone(), GateMode::RetireDrops)),
        )
        .await;
        open_file(&mut mounted_a, "slot-0", O_RDONLY).await;
        let release = gate.block_drops();
        mounted_a.initialize().await;
        tokio::time::timeout(Duration::from_secs(3), gate.drop_started.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();

        let (node, handle) = open_file(&mut mounted_b, "fast", O_RDONLY).await;
        assert_eq!(
            &mounted_b
                .request(READ, node, &read_body(handle, 0), 0)
                .await[16..],
            b"f"
        );
        read_disk_bytes().await;
        let start = Instant::now();
        mounted_a.close();
        assert!(start.elapsed() < Duration::from_secs(3));
        drop(release);
        mounted_a.abort_and_join().await;
        mounted_b.close();
        mounted_b.abort_and_join().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stalled_store_cleanup_keeps_other_store_and_disk_progressing() {
        stalled_cleanup_tiny_pool_case(false, AccessMode::ReadWrite, AccessMode::ReadWrite).await;
        stalled_cleanup_tiny_pool_case(true, AccessMode::ReadWrite, AccessMode::ReadOnly).await;
        stalled_cleanup_tiny_pool_case(true, AccessMode::ReadOnly, AccessMode::ReadWrite).await;
    }

    /// A request resolves its path before the host looks, so a rename of an ancestor in between
    /// must not turn into ESTALE.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_rename_during_a_stalled_request_does_not_make_its_node_stale() {
        let cases: [(Operation, u32, Vec<u8>); 2] = [
            (Operation::Stat, GETATTR, Vec::new()),
            (Operation::Open, OPEN, fuse::open_body(O_RDONLY)),
        ];
        for (operation, opcode, body) in cases {
            let (root, mut mounted, gate) =
                mount_with_gate(operation, GateMode::StallBefore(operation)).await;
            std::fs::create_dir(root.path().join("directory")).unwrap();
            std::fs::write(root.path().join("directory/child"), "child").unwrap();
            let directory = mounted.lookup(ROOT, "directory").await;
            let entry = mounted
                .request(LOOKUP, directory, &fuse::name_body("child"), 0)
                .await;
            let child = fuse::reply_u64(&entry, 16);
            gate.arm(1);
            let pending = mounted.submit(0, opcode, child, &body);
            gate.wait_started(1).await;
            mounted
                .request(RENAME, ROOT, &fuse::rename_body("directory", "moved"), 0)
                .await;
            gate.release.notify_one();
            let reply = mounted.receive(pending).await;
            assert_eq!(fuse::reply_error(&reply), 0, "FUSE opcode {opcode}");
            mounted.close();
            mounted.abort_and_join().await;
        }
    }

    /// The host answered the LOOKUP with the old name, which the rename has since replaced.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_lookup_overtaken_by_a_rename_does_not_move_the_node_back() {
        let (_root, mut mounted, gate) = mount_gated(Operation::Lookup).await;
        let node = mounted.lookup(ROOT, "slow").await;
        gate.arm(1);
        let lookup = mounted.submit(0, LOOKUP, ROOT, &fuse::name_body("slow"));
        gate.wait_started(1).await;
        mounted
            .request(RENAME, ROOT, &fuse::rename_body("slow", "moved"), 0)
            .await;
        gate.release.notify_one();
        let reply = mounted.receive(lookup).await;
        assert_eq!(fuse::reply_error(&reply), 0);
        assert_eq!(fuse::reply_u64(&reply, 16), node);
        mounted.request(GETATTR, node, &[], 0).await;
        mounted.close();
        mounted.abort_and_join().await;
    }
}
