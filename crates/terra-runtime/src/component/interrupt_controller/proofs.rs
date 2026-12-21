//! What the host injects from the interrupt controller's answers: only interrupts inside this VM's
//! vCPU and line grants.
use super::{IOAPIC_PINS, X86Interrupt, controller, inject_irq_level, inject_x86_interrupts};
use std::cell::{Cell, RefCell};

fn any_interrupt() -> X86Interrupt {
    X86Interrupt {
        vector: kani::any(),
        destination: kani::any(),
        level_triggered: kani::any(),
    }
}

/// A non-reserved vector for one of the VM's own vCPUs or the broadcast destination.
fn is_granted(interrupt: &X86Interrupt, vcpus: u8) -> bool {
    interrupt.vector >= 32 && (interrupt.destination == u8::MAX || interrupt.destination < vcpus)
}

/// An IOAPIC access, EOI or line change injects the controller's interrupts only when every one
/// of them is granted: a vector of 32 or above, for a vCPU the VM has or the broadcast
/// destination. A batch holding any other interrupt injects nothing and fails. A granted batch is
/// injected whole and in order, up to the first injection that fails, whose error is returned.
/// Batches of up to three interrupts; the pin cap has its own harnesses.
#[kani::proof]
#[kani::unwind(5)]
fn x86_interrupts_are_injected_only_when_the_whole_batch_is_granted() {
    let all = [any_interrupt(), any_interrupt(), any_interrupt()];
    let count = kani::any_where(|count: &usize| *count <= all.len());
    let batch = &all[..count];
    let vcpus: u8 = kani::any();
    // The injection, counted from one, that fails; any other value lets every injection succeed.
    let failing: usize = kani::any();
    let injected = RefCell::new(Vec::new());
    let result = inject_x86_interrupts(batch.to_vec(), vcpus, |interrupt| {
        let mut injected = injected.borrow_mut();
        injected.push(interrupt);
        if injected.len() == failing {
            wasmtime::bail!("injection failed");
        }
        Ok(())
    });
    let injected = injected.into_inner();
    let is_batch_granted = batch.iter().all(|interrupt| is_granted(interrupt, vcpus));
    let fails = (1..=count).contains(&failing);
    if is_batch_granted {
        assert!(injected.len() == if fails { failing } else { count });
        for (injected, granted) in injected.iter().zip(batch) {
            assert!(injected == granted);
        }
        assert!(result.is_ok() == !fails);
    } else {
        assert!(injected.is_empty() && result.is_err());
    }
    kani::cover!(result.is_ok() && count == all.len(), "a full batch");
    kani::cover!(
        is_batch_granted && fails && failing < count,
        "a failed injection stops the batch"
    );
    kani::cover!(
        batch.iter().any(|interrupt| interrupt.vector < 32),
        "a reserved vector"
    );
    kani::cover!(
        batch
            .iter()
            .any(|interrupt| interrupt.vector >= 32 && !is_granted(interrupt, vcpus)),
        "a destination outside the vCPU grant"
    );
    kani::cover!(
        result.is_ok()
            && batch
                .iter()
                .any(|interrupt| interrupt.destination == u8::MAX),
        "a broadcast"
    );
}

/// A batch of one interrupt more than the IOAPIC has pins injects nothing, whatever it holds.
#[kani::proof]
#[kani::unwind(27)]
fn x86_interrupt_batches_beyond_the_ioapic_pins_inject_nothing() {
    let batch = (0..=IOAPIC_PINS).map(|_| any_interrupt()).collect();
    let result = inject_x86_interrupts(batch, kani::any(), |_| {
        panic!("a batch beyond the pins reached injection")
    });
    assert!(result.is_err());
    kani::cover!(true);
}

/// The pin cap is inclusive: one granted interrupt per IOAPIC pin is injected in full.
#[kani::proof]
#[kani::unwind(27)]
fn x86_interrupt_batches_of_one_per_ioapic_pin_are_injected() {
    let granted = X86Interrupt {
        vector: 32,
        destination: u8::MAX,
        level_triggered: false,
    };
    let injected = Cell::new(0);
    let result = inject_x86_interrupts(vec![granted; IOAPIC_PINS], 1, |interrupt| {
        assert!(interrupt == granted);
        injected.set(injected.get() + 1);
        Ok(())
    });
    assert!(result.is_ok() && injected.get() == IOAPIC_PINS);
    kani::cover!(true);
}

/// A device's line change reaches the VM only on the GSI its slot was granted: the controller's
/// level change is injected once and unchanged exactly when the slot has a route and the change
/// names that route's GSI, and its injection's error is returned; any other change injects
/// nothing and fails, and no change injects nothing. Up to three granted routes.
#[kani::proof]
#[kani::unwind(5)]
fn irq_levels_reach_the_vm_only_on_the_gsi_granted_to_their_slot() {
    let all: [u32; 3] = kani::any();
    let route_count = kani::any_where(|count: &usize| *count <= all.len());
    let routes = &all[..route_count];
    let slot: u8 = kani::any();
    let change = kani::any::<bool>().then(|| controller::IrqLevel {
        gsi: kani::any(),
        asserted: kani::any(),
    });
    let fails: bool = kani::any();
    let injected = Cell::new(None);
    let result = inject_irq_level(slot, change, routes, |gsi, asserted| {
        assert!(injected.replace(Some((gsi, asserted))).is_none());
        if fails {
            wasmtime::bail!("injection failed");
        }
        Ok(())
    });
    let has_route = usize::from(slot) < route_count;
    let granted = change.filter(|change| has_route && all[usize::from(slot)] == change.gsi);
    assert!(injected.get() == granted.map(|change| (change.gsi, change.asserted)));
    assert!(result.is_ok() == (change.is_none() || granted.is_some() && !fails));
    kani::cover!(granted.is_some() && !fails, "a granted change is injected");
    kani::cover!(
        change.is_some() && has_route && granted.is_none(),
        "another line's GSI"
    );
    kani::cover!(change.is_some() && !has_route, "a slot without a route");
    kani::cover!(change.is_none(), "no change");
}
