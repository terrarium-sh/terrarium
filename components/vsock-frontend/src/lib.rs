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
    });
}

use bindings::{exports, terra, wit_stream};
use std::sync::{
    LazyLock, Mutex,
    atomic::{AtomicBool, Ordering},
};
use terra_device_transport::{
    DeviceError,
    types::{Reply, Request},
};
use terra_vsock_device::VsockSwitch;

mod agent;
mod mmio {
    use super::transport;

    terra_device_transport::mmio_device!(
        transport::mmio_read,
        transport::mmio_write,
        super::reset_device,
        close
    );

    async fn close() -> Result<(), DeviceError> {
        super::close_device().await;
        Ok(())
    }
}
mod network;
mod relay;
mod transport;
mod worker;

static SWITCH: LazyLock<Mutex<VsockSwitch>> = LazyLock::new(|| Mutex::new(VsockSwitch::new()));
static CONFIGURED: AtomicBool = AtomicBool::new(false);
static WORK: terra_device_transport::Doorbell = terra_device_transport::Doorbell::new();
#[cfg(test)]
static SWITCH_TEST: Mutex<()> = Mutex::new(());

fn switch() -> std::sync::MutexGuard<'static, VsockSwitch> {
    SWITCH
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn wake_worker() {
    WORK.ring(1);
}

async fn wait_for_work() {
    WORK.wait().await;
}

struct Frontend;

impl exports::terra::mmio::device::Guest for Frontend {
    async fn serve(
        requests: wit_bindgen::StreamReader<Request>,
    ) -> wit_bindgen::StreamReader<Reply> {
        mmio::serve(requests).await
    }
}

impl exports::terra::vsock_frontend::api::Guest for Frontend {
    fn configure_device(network: Option<terra::network::types::Config>) -> Result<(), DeviceError> {
        if WORK.is_closed() || CONFIGURED.load(Ordering::Acquire) {
            return Err(DeviceError::NotReady);
        }
        let capacity = network
            .as_ref()
            .map_or(0, |config| config.flow_capacity as usize);
        let is_network_enabled = network.is_some();
        if let Some(config) = network {
            network::configure(config).map_err(|error| match error {
                terra::network::types::Error::Malformed => DeviceError::BadLen,
                terra::network::types::Error::Backpressure => DeviceError::TooLarge,
                terra::network::types::Error::NotReady => DeviceError::NotReady,
            })?;
        }
        CONFIGURED.store(true, Ordering::Release);
        *switch() = VsockSwitch::with_network_socket_capacity(is_network_enabled, capacity);
        transport::configure()
    }

    async fn run() -> Result<(), DeviceError> {
        worker::run().await
    }
}

async fn close_device() {
    WORK.close();
    network::close();
    transport::close();
    wake_worker();
    worker::finish().await;
}

fn reset_device() {
    let _ = transport::mmio_write(terra_device_transport::REG_STATUS, 4, 0);
}

#[cfg(target_arch = "wasm32")]
#[allow(unsafe_code)]
mod component_exports {
    use super::{Frontend, bindings};
    bindings::export!(Frontend with_types_in bindings);
}

#[cfg(feature = "fuzzing")]
pub fn fuzz_tx_descriptors(bytes: &[u8], head: u16, queue_size: u16) {
    transport::fuzz_tx_descriptors(bytes, head, queue_size);
}
