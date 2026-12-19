#![cfg_attr(test, allow(clippy::expect_used, clippy::panic, clippy::unwrap_used))]

#[allow(unsafe_code, clippy::same_length_and_capacity)]
mod bindings {
    wit_bindgen::generate!({ world: "device", path: "wit", generate_all });
}
use bindings::{exports, terra, wasi, wit_stream};

mod transport;
pub mod wire;

mod mmio {
    use super::transport;
    use crate::terra::mmio::types::DeviceError;

    terra_device_transport::mmio_device!(
        DeviceError,
        transport::mmio_read,
        transport::mmio_write,
        transport::reset,
        transport::close
    );
}

struct Share;

impl exports::terra::mmio::device::Guest for Share {
    async fn serve(
        requests: wit_bindgen::rt::async_support::StreamReader<terra::mmio::types::Request>,
    ) -> wit_bindgen::rt::async_support::StreamReader<terra::mmio::types::Reply> {
        mmio::serve(requests).await
    }
}

impl exports::terra::share::transport::Guest for Share {
    async fn configure(tag: String, max_nodes: u32) -> Result<(), terra::mmio::types::DeviceError> {
        transport::configure(&tag, max_nodes).await
    }

    async fn run() -> Result<(), terra::mmio::types::DeviceError> {
        transport::run().await
    }
}

#[cfg(target_arch = "wasm32")]
#[allow(unsafe_code)]
mod component_exports {
    use super::{Share, bindings};
    bindings::export!(Share with_types_in bindings);
}
