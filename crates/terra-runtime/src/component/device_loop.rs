//! Drive a Wasm device and deliver its interrupts.

use wasmtime::component::{Lift, TypedFunc};

use crate::box_runtime::DeviceWorker;
use crate::box_runtime::store::StoreHost;
use crate::component::context::DeviceHost;
use crate::machine::DeviceKind;

pub(crate) fn register<H, E>(
    worker: &mut DeviceWorker<H>,
    run: TypedFunc<(), (Result<(), E>,)>,
    kind: DeviceKind,
) -> wasmtime::Result<()>
where
    H: StoreHost + DeviceHost,
    E: Lift + std::fmt::Debug + Send + Sync + 'static,
{
    worker.register_loop(Box::new(move |accessor| {
        Box::pin(async move {
            let interrupt =
                accessor.with(|mut store| store.data_mut().context().interrupt().cloned())?;
            tokio::select! {
                biased;
                result = run.call_concurrent(accessor, ()) => result?.0.map_err(|error| {
                    wasmtime::Error::msg(format!("{} worker: {error:?}", kind.name()))
                }),
                result = interrupt.deliver() => match result? {},
            }
        })
    }))
}
