//! Shared device capabilities and host imports.

use crate::component::bindings::{interrupt, memory};
use crate::memory::{BoundedMemory, GuestRam};
use std::sync::Arc;
use terra_limits::MAX_SINGLE_GUEST_COPY_BYTES;
use wasmtime_wasi::{ResourceTable, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

pub use crate::component::bindings::memory::Host as MemoryHost;

const MAX_SIGNALS_PER_WINDOW: u32 = 64;

/// One device's interrupt line and the budget that bounds its wakeups.
struct InterruptLine {
    is_asserted: bool,
    window_count: u32,
    wake: Arc<tokio::sync::Notify>,
}

impl InterruptLine {
    fn new() -> Self {
        Self {
            is_asserted: false,
            window_count: 0,
            wake: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Only a change spends the window's budget, and a change past the budget still moves the
    /// line, so the device loop forwards the latest level on its next wakeup.
    fn set_asserted(&mut self, asserted: bool) {
        if self.is_asserted == asserted {
            return;
        }
        self.is_asserted = asserted;
        if self.window_count < MAX_SIGNALS_PER_WINDOW {
            self.window_count += 1;
            self.wake.notify_one();
        }
    }

    fn end_window(&mut self) {
        self.window_count = 0;
    }
}

#[must_use]
pub(crate) fn isolated_wasi_ctx() -> WasiCtx {
    WasiCtxBuilder::new()
        .max_random_size(MAX_SINGLE_GUEST_COPY_BYTES)
        .allow_tcp(false)
        .allow_udp(false)
        .allow_ip_name_lookup(false)
        .build()
}

#[cfg(test)]
use tests::MemoryReadCounters;
#[cfg(not(test))]
struct MemoryReadCounters;

#[cfg(not(test))]
#[allow(clippy::unused_self)]
impl MemoryReadCounters {
    fn new() -> Self {
        Self
    }

    fn record_read(&self) {}

    fn record_read_ranges(&self) {}
}

/// Common WASI, guest memory and interrupt state for one device.
pub struct DeviceContext {
    ctx: WasiCtx,
    table: ResourceTable,
    ram: GuestRam,
    line: InterruptLine,
    memory_read_calls: MemoryReadCounters,
}

impl DeviceContext {
    #[must_use]
    pub fn new(ram_size: u64) -> Option<Self> {
        Some(Self::with_ram(GuestRam::new(ram_size)?))
    }

    /// Attach an already-mapped RAM alias (for example the VM worker's
    /// mapping) instead of allocating. The memory imports keep their
    /// bounds; only the backing mapping changes.
    #[must_use]
    pub fn with_ram(ram: GuestRam) -> Self {
        Self {
            ctx: isolated_wasi_ctx(),
            table: ResourceTable::new(),
            ram,
            line: InterruptLine::new(),
            memory_read_calls: MemoryReadCounters::new(),
        }
    }

    pub(crate) fn guest_ram(&self) -> &GuestRam {
        &self.ram
    }

    fn memory(&self) -> BoundedMemory<'_> {
        BoundedMemory::new(&self.ram)
    }

    #[must_use]
    pub fn interrupt_notification(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.line.wake)
    }

    pub fn guest_write(
        &mut self,
        offset: u64,
        data: &[u8],
    ) -> Result<(), crate::memory::MemoryError> {
        self.memory().write(offset, data)
    }

    pub(crate) fn interrupt_asserted(&self) -> bool {
        self.line.is_asserted
    }

    /// End the interrupt coalescing window so the next burst is counted
    /// fresh. Called by the scheduler between turns, never by guests.
    pub fn end_window(&mut self) {
        self.line.end_window();
    }
}

impl WasiView for DeviceContext {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.ctx,
            table: &mut self.table,
        }
    }
}

pub trait DeviceHost: WasiView + Send + 'static {
    fn context(&mut self) -> &mut DeviceContext;
}

impl DeviceHost for DeviceContext {
    fn context(&mut self) -> &mut DeviceContext {
        self
    }
}

fn memory_error(error: crate::memory::MemoryError) -> memory::MemoryError {
    match error {
        crate::memory::MemoryError::OutOfRange => memory::MemoryError::OutOfRange,
        crate::memory::MemoryError::TooLarge => memory::MemoryError::TooLarge,
        crate::memory::MemoryError::Unmapped => memory::MemoryError::Unmapped,
    }
}

impl memory::Host for DeviceContext {
    fn read(&mut self, offset: u64, len: u64) -> Result<Vec<u8>, memory::MemoryError> {
        self.memory_read_calls.record_read();
        self.memory().read(offset, len).map_err(memory_error)
    }

    fn read_ranges(
        &mut self,
        ranges: Vec<memory::ReadRange>,
    ) -> Result<Vec<u8>, memory::MemoryError> {
        self.memory_read_calls.record_read_ranges();
        self.memory().read_ranges(&ranges).map_err(memory_error)
    }

    fn write(&mut self, offset: u64, data: Vec<u8>) -> Result<(), memory::MemoryError> {
        self.memory().write(offset, &data).map_err(memory_error)
    }

    fn write_ranges(&mut self, ranges: Vec<memory::WriteRange>) -> Result<(), memory::MemoryError> {
        self.memory().write_ranges(&ranges).map_err(memory_error)
    }

    fn address_limit(&mut self) -> u64 {
        self.ram.address_limit()
    }
}

impl interrupt::Host for DeviceContext {
    fn set_asserted(&mut self, asserted: bool) {
        self.line.set_asserted(asserted);
    }
}

pub fn add_device_imports<T: Send + 'static>(
    linker: &mut wasmtime::component::Linker<T>,
    context: fn(&mut T) -> &mut DeviceContext,
) -> wasmtime::Result<()> {
    use wasmtime::component::HasSelf;
    memory::add_to_linker::<T, HasSelf<DeviceContext>>(linker, context)?;
    interrupt::add_to_linker::<T, HasSelf<DeviceContext>>(linker, context)?;
    Ok(())
}

#[cfg(kani)]
mod proofs;

#[cfg(test)]
mod tests {
    #[derive(Default)]
    pub(super) struct MemoryReadCounters(std::sync::Arc<[std::sync::atomic::AtomicU64; 2]>);

    impl MemoryReadCounters {
        pub(super) fn new() -> Self {
            Self::default()
        }

        pub(super) fn record_read(&self) {
            self.0[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }

        pub(super) fn record_read_ranges(&self) {
            self.0[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    impl super::DeviceContext {
        pub(crate) fn memory_read_import_counters(
            &self,
        ) -> std::sync::Arc<[std::sync::atomic::AtomicU64; 2]> {
            std::sync::Arc::clone(&self.memory_read_calls.0)
        }
    }
}
