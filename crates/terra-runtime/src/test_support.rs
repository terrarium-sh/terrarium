//! Fixtures that exercise the production device runtime without starting a virtual machine.

#[cfg(test)]
mod agent;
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
