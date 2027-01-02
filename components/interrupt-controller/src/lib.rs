//! Emulates the x86 IOAPIC without host authority.

#[allow(unsafe_code, clippy::same_length_and_capacity)]
mod bindings {
    wit_bindgen::generate!({ world: "interrupt-controller", path: "wit", generate_all, additional_derives: [PartialEq, Eq] });
}

use bindings::exports::terra::interrupt_controller::controller::{Guest, X86Interrupt};
use std::sync::{Mutex, MutexGuard, PoisonError};

const PINS: usize = terra_limits::X86_IOAPIC_PINS as usize;
const REGISTER_SELECT: u8 = 0;
const WINDOW: u8 = 0x10;
const VERSION_REGISTER: u8 = 1;
const VERSION: u32 = ((terra_limits::X86_IOAPIC_PINS - 1) << 16) | 0x11;
const REDIRECTION_BASE: u8 = 0x10;
const MASKED: u32 = 1 << 16;

struct IoApic {
    register: u8,
    /// Low and high register halves of each redirection entry.
    redirection: [[u32; 2]; PINS],
}

impl IoApic {
    const fn new() -> Self {
        Self {
            register: 0,
            redirection: [[MASKED, 0]; PINS],
        }
    }

    fn access(&mut self, offset: u8, width: u8, write: bool, value: u32) -> u32 {
        match (offset, width, write) {
            (REGISTER_SELECT, 4, false) => return u32::from(self.register),
            (REGISTER_SELECT, 4, true) => self.register = value.to_le_bytes()[0],
            (WINDOW, 4, false) => return self.read_register(),
            (WINDOW, 4, true) => {
                if let Some((pin, half)) = self.redirection_half() {
                    self.redirection[pin][half] = value;
                }
            }
            _ => {}
        }
        0
    }

    fn redirection_half(&self) -> Option<(usize, usize)> {
        let index = usize::from(self.register.checked_sub(REDIRECTION_BASE)?);
        (index / 2 < PINS).then_some((index / 2, index % 2))
    }

    fn read_register(&self) -> u32 {
        if self.register == VERSION_REGISTER {
            return VERSION;
        }
        self.redirection_half()
            .map_or(0, |(pin, half)| self.redirection[pin][half])
    }

    fn pulse(&self, pin: u8) -> Option<X86Interrupt> {
        let [low, high] = *self.redirection.get(usize::from(pin))?;
        (low & MASKED == 0).then_some(X86Interrupt {
            vector: low.to_le_bytes()[0],
            destination: high.to_le_bytes()[3],
        })
    }
}

static IOAPIC: Mutex<IoApic> = Mutex::new(IoApic::new());

fn ioapic() -> MutexGuard<'static, IoApic> {
    IOAPIC.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Component;

#[allow(unsafe_code)]
mod component_exports {
    use super::{Component, bindings};
    bindings::export!(Component with_types_in bindings);
}

impl Guest for Component {
    fn pulse(pin: u8) -> Option<X86Interrupt> {
        ioapic().pulse(pin)
    }

    fn access(offset: u8, width: u8, write: bool, value: u32) -> u32 {
        ioapic().access(offset, width, write, value)
    }
}

#[cfg(kani)]
mod proofs;
