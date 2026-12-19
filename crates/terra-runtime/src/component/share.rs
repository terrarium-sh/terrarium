//! Terra share device host over the box-wide MMIO router.

mod bindings;
mod grant;
mod host;
#[cfg(test)]
mod stalled_io;
#[cfg(test)]
mod tests;

use wasmtime::component::Component;

use crate::component::InterruptCallback;
use crate::component::MmioDevice;
use crate::component::device_loop::DeviceLoop;
use crate::machine::DeviceKind;

pub use grant::{ShareGrant, root_handles, share_tag};
pub use host::ShareHost;
pub use terra_platform::filesystem::share_pool::SharePool;

const MAX_BLOCKING_THREADS: usize = 33;

pub(crate) type ShareLinker =
    wasmtime::component::Linker<crate::box_runtime::store::StoreState<ShareHost>>;

/// The share device's runtime, shut down without waiting since it may drop inside async code.
struct ShareRuntime(Option<tokio::runtime::Runtime>);

impl Drop for ShareRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

pub fn register_device(
    runtime: &mut crate::box_runtime::BoxRuntime,
    host: ShareHost,
    component: &Component,
    tag: &str,
    max_nodes: u32,
    interrupt: InterruptCallback,
) -> wasmtime::Result<MmioDevice> {
    register_device_with_host_factory(
        runtime,
        move || Ok(host),
        component,
        tag,
        max_nodes,
        interrupt,
    )
}

pub fn register_device_with_host_factory(
    runtime: &mut crate::box_runtime::BoxRuntime,
    create_host: impl FnOnce() -> wasmtime::Result<ShareHost> + Send + 'static,
    component: &Component,
    tag: &str,
    max_nodes: u32,
    interrupt: InterruptCallback,
) -> wasmtime::Result<MmioDevice> {
    register_device_with_linker(
        runtime,
        create_host,
        component,
        tag,
        max_nodes,
        interrupt,
        |_| Ok(()),
    )
}

pub(crate) fn register_device_with_linker(
    runtime: &mut crate::box_runtime::BoxRuntime,
    create_host: impl FnOnce() -> wasmtime::Result<ShareHost> + Send + 'static,
    component: &Component,
    tag: &str,
    max_nodes: u32,
    interrupt: InterruptCallback,
    extend_linker: impl FnOnce(&mut ShareLinker) -> wasmtime::Result<()> + Send + 'static,
) -> wasmtime::Result<MmioDevice> {
    let tag = tag.to_owned();
    let child = runtime.child_factory();
    let component = component.clone();
    let setup = crate::box_runtime::setup::setup(
        async move {
            let child = child(create_host()?);
            create_worker(child, &component, tag, max_nodes, interrupt, extend_linker).await
        },
        runtime.shutdown_receiver(),
    );
    let setup: crate::box_runtime::setup::Setup = Box::new(move |requests| {
        Box::pin(async move {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .max_blocking_threads(MAX_BLOCKING_THREADS)
                .thread_name("terra-share")
                .enable_all()
                .build()?;
            let handle = runtime.handle().clone();
            let worker_handle = handle.clone();
            let executor = ShareRuntime(Some(runtime));
            tokio_util::task::AbortOnDropHandle::new(handle.spawn(async move {
                let mut prepared = setup(requests).await?;
                prepared.worker = prepared.worker.run_on(worker_handle, executor);
                Ok(prepared)
            }))
            .await?
        })
    });
    runtime.grant_device_setup(DeviceKind::Fs, setup)
}

async fn create_worker(
    mut child: crate::box_runtime::DeviceWorker<ShareHost>,
    component: &Component,
    tag: String,
    max_nodes: u32,
    interrupt: InterruptCallback,
    extend_linker: impl FnOnce(&mut ShareLinker) -> wasmtime::Result<()>,
) -> wasmtime::Result<(
    crate::box_runtime::DeviceWorker<ShareHost>,
    crate::component::mmio::Serve,
)> {
    let wake = child.store.data().device.interrupt_notification();
    let mut linker = share_component_linker(child.store.engine())?;
    extend_linker(&mut linker)?;
    let instance =
        bindings::ShareComponent::instantiate_async(&mut child.store, component, &linker)
            .await
            .map_err(|error| error.context("share component initialization"))?;
    let transport = instance.terra_share_transport();
    let configure = transport.func_configure();
    let (configured,) = configure
        .call_async(&mut child.store, (tag, max_nodes))
        .await
        .map_err(|error| error.context("share component configuration"))?;
    configured.map_err(|error| wasmtime::Error::msg(format!("share configure: {error:?}")))?;
    let device_loop = DeviceLoop {
        run: transport.func_run(),
        interrupt,
    };
    let serve = instance.terra_mmio_device().func_serve();
    device_loop.register(&mut child, wake, DeviceKind::Fs)?;
    Ok((child, serve))
}

pub fn share_component_linker<T: wasmtime_wasi::WasiView + AsMut<ShareHost> + 'static>(
    engine: &wasmtime::Engine,
) -> wasmtime::Result<wasmtime::component::Linker<T>> {
    use wasmtime::component::HasSelf;
    let mut linker = wasmtime::component::Linker::new(engine);
    crate::component::clocks::add_monotonic_now_and_wait_for(&mut linker)?;
    bindings::wit::share::host::add_to_linker::<T, HasSelf<ShareHost>>(&mut linker, AsMut::as_mut)?;
    crate::component::context::add_device_imports(&mut linker, |host: &mut T| {
        &mut host.as_mut().device
    })?;
    Ok(linker)
}
