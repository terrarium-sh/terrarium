//! Memory component bindings over the box-wide MMIO router.

mod bindings;
mod host;

use crate::machine::DeviceKind;

#[cfg(test)]
use std::sync::Arc;

use crate::component::context::DeviceContext;
use wasmtime::component::Component;

use bindings::MemComponent;
pub use host::mem_component_linker;

use crate::component::MmioDevice;
use crate::component::device_loop;

#[cfg(test)]
pub(crate) async fn instantiate(
    engine: &wasmtime::Engine,
    host: DeviceContext,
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
    host: DeviceContext,
    component: &Component,
) -> wasmtime::Result<MmioDevice> {
    register_device_with_host_factory(runtime, move || Ok(host), component)
}

pub fn register_device_with_host_factory(
    runtime: &mut crate::box_runtime::BoxRuntime,
    create_host: impl FnOnce() -> wasmtime::Result<DeviceContext> + Send + 'static,
    component: &Component,
) -> wasmtime::Result<MmioDevice> {
    if runtime.has_component(DeviceKind::Memory) {
        return Err(wasmtime::Error::msg("box already has a memory component"));
    }
    let child = runtime.child_factory();
    let component = component.clone();
    runtime.grant_device_worker(DeviceKind::Memory, async move {
        create_worker(child(create_host()?), &component).await
    })
}

async fn create_worker(
    mut child: crate::box_runtime::DeviceWorker<DeviceContext>,
    component: &Component,
) -> wasmtime::Result<(
    crate::box_runtime::DeviceWorker<DeviceContext>,
    crate::component::mmio::Serve,
)> {
    let linker = mem_component_linker(child.store.engine())?;
    let instance = async {
        let instance =
            MemComponent::instantiate_async(&mut child.store, component, &linker).await?;
        let configure = instance.terra_host_device_api().func_configure();
        let (configured,) = configure.call_async(&mut child.store, (false,)).await?;
        configured.map_err(|error| wasmtime::Error::msg(format!("memory configure: {error:?}")))?;
        Ok::<_, wasmtime::Error>(instance)
    }
    .await
    .map_err(|error| error.context("memory component setup"))?;
    let serve = instance.terra_mmio_device().func_serve();
    let run = instance.terra_host_device_api().func_run();
    device_loop::register(&mut child, run, DeviceKind::Memory)?;
    Ok((child, serve))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::context::DeviceContext;
    use crate::engine::device_engine;
    use crate::memory::GuestRam;

    async fn channel() -> crate::component::StandaloneDevice {
        let engine = device_engine().expect("engine builds");
        let component =
            Component::new(&engine, crate::test_fixtures::wasm::MEM).expect("component compiles");
        let ram = GuestRam::new(64 * 1024).expect("RAM");
        let host = DeviceContext::with_ram(ram.clone());
        crate::component::mem::instantiate(&engine, host, &component)
            .await
            .expect("actor instantiates")
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn actor_configures_and_serves_component_mmio() {
        let channel = channel().await;

        assert_eq!(
            channel.read(0, 4).expect("magic read"),
            0x7472_6976_u32.to_le_bytes()
        );
        assert!(channel.read(0, 3).is_err());
        assert_eq!(channel.request_counts(), (1, 0));
        channel.close().expect("actor closes");
        assert_eq!(channel.request_counts(), (2, 0));
        assert!(channel.read(0, 4).is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shared_box_worker_serves_and_stops() {
        let engine = device_engine().expect("engine builds");
        let component =
            Component::new(&engine, crate::test_fixtures::wasm::MEM).expect("component compiles");
        let ram = GuestRam::new(64 * 1024).expect("RAM");
        let mut runtime =
            crate::box_runtime::BoxRuntime::new(&engine, crate::box_runtime::store::BoxHost::new())
                .expect("box runtime");
        runtime.initialize_mmio().expect("MMIO service");
        runtime
            .connect_interrupts(|_| panic!("register reads must not interrupt the guest"))
            .expect("interrupts");
        let channel = crate::component::mem::register_device(
            &mut runtime,
            DeviceContext::with_ram(ram),
            &component,
        )
        .expect("shared worker instantiates");
        let runtime = runtime.prepare().await.unwrap().start();
        for _ in 0..32 {
            assert_eq!(
                channel.read(0, 4).expect("magic read"),
                0x7472_6976_u32.to_le_bytes()
            );
        }
        assert_eq!(channel.request_counts(), (32, 0));
        channel.close().expect("worker closes");
        runtime.join().await.expect("box stops cleanly");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn worker_reclaims_on_third_queue_without_stats_or_hints() {
        let engine = device_engine().unwrap();
        let component = Component::new(&engine, crate::test_fixtures::wasm::MEM).unwrap();
        let ram = GuestRam::new(64 * 1024).unwrap();
        let memory = ram.memory();
        let host = DeviceContext::with_ram(ram.clone());
        let channel = crate::component::mem::instantiate(&engine, host, &component)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
        let mut descriptor = [0; 16];
        descriptor[..8].copy_from_slice(&0x4000u64.to_le_bytes());
        descriptor[8..12].copy_from_slice(&4096u32.to_le_bytes());
        descriptor[12..14].copy_from_slice(&2u16.to_le_bytes());
        memory.write(0x1000, &descriptor).unwrap();
        memory.write(0x2002, &1u16.to_le_bytes()).unwrap();
        memory.write(0x2004, &0u16.to_le_bytes()).unwrap();
        memory.write(0x4000, &[0x5a; 4096]).unwrap();
        crate::test_support::virtio::start_single_queue(
            &channel,
            (1 << 4) | (1 << 5),
            2,
            crate::test_support::virtio::QueueLayout {
                size: 256,
                descriptors: 0x1000,
                available: 0x2000,
                used: 0x3000,
            },
        )
        .unwrap();
        channel
            .write(
                crate::test_support::virtio::QUEUE_NOTIFY,
                &2u32.to_le_bytes(),
            )
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while channel
                .read(crate::test_support::virtio::INTERRUPT_STATUS, 4)
                .unwrap()
                != 1_u32.to_le_bytes()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("worker completes and interrupts");
        assert_eq!(ram.read_u16(0x3002).unwrap(), 1);
        #[cfg(target_os = "linux")]
        assert_eq!(memory.read(0x4000, 4096).unwrap(), vec![0; 4096]);
        channel.write(0x10c, &[0xaa; 4]).unwrap();
        assert_eq!(channel.read(0x10c, 4).unwrap(), vec![0xaa; 4]);
        let mut descriptor = [0; 16];
        descriptor[..8].copy_from_slice(&0x5000u64.to_le_bytes());
        descriptor[8..12].copy_from_slice(&4096u32.to_le_bytes());
        descriptor[12..14].copy_from_slice(&2u16.to_le_bytes());
        memory.write(0x1010, &descriptor).unwrap();
        memory.write(0x2002, &2u16.to_le_bytes()).unwrap();
        memory.write(0x2006, &1u16.to_le_bytes()).unwrap();
        memory.write(0x5000, &[0x5a; 4096]).unwrap();
        channel
            .write(
                crate::test_support::virtio::QUEUE_NOTIFY,
                &2u32.to_le_bytes(),
            )
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while ram.read_u16(0x3002).unwrap() != 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("worker completes poisoned report");
        assert_eq!(memory.read(0x5000, 4096).unwrap(), vec![0x5a; 4096]);
        channel
            .write(crate::test_support::virtio::STATUS, &[0; 4])
            .unwrap();
        assert_eq!(
            channel
                .read(crate::test_support::virtio::INTERRUPT_STATUS, 4)
                .unwrap(),
            [0; 4]
        );
        channel.close().unwrap();
    }
}
