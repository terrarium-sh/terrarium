//! Host disk capabilities and block component linker.

use super::backing::{BackingError, BlockBacking, DiskGrant};
use super::bindings::disk;
use crate::component::AccessMode;
use crate::component::bindings::memory::GuestRange;
use crate::component::context::{DeviceContext, DeviceHost, add_device_imports};
use crate::memory::GuestRam;
use std::sync::atomic::AtomicU8;
use std::sync::{Arc, Mutex};
use terra_limits::MAX_GUEST_TRANSFER_BYTES;
use terra_platform::filesystem::disk::check_range;
use wasmtime::Engine;
use wasmtime::component::HasSelf;
use wasmtime_wasi::{WasiCtxView, WasiView};

// Kani cannot run tokio, so the proofs supply the blocking pool.
#[cfg(kani)]
use proofs::run_blocking;

pub struct BlockHost {
    pub context: DeviceContext,
    disk: DiskGate,
}

/// The device's one disk grant, with the capacity every request is checked against.
struct DiskGate {
    grant: Arc<Mutex<DiskGrant>>,
    capacity: u64,
    access: AccessMode,
    slot: Arc<tokio::sync::Semaphore>,
}

impl DiskGate {
    fn new(grant: DiskGrant) -> Self {
        Self {
            capacity: grant.capacity(),
            access: grant.access(),
            grant: Arc::new(Mutex::new(grant)),
            slot: Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }
}

impl BlockHost {
    #[must_use]
    pub fn new(ram: GuestRam, disk: DiskGrant) -> Self {
        Self {
            context: DeviceContext::with_ram(ram),
            disk: DiskGate::new(disk),
        }
    }

    #[must_use]
    pub(crate) const fn disk_access(&self) -> AccessMode {
        self.disk.access
    }
}

impl DeviceHost for BlockHost {
    fn context(&mut self) -> &mut DeviceContext {
        &mut self.context
    }
}
impl WasiView for BlockHost {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        self.context.ctx()
    }
}

impl AsMut<BlockHost> for BlockHost {
    fn as_mut(&mut self) -> &mut Self {
        self
    }
}

impl crate::box_runtime::store::StoreHost for BlockHost {}

fn check_request(
    offset: u64,
    len: u64,
    max_len: u64,
    capacity: u64,
) -> Result<(), disk::DiskError> {
    if len > max_len {
        return Err(disk::DiskError::TooLarge);
    }
    check_range(capacity, offset, len).map_err(|_| disk::DiskError::OutOfRange)
}

const fn guest_error(error: BackingError) -> disk::DiskError {
    match error {
        BackingError::OutOfRange => disk::DiskError::OutOfRange,
        BackingError::ReadOnly => disk::DiskError::Readonly,
        BackingError::Io => disk::DiskError::Io,
    }
}

fn run_disk_job<T: Send + 'static, F>(
    disk: &DiskGate,
    offset: u64,
    len: u64,
    max_len: u64,
    operation: F,
) -> impl core::future::Future<Output = Result<T, disk::DiskError>> + Send + use<T, F>
where
    F: FnOnce(&mut DiskGrant) -> Result<T, BackingError> + Send + 'static,
{
    let grant = Arc::clone(&disk.grant);
    let capacity = disk.capacity;
    let slot = Arc::clone(&disk.slot);
    async move {
        check_request(offset, len, max_len, capacity)?;
        run_blocking(slot, move || run_on_grant(&grant, operation)).await
    }
}

#[cfg(not(kani))]
async fn run_blocking<T: Send + 'static>(
    slot: Arc<tokio::sync::Semaphore>,
    job: impl FnOnce() -> Result<T, disk::DiskError> + Send + 'static,
) -> Result<T, disk::DiskError> {
    let permit = slot
        .acquire_owned()
        .await
        .map_err(|_| disk::DiskError::Io)?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        job()
    })
    .await
    .map_err(|_| disk::DiskError::Io)?
}

fn run_on_grant<T>(
    grant: &Mutex<DiskGrant>,
    operation: impl FnOnce(&mut DiskGrant) -> Result<T, BackingError>,
) -> Result<T, disk::DiskError> {
    let mut grant = grant.lock().map_err(|_| disk::DiskError::Io)?;
    operation(&mut grant).map_err(guest_error)
}

impl<T: Send + 'static> disk::HostWithStore<T> for HasSelf<BlockHost> {
    fn read_into_guest(
        host: &wasmtime::component::Accessor<T, Self>,
        offset: u64,
        targets: Vec<GuestRange>,
    ) -> impl core::future::Future<Output = Result<(), disk::DiskError>> + Send {
        host.with(|mut access| {
            let host = access.get();
            disk_read_into_guest(&host.disk, host.context.guest_ram(), offset, targets)
        })
    }
    fn write_from_guest(
        host: &wasmtime::component::Accessor<T, Self>,
        offset: u64,
        sources: Vec<GuestRange>,
    ) -> impl core::future::Future<Output = Result<(), disk::DiskError>> + Send {
        host.with(|mut access| {
            let host = access.get();
            disk_write_from_guest(&host.disk, host.context.guest_ram(), offset, sources)
        })
    }
    fn discard(
        host: &wasmtime::component::Accessor<T, Self>,
        offset: u64,
        len: u64,
    ) -> impl core::future::Future<Output = Result<(), disk::DiskError>> + Send {
        host.with(|mut access| disk_discard(&access.get().disk, offset, len))
    }
    fn sync(
        host: &wasmtime::component::Accessor<T, Self>,
    ) -> impl core::future::Future<Output = Result<(), disk::DiskError>> + Send {
        host.with(|mut access| disk_sync(&access.get().disk))
    }
}

fn disk_read_into_guest(
    disk: &DiskGate,
    ram: &GuestRam,
    offset: u64,
    targets: Vec<GuestRange>,
) -> impl core::future::Future<Output = Result<(), disk::DiskError>> + Send + use<> {
    run_transfer(disk, ram, offset, targets, move |grant, guest| {
        grant.read_at(offset, guest)
    })
}

fn disk_write_from_guest(
    disk: &DiskGate,
    ram: &GuestRam,
    offset: u64,
    sources: Vec<GuestRange>,
) -> impl core::future::Future<Output = Result<(), disk::DiskError>> + Send + use<> {
    run_transfer(disk, ram, offset, sources, move |grant, guest| {
        grant.write_at(offset, guest)
    })
}

/// Moves consecutive disk bytes from `offset` through the guest ranges in order.
fn run_transfer<F>(
    disk: &DiskGate,
    ram: &GuestRam,
    offset: u64,
    ranges: Vec<GuestRange>,
    transfer: F,
) -> impl core::future::Future<Output = Result<(), disk::DiskError>> + Send + use<F>
where
    F: Fn(&mut DiskGrant, &[&[AtomicU8]]) -> Result<(), BackingError> + Send + 'static,
{
    let ram = ram.clone();
    let len = ranges
        .iter()
        .fold(0_u64, |total, range| total.saturating_add(range.len));
    run_disk_job(disk, offset, len, MAX_GUEST_TRANSFER_BYTES, move |grant| {
        let guest = ram.resolve_runs(&ranges).ok_or(BackingError::OutOfRange)?;
        transfer(grant, &guest)
    })
}

fn disk_discard(
    disk: &DiskGate,
    offset: u64,
    len: u64,
) -> impl core::future::Future<Output = Result<(), disk::DiskError>> + Send + use<> {
    run_disk_job(
        disk,
        offset,
        len,
        terra_limits::MAX_GUEST_DISCARD_BYTES,
        move |grant| grant.discard(offset, len),
    )
}

fn disk_sync(
    disk: &DiskGate,
) -> impl core::future::Future<Output = Result<(), disk::DiskError>> + Send + use<> {
    run_disk_job(disk, 0, 0, 0, |grant| grant.sync())
}

impl disk::Host for BlockHost {
    fn capacity(&mut self) -> u64 {
        self.disk.capacity
    }
}

pub fn block_component_linker<T: WasiView + AsMut<BlockHost> + 'static>(
    engine: &Engine,
) -> wasmtime::Result<wasmtime::component::Linker<T>> {
    let mut linker = wasmtime::component::Linker::new(engine);
    disk::add_to_linker::<T, HasSelf<BlockHost>>(&mut linker, AsMut::as_mut)?;
    add_device_imports(&mut linker, |host: &mut T| host.as_mut().context())?;
    Ok(linker)
}

#[cfg(kani)]
mod proofs;

#[cfg(test)]
mod tests {
    use crate::component::AccessMode;
    use crate::component::block::backing::BoundedDisk;
    use std::assert_matches;
    #[tokio::test]
    async fn cancelled_waiter_keeps_its_disk_slot_until_blocking_work_returns() {
        use super::{
            BlockHost, GuestRange, disk::DiskError, disk_read_into_guest, disk_sync, run_disk_job,
        };

        let host = BlockHost::new(
            crate::memory::GuestRam::new(4096).unwrap(),
            crate::component::block::backing::DiskGrant::Mem(
                crate::component::block::backing::BoundedDisk::new(0, AccessMode::ReadWrite),
            ),
        );
        let other = BlockHost::new(
            crate::memory::GuestRam::new(4096).unwrap(),
            crate::component::block::backing::DiskGrant::Mem(
                crate::component::block::backing::BoundedDisk::new(0, AccessMode::ReadWrite),
            ),
        );
        let (started, started_rx) = tokio::sync::oneshot::channel();
        let (release, release_rx) = std::sync::mpsc::sync_channel(0);
        let operation = run_disk_job(&host.disk, 0, 0, 0, move |_| {
            started.send(()).expect("work started");
            release_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("work released");
            Ok(())
        });
        assert_matches!(
            disk_read_into_guest(
                &host.disk,
                host.context.guest_ram(),
                u64::MAX,
                vec![GuestRange { offset: 0, len: 1 }],
            )
            .await,
            Err(DiskError::OutOfRange)
        );
        let waiter = tokio::spawn(operation);
        started_rx.await.expect("work is running");
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        let sync = disk_sync(&host.disk);
        tokio::pin!(sync);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), &mut sync)
                .await
                .is_err()
        );
        disk_sync(&other.disk)
            .await
            .expect("other disk stays available");
        release.send(()).expect("work unblocked");
        tokio::time::timeout(std::time::Duration::from_secs(2), sync)
            .await
            .expect("queued sync completes after cancelled work")
            .expect("disk synced");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn component_completes_host_io_failures_with_ioerr() {
        use super::{BlockHost, DiskGrant};
        use crate::component::block::component_tests::fixture_with_host;
        use crate::engine::device_engine;
        use terra_hypervisor::memory::MemoryRange;

        let host = BlockHost::new(
            crate::memory::GuestRam::new(256 * 1024).unwrap(),
            DiskGrant::Mem(BoundedDisk::new(4096, AccessMode::ReadWrite)),
        );
        let disk = std::sync::Arc::clone(&host.disk.grant);
        assert!(
            std::panic::catch_unwind(|| {
                let _guard = disk.lock().unwrap();
                panic!("disk failed");
            })
            .is_err()
        );
        let engine = device_engine().unwrap();
        let component =
            wasmtime::component::Component::new(&engine, crate::test_fixtures::wasm::BLOCK)
                .unwrap();
        let mut fixture = fixture_with_host(&engine, host, &component).await;
        for (request_type, ranges) in [
            (
                0,
                vec![MemoryRange {
                    addr: 0x2000,
                    len: 512,
                }],
            ),
            (
                1,
                vec![MemoryRange {
                    addr: 0x2000,
                    len: 512,
                }],
            ),
            (4, vec![]),
        ] {
            fixture.stage_request(request_type, 0, &ranges, 0x3000);
            assert_eq!(fixture.complete_request().await, 1);
            assert_eq!(fixture.read(0x3000, 1).unwrap(), [1]);
        }
    }

    /// A reset waits for host I/O that is moving guest bytes, so nothing lands in the guest's
    /// buffers afterwards. The old request never completes, and a newly negotiated queue works.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn component_reset_fences_inflight_host_io() {
        use super::{BlockBacking, BlockHost, DiskGrant};
        use crate::component::block::component_tests::fixture_with_host;
        use crate::engine::device_engine;
        use crate::memory::tests::guest_bytes;
        use terra_hypervisor::memory::MemoryRange;

        let mut backing = BoundedDisk::new(4096, AccessMode::ReadWrite);
        backing.write_at(0, &[&guest_bytes(&[0xA5; 512])]).unwrap();
        let host = BlockHost::new(
            crate::memory::GuestRam::new(256 * 1024).unwrap(),
            DiskGrant::Mem(backing),
        );
        let disk = std::sync::Arc::clone(&host.disk.grant);
        let disk_slot = std::sync::Arc::clone(&host.disk.slot);
        let engine = device_engine().unwrap();
        let component =
            wasmtime::component::Component::new(&engine, crate::test_fixtures::wasm::BLOCK)
                .unwrap();
        let mut fixture = fixture_with_host(&engine, host, &component).await;
        let (locked, locked_rx) = tokio::sync::oneshot::channel();
        let (release, release_rx) = std::sync::mpsc::sync_channel(0);
        let blocker = std::thread::spawn(move || {
            let _guard = disk.lock().unwrap();
            locked.send(()).unwrap();
            release_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
        });
        locked_rx.await.unwrap();
        fixture.stage_request(
            0,
            0,
            &[MemoryRange {
                addr: 0x2000,
                len: 512,
            }],
            0x3000,
        );
        fixture
            .device
            .write(
                crate::test_support::virtio::QUEUE_NOTIFY,
                &0_u32.to_le_bytes(),
            )
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while disk_slot.available_permits() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("host read is suspended");
        std::thread::scope(|scope| {
            let reset = scope.spawn(|| fixture.device.reset());
            std::thread::sleep(std::time::Duration::from_millis(100));
            assert!(!reset.is_finished(), "reset waits for the running read");
            release.send(()).unwrap();
            reset.join().unwrap().unwrap();
        });
        blocker.join().unwrap();
        fixture.write(0x2000, &[0xCD; 512]).unwrap();
        fixture.clear_queue();
        assert_eq!(
            fixture
                .submit_request(
                    0,
                    0,
                    &[MemoryRange {
                        addr: 0x4000,
                        len: 512
                    }],
                    0x3100
                )
                .await,
            0
        );
        assert_eq!(fixture.read(0x4000, 512).unwrap(), [0xA5; 512]);
        assert_eq!(fixture.read(0x2000, 512).unwrap(), [0xCD; 512]);
        assert_eq!(fixture.read(0x3000, 1).unwrap(), [0xFF]);
        assert_eq!(fixture.read(0x23002, 2).unwrap(), 1_u16.to_le_bytes());
        fixture.device.close().unwrap();
    }
}
