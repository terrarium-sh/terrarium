use wasmtime::component::HasSelf;

use super::bindings::wit as terra;
use crate::component::bindings::memory::GuestRange;
use crate::component::context::DeviceContext;
use terra_hypervisor::memory::{DiscardError, MemoryRange};

/// The guest reports freed memory continually, so only the first host failure is logged.
static FIRST_HOST_RECLAIM_FAILURE: std::sync::Once = std::sync::Once::new();

impl terra::mem::host::Host for DeviceContext {
    fn discard(&mut self, ranges: Vec<GuestRange>) {
        let ranges = ranges.iter().map(|range| MemoryRange {
            addr: range.offset,
            len: range.len,
        });
        let discarded = self
            .guest_ram()
            .memory()
            .discard(&ranges.collect::<Vec<_>>());
        match discarded {
            Ok(()) | Err(DiscardError::Invalid) => {}
            Err(error @ (DiscardError::Unsupported | DiscardError::Io)) => {
                FIRST_HOST_RECLAIM_FAILURE
                    .call_once(|| log::warn!("guest memory reclaim failed on the host: {error:?}"));
            }
        }
    }
}

pub fn mem_component_linker<T: crate::component::context::DeviceHost>(
    engine: &wasmtime::Engine,
) -> wasmtime::Result<wasmtime::component::Linker<T>> {
    let mut linker = wasmtime::component::Linker::new(engine);
    crate::component::context::add_device_imports(&mut linker, T::context)?;
    terra::mem::host::add_to_linker::<T, HasSelf<DeviceContext>>(&mut linker, T::context)?;
    Ok(linker)
}
