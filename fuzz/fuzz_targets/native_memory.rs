#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use terra_runtime::component::context::{DeviceContext, GuestRange, MemoryHost};
use terra_runtime::component::vmm::{BootEntry, PreparedMachine, VirtualMachine};
use terra_runtime::machine::{Architecture, MachineConfig};
use terra_runtime::memory::GuestRam;

#[derive(Arbitrary, Debug)]
struct Input {
    offset: u64,
    length: u64,
    bytes: Vec<u8>,
}

struct Machine(GuestRam);

impl VirtualMachine for Machine {
    fn memory(&self) -> wasmtime::Result<GuestRam> {
        Ok(self.0.clone())
    }
}

fn range(offset: u64, len: u64) -> GuestRange {
    GuestRange { offset, len }
}

fuzz_target!(|input: Input| {
    let Some(mut host) = DeviceContext::new(4096) else {
        return;
    };
    let all = [range(0, 4096)];
    let Ok(before) = host.read(all.to_vec()) else {
        return;
    };
    let target = [range(input.offset, input.bytes.len() as u64)];
    if host.write(target.to_vec(), input.bytes.clone()).is_err() {
        assert_eq!(host.read(all.to_vec()), Ok(before));
    } else {
        assert_eq!(host.read(target.to_vec()), Ok(input.bytes));
    }
    if let Ok(bytes) = host.read(vec![range(input.offset, input.length)]) {
        assert_eq!(bytes.len() as u64, input.length);
        assert!(
            input
                .offset
                .checked_add(input.length)
                .is_some_and(|end| end <= 4096)
        );
    }
    let Some(ram) = GuestRam::new(4096) else {
        return;
    };
    let Ok(config) = MachineConfig::new(Architecture::Arm, 4096, 1, Vec::new()) else {
        return;
    };
    let mut prepared = PreparedMachine::new(config, Machine(ram));
    let entry = BootEntry {
        entry: input.offset,
        boot_argument: input.length,
    };
    if prepared.accept_boot(entry).is_ok() {
        assert!(input.offset < 4096 && input.offset.is_multiple_of(4));
        assert_eq!(input.length, 0);
        assert!(prepared.accept_boot(entry).is_err());
    }
});
