//! Host disk capabilities and block component linker.

use super::backing::{DiskError, DiskGrant};
use super::bindings::disk;
use crate::component::AccessMode;
use crate::component::bindings::memory::GuestRange;
use crate::component::context::{DeviceContext, DeviceHost, add_device_imports};
use crate::memory::GuestRam;
use std::sync::Arc;
use std::sync::atomic::AtomicU8;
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

impl BlockHost {
    #[must_use]
    pub fn new(ram: GuestRam, disk: DiskGrant) -> Self {
        Self {
            context: DeviceContext::with_ram(ram),
            disk: DiskGate(Arc::new(disk)),
        }
    }

    #[must_use]
    pub(crate) fn disk_access(&self) -> AccessMode {
        self.disk.0.access()
    }
}

/// The device's one disk.
struct DiskGate(Arc<DiskGrant>);

impl DiskGate {
    /// Runs `operation` on a blocking thread, where it goes on when the caller stops waiting.
    fn run<F>(&self, operation: F) -> impl Future<Output = Result<(), ()>> + Send + use<F>
    where
        F: FnOnce(&DiskGrant) -> Result<(), DiskError> + Send + 'static,
    {
        let disk = Arc::clone(&self.0);
        run_blocking(move || operation(&disk))
    }

    /// Moves consecutive disk bytes through the guest ranges in order.
    fn transfer<F>(
        &self,
        ram: &GuestRam,
        ranges: Vec<GuestRange>,
        transfer: F,
    ) -> impl Future<Output = Result<(), ()>> + Send + use<F>
    where
        F: FnOnce(&DiskGrant, &[&[AtomicU8]]) -> Result<(), DiskError> + Send + 'static,
    {
        let ram = ram.clone();
        self.run(move |disk| {
            let guest = ram.resolve_runs(&ranges).ok_or(DiskError::OutOfRange)?;
            transfer(disk, &guest)
        })
    }

    fn read_into_guest(
        &self,
        ram: &GuestRam,
        offset: u64,
        targets: Vec<GuestRange>,
    ) -> impl Future<Output = Result<(), ()>> + Send + use<> {
        self.transfer(ram, targets, move |disk, guest| disk.read_at(offset, guest))
    }

    fn write_from_guest(
        &self,
        ram: &GuestRam,
        offset: u64,
        sources: Vec<GuestRange>,
    ) -> impl Future<Output = Result<(), ()>> + Send + use<> {
        self.transfer(ram, sources, move |disk, guest| {
            disk.write_at(offset, guest)
        })
    }

    fn discard(
        &self,
        offset: u64,
        len: u64,
    ) -> impl Future<Output = Result<(), ()>> + Send + use<> {
        self.run(move |disk| disk.discard(offset, len))
    }

    fn sync(&self) -> impl Future<Output = Result<(), ()>> + Send + use<> {
        self.run(DiskGrant::sync)
    }
}

#[cfg(not(kani))]
async fn run_blocking(
    job: impl FnOnce() -> Result<(), DiskError> + Send + 'static,
) -> Result<(), ()> {
    let result = tokio::task::spawn_blocking(job).await.map_err(drop)?;
    result.map_err(drop)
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

impl<T: Send + 'static> disk::HostWithStore<T> for HasSelf<BlockHost> {
    fn read_into_guest(
        host: &wasmtime::component::Accessor<T, Self>,
        offset: u64,
        targets: Vec<GuestRange>,
    ) -> impl Future<Output = Result<(), ()>> + Send {
        host.with(|mut access| {
            let BlockHost { context, disk } = access.get();
            disk.read_into_guest(context.guest_ram(), offset, targets)
        })
    }

    fn write_from_guest(
        host: &wasmtime::component::Accessor<T, Self>,
        offset: u64,
        sources: Vec<GuestRange>,
    ) -> impl Future<Output = Result<(), ()>> + Send {
        host.with(|mut access| {
            let BlockHost { context, disk } = access.get();
            disk.write_from_guest(context.guest_ram(), offset, sources)
        })
    }

    fn discard(
        host: &wasmtime::component::Accessor<T, Self>,
        offset: u64,
        len: u64,
    ) -> impl Future<Output = Result<(), ()>> + Send {
        host.with(|mut access| access.get().disk.discard(offset, len))
    }

    fn sync(
        host: &wasmtime::component::Accessor<T, Self>,
    ) -> impl Future<Output = Result<(), ()>> + Send {
        host.with(|mut access| access.get().disk.sync())
    }
}

impl disk::Host for BlockHost {
    fn capacity(&mut self) -> u64 {
        self.disk.0.capacity()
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
    use super::{BlockHost, DiskGrant};
    use crate::component::block::backing::tests::{hold_reads, packed_disk};
    use crate::component::block::component_tests::{
        DATA, DATA_DESCRIPTOR, Fixture, STATUS, T_FLUSH, T_IN, USED, fixture_with_host, one,
    };
    use crate::engine::device_engine;
    use crate::test_support::virtio;
    use std::sync::Arc;
    use std::time::Duration;
    use terra_limits::MAX_ACTIVE_DISK_REQUESTS;

    async fn packed_fixture() -> (Arc<DiskGrant>, Fixture) {
        let ram = crate::memory::GuestRam::new(256 * 1024).unwrap();
        let host = BlockHost::new(ram, packed_disk(&[0xA5; 4096]));
        let disk = Arc::clone(&host.disk.0);
        let engine = device_engine().unwrap();
        let component =
            wasmtime::component::Component::new(&engine, crate::test_fixtures::wasm::BLOCK)
                .unwrap();
        (disk, fixture_with_host(&engine, host, &component).await)
    }

    fn ring_doorbell(fixture: &Fixture) {
        fixture
            .device
            .write(virtio::QUEUE_NOTIFY, &0_u32.to_le_bytes())
            .unwrap();
    }

    /// The disk requests that the host is running: each holds the disk, as do the host itself and
    /// the test.
    fn running_requests(disk: &Arc<DiskGrant>) -> usize {
        Arc::strong_count(disk) - 2
    }

    async fn wait_for_running_requests(disk: &Arc<DiskGrant>, expected: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while running_requests(disk) != expected {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the requests start");
    }

    /// Asks for one read more than may run at once, and waits until the others run.
    async fn overfill(disk: &Arc<DiskGrant>, fixture: &mut Fixture) {
        for _ in 0..=MAX_ACTIVE_DISK_REQUESTS {
            fixture.stage_request(T_IN, 0, &one(DATA, 512), STATUS);
        }
        ring_doorbell(fixture);
        wait_for_running_requests(disk, MAX_ACTIVE_DISK_REQUESTS).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[allow(clippy::await_holding_lock)]
    async fn a_request_is_answered_while_an_earlier_one_stalls() {
        let (disk, mut fixture) = packed_fixture().await;
        let held_reads = hold_reads(&disk);
        fixture.stage_request(T_IN, 0, &one(DATA, 512), STATUS);
        ring_doorbell(&fixture);
        wait_for_running_requests(&disk, 1).await;
        assert_eq!(fixture.submit_request(T_FLUSH, 0, &[], STATUS + 1).await, 0);
        assert_eq!(fixture.read(STATUS, 1).unwrap(), [0xFF]);
        drop(held_reads);
        fixture.complete_request().await;
        assert_eq!(fixture.read(STATUS, 1).unwrap(), [0]);
    }

    /// The guest rings no doorbell again for a request that found every slot taken.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[allow(clippy::await_holding_lock)]
    async fn a_waiting_request_starts_once_another_finishes() {
        let (disk, mut fixture) = packed_fixture().await;
        let held_reads = hold_reads(&disk);
        overfill(&disk, &mut fixture).await;
        drop(held_reads);
        let all = u16::try_from(MAX_ACTIVE_DISK_REQUESTS + 1).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while fixture.read(USED + 2, 2).unwrap() != all.to_le_bytes() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("every request is answered");
    }

    /// The host moves bytes into guest buffers itself, so a reset that returned earlier would let
    /// a running read land in memory that the guest has reused. The running reads never complete,
    /// and one that was still in the ring never starts.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[allow(clippy::await_holding_lock)]
    async fn a_guest_reset_waits_for_running_reads_and_drops_the_others() {
        const LATE_DATA: u64 = DATA + 512;
        let (disk, mut fixture) = packed_fixture().await;
        let held_reads = hold_reads(&disk);
        overfill(&disk, &mut fixture).await;
        // A request's descriptors are read when it starts, so only a late read would land here.
        fixture
            .write(DATA_DESCRIPTOR, &LATE_DATA.to_le_bytes())
            .unwrap();
        std::thread::scope(|scope| {
            let reset = scope.spawn(|| fixture.device.write(virtio::STATUS, &[0; 4]));
            std::thread::sleep(Duration::from_millis(100));
            assert!(!reset.is_finished(), "reset waits for the running reads");
            assert_eq!(running_requests(&disk), MAX_ACTIVE_DISK_REQUESTS);
            drop(held_reads);
            reset.join().unwrap().unwrap();
        });
        assert_eq!(fixture.read(DATA, 512).unwrap(), [0xA5; 512]);
        fixture.device.close().unwrap();
        assert_eq!(fixture.read(LATE_DATA, 512).unwrap(), [0; 512]);
        assert_eq!(fixture.read(STATUS, 1).unwrap(), [0xFF]);
        assert_eq!(fixture.read(USED + 2, 2).unwrap(), [0; 2]);
    }
}
