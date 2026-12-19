use wasmtime::component::HasSelf;

use super::bindings::wit as terra;
use crate::component::context::DeviceContext;
use crate::memory::{ReclaimError, ReclaimRange};

/// The guest reports freed memory continually, so only the first host failure is logged.
static FIRST_HOST_RECLAIM_FAILURE: std::sync::Once = std::sync::Once::new();

const fn map_reclaim_error(error: ReclaimError) -> terra::mem::host::Error {
    match error {
        ReclaimError::Invalid => terra::mem::host::Error::Invalid,
        ReclaimError::TooLarge => terra::mem::host::Error::TooLarge,
        ReclaimError::Io | ReclaimError::Unsupported => terra::mem::host::Error::Io,
    }
}

fn reclaim_error(error: ReclaimError) -> terra::mem::host::Error {
    if matches!(error, ReclaimError::Io | ReclaimError::Unsupported) {
        FIRST_HOST_RECLAIM_FAILURE
            .call_once(|| log::warn!("guest memory reclaim failed on the host: {error:?}"));
    }
    map_reclaim_error(error)
}

impl terra::mem::host::Host for DeviceContext {
    fn discard(
        &mut self,
        ranges: Vec<terra::mem::host::Range>,
    ) -> Result<(), terra::mem::host::Error> {
        let ranges = ranges
            .into_iter()
            .map(|range| ReclaimRange {
                addr: range.addr,
                len: range.len,
            })
            .collect::<Vec<_>>();
        self.guest_ram().discard(&ranges).map_err(reclaim_error)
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

#[cfg(test)]
mod tests {
    use super::terra::mem::host::{Error, Host as _, Range};
    use crate::component::context::DeviceContext;

    #[test]
    fn discard_import_rejects_oversized_batches() {
        let mut host = DeviceContext::new(4096).unwrap();
        let count = terra_limits::MAX_RECLAIM_REPORT_RANGES + 1;
        let ranges = (0..count).map(|_| Range { addr: 0, len: 4096 }).collect();
        assert_eq!(host.discard(ranges), Err(Error::TooLarge));
    }
}
