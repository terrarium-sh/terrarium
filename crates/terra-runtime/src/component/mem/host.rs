use wasmtime::component::HasSelf;

use super::bindings::wit as terra;
use crate::component::context::DeviceContext;
use crate::memory::{GuestRam, ReclaimError};
use terra_hypervisor::memory::MemoryRange;

/// The guest reports freed memory continually, so only the first host failure is logged.
static FIRST_HOST_RECLAIM_FAILURE: std::sync::Once = std::sync::Once::new();

fn reclaim_error(error: ReclaimError) -> terra::mem::host::Error {
    match error {
        ReclaimError::Invalid => terra::mem::host::Error::Invalid,
        ReclaimError::TooLarge => terra::mem::host::Error::TooLarge,
        ReclaimError::Io | ReclaimError::Unsupported => {
            FIRST_HOST_RECLAIM_FAILURE
                .call_once(|| log::warn!("guest memory reclaim failed on the host: {error:?}"));
            terra::mem::host::Error::Io
        }
    }
}

fn discard_reported_ranges(
    ram: &GuestRam,
    ranges: &[terra::mem::host::Range],
) -> Result<(), terra::mem::host::Error> {
    let ranges = ranges
        .iter()
        .map(|range| MemoryRange {
            addr: range.addr,
            len: range.len,
        })
        .collect::<Vec<_>>();
    ram.discard(&ranges).map_err(reclaim_error)
}

impl terra::mem::host::Host for DeviceContext {
    fn discard(
        &mut self,
        ranges: Vec<terra::mem::host::Range>,
    ) -> Result<(), terra::mem::host::Error> {
        discard_reported_ranges(self.guest_ram(), &ranges)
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

#[cfg(kani)]
mod proofs;
