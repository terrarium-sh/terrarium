//! Fixtures that exercise the production device runtime without starting a virtual machine.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::TrustedArtifacts;
use crate::box_runtime::{BoxHost, BoxRuntime};
use crate::component::block::backing::{DiskGrant, FileDisk};
use crate::component::context::{DeviceContext, DeviceHost};
use crate::component::{AccessMode, MmioDevice};
use crate::memory::{BoundedMemory, GuestRam};
use wasmtime::{Engine, Store, StoreLimits, StoreLimitsBuilder};
use wasmtime_wasi::{WasiCtxView, WasiView};

mod agent;
mod boot;
mod filesystem;
pub use filesystem::FuzzShare;
#[cfg(unix)]
pub use filesystem::create_fifo;
pub mod fuse;
pub(crate) mod network;
mod network_stream;
pub mod virtio;
mod vsock;
pub mod yamux;

pub struct StandaloneHost<H> {
    host: H,
    limits: StoreLimits,
}

impl<H> std::ops::Deref for StandaloneHost<H> {
    type Target = H;

    fn deref(&self) -> &H {
        &self.host
    }
}

impl<H> std::ops::DerefMut for StandaloneHost<H> {
    fn deref_mut(&mut self) -> &mut H {
        &mut self.host
    }
}

impl<H> AsMut<H> for StandaloneHost<H> {
    fn as_mut(&mut self) -> &mut H {
        &mut self.host
    }
}

impl<H: WasiView> WasiView for StandaloneHost<H> {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        self.host.ctx()
    }
}

impl<H: DeviceHost> DeviceHost for StandaloneHost<H> {
    fn context(&mut self) -> &mut DeviceContext {
        self.host.context()
    }
}

/// Store for one standalone device with a per-linear-memory limit.
#[must_use]
pub fn device_store_with_limits<H: DeviceHost>(
    engine: &Engine,
    host: H,
    limits: crate::box_runtime::store::ComponentMemoryLimits,
) -> Store<StandaloneHost<H>> {
    let limits = StoreLimitsBuilder::new()
        .memory_size(limits.component_bytes())
        .table_elements(1024)
        .instances(16)
        .memories(4)
        .tables(8)
        .build();
    let mut store = crate::engine::device_store(engine, StandaloneHost { host, limits });
    store.set_hostcall_fuel(crate::box_runtime::store::MAX_COMPONENT_HOSTCALL_ALLOCATION_BYTES);
    store.limiter(|host| &mut host.limits);
    store
}

const FIXTURE_STARTUP_WAIT: Duration = Duration::from_secs(120);
const STEP_WAIT: Duration = Duration::from_secs(5);

pub async fn run_device_suite(
    artifacts: TrustedArtifacts,
    directory: &Path,
) -> wasmtime::Result<()> {
    let engine = crate::engine::device_engine()?;
    boot::run(&artifacts, &engine)
        .await
        .map_err(|error| error.context("boot device suite"))?;
    vsock::run(&artifacts, &engine)
        .await
        .map_err(|error| error.context("vsock frontend device suite"))?;
    exercise_storage_and_memory(&artifacts, &engine, directory)
        .await
        .map_err(|error| error.context("storage and memory device suite"))?;
    filesystem::run(&artifacts, &engine, directory)
        .await
        .map_err(|error| error.context("filesystem device suite"))?;
    network::run(&artifacts, &engine)
        .await
        .map_err(|error| error.context("network device suite"))?;
    agent::run(&artifacts, &engine, directory)
        .await
        .map_err(|error| error.context("agent device suite"))
}

const DESCRIPTORS: u64 = 0x1000;
const AVAILABLE: u64 = 0x2000;
const USED: u64 = 0x3000;
const HEADER: u64 = 0x4000;
const DATA: u64 = 0x5000;
const STATUS: u64 = 0x6000;
const QUEUE_SIZE: u16 = 8;
const QUEUE: virtio::QueueLayout = virtio::QueueLayout {
    size: QUEUE_SIZE,
    descriptors: DESCRIPTORS,
    available: AVAILABLE,
    used: USED,
};
const RECLAIM_ADDRESS: u64 = 64 * 1024;
const RECLAIM_BYTES: u32 = 64 * 1024;

fn write_memory(ram: &GuestRam, address: u64, bytes: &[u8]) -> wasmtime::Result<()> {
    BoundedMemory::new(ram)
        .write(address, bytes)
        .map_err(|error| wasmtime::Error::msg(format!("device suite memory write: {error:?}")))
}

fn read_memory(ram: &GuestRam, address: u64, length: u64) -> wasmtime::Result<Vec<u8>> {
    BoundedMemory::new(ram)
        .read(address, length)
        .map_err(|error| wasmtime::Error::msg(format!("device suite memory read: {error:?}")))
}

async fn submit_descriptors(
    device: &MmioDevice,
    ram: &GuestRam,
    queue: u32,
    index: u16,
    descriptors: &[(u64, u32, u16)],
) -> wasmtime::Result<()> {
    for (slot, &(address, length, flags)) in descriptors.iter().enumerate() {
        let mut descriptor = [0; 16];
        descriptor[..8].copy_from_slice(&address.to_le_bytes());
        descriptor[8..12].copy_from_slice(&length.to_le_bytes());
        descriptor[12..14].copy_from_slice(&flags.to_le_bytes());
        descriptor[14..].copy_from_slice(&u16::try_from(slot + 1)?.to_le_bytes());
        write_memory(ram, DESCRIPTORS + u64::try_from(slot)? * 16, &descriptor)?;
    }
    write_memory(
        ram,
        AVAILABLE + 4 + u64::from(index % QUEUE_SIZE) * 2,
        &[0; 2],
    )?;
    write_memory(ram, AVAILABLE + 2, &index.wrapping_add(1).to_le_bytes())?;
    device.write(virtio::QUEUE_NOTIFY, &queue.to_le_bytes())?;
    tokio::time::timeout(STEP_WAIT, async {
        while read_memory(ram, USED + 2, 2)? != index.wrapping_add(1).to_le_bytes() {
            if let Some(error) = device.failure() {
                wasmtime::bail!("test device failed: {error}");
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        wasmtime::Result::Ok(())
    })
    .await??;
    device.write(virtio::INTERRUPT_ACK, &1_u32.to_le_bytes())?;
    Ok(())
}

async fn submit_block(
    device: &MmioDevice,
    ram: &GuestRam,
    index: u16,
    operation: u32,
    data: &[u8],
) -> wasmtime::Result<Vec<u8>> {
    let mut header = [0; 16];
    header[..4].copy_from_slice(&operation.to_le_bytes());
    write_memory(ram, HEADER, &header)?;
    write_memory(ram, DATA, data)?;
    write_memory(ram, STATUS, &[0xff])?;
    let mut descriptors = vec![(HEADER, 16, 1)];
    if !data.is_empty() {
        descriptors.push((
            DATA,
            u32::try_from(data.len())?,
            if operation == 1 || operation == 11 {
                1
            } else {
                3
            },
        ));
    }
    descriptors.push((STATUS, 1, 2));
    submit_descriptors(device, ram, 0, index, &descriptors).await?;
    let status = read_memory(ram, STATUS, 1)?;
    wasmtime::ensure!(
        status == [0],
        "block device suite request {index} (operation {operation}) failed with status {}",
        status[0]
    );
    read_memory(ram, DATA, u64::try_from(data.len())?)
}

async fn exercise_storage_and_memory(
    artifacts: &TrustedArtifacts,
    engine: &wasmtime::Engine,
    directory: &Path,
) -> wasmtime::Result<()> {
    let disk_path = directory.join("disk.img");
    std::fs::File::create(&disk_path)?.set_len(64 * 1024)?;
    let block_ram = GuestRam::new(64 * 1024)
        .ok_or_else(|| wasmtime::Error::msg("allocating block device suite memory"))?;
    let memory_ram = GuestRam::new(128 * 1024)
        .ok_or_else(|| wasmtime::Error::msg("allocating memory device suite memory"))?;
    let mut runtime = BoxRuntime::new(engine, BoxHost::new())?;
    runtime.initialize_mmio()?;
    let block = crate::component::block::register_device(
        &mut runtime,
        crate::component::block::BlockHost::new(
            block_ram.clone(),
            DiskGrant::File(FileDisk::open(&disk_path, AccessMode::ReadWrite)?),
        ),
        &artifacts.block.deserialize(engine)?,
        Arc::new(|_| Ok(())),
    )?;
    let memory = crate::component::mem::register_device(
        &mut runtime,
        DeviceContext::with_ram(memory_ram.clone()),
        &artifacts.mem.deserialize(engine)?,
        Arc::new(|_| Ok(())),
    )?;
    let runtime = runtime.prepare().await?.start();
    let result = async {
        virtio::start_single_queue(&block, (1 << 9) | (1 << 13), 0, QUEUE)?;
        let bytes = [0xa5; 512];
        submit_block(&block, &block_ram, 0, 1, &bytes).await?;
        submit_block(&block, &block_ram, 1, 4, &[]).await?;
        wasmtime::ensure!(
            submit_block(&block, &block_ram, 2, 0, &[0; 512]).await? == bytes,
            "block device suite read disagrees with its write"
        );
        wasmtime::ensure!(
            std::fs::read(&disk_path)?[..512] == bytes,
            "block device suite flush did not persist"
        );
        let mut discard = [0; 16];
        discard[8..12].copy_from_slice(&8_u32.to_le_bytes());
        submit_block(&block, &block_ram, 3, 11, &discard).await?;
        virtio::start_single_queue(&memory, (1 << 4) | (1 << 5), 2, QUEUE)?;
        for offset in (0..u64::from(RECLAIM_BYTES)).step_by(4096) {
            write_memory(&memory_ram, RECLAIM_ADDRESS + offset, &[0x5a; 4096])?;
        }
        tokio::time::sleep(Duration::from_millis(1200)).await;
        submit_descriptors(
            &memory,
            &memory_ram,
            2,
            0,
            &[(RECLAIM_ADDRESS, RECLAIM_BYTES, 2)],
        )
        .await?;
        #[cfg(target_os = "linux")]
        for offset in (0..u64::from(RECLAIM_BYTES)).step_by(4096) {
            wasmtime::ensure!(
                read_memory(&memory_ram, RECLAIM_ADDRESS + offset, 4096)? == [0; 4096],
                "memory device suite did not reclaim the reported page"
            );
        }
        for device in [&block, &memory] {
            device.write(virtio::STATUS, &virtio::STATUS_RESET.to_le_bytes())?;
            wasmtime::ensure!(
                device.read(virtio::MAGIC_VALUE, 4)? == virtio::MAGIC.to_le_bytes(),
                "test device reset failed"
            );
        }
        wasmtime::Result::Ok(())
    }
    .await;
    block.close()?;
    memory.close()?;
    runtime.join().await?;
    result
}

#[cfg(test)]
mod tests {
    #[tokio::test(flavor = "multi_thread")]
    async fn production_devices_run_without_virtualization() {
        let directory = tempfile::tempdir().unwrap();
        super::run_device_suite(crate::test_fixtures::trusted_artifacts(), directory.path())
            .await
            .unwrap();
    }

    #[test]
    fn standalone_device_store_applies_per_memory_limit() {
        use wasmtime::ResourceLimiter as _;

        let engine = crate::engine::device_engine().expect("engine");
        let limits = crate::box_runtime::store::ComponentMemoryLimits::new(16 << 20)
            .expect("component limits");
        let mut store = super::device_store_with_limits(
            &engine,
            super::DeviceContext::new(4096).expect("RAM"),
            limits,
        );
        let pages = |count| wasmtime::MemoryType::new(count, None).unwrap();
        let memory = wasmtime::Memory::new(&mut store, pages(256)).unwrap();
        assert!(memory.grow(&mut store, 1).is_err());
        assert_eq!(memory.size(&store), 256);
        wasmtime::Memory::new(&mut store, pages(256)).unwrap();
        assert!(wasmtime::Memory::new(&mut store, pages(257)).is_err());
        let limits = &mut store.data_mut().limits;
        assert!(limits.table_growing(0, 1024, None).unwrap());
        assert!(!limits.table_growing(0, 1025, None).unwrap());
        assert_eq!(
            (limits.instances(), limits.memories(), limits.tables()),
            (16, 4, 8)
        );
    }
}
