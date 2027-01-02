use super::{IoApic, PINS};

#[kani::proof]
#[kani::unwind(26)]
fn access_reads_and_updates_only_the_addressed_register() {
    let (register, redirection) = kani::any();
    let mut ioapic = IoApic {
        register,
        redirection,
    };
    let (offset, width, write, value) = kani::any();
    let result = ioapic.access(offset, width, write, value);

    let selected = usize::from(register).checked_sub(0x10);
    let expected = match (offset, width, write) {
        (0, 4, false) => u32::from(register),
        (0x10, 4, false) if register == 1 => ((PINS as u32 - 1) << 16) | 0x11,
        (0x10, 4, false) => selected
            .and_then(|i| redirection.get(i / 2).map(|pair| pair[i % 2]))
            .unwrap_or(0),
        _ => 0,
    };
    assert!(result == expected);

    let select = write && width == 4 && offset == 0;
    assert!(ioapic.register == if select { value as u8 } else { register });
    let pin = kani::any_where(|pin: &usize| *pin < PINS);
    let half = usize::from(kani::any::<bool>());
    let addressed = offset == 0x10 && width == 4 && selected == Some(2 * pin + half);
    let before = redirection[pin][half];
    let expected_word = if write && addressed { value } else { before };
    assert!(ioapic.redirection[pin][half] == expected_word);
    kani::cover!(select && ioapic.register != register);
    kani::cover!(write && addressed && value != before);
    kani::cover!(!write && addressed && result != 0);
}

#[kani::proof]
#[kani::unwind(2)]
fn reset_masks_every_pin() {
    let ioapic = IoApic::new();
    let pin = kani::any_where(|pin: &usize| *pin < PINS);
    let [low, high] = ioapic.redirection[pin];
    assert!(ioapic.register == 0 && low == 1 << 16 && high == 0);
    kani::cover!(pin == PINS - 1);
}

#[kani::proof]
#[kani::unwind(26)]
fn pulse_routes_exactly_the_unmasked_pins() {
    let ioapic = IoApic {
        register: kani::any(),
        redirection: kani::any(),
    };
    let pin = kani::any();
    let interrupt = ioapic.pulse(pin);
    let i = usize::from(pin);
    let enabled = i < PINS && ioapic.redirection[i][0] & (1 << 16) == 0;
    assert!(interrupt.is_some() == enabled);
    if let Some(irq) = interrupt {
        let [low, high] = ioapic.redirection[i];
        assert!(irq.vector == low as u8 && irq.destination == (high >> 24) as u8);
    }
    kani::cover!(interrupt.is_some());
}
