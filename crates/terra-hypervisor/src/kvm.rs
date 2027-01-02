//! Linux KVM backend.

#[cfg(target_arch = "aarch64")]
mod aarch64;
mod kick;
#[cfg(target_arch = "x86_64")]
mod x86_64;

#[cfg(target_arch = "aarch64")]
pub(crate) use aarch64::{Machine, Vm};
#[cfg(target_arch = "x86_64")]
pub(crate) use x86_64::{Machine, Vm};

use crate::vm::{MmioRead, MmioWrite, VcpuAction, VcpuExit, VcpuHandler};
use std::{error, fmt};

#[derive(Debug)]
pub enum KvmError {
    #[cfg(target_arch = "x86_64")]
    ApiVersion(i32),
    #[cfg(target_arch = "x86_64")]
    MissingCap(&'static str),
    #[cfg(target_arch = "x86_64")]
    NoVcpus,
    BadVcpuCount(usize),
    Memory(&'static str),
    Kvm(kvm_ioctls::Error),
    Operation(&'static str, kvm_ioctls::Error),
    #[cfg(target_arch = "aarch64")]
    InvalidInterruptController,
    UnexpectedExit(&'static str),
    UnexpectedAction(&'static str),
    /// Entry/hardware failure or an exit newer than this crate release.
    #[cfg(target_arch = "x86_64")]
    FatalExit(&'static str, u64),
    #[cfg(target_arch = "x86_64")]
    InternalError(u32, Vec<u64>),
    UnsupportedExitSize,
    KickHandler(std::io::Error),
    Handler(String),
}

impl From<kvm_ioctls::Error> for KvmError {
    fn from(error: kvm_ioctls::Error) -> Self {
        Self::Kvm(error)
    }
}

impl fmt::Display for KvmError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(target_arch = "x86_64")]
            Self::ApiVersion(version) => write!(formatter, "unsupported KVM API version {version}"),
            #[cfg(target_arch = "x86_64")]
            Self::MissingCap(capability) => {
                write!(formatter, "missing KVM capability {capability}")
            }
            #[cfg(target_arch = "x86_64")]
            Self::NoVcpus => formatter.write_str("KVM supports no vCPUs"),
            Self::BadVcpuCount(count) => write!(formatter, "invalid vCPU count: {count}"),
            Self::Memory(operation) => write!(formatter, "KVM memory {operation} failed"),
            Self::Kvm(error) => write!(formatter, "KVM error: {error}"),
            Self::Operation(operation, error) => write!(formatter, "{operation}: {error}"),
            #[cfg(target_arch = "aarch64")]
            Self::InvalidInterruptController => {
                formatter.write_str("ARM interrupt controller required")
            }
            Self::UnexpectedExit(exit) => write!(formatter, "unexpected KVM exit {exit}"),
            Self::UnexpectedAction(expected) => {
                write!(formatter, "vCPU handler: vCPU action must be {expected}")
            }
            #[cfg(target_arch = "x86_64")]
            Self::FatalExit(exit, code) => write!(formatter, "fatal KVM exit {exit} ({code:#x})"),
            #[cfg(target_arch = "x86_64")]
            Self::InternalError(suberror, data) => write!(
                formatter,
                "KVM internal error {suberror:#x}, data {data:x?}"
            ),
            Self::UnsupportedExitSize => {
                formatter.write_str("KVM exit payload has an unsupported size")
            }
            Self::KickHandler(error) => {
                write!(formatter, "installing KVM vCPU kick handler: {error}")
            }
            Self::Handler(error) => write!(formatter, "vCPU handler: {error}"),
        }
    }
}

impl error::Error for KvmError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Kvm(error) | Self::Operation(_, error) => Some(error),
            Self::KickHandler(error) => Some(error),
            #[cfg(target_arch = "x86_64")]
            Self::ApiVersion(_)
            | Self::MissingCap(_)
            | Self::NoVcpus
            | Self::FatalExit(..)
            | Self::InternalError(..) => None,
            #[cfg(target_arch = "aarch64")]
            Self::InvalidInterruptController => None,
            Self::BadVcpuCount(_)
            | Self::Memory(_)
            | Self::UnexpectedExit(_)
            | Self::UnexpectedAction(_)
            | Self::UnsupportedExitSize
            | Self::Handler(_) => None,
        }
    }
}

fn exchange(handler: &mut dyn VcpuHandler, exit: VcpuExit) -> Result<VcpuAction, KvmError> {
    handler.exchange(exit).map_err(KvmError::Handler)
}

fn exchange_and_reenter(handler: &mut dyn VcpuHandler, exit: VcpuExit) -> Result<(), KvmError> {
    if matches!(exchange(handler, exit)?, VcpuAction::Reenter) {
        Ok(())
    } else {
        Err(KvmError::UnexpectedAction("reenter"))
    }
}

fn mmio_width(length: usize) -> Result<u8, KvmError> {
    match length {
        1 => Ok(1),
        2 => Ok(2),
        4 => Ok(4),
        8 => Ok(8),
        _ => Err(KvmError::UnsupportedExitSize),
    }
}

fn read_mmio(handler: &mut dyn VcpuHandler, address: u64, data: &mut [u8]) -> Result<(), KvmError> {
    let width = mmio_width(data.len())?;
    let exit = VcpuExit::MmioRead(MmioRead { address, width });
    let VcpuAction::MmioRead(value) = exchange(handler, exit)? else {
        return Err(KvmError::UnexpectedAction("mmio-read"));
    };
    data.copy_from_slice(&value.to_le_bytes()[..data.len()]);
    Ok(())
}

fn write_mmio(handler: &mut dyn VcpuHandler, address: u64, data: &[u8]) -> Result<(), KvmError> {
    let width = mmio_width(data.len())?;
    let mut value = [0; 8];
    value[..data.len()].copy_from_slice(data);
    let write = MmioWrite {
        address,
        width,
        value: u64::from_le_bytes(value),
    };
    exchange_and_reenter(handler, VcpuExit::MmioWrite(write))
}

#[cfg(kani)]
mod proofs;
