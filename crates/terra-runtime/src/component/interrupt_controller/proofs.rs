//! What the host injects from the IOAPIC component's answers: only interrupts inside this VM's vCPU
//! grant.
use super::{X86Interrupt, inject_x86_interrupt};
use std::cell::Cell;

/// A pulse injects the component's interrupt, once and unchanged, exactly when its vector is not
/// reserved and its destination is one of the VM's own vCPUs or the broadcast; any other interrupt
/// injects nothing and fails. A failed injection's error is returned.
#[kani::proof]
#[kani::unwind(2)]
fn an_x86_interrupt_is_injected_only_within_the_vcpu_grant() {
    let interrupt = X86Interrupt {
        vector: kani::any(),
        destination: kani::any(),
    };
    let vcpus: u8 = kani::any();
    let fails: bool = kani::any();
    let injected = Cell::new(None);
    let result = inject_x86_interrupt(interrupt, vcpus, |interrupt| {
        assert!(injected.replace(Some(interrupt)).is_none());
        if fails {
            wasmtime::bail!("injection failed");
        }
        Ok(())
    });
    let is_broadcast = interrupt.destination == u8::MAX;
    let is_granted = interrupt.vector >= 32 && (is_broadcast || interrupt.destination < vcpus);
    assert!(injected.get() == is_granted.then_some(interrupt));
    assert!(result.is_ok() == (is_granted && !fails));
    kani::cover!(result.is_ok() && !is_broadcast, "a vCPU's interrupt");
    kani::cover!(result.is_ok() && is_broadcast, "a broadcast");
    kani::cover!(is_granted && fails, "a failed injection");
    kani::cover!(interrupt.vector < 32, "a reserved vector");
    kani::cover!(
        interrupt.vector >= 32 && !is_granted,
        "a destination outside the vCPU grant"
    );
}
