//! ARM guest exits that reach userspace undecoded: MMIO data aborts and PSCI calls.

use crate::vm::{MmioRead, MmioWrite, VcpuAction, VcpuExit};
use std::fmt;

#[cfg(kani)]
mod proofs;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ArmMmioError {
    UnexpectedException(u64),
    UndecodableDataAbort(u64),
    UnexpectedCompletion(VcpuAction),
}

impl fmt::Display for ArmMmioError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnexpectedException(syndrome) => {
                write!(
                    formatter,
                    "unexpected ARM exception (syndrome {syndrome:#x})"
                )
            }
            Self::UndecodableDataAbort(syndrome) => {
                write!(
                    formatter,
                    "undecodable ARM data abort (syndrome {syndrome:#x})"
                )
            }
            Self::UnexpectedCompletion(action) => {
                write!(formatter, "unexpected ARM MMIO completion {action:?}")
            }
        }
    }
}

impl std::error::Error for ArmMmioError {}

/// A load or store that faulted on device memory, decoded from its ARM data-abort syndrome into
/// the MMIO exit KVM and WHP on x86 already deliver decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ArmMmioAccess {
    width: u8,
    register: u8,
    is_write: bool,
    is_sign_extended: bool,
    is_64_bit_register: bool,
}

impl ArmMmioAccess {
    /// `Ok(None)` identifies an HVC call for the platform to handle.
    pub fn decode(syndrome: u64) -> Result<Option<Self>, ArmMmioError> {
        const EC: u64 = 0b11_1111 << 26;
        const DATA_ABORT_LOWER: u64 = 0x24 << 26;
        const DATA_ABORT_SAME: u64 = 0x25 << 26;
        const HVC64: u64 = 0x16 << 26;
        const ISV: u64 = 1 << 24;
        const SAS: u64 = 0b11 << 22;
        const SSE: u64 = 1 << 21;
        const SRT: u64 = 0b1_1111 << 16;
        const SF: u64 = 1 << 15;
        const WNR: u64 = 1 << 6;

        if syndrome & EC == HVC64 {
            return Ok(None);
        }
        if !matches!(syndrome & EC, DATA_ABORT_LOWER | DATA_ABORT_SAME) {
            return Err(ArmMmioError::UnexpectedException(syndrome));
        }
        let width = 1_u8 << ((syndrome & SAS) >> 22);
        let is_64_bit_register = syndrome & SF != 0;
        if syndrome & ISV == 0 || (!is_64_bit_register && width == 8) {
            return Err(ArmMmioError::UndecodableDataAbort(syndrome));
        }
        Ok(Some(Self {
            width,
            register: ((syndrome & SRT) >> 16) as u8,
            is_write: syndrome & WNR != 0,
            is_sign_extended: syndrome & SSE != 0,
            is_64_bit_register,
        }))
    }

    /// A store reads its source register through `read_register`; register 31 is the zero register.
    pub fn exit<E>(
        self,
        address: u64,
        read_register: impl FnOnce(u8) -> Result<u64, E>,
    ) -> Result<VcpuExit, E> {
        if !self.is_write {
            return Ok(VcpuExit::MmioRead(MmioRead {
                address,
                width: self.width,
            }));
        }
        let value = if self.register == 31 {
            0
        } else {
            read_register(self.register)?
        };
        Ok(VcpuExit::MmioWrite(MmioWrite {
            address,
            width: self.width,
            value: value & self.width_mask(),
        }))
    }

    /// The guest register write that completes the access; the caller then steps past the
    /// faulting instruction.
    pub fn complete(self, action: VcpuAction) -> Result<ArmRegisterWrite, ArmMmioError> {
        match action {
            VcpuAction::Reenter if self.is_write => Ok(ArmRegisterWrite {
                register: None,
                value: 0,
            }),
            VcpuAction::MmioRead(value) if !self.is_write => Ok(ArmRegisterWrite {
                register: (self.register != 31).then_some(self.register),
                value: self.load_value(value),
            }),
            VcpuAction::Start
            | VcpuAction::Reenter
            | VcpuAction::MmioRead(_)
            | VcpuAction::PioZero
            | VcpuAction::IoApicValue(_) => Err(ArmMmioError::UnexpectedCompletion(action)),
        }
    }

    fn width_mask(self) -> u64 {
        u64::MAX >> (64 - u32::from(self.width) * 8)
    }

    fn load_value(self, value: u64) -> u64 {
        let value = value & self.width_mask();
        let value = if self.is_sign_extended {
            let shift = 64 - u32::from(self.width) * 8;
            ((value << shift).cast_signed() >> shift).cast_unsigned()
        } else {
            value
        };
        if self.is_64_bit_register {
            value
        } else {
            value & u64::from(u32::MAX)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ArmRegisterWrite {
    pub(crate) register: Option<u8>,
    pub(crate) value: u64,
}

/// An EL1 access to a debug OS register (`OSLAR_EL1`, `OSLSR_EL1`, `OSDLR_EL1`, `DBGPRCR_EL1`)
/// that Hypervisor.framework traps to the host through `MDCR_EL2.TDOSA`. Nothing in a VM without
/// a host debugger observes their state, so a completed access writes no register and reads zero.
#[cfg_attr(not(any(target_os = "macos", kani)), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ArmDebugOsAccess {
    read_register: Option<u8>,
}

#[cfg_attr(not(any(target_os = "macos", kani)), allow(dead_code))]
impl ArmDebugOsAccess {
    /// `None` for exceptions that are not a trapped debug OS-register access.
    pub fn decode(syndrome: u64) -> Option<Self> {
        const EC: u64 = 0b11_1111 << 26;
        const SYS64_TRAP: u64 = 0x18 << 26;
        if syndrome & EC != SYS64_TRAP {
            return None;
        }
        let op0 = (syndrome >> 20) & 0b11;
        let op1 = (syndrome >> 14) & 0b111;
        let op2 = (syndrome >> 17) & 0b111;
        let crn = (syndrome >> 10) & 0b1111;
        let crm = (syndrome >> 1) & 0b1111;
        let is_debug_os = (op0, op1, crn, op2) == (2, 0, 1, 4) && matches!(crm, 0 | 1 | 3 | 4);
        if !is_debug_os {
            return None;
        }
        let is_read = syndrome & 1 != 0;
        let destination = ((syndrome >> 5) & 0b1_1111) as u8;
        Some(Self {
            read_register: (is_read && destination != 31).then_some(destination),
        })
    }

    /// The guest register write that completes the access.
    pub fn complete(self) -> ArmRegisterWrite {
        ArmRegisterWrite {
            register: self.read_register,
            value: 0,
        }
    }
}

/// ARM PSCI calls for hypervisors that exit to userspace on HVC.
#[cfg_attr(not(any(target_os = "macos", kani)), allow(dead_code))]
pub(crate) mod psci {
    const VERSION: u64 = 0x8400_0000;
    const CPU_OFF: u64 = 0x8400_0002;
    const CPU_ON_32: u64 = 0x8400_0003;
    const CPU_ON: u64 = 0xc400_0003;
    const AFFINITY_INFO_32: u64 = 0x8400_0004;
    const AFFINITY_INFO: u64 = 0xc400_0004;
    const SYSTEM_OFF: u64 = 0x8400_0008;
    const SYSTEM_RESET: u64 = 0x8400_0009;
    const FEATURES: u64 = 0x8400_000a;

    const VERSION_1_0: i64 = 0x0001_0000;
    const SUCCESS: i64 = 0;
    const NOT_SUPPORTED: i64 = -1;
    const INVALID_PARAMETERS: i64 = -2;
    const DENIED: i64 = -3;
    const ALREADY_ON: i64 = -4;

    /// The guest registers x0..x3 of an HVC call.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct PsciCall {
        pub function: u64,
        pub argument0: u64,
        pub argument1: u64,
        pub argument2: u64,
    }

    impl PsciCall {
        #[must_use]
        pub const fn from_registers([function, argument0, argument1, argument2]: [u64; 4]) -> Self {
            Self {
                function,
                argument0,
                argument1,
                argument2,
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum PsciAction {
        Return(i64),
        StartCpu {
            target: usize,
            entry: u64,
            context: u64,
        },
        PowerOffCaller,
        StopMachine,
    }

    /// `powered_cpus[n]` is whether CPU `n` is on; `is_entry_valid` accepts a `CPU_ON` entry point.
    pub fn decide(
        call: PsciCall,
        powered_cpus: &[bool],
        is_entry_valid: impl FnOnce(u64) -> bool,
    ) -> PsciAction {
        let target = u8::try_from(call.argument0).ok().and_then(|target| {
            Some((usize::from(target), *powered_cpus.get(usize::from(target))?))
        });
        let status = match call.function {
            VERSION => VERSION_1_0,
            FEATURES => features(call.argument0),
            AFFINITY_INFO | AFFINITY_INFO_32 => match target {
                _ if call.argument1 != 0 => INVALID_PARAMETERS,
                Some((_, is_powered)) => i64::from(!is_powered),
                None => DENIED,
            },
            CPU_ON | CPU_ON_32 => match target {
                Some((_, true)) => ALREADY_ON,
                Some((target, false)) if is_entry_valid(call.argument1) => {
                    return PsciAction::StartCpu {
                        target,
                        entry: call.argument1,
                        context: call.argument2,
                    };
                }
                Some((_, false)) => INVALID_PARAMETERS,
                None => DENIED,
            },
            CPU_OFF => return PsciAction::PowerOffCaller,
            SYSTEM_OFF | SYSTEM_RESET => return PsciAction::StopMachine,
            _ => NOT_SUPPORTED,
        };
        PsciAction::Return(status)
    }

    fn features(function: u64) -> i64 {
        match function {
            VERSION | FEATURES | CPU_OFF | CPU_ON | CPU_ON_32 | AFFINITY_INFO
            | AFFINITY_INFO_32 | SYSTEM_OFF | SYSTEM_RESET => SUCCESS,
            _ => NOT_SUPPORTED,
        }
    }
}
