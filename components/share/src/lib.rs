#![cfg_attr(test, allow(clippy::expect_used, clippy::panic, clippy::unwrap_used))]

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
    });
}
use bindings::{exports, terra, wasi, wit_stream};
use terra_device_transport::DeviceError;

mod transport;
pub mod wire;

struct Share;

terra_device_transport::mmio_device!(
    Share,
    |offset, width| transport::DEVICE.mmio_read(offset, width),
    |offset, width, value| transport::DEVICE.mmio_write(offset, width, value),
    transport::close
);

impl exports::terra::share::transport::Guest for Share {
    async fn configure(tag: String, max_nodes: u32) -> Result<(), DeviceError> {
        transport::configure(&tag, max_nodes).await
    }

    async fn run() -> Result<(), DeviceError> {
        transport::run().await;
        Ok(())
    }
}

#[cfg(target_arch = "wasm32")]
#[allow(unsafe_code)]
mod component_exports {
    use super::{Share, bindings};
    bindings::export!(Share with_types_in bindings);
}
