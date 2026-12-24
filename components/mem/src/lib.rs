#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

#[allow(unsafe_code, clippy::same_length_and_capacity)]
mod bindings {
    wit_bindgen::generate!({
        world: "device",
        path: "wit",
        generate_all,
        with: {
            "terra:host/memory@0.1.0": terra_device_transport::memory,
            "terra:host/interrupt@0.1.0": terra_device_transport::interrupt,
            "terra:mmio/types@0.1.0": terra_device_transport::types,
        },
        additional_derives: [PartialEq, Eq],
    });
}
use bindings::{exports, terra, wit_stream};

mod transport;

use exports::terra::host::device_api::Guest;
use terra_device_transport::DeviceError;

struct Mem;

terra_device_transport::mmio_device!(
    Mem,
    |offset, width| transport::DEVICE.mmio_read(offset, width),
    transport::mmio_write,
    async || {
        transport::DEVICE.close();
        Ok(())
    }
);

impl Guest for Mem {
    #[allow(clippy::unused_async_trait_impl)]
    async fn configure(_readonly: bool) -> Result<(), DeviceError> {
        transport::configure();
        Ok(())
    }

    async fn run() -> Result<(), DeviceError> {
        transport::run().await;
        Ok(())
    }
}

#[cfg(target_arch = "wasm32")]
#[allow(unsafe_code)]
mod component_exports {
    use super::{Mem, bindings};
    bindings::export!(Mem with_types_in bindings);
}
