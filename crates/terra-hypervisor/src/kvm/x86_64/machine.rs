//! The KVM `x86_64` VM, its guest RAM, and vCPU exit dispatch.

#![allow(unsafe_code)]

use super::super::{
    KvmError, exchange, exchange_and_reenter, read_mmio, unexpected_action, write_mmio,
};

use crate::memory::GuestMemory;
use crate::vcpus::Stop;
use crate::vm::{PioRead, PioWrite, VcpuAction, VcpuExit, VcpuHandler, VcpuOutcome};
use kvm_bindings::{KVM_API_VERSION, kvm_userspace_memory_region};
use kvm_ioctls::{Cap, Kvm, VcpuExit as KvmVcpuExit, VcpuFd, VmFd};

/// Largest PIO transfer completed in one exit (the `kvm_run` buffer).
pub const MAX_IO_BYTES: usize = 8192;

pub fn open_kvm() -> Result<Kvm, KvmError> {
    let kvm = Kvm::new()?;
    let api = u32::try_from(kvm.get_api_version()).map_err(|_| KvmError::ApiVersion(-1))?;
    if api != KVM_API_VERSION {
        return Err(KvmError::ApiVersion(kvm.get_api_version()));
    }
    if !kvm.check_extension(Cap::UserMemory) {
        return Err(KvmError::MissingCap("KVM_CAP_USER_MEMORY"));
    }
    let max_vcpus = kvm.get_max_vcpus();
    if kvm.get_nr_vcpus() == 0 || max_vcpus == 0 {
        return Err(KvmError::NoVcpus);
    }
    Ok(kvm)
}

/// One static machine: VM fd plus owned guest RAM. Field order is the
/// drop order: the VM closes before its RAM unmaps. The mapping is
/// reference-counted so device stores can alias it: the VM fd still
/// closes first, and the pages outlive every vCPU thread and device.
pub struct Machine {
    vm: VmFd,
    ram: GuestMemory,
}

fn validate_ram_range(base: u64, len: u64) -> Result<(), KvmError> {
    let end = base
        .checked_add(len)
        .ok_or(KvmError::Memory("range overflow"))?;
    if base < terra_limits::X86_KVM_TSS_ADDR + 3 * terra_limits::RAM_PAGE_SIZE
        && end > terra_limits::X86_KVM_IDENTITY_MAP_ADDR
    {
        return Err(KvmError::Memory("overlaps reserved Intel KVM pages"));
    }
    Ok(())
}

impl Machine {
    /// Create the VM and map its RAM.
    pub fn new(
        kvm: &Kvm,
        ram_base: u64,
        ram_bytes: u64,
        vcpu_count: usize,
    ) -> Result<Self, KvmError> {
        if vcpu_count == 0 {
            return Err(KvmError::BadVcpuCount(vcpu_count));
        }
        if vcpu_count > kvm.get_max_vcpus() {
            return Err(KvmError::BadVcpuCount(vcpu_count));
        }
        let vm = kvm
            .create_vm()
            .map_err(|e| KvmError::Operation("KVM_CREATE_VM", e))?;
        vm.set_tss_address(
            usize::try_from(terra_limits::X86_KVM_TSS_ADDR)
                .map_err(|_| KvmError::Memory("TSS address"))?,
        )
        .map_err(|e| KvmError::Operation("KVM_SET_TSS_ADDR", e))?;
        vm.set_identity_map_address(terra_limits::X86_KVM_IDENTITY_MAP_ADDR)
            .map_err(|e| KvmError::Operation("KVM_SET_IDENTITY_MAP_ADDR", e))?;
        if ram_base != terra_limits::X86_RAM_BASE {
            return Err(KvmError::Memory("RAM base"));
        }
        let ram = terra_limits::x86_ram_layout(ram_bytes)
            .and_then(GuestMemory::from_layout)
            .ok_or(KvmError::Memory("map"))?;
        let machine = Self { vm, ram };
        for (slot, range) in machine.ram.ranges().into_iter().enumerate() {
            validate_ram_range(range.addr, range.len)?;
            let host_addr = machine
                .ram
                .host_address(range.addr)
                .ok_or(KvmError::Memory("host-addr"))?;
            let region = kvm_userspace_memory_region {
                slot: u32::try_from(slot).map_err(|_| KvmError::Memory("slot"))?,
                flags: 0,
                guest_phys_addr: range.addr,
                memory_size: range.len,
                userspace_addr: host_addr as u64,
            };
            // SAFETY: `host_addr` is the base of the live mapping owned by `machine.ram`.
            unsafe { machine.vm.set_user_memory_region(region) }
                .map_err(|e| KvmError::Operation("KVM_SET_USER_MEMORY_REGION", e))?;
        }
        Ok(machine)
    }

    pub fn create_vcpu(&self, id: u64) -> Result<VcpuFd, KvmError> {
        self.vm
            .create_vcpu(id)
            .map_err(|e| KvmError::Operation("KVM_CREATE_VCPU", e))
    }

    #[must_use]
    pub fn vm_fd(&self) -> &VmFd {
        &self.vm
    }

    pub fn set_interrupt_line(&self, irq: u32, level: bool) -> Result<(), String> {
        self.vm_fd()
            .set_irq_line(irq, level)
            .map_err(|error| format!("KVM interrupt: {error}"))
    }

    #[allow(clippy::unused_self)]
    pub fn request_x86_interrupt(&self, _: u8, _: u8) -> Result<(), String> {
        Err("KVM routes x86 interrupts through its in-kernel IOAPIC".to_owned())
    }

    #[must_use]
    pub fn memory(&self) -> GuestMemory {
        self.ram.clone()
    }
}

fn trace_exit(exit: &str) {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ENABLED.get_or_init(|| std::env::var_os("TERRA_BOOT_TRACE").is_some()) {
        eprintln!("BOOT TRACE {exit}");
    }
}

fn pio_length(length: usize) -> Result<u32, KvmError> {
    if length > MAX_IO_BYTES {
        return Err(KvmError::UnsupportedExitSize);
    }
    u32::try_from(length).map_err(|_| KvmError::UnsupportedExitSize)
}

#[allow(clippy::too_many_lines)]
fn dispatch_kernel_exit(
    handler: &mut dyn VcpuHandler,
    stop: &Stop,
    exit: KvmVcpuExit<'_>,
) -> Result<Option<VcpuOutcome>, KvmError> {
    match exit {
        KvmVcpuExit::IoIn(port, data) => {
            let action = exchange(
                handler,
                VcpuExit::PioRead(PioRead {
                    port,
                    length: pio_length(data.len())?,
                }),
            )?;
            if !matches!(action, VcpuAction::PioZero) {
                return Err(unexpected_action("pio-zero"));
            }
            data.fill(0);
        }
        KvmVcpuExit::IoOut(port, data) => {
            exchange_and_reenter(
                handler,
                VcpuExit::PioWrite(PioWrite {
                    port,
                    length: pio_length(data.len())?,
                }),
            )?;
        }
        KvmVcpuExit::MmioRead(address, data) => read_mmio(handler, address, data)?,
        KvmVcpuExit::MmioWrite(address, data) => write_mmio(handler, address, data)?,
        KvmVcpuExit::X86Rdmsr(_) => return Err(KvmError::UnexpectedExit("rdmsr")),
        KvmVcpuExit::X86Wrmsr(_) => return Err(KvmError::UnexpectedExit("wrmsr")),
        KvmVcpuExit::Hlt => {
            trace_exit("hlt");
            exchange_and_reenter(handler, VcpuExit::Halt)?;
        }
        KvmVcpuExit::Intr | KvmVcpuExit::IoapicEoi(_) => {
            if stop.is_requested() {
                return Ok(Some(VcpuOutcome::Stopped));
            }
            trace_exit("interrupted");
            exchange_and_reenter(handler, VcpuExit::Interrupted)?;
        }
        KvmVcpuExit::Shutdown => {
            stop.request();
            let _ = handler.exchange(VcpuExit::Shutdown);
            return Ok(Some(VcpuOutcome::Shutdown));
        }
        KvmVcpuExit::FailEntry(reason, _) => {
            return Err(KvmError::FatalExit("fail-entry", reason));
        }
        KvmVcpuExit::InternalError => {
            return Err(KvmError::FatalExit("internal-error", 0));
        }
        KvmVcpuExit::Unsupported(code) => {
            return Err(KvmError::FatalExit("unsupported-exit", u64::from(code)));
        }
        KvmVcpuExit::Unknown => {
            return Err(KvmError::UnexpectedExit("unknown"));
        }
        KvmVcpuExit::Exception => {
            return Err(KvmError::UnexpectedExit("exception"));
        }
        KvmVcpuExit::Hypercall(_) => {
            return Err(KvmError::UnexpectedExit("hypercall"));
        }
        KvmVcpuExit::Debug(_) => {
            return Err(KvmError::UnexpectedExit("debug"));
        }
        KvmVcpuExit::IrqWindowOpen => {
            return Err(KvmError::UnexpectedExit("irq-window-open"));
        }
        KvmVcpuExit::SetTpr => {
            return Err(KvmError::UnexpectedExit("set-tpr"));
        }
        KvmVcpuExit::TprAccess => {
            return Err(KvmError::UnexpectedExit("tpr-access"));
        }
        KvmVcpuExit::S390Sieic => {
            return Err(KvmError::UnexpectedExit("s390-sieic"));
        }
        KvmVcpuExit::S390Reset => {
            return Err(KvmError::UnexpectedExit("s390-reset"));
        }
        KvmVcpuExit::Dcr => return Err(KvmError::UnexpectedExit("dcr")),
        KvmVcpuExit::Nmi => return Err(KvmError::UnexpectedExit("nmi")),
        KvmVcpuExit::Osi => return Err(KvmError::UnexpectedExit("osi")),
        KvmVcpuExit::PaprHcall => {
            return Err(KvmError::UnexpectedExit("papr-hcall"));
        }
        KvmVcpuExit::S390Ucontrol => {
            return Err(KvmError::UnexpectedExit("s390-ucontrol"));
        }
        KvmVcpuExit::Watchdog => {
            return Err(KvmError::UnexpectedExit("watchdog"));
        }
        KvmVcpuExit::S390Tsch => {
            return Err(KvmError::UnexpectedExit("s390-tsch"));
        }
        KvmVcpuExit::Epr => return Err(KvmError::UnexpectedExit("epr")),
        KvmVcpuExit::SystemEvent(_, _) => {
            return Err(KvmError::UnexpectedExit("system-event"));
        }
        KvmVcpuExit::S390Stsi => {
            return Err(KvmError::UnexpectedExit("s390-stsi"));
        }
        KvmVcpuExit::Hyperv => return Err(KvmError::UnexpectedExit("hyperv")),
        KvmVcpuExit::MemoryFault { .. } => {
            return Err(KvmError::UnexpectedExit("memory-fault"));
        }
    }
    Ok(None)
}

/// Run one Linux KVM vCPU through its platform handler.
pub fn run_kernel_vcpu(
    vcpu: &mut VcpuFd,
    stop: &Stop,
    handler: &mut dyn VcpuHandler,
) -> Result<VcpuOutcome, KvmError> {
    loop {
        if stop.is_requested() {
            let outcome = VcpuOutcome::Stopped;
            handler.finished(outcome);
            return Ok(outcome);
        }
        match vcpu.run() {
            Ok(KvmVcpuExit::InternalError) => {
                // SAFETY: KVM_EXIT_INTERNAL_ERROR selects the internal member of kvm_run.
                let internal = unsafe { vcpu.get_kvm_run().__bindgen_anon_1.internal };
                let count = usize::try_from(internal.ndata)
                    .unwrap_or(internal.data.len())
                    .min(internal.data.len());
                return Err(KvmError::InternalError(
                    internal.suberror,
                    internal.data[..count].to_vec(),
                ));
            }
            Ok(exit) => {
                if let Some(outcome) = dispatch_kernel_exit(handler, stop, exit)? {
                    handler.finished(outcome);
                    return Ok(outcome);
                }
            }
            Err(error) if error.errno() == libc::EINTR || error.errno() == libc::EAGAIN => {
                if stop.is_requested() {
                    let outcome = VcpuOutcome::Stopped;
                    handler.finished(outcome);
                    return Ok(outcome);
                }
            }
            Err(error) => return Err(KvmError::Operation("KVM_RUN", error)),
        }
    }
}

/// Park an application processor until the guest sends INIT/SIPI.
pub fn park_ap(vcpu: &VcpuFd) -> Result<(), KvmError> {
    vcpu.set_mp_state(kvm_bindings::kvm_mp_state {
        mp_state: kvm_bindings::KVM_MP_STATE_UNINITIALIZED,
    })
    .map_err(|e| KvmError::Operation("KVM_SET_MP_STATE", e))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intel_kvm_pages_are_outside_guest_ram() {
        for bytes in [512 << 20, 4 << 30, 64 << 30] {
            for range in terra_limits::x86_ram_layout(bytes).unwrap().regions() {
                validate_ram_range(range.base, range.size).unwrap();
            }
        }
        for base in [
            terra_limits::X86_KVM_IDENTITY_MAP_ADDR,
            terra_limits::X86_KVM_TSS_ADDR,
        ] {
            assert!(validate_ram_range(base, terra_limits::RAM_PAGE_SIZE).is_err());
        }
    }

    #[test]
    fn oversized_transfers_rejected() {
        assert!(pio_length(MAX_IO_BYTES + 1).is_err());
    }
}
