//! The register accesses and the blocking close that only fixtures issue.

use super::super::{Command, QueueError, RegisterAccess, enqueue, wait_for_reply};
use super::{DeviceState, MmioDevice};
use crate::component::recorded_failure;

impl MmioDevice {
    pub fn read(&self, offset: u64, len: usize) -> wasmtime::Result<Vec<u8>> {
        validate_width(len)?;
        let width = u8::try_from(len)?;
        let bytes = self
            .access(offset, width, RegisterAccess::Read)?
            .to_le_bytes();
        Ok(bytes
            .get(..len)
            .ok_or_else(|| wasmtime::Error::msg("MMIO reply width invalid"))?
            .to_vec())
    }

    pub fn write(&self, offset: u64, bytes: &[u8]) -> wasmtime::Result<()> {
        validate_width(bytes.len())?;
        let mut value = [0; 8];
        value
            .get_mut(..bytes.len())
            .ok_or_else(|| wasmtime::Error::msg("MMIO width too large"))?
            .copy_from_slice(bytes);
        self.access(
            offset,
            u8::try_from(bytes.len())?,
            RegisterAccess::Write(u64::from_le_bytes(value)),
        )
        .map(|_| ())
    }

    pub fn close(&self) -> wasmtime::Result<()> {
        let Some(closing) = self.begin_close()? else {
            return Ok(());
        };
        if let Some(failure) = recorded_failure(&self.failure) {
            return Err(wasmtime::Error::msg(failure));
        }
        let command = Command::Close(self.device.slot);
        let response = enqueue(&self.sender, &self.admission, command, Some(closing))?;
        wait_for_reply(&self.failure, &response)
            .map(|_| ())
            .map_err(QueueError::into_error)
    }

    #[must_use]
    pub fn failure(&self) -> Option<String> {
        recorded_failure(&self.failure)
    }

    fn access(&self, offset: u64, width: u8, access: RegisterAccess) -> wasmtime::Result<u64> {
        if let Some(failure) = recorded_failure(&self.failure) {
            return Err(wasmtime::Error::msg(failure));
        }
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *state != DeviceState::Open {
            return Err(wasmtime::Error::msg("MMIO device unavailable"));
        }
        if let Some(value) = self.device.interrupt.access_register(offset, width, access) {
            return Ok(value);
        }
        let address = self
            .device
            .base
            .checked_add(offset)
            .ok_or_else(|| wasmtime::Error::msg("MMIO address overflow"))?;
        let command = Command::Access(address, width, access);
        let response = enqueue(&self.sender, &self.admission, command, None)?;
        drop(state);
        wait_for_reply(&self.failure, &response)
            .map(|routed| routed.reply.value)
            .map_err(QueueError::into_error)
    }
}

fn validate_width(width: usize) -> wasmtime::Result<()> {
    if matches!(width, 1 | 2 | 4 | 8) {
        Ok(())
    } else {
        Err(wasmtime::Error::msg("invalid MMIO width"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_virtio_mmio_widths() {
        for width in [1, 2, 4, 8] {
            validate_width(width).expect("valid MMIO width");
        }
        for width in [0, 3, 5, 9] {
            assert!(validate_width(width).is_err());
        }
    }
}
