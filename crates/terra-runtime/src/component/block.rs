//! Block component bindings over the box-wide MMIO router.

pub mod backing;
mod bindings;
mod host;

use crate::machine::DeviceKind;

#[cfg(test)]
use std::sync::Arc;

use wasmtime::component::Component;

use bindings::BlockDevice;
#[cfg(test)]
pub(crate) use bindings::disk::HostWithStore as DiskHostWithStore;
pub use host::{BlockHost, block_component_linker};

use crate::component::MmioDevice;

use crate::component::device_loop;

#[cfg(test)]
pub(crate) async fn instantiate(
    engine: &wasmtime::Engine,
    host: BlockHost,
    component: &Component,
) -> wasmtime::Result<crate::component::StandaloneDevice> {
    let mut runtime =
        crate::box_runtime::BoxRuntime::new(engine, crate::box_runtime::store::BoxHost::new())?;
    crate::component::mmio::initialize_test_mmio(&mut runtime)?;
    let channel = register_device(&mut runtime, host, component)?;
    Ok(crate::component::StandaloneDevice {
        _runtime: Arc::new(runtime.prepare().await?.start()),
        device: channel,
    })
}

pub fn register_device(
    runtime: &mut crate::box_runtime::BoxRuntime,
    host: BlockHost,
    component: &Component,
) -> wasmtime::Result<MmioDevice> {
    register_device_with_host_factory(runtime, move || Ok(host), component)
}

pub fn register_device_with_host_factory(
    runtime: &mut crate::box_runtime::BoxRuntime,
    create_host: impl FnOnce() -> wasmtime::Result<BlockHost> + Send + 'static,
    component: &Component,
) -> wasmtime::Result<MmioDevice> {
    let child = runtime.child_factory();
    let component = component.clone();
    runtime.grant_device_worker(DeviceKind::Block, async move {
        create_worker(child(create_host()?), &component).await
    })
}

async fn create_worker(
    mut child: crate::box_runtime::DeviceWorker<BlockHost>,
    component: &Component,
) -> wasmtime::Result<(
    crate::box_runtime::DeviceWorker<BlockHost>,
    crate::component::mmio::Serve,
)> {
    let readonly = child.store.data().disk_access().is_read_only();
    let linker = block_component_linker(child.store.engine())?;
    let instance = BlockDevice::instantiate_async(&mut child.store, component, &linker)
        .await
        .map_err(|error| error.context("block component initialization"))?;
    let api = instance.terra_host_device_api();
    let configure = api.func_configure();
    let (result,) = configure
        .call_async(&mut child.store, (readonly,))
        .await
        .map_err(|error| error.context("block component configuration"))?;
    result.map_err(|error| wasmtime::Error::msg(format!("block configure: {error:?}")))?;
    let serve = instance.terra_mmio_device().func_serve();
    device_loop::register(&mut child, api.func_run(), DeviceKind::Block)?;
    Ok((child, serve))
}

#[cfg(test)]
mod tests {
    use crate::component::AccessMode;
    use crate::component::block::BlockHost;
    use crate::component::block::backing::BoundedDisk;
    use crate::component::block::backing::DiskGrant;
    use crate::engine::device_engine;
    use crate::memory::GuestRam;
    use crate::test_support::virtio;
    use wasmtime::component::Component;

    const QUEUE: virtio::QueueLayout = virtio::QueueLayout {
        size: 256,
        descriptors: 0x1000,
        available: 0x2000,
        used: 0x3000,
    };

    #[tokio::test(flavor = "multi_thread")]
    async fn actor_configures_and_serves_component_mmio() {
        let engine = device_engine().expect("engine builds");
        let component =
            Component::new(&engine, crate::test_fixtures::wasm::BLOCK).expect("component compiles");
        let host = crate::component::block::BlockHost::new(
            crate::memory::GuestRam::new(64 * 1024).unwrap(),
            DiskGrant::Mem(BoundedDisk::new(4096, AccessMode::ReadWrite)),
        );

        let channel = crate::component::block::instantiate(&engine, host, &component)
            .await
            .expect("actor instantiates");

        assert_eq!(
            channel.read(virtio::MAGIC_VALUE, 4).expect("magic read"),
            virtio::MAGIC.to_le_bytes()
        );
        assert!(channel.read(0, 3).is_err());
        assert_eq!(channel.request_counts(), (1, 0));
        channel.write(virtio::STATUS, &[0]).expect("one-byte reset");
        channel
            .write(virtio::STATUS, &[0x80])
            .expect("failed reset");
        assert_eq!(
            channel
                .read(virtio::MAGIC_VALUE, 4)
                .expect("worker survives resets"),
            virtio::MAGIC.to_le_bytes()
        );
        channel.close().expect("actor closes");
        assert_eq!(channel.request_counts(), (5, 0));
        assert!(channel.read(0, 4).is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::too_many_lines)]
    async fn shared_box_keeps_block_backings_and_readonly_state_separate() {
        let engine = device_engine().expect("engine builds");
        let component =
            Component::new(&engine, crate::test_fixtures::wasm::BLOCK).expect("component compiles");
        let ram = GuestRam::new(64 * 1024).expect("RAM");
        let mut runtime =
            crate::box_runtime::BoxRuntime::new(&engine, crate::box_runtime::store::BoxHost::new())
                .expect("box runtime");
        crate::component::mmio::initialize_test_mmio(&mut runtime).expect("MMIO service");
        let writable = BlockHost::new(
            ram.clone(),
            DiskGrant::Mem(BoundedDisk::new(4096, AccessMode::ReadWrite)),
        );
        let readonly = BlockHost::new(
            ram,
            DiskGrant::Mem(BoundedDisk::new(8192, AccessMode::ReadOnly)),
        );
        let first = crate::component::block::register_device(&mut runtime, writable, &component)
            .expect("first block instantiates");
        let second = crate::component::block::register_device(&mut runtime, readonly, &component)
            .expect("second block instantiates");
        let mut other_box =
            crate::box_runtime::BoxRuntime::new(&engine, crate::box_runtime::store::BoxHost::new())
                .unwrap();
        crate::component::mmio::initialize_test_mmio(&mut other_box).unwrap();
        let other_device = crate::component::block::register_device(
            &mut other_box,
            BlockHost::new(
                crate::memory::GuestRam::new(4096).unwrap(),
                crate::component::block::backing::DiskGrant::Mem(
                    crate::component::block::backing::BoundedDisk::new(0, AccessMode::ReadWrite),
                ),
            ),
            &component,
        )
        .unwrap();
        assert_eq!(
            first
                .map_mmio(&mut other_box, 0xf000_0000, 0x1000)
                .unwrap_err()
                .to_string(),
            "device belongs to another box"
        );
        let other_running = other_box.prepare().await.unwrap().start();
        assert_eq!(
            other_device.read(virtio::MAGIC_VALUE, 4).unwrap(),
            virtio::MAGIC.to_le_bytes()
        );
        other_device.close().unwrap();
        other_running.join().await.unwrap();
        first
            .map_mmio(&mut runtime, 0xd000_0000, 0x1000)
            .expect("first physical mapping");
        second
            .map_mmio(&mut runtime, 0xe000_0000, 0x1000)
            .expect("second physical mapping");
        let runtime = runtime.prepare().await.unwrap().start();
        assert_eq!(
            first.read(0x100, 4).expect("first capacity"),
            8_u32.to_le_bytes()
        );
        assert_eq!(
            second.read(0x100, 4).expect("second capacity"),
            16_u32.to_le_bytes()
        );
        let first_features = u32::from_le_bytes(
            first
                .read(0x10, 4)
                .expect("first features")
                .try_into()
                .unwrap(),
        );
        let second_features = u32::from_le_bytes(
            second
                .read(0x10, 4)
                .expect("second features")
                .try_into()
                .unwrap(),
        );
        assert_eq!(first_features & (1 << 5), 0);
        assert_ne!(second_features & (1 << 5), 0);
        first.close().expect("first closes");
        second.close().expect("second closes");
        runtime.join().await.expect("box stops cleanly");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn component_resyncs_overfull_guest_queue_and_completes_new_work() {
        let engine = device_engine().unwrap();
        let component = Component::new(&engine, crate::test_fixtures::wasm::BLOCK).unwrap();
        let host = crate::component::block::BlockHost::new(
            crate::memory::GuestRam::new(64 * 1024).unwrap(),
            DiskGrant::Mem(BoundedDisk::new(4096, AccessMode::ReadWrite)),
        );
        let ram = host.context.guest_ram().clone();

        ram.memory().write(0x2002, &257u16.to_le_bytes()).unwrap();
        let channel = crate::component::block::instantiate(&engine, host, &component)
            .await
            .unwrap();
        virtio::start_single_queue(&channel, 0, 0, QUEUE).unwrap();
        channel
            .write(virtio::QUEUE_NOTIFY, &0u32.to_le_bytes())
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(channel.failure().is_none());
        assert_eq!(
            channel.read(virtio::MAGIC_VALUE, 4).unwrap(),
            virtio::MAGIC.to_le_bytes()
        );
        assert_eq!(ram.read_u16(0x3002).unwrap(), 0);
        ram.memory().write(0x2002, &258u16.to_le_bytes()).unwrap();
        channel
            .write(virtio::QUEUE_NOTIFY, &0u32.to_le_bytes())
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while ram.read_u16(0x3002).unwrap() != 1 {
                assert!(channel.failure().is_none());
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("worker completes a new request after resynchronizing");
        channel.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn worker_completes_the_queue_and_interrupts_until_reset() {
        let engine = device_engine().unwrap();
        let component = Component::new(&engine, crate::test_fixtures::wasm::BLOCK).unwrap();
        let ram = GuestRam::new(64 * 1024).unwrap();
        let memory = ram.memory();
        let host = crate::component::block::BlockHost::new(
            ram.clone(),
            DiskGrant::Mem(BoundedDisk::new(4096, AccessMode::ReadWrite)),
        );
        let channel = crate::component::block::instantiate(&engine, host, &component)
            .await
            .unwrap();
        let descriptor = |addr: u64, len: u32, flags: u16, next: u16| {
            let mut bytes = [0; 16];
            bytes[..8].copy_from_slice(&addr.to_le_bytes());
            bytes[8..12].copy_from_slice(&len.to_le_bytes());
            bytes[12..14].copy_from_slice(&flags.to_le_bytes());
            bytes[14..].copy_from_slice(&next.to_le_bytes());
            bytes
        };
        let mut table = Vec::new();
        table.extend(descriptor(0x4000, 16, 1, 1));
        table.extend(descriptor(0x4200, 1, 2, 0));
        memory.write(0x1000, &table).unwrap();
        memory.write(0x4000, &4u32.to_le_bytes()).unwrap();
        memory.write(0x2002, &1u16.to_le_bytes()).unwrap();
        memory.write(0x2004, &0u16.to_le_bytes()).unwrap();
        virtio::start_single_queue(&channel, 0, 0, QUEUE).unwrap();
        let _ = channel.write(virtio::QUEUE_NOTIFY, &0u32.to_le_bytes());
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while channel.read(virtio::INTERRUPT_STATUS, 4).unwrap() != 1_u32.to_le_bytes() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("worker completes and interrupts");
        assert_eq!(ram.read_u16(0x3002).unwrap(), 1);
        assert_eq!(memory.read(0x4200, 1).unwrap(), vec![0]);
        channel
            .write(virtio::STATUS, &virtio::STATUS_RESET.to_le_bytes())
            .unwrap();
        assert_eq!(channel.read(virtio::INTERRUPT_STATUS, 4).unwrap(), [0; 4]);
        channel.close().unwrap();
    }
}

#[cfg(test)]
mod component_tests;
