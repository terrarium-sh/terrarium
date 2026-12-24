//! Shared device capabilities and host imports.

use crate::component::bindings::interrupt;
use crate::component::bindings::memory;
use crate::component::interrupts::DeviceInterrupt;
use crate::memory::GuestRam;
use wasmtime_wasi::{ResourceTable, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

pub use crate::component::bindings::memory::{GuestRange, Host as MemoryHost};

const MAX_RANDOM_BYTES: u64 = 16 * 1024;

#[must_use]
pub(crate) fn isolated_wasi_ctx() -> WasiCtx {
    WasiCtxBuilder::new()
        .max_random_size(MAX_RANDOM_BYTES)
        .allow_tcp(false)
        .allow_udp(false)
        .allow_ip_name_lookup(false)
        .build()
}

/// Common WASI, guest memory and interrupt state for one device.
pub struct DeviceContext {
    ctx: WasiCtx,
    table: ResourceTable,
    ram: GuestRam,
    interrupt: Option<DeviceInterrupt>,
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
            interrupt: None,
        }
    }

    pub(crate) fn guest_ram(&self) -> &GuestRam {
        &self.ram
    }

    pub(crate) fn connect_interrupt(&mut self, interrupt: DeviceInterrupt) {
        self.interrupt = Some(interrupt);
    }

    pub(crate) fn interrupt(&self) -> wasmtime::Result<&DeviceInterrupt> {
        self.interrupt
            .as_ref()
            .ok_or_else(|| wasmtime::Error::msg("device has no interrupt line"))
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

impl memory::Host for DeviceContext {
    fn read(&mut self, sources: Vec<GuestRange>) -> Result<Vec<u8>, ()> {
        self.ram.read(&sources).ok_or(())
    }

    fn read_u16(&mut self, offset: u64) -> Result<u16, ()> {
        self.ram.read_u16(offset).ok_or(())
    }

    fn write(&mut self, targets: Vec<GuestRange>, data: Vec<u8>) -> Result<(), ()> {
        self.ram.write(&targets, &data).ok_or(())
    }

    fn address_limit(&mut self) -> u64 {
        self.ram.address_limit()
    }
}

impl interrupt::Host for DeviceContext {
    fn raise(&mut self) -> wasmtime::Result<()> {
        self.interrupt()?.raise();
        Ok(())
    }

    fn clear(&mut self) -> wasmtime::Result<()> {
        self.interrupt()?.clear();
        Ok(())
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
