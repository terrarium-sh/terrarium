//! Native virtual-machine contracts.

use std::sync::Arc;

use crate::memory::GuestMemory;
use crate::vcpus::Vcpus;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterruptControllerConfig {
    X86,
    Arm(GicConfig),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GicConfig {
    pub distributor_base: u64,
    pub distributor_size: u64,
    pub redistributor_base: u64,
    pub redistributor_size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VmConfig {
    pub ram_base: u64,
    pub ram_bytes: u64,
    pub vcpus: u8,
    pub interrupt_controller: InterruptControllerConfig,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterruptMode {
    NativeLines,
    /// The host emulates the x86 IOAPIC and requests each interrupt by vector.
    SoftwareIoapic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VmCapabilities {
    pub interrupt_mode: InterruptMode,
    pub tsc_frequency: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootState {
    pub entry: u64,
    pub boot_argument: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MmioRead {
    pub address: u64,
    pub width: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MmioWrite {
    pub address: u64,
    pub width: u8,
    pub value: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PioRead {
    pub port: u16,
    pub length: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PioWrite {
    pub port: u16,
    pub length: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IoApicAccess {
    pub offset: u8,
    pub width: u8,
    pub write: bool,
    pub value: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VcpuExit {
    Halt,
    Shutdown,
    Interrupted,
    MmioRead(MmioRead),
    MmioWrite(MmioWrite),
    PioRead(PioRead),
    PioWrite(PioWrite),
    IoApicAccess(IoApicAccess),
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub enum VcpuAction {
    Start,
    Reenter,
    MmioRead(u64),
    PioZero,
    IoApicValue(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VcpuOutcome {
    Shutdown,
    Stopped,
}

pub trait VcpuHandler: Send {
    fn exchange(&mut self, exit: VcpuExit) -> Result<VcpuAction, String>;

    fn finished(&mut self, outcome: VcpuOutcome);

    fn failed(&mut self, _error: &str) {}
}

/// The GIC's number for device interrupt `irq`: the numbers below 32 belong to single CPUs.
#[cfg(target_arch = "aarch64")]
pub(crate) fn gic_interrupt_id(irq: u32) -> Result<u32, String> {
    irq.checked_add(32)
        .ok_or_else(|| format!("IRQ {irq} is outside the interrupt controller"))
}

pub(crate) fn report_vcpu_failure<T, E: std::fmt::Display>(
    id: impl std::fmt::Display,
    handler: &mut dyn VcpuHandler,
    outcome: Result<T, E>,
) -> Result<T, E> {
    if let Err(error) = &outcome {
        let error = format!("vCPU {id} failed: {error}");
        log::error!("{error}");
        handler.failed(&error);
    }
    outcome
}

#[cfg(target_os = "macos")]
use crate::hvf as backend;
#[cfg(target_os = "linux")]
use crate::kvm as backend;
#[cfg(windows)]
use crate::whp as backend;

pub struct PreparedVm(backend::Vm);

impl PreparedVm {
    pub fn create(config: &VmConfig, hard_stop: Option<fn() -> !>) -> Result<Self, String> {
        backend::Vm::create(config, hard_stop).map(Self)
    }

    pub fn capabilities() -> Result<VmCapabilities, String> {
        backend::Vm::capabilities()
    }

    #[must_use]
    pub fn handle(&self) -> VmHandle {
        self.0.handle()
    }

    pub fn start(
        self,
        boot: BootState,
        handlers: Vec<Box<dyn VcpuHandler>>,
    ) -> Result<RunningVcpus, String> {
        self.0.start(boot, handlers).map(RunningVcpus)
    }
}

pub struct RunningVcpus(Vcpus);

impl RunningVcpus {
    pub fn request_stop(&mut self) {
        self.0.request_stop();
    }
    pub fn join(&mut self) -> Result<Vec<Result<(), String>>, String> {
        self.0.join()
    }
}

#[derive(Clone)]
pub struct VmHandle(Arc<backend::Machine>);

impl VmHandle {
    pub(crate) fn new(machine: Arc<backend::Machine>) -> Self {
        Self(machine)
    }

    #[must_use]
    pub fn memory(&self) -> GuestMemory {
        self.0.memory()
    }

    /// Delivers one edge on an interrupt line. The caller serializes pulses on the same line,
    /// because two that overlap reach the guest as one.
    pub fn pulse_interrupt(&self, irq: u32) -> Result<(), String> {
        self.0.set_interrupt_line(irq, true)?;
        self.0.set_interrupt_line(irq, false)
    }

    pub fn request_x86_interrupt(&self, vector: u8, destination: u8) -> Result<(), String> {
        self.0.request_x86_interrupt(vector, destination)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every [`VcpuExit`] variant declared in this file is a gate of its own in
    /// `scripts/checks/boundary-gates.json`, and the record names no other exit gate: a new
    /// variant fails here until the record holds it.
    #[test]
    fn every_vcpu_exit_is_a_recorded_boundary_gate() {
        let declared: std::collections::BTreeSet<_> = include_str!("vm.rs")
            .lines()
            .skip_while(|line| *line != "pub enum VcpuExit {")
            .skip(1)
            .take_while(|line| *line != "}")
            .filter_map(|line| line.strip_prefix("    "))
            .filter(|line| line.starts_with(char::is_uppercase))
            .map(|variant| {
                format!(
                    "exit:{}",
                    variant.split(['(', ' ', ',', '{']).next().unwrap()
                )
            })
            .collect();
        let record: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(include_str!("../../../scripts/checks/boundary-gates.json"))
                .unwrap();
        let recorded = record
            .keys()
            .filter(|key| key.starts_with("exit:"))
            .cloned()
            .collect();
        assert_eq!(declared, recorded);
    }

    #[test]
    fn worker_errors_notify_once_and_successes_remain_successful() {
        #[derive(Default)]
        struct Handler(Vec<String>);
        impl VcpuHandler for Handler {
            fn exchange(&mut self, _: VcpuExit) -> Result<VcpuAction, String> {
                panic!("worker outcome must not resume the guest")
            }
            fn finished(&mut self, _: VcpuOutcome) {
                panic!("failure reporting must not send a successful outcome")
            }
            fn failed(&mut self, error: &str) {
                self.0.push(error.to_owned());
            }
        }
        let mut handler = Handler::default();
        let hardware_error = std::io::Error::other("boot register write failed");
        let hardware_outcome: Result<(), _> =
            report_vcpu_failure(0, &mut handler, Err(hardware_error));
        assert_eq!(
            hardware_outcome.unwrap_err().to_string(),
            "boot register write failed"
        );
        let emulation_outcome: Result<(), _> =
            report_vcpu_failure(1_u32, &mut handler, Err("WHP emulation failed".to_owned()));
        assert_eq!(emulation_outcome, Err("WHP emulation failed".to_owned()));
        assert_eq!(
            report_vcpu_failure(2, &mut handler, Ok::<_, String>(VcpuOutcome::Stopped)),
            Ok(VcpuOutcome::Stopped)
        );
        assert_eq!(
            handler.0,
            [
                "vCPU 0 failed: boot register write failed",
                "vCPU 1 failed: WHP emulation failed"
            ]
        );
    }
}
