//! No interrupt is lost: whatever order devices, guest and platform act in, the guest looks at all
//! work a device finished.
use std::sync::atomic::AtomicBool;

use super::{PendingInterrupt, USED_BUFFER};

/// Devices sharing the modelled line; a box with every volume or share puts eleven on one.
const DEVICES: u32 = 11;
const DEVICE_COUNT: usize = DEVICES as usize;

/// Where the guest's handler is; it visits every device on the line in turn.
#[derive(Clone, Copy, PartialEq, kani::Arbitrary)]
enum Handler {
    Idle,
    ReadStatus(u32),
    Acknowledge(u32, u64),
    Scan(u32),
}
use Handler::{Acknowledge, Idle, ReadStatus, Scan};

/// Linux's `handle_edge_irq`: a pulse while the handler runs either stays latched in the CPU's
/// local controller, or masks the line and asks for another pass. A pulse on a masked line is lost.
struct Guest {
    is_latched: bool,
    is_masked: bool,
    must_rerun: bool,
    handler: Handler,
}

impl Guest {
    fn receive_pulse(&mut self) {
        if self.is_masked {
            return;
        }
        if self.handler != Idle && kani::any() {
            self.is_masked = true;
            self.must_rerun = true;
        } else {
            self.is_latched = true;
        }
    }

    fn finish(&mut self, device: u32) {
        self.handler = if device + 1 < DEVICES {
            ReadStatus(device + 1)
        } else if self.must_rerun {
            self.must_rerun = false;
            self.is_masked = false;
            ReadStatus(0)
        } else {
            Idle
        };
    }

    fn will_answer(&self, device: u32) -> bool {
        self.is_latched
            || self.must_rerun
            || match self.handler {
                Idle => false,
                ReadStatus(at) => at <= device,
                Acknowledge(at, status) => at < device || (at == device && status != 0),
                Scan(at) => at < device,
            }
    }
}

fn any_interrupt() -> PendingInterrupt {
    PendingInterrupt(AtomicBool::new(kani::any()))
}

struct World {
    interrupts: [PendingInterrupt; DEVICE_COUNT],
    guest: Guest,
    /// Finished work the guest has not looked at, one bit per device.
    unseen: u64,
    /// Devices that published work and have yet to raise.
    owes_raise: u64,
    /// Devices whose new raise has yet to be delivered.
    owes_pulse: u64,
}

impl World {
    fn any() -> Self {
        Self {
            interrupts: core::array::from_fn(|_| any_interrupt()),
            guest: Guest {
                is_latched: kani::any(),
                is_masked: kani::any(),
                must_rerun: kani::any(),
                handler: kani::any_where(|handler| match handler {
                    Idle => true,
                    ReadStatus(at) | Scan(at) => *at < DEVICES,
                    Acknowledge(at, status) => *at < DEVICES && *status <= USED_BUFFER,
                }),
            },
            unseen: kani::any(),
            owes_raise: kani::any(),
            owes_pulse: kani::any(),
        }
    }

    /// Every waiting interrupt has a pulse to come or is one the guest will still answer, and unseen
    /// work always has a waiting interrupt, a raise to come, or the guest about to look.
    fn is_nothing_lost(&self, slot: u32) -> bool {
        let device = 1 << slot;
        let is_raised = self.interrupts[slot as usize].is_raised();
        (!is_raised || self.owes_pulse & device != 0 || self.guest.will_answer(slot))
            && (self.unseen & device == 0
                || self.owes_raise & device != 0
                || is_raised
                || self.guest.handler == Scan(slot))
            && (!self.guest.is_masked || self.guest.must_rerun)
            && (!self.guest.must_rerun || self.guest.handler != Idle)
    }

    fn step(&mut self) {
        let slot = kani::any_where(|slot: &u32| *slot < DEVICES);
        let device = 1 << slot;
        match kani::any::<u8>() {
            0 => {
                self.unseen |= device;
                self.owes_raise |= device;
            }
            1 if self.owes_raise & device != 0 => {
                self.owes_raise &= !device;
                if self.interrupts[slot as usize].raise() {
                    self.owes_pulse |= device;
                }
            }
            2 => {
                self.interrupts[slot as usize].clear();
                self.unseen &= !device;
                self.owes_raise &= !device;
            }
            // The guest may answer between a delivery's check and its pulse, so a pulse can come at
            // any time.
            3 => {
                self.owes_pulse &= !device;
                self.guest.receive_pulse();
            }
            4 if !self.interrupts[slot as usize].is_raised() => self.owes_pulse &= !device,
            _ => self.run_guest(),
        }
    }

    fn run_guest(&mut self) {
        match self.guest.handler {
            Idle => {
                if std::mem::take(&mut self.guest.is_latched) {
                    self.guest.handler = ReadStatus(0);
                }
            }
            ReadStatus(slot) => {
                self.guest.handler = Acknowledge(slot, self.interrupts[slot as usize].status());
            }
            Acknowledge(slot, status) => {
                self.interrupts[slot as usize].acknowledge(status);
                if status == 0 {
                    self.guest.finish(slot);
                } else {
                    self.guest.handler = Scan(slot);
                }
            }
            Scan(slot) => {
                self.unseen &= !(1 << slot);
                self.guest.finish(slot);
            }
        }
    }
}

/// One step by any device, the guest or the repeat timer keeps the promise that no interrupt is
/// lost, from every state that keeps it. With the base case below it holds forever.
#[kani::proof]
#[kani::unwind(12)]
fn no_step_loses_an_interrupt() {
    let mut world = World::any();
    let slot = kani::any_where(|slot: &u32| *slot < DEVICES);
    kani::assume(world.is_nothing_lost(slot));
    let (was_latched, was_masked) = (world.guest.is_latched, world.guest.is_masked);
    let was_raised = world.interrupts[slot as usize].is_raised();
    let owed_pulse = world.owes_pulse & (1 << slot) != 0;
    world.step();
    assert!(world.is_nothing_lost(slot));
    kani::cover!(!was_latched && world.guest.is_latched, "a pulse is latched");
    kani::cover!(
        !was_masked && world.guest.is_masked,
        "a pulse masks the line"
    );
    kani::cover!(
        was_masked && owed_pulse && world.owes_pulse & (1 << slot) == 0,
        "a pulse is dropped while the line is masked"
    );
    kani::cover!(
        was_raised && !world.interrupts[slot as usize].is_raised(),
        "the guest or a reset clears the interrupt"
    );
}

/// A line starts with nothing lost, and a guest with nothing left to handle has looked at all work.
#[kani::proof]
#[kani::unwind(12)]
fn a_fresh_line_has_nothing_lost_and_an_idle_guest_has_seen_everything() {
    let slot = kani::any_where(|slot: &u32| *slot < DEVICES);
    let idle = Guest {
        is_latched: false,
        is_masked: false,
        must_rerun: false,
        handler: Idle,
    };
    let fresh = World {
        interrupts: Default::default(),
        guest: idle,
        unseen: 0,
        owes_raise: 0,
        owes_pulse: 0,
    };
    assert!(fresh.is_nothing_lost(slot));

    let world = World::any();
    kani::assume(world.is_nothing_lost(slot));
    kani::assume(world.guest.handler == Idle && !world.guest.is_latched);
    kani::assume((world.owes_raise | world.owes_pulse) & (1 << slot) == 0);
    assert!(world.unseen & (1 << slot) == 0 && !world.interrupts[slot as usize].is_raised());
    kani::cover!(true);
}

/// The guest reads exactly whether its device waits, a raise is new only when none waits, and only
/// an acknowledge of a read interrupt or a clear answers it.
#[kani::proof]
#[kani::unwind(2)]
fn the_guest_reads_and_answers_exactly_the_raised_interrupt() {
    let interrupt = any_interrupt();
    let was_raised = interrupt.is_raised();
    assert!(interrupt.status() == u64::from(was_raised));
    let status: u64 = kani::any();
    match kani::any::<u8>() {
        0 => assert!(interrupt.raise() == !was_raised && interrupt.is_raised()),
        1 => {
            interrupt.acknowledge(status);
            assert!(interrupt.is_raised() == (was_raised && status & USED_BUFFER == 0));
        }
        _ => {
            interrupt.clear();
            assert!(!interrupt.is_raised());
        }
    }
    kani::cover!(was_raised && !interrupt.is_raised(), "answered");
    kani::cover!(was_raised && interrupt.is_raised(), "still waiting");
}
