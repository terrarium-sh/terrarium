//! Fixtures that exercise the production device runtime without starting a virtual machine.

use crate::component::network::NetworkBackend;
use crate::component::vsock::streams::{StreamEndpoint, StreamError};

#[cfg(test)]
mod boot;
mod filesystem;
pub use filesystem::FuzzShare;
#[cfg(unix)]
pub use filesystem::create_fifo;
pub mod fuse;
#[cfg(test)]
pub(crate) mod network;
#[cfg(test)]
mod network_stream;
pub mod virtio;
#[cfg(test)]
mod vsock;
pub mod yamux;

#[cfg(test)]
const FIXTURE_STARTUP_WAIT: std::time::Duration = std::time::Duration::from_secs(120);
#[cfg(test)]
const STEP_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

impl StreamEndpoint {
    /// Takes up to `max` bytes the peer wrote; empty when none are queued yet.
    pub fn try_read(&mut self, connection_number: u64, max: usize) -> Result<Vec<u8>, StreamError> {
        let mut bytes = vec![0; max];
        let count = self.read_into(connection_number, &mut bytes)?;
        bytes.truncate(count);
        Ok(bytes)
    }
}

pub fn start_test_broker(
    config: terra_network::config::Config,
) -> wasmtime::Result<NetworkBackend> {
    let broker = terra_network::Broker::bind(&config)?;
    let (worker, endpoint) =
        tokio::io::duplex(terra_protocol::network::MAX_NETWORK_FRAME_BYTES * 2);
    tokio::spawn(broker.serve(endpoint));
    Ok(NetworkBackend {
        client: terra_network::Client::new(worker),
        listeners: config.listeners,
    })
}

fn write_memory(ram: &crate::memory::GuestRam, address: u64, bytes: &[u8]) -> wasmtime::Result<()> {
    ram.memory()
        .write(address, bytes)
        .ok_or_else(|| wasmtime::Error::msg("device suite memory write"))
}

fn read_memory(
    ram: &crate::memory::GuestRam,
    address: u64,
    length: usize,
) -> wasmtime::Result<Vec<u8>> {
    ram.memory()
        .read(address, length)
        .ok_or_else(|| wasmtime::Error::msg("device suite memory read"))
}
