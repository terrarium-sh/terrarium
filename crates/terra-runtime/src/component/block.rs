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
    use crate::component::block::backing::tests::temporary_disk;
    use crate::engine::device_engine;
    use crate::test_support::virtio;
    use wasmtime::component::Component;

    const QUEUE: virtio::QueueLayout = virtio::QueueLayout {
        size: 256,
        descriptors: 0x1000,
        available: 0x2000,
        used: 0x3000,
    };

    #[tokio::test(flavor = "multi_thread")]
    async fn component_resyncs_overfull_guest_queue_and_completes_new_work() {
        let engine = device_engine().unwrap();
        let component = Component::new(&engine, crate::test_fixtures::wasm::BLOCK).unwrap();
        let host = crate::component::block::BlockHost::new(
            crate::memory::GuestRam::new(64 * 1024).unwrap(),
            temporary_disk(4096, AccessMode::ReadWrite),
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
}

#[cfg(test)]
mod component_tests;
