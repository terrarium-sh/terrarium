//! Restricted broker authority and network policy for the device frontend.

mod bindings;
pub(super) mod broker_linker;
mod config;
pub(super) mod host;
pub(super) mod stream;

pub use config::PortMapping;
pub(super) use host::DenialDiagnostics;
pub use host::{NetworkBackend, NetworkHost};

#[cfg(any(test, feature = "test-support"))]
pub fn start_test_broker(
    config: terra_network::config::Config,
) -> wasmtime::Result<NetworkBackend> {
    let broker = terra_network::Broker::bind(&config)?;
    let (worker, endpoint) =
        tokio::io::duplex(terra_protocol::network::MAX_NETWORK_PAYLOAD_BYTES * 2);
    tokio::spawn(broker.serve(endpoint));
    Ok(NetworkBackend {
        client: terra_network::Client::new(worker),
        listeners: config.listeners,
    })
}
