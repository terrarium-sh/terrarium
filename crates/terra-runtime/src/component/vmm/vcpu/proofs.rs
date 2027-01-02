use super::{Completion, Exit, accepts_completion, native_action, native_exit, platform, vm};
use vm::{VcpuAction, VcpuExit};

#[kani::proof]
#[kani::unwind(2)]
fn native_exits_preserve_every_payload() {
    assert!(native_exit(VcpuExit::Halt) == Some(Exit::Halt));
    assert!(native_exit(VcpuExit::Shutdown) == Some(Exit::Shutdown));
    assert!(native_exit(VcpuExit::Interrupted) == Some(Exit::Interrupted));
    assert!(native_exit(VcpuExit::Stopped) == Some(Exit::Stopped));

    let (port, length) = kani::any();
    let read = native_exit(VcpuExit::PioRead(vm::PioRead { port, length }));
    let write = native_exit(VcpuExit::PioWrite(vm::PioWrite { port, length }));
    assert!(read == Some(Exit::PioRead(platform::PioRead { port, length })));
    assert!(write == Some(Exit::PioWrite(platform::PioWrite { port, length })));
    kani::cover!(read.is_some() && write.is_some() && port == u16::MAX);

    let (address, width, value) = kani::any();
    let load = vm::MmioRead { address, width };
    let store = vm::MmioWrite {
        address,
        width,
        value,
    };
    let (offset, write, value) = kani::any();
    let access = vm::IoApicAccess {
        offset,
        width,
        write,
        value,
    };
    assert!(native_exit(VcpuExit::MmioRead(load)).is_none());
    assert!(native_exit(VcpuExit::MmioWrite(store)).is_none());
    assert!(native_exit(VcpuExit::IoApicAccess(access)).is_none());
}

#[kani::proof]
#[kani::unwind(8)]
fn rendezvous_accepts_and_translates_only_matching_completions() {
    use Completion::{PioZero, Reenter, Start};

    let completions = [Start, Reenter, PioZero];
    let actions = completions.map(native_action);
    assert!(actions == [VcpuAction::Start, VcpuAction::Reenter, VcpuAction::PioZero]);

    let (port, length) = kani::any();
    let read = Exit::PioRead(platform::PioRead { port, length });
    let write = Exit::PioWrite(platform::PioWrite { port, length });
    for (exit, expected) in [
        (Exit::Halt, Some(Reenter)),
        (Exit::Interrupted, Some(Reenter)),
        (write, Some(Reenter)),
        (read, Some(PioZero)),
        (Exit::Shutdown, None),
        (Exit::Stopped, None),
    ] {
        for completion in completions {
            assert!(accepts_completion(&exit, completion) == (Some(completion) == expected));
        }
    }
    kani::cover!(accepts_completion(&read, PioZero));
}
