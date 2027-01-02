use super::{KvmError, MmioRead, MmioWrite, mmio_width, read_mmio, write_mmio};
use crate::vm::{VcpuAction, VcpuExit, VcpuHandler, VcpuOutcome};

struct Device {
    exit: Option<VcpuExit>,
    reply: Option<VcpuAction>,
}

impl VcpuHandler for Device {
    fn exchange(&mut self, exit: VcpuExit) -> Result<VcpuAction, String> {
        assert!(self.exit.replace(exit).is_none());
        self.reply.ok_or_else(String::new)
    }

    fn finished(&mut self, _: VcpuOutcome) {
        unreachable!()
    }
}

/// Check the width guard for every length and the exchange for up to nine bytes.
#[kani::proof]
#[kani::unwind(11)]
fn mmio_exchanges_only_the_requested_bytes_with_the_matching_reply() {
    let len = kani::any();
    let valid = matches!(len, 1 | 2 | 4 | 8);
    assert!(mmio_width(len).ok() == valid.then_some(len as u8));
    let input: [u8; 9] = kani::any();
    if len > input.len() {
        return;
    }
    let mut data = input;
    let address = kani::any();
    let reply = kani::any();
    let mut device = Device { exit: None, reply };
    let read = kani::any();
    let result = if read {
        read_mmio(&mut device, address, &mut data[..len])
    } else {
        write_mmio(&mut device, address, &data[..len])
    };
    if !valid {
        assert!(matches!(result, Err(KvmError::UnsupportedExitSize)));
        assert!(device.exit.is_none() && data == input);
        kani::cover!(len == 9);
        return;
    }

    let width = len as u8;
    if read {
        assert!(device.exit == Some(VcpuExit::MmioRead(MmioRead { address, width })));
        assert!(result.is_ok() == matches!(reply, Some(VcpuAction::MmioRead(_))));
        if let Some(VcpuAction::MmioRead(value)) = reply {
            for i in 0..len {
                assert!(data[i] == (value >> (8 * i)) as u8);
            }
            assert!(data[len..] == input[len..]);
        } else {
            assert!(data == input);
        }
    } else {
        let word = u64::from_le_bytes(input[..8].try_into().unwrap());
        let value = word & (u64::MAX >> (64 - 8 * len));
        let write = MmioWrite {
            address,
            width,
            value,
        };
        assert!(device.exit == Some(VcpuExit::MmioWrite(write)));
        assert!(result.is_ok() == (reply == Some(VcpuAction::Reenter)));
    }
    if reply.is_none() {
        assert!(matches!(result, Err(KvmError::Handler(_))));
    } else if result.is_err() {
        assert!(matches!(result, Err(KvmError::UnexpectedAction(_))));
    }
    kani::cover!(read && result.is_ok());
    kani::cover!(!read && result.is_ok());
    kani::cover!(result.is_err() && reply.is_some());
}
