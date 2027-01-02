use super::*;

#[kani::proof]
#[kani::unwind(2)]
fn pending_entries_wrap_and_resynchronize_overruns() {
    let (start, available, size) = kani::any();
    let mut next = start;
    let count = resync_pending_queue_entries(&mut next, available, size);
    let distance = (u32::from(available) + 65_536 - u32::from(start)) % 65_536;
    if size != 0 && distance <= u32::from(size) {
        assert!(u32::from(count) == distance && next == start);
    } else {
        assert!(count == 0 && next == available);
    }
    kani::cover!(available < start && count > 0);
    kani::cover!(count == size && size > 0);
    kani::cover!(distance == u32::from(size) + 1 && next == available);
}

#[kani::proof]
#[kani::unwind(5)]
fn status_writes_follow_the_sequence_and_reset_device_state() {
    use WriteOutcome::{None, Reset};

    let current = kani::any_where(|v: &u8| matches!(v & 0x7f, 0 | 1 | 3 | 11 | 15));
    let written: u8 = kani::any();
    let width = if kani::any() { 1 } else { 4 };
    let mut device = MmioTransport::new(0x10_000, 2, kani::any(), vec![1, 2, 3, 4]);
    let features = device.host_features & u64::from(kani::any::<u32>());
    let size: u16 = kani::any();
    device.status = current;
    device.guest_features = features;
    device.queues[0].num = size;

    let fail = written & 0xc0 == 0x80;
    let (result, next) = match (current, written) {
        (_, 0) => (Ok(Reset), 0),
        (0, 1) | (1, 3) | (3, 11) | (11, 15) => (Ok(None), written),
        (0..=15, _) if fail => (Ok(Reset), current | 0x80),
        _ if current == written && fail => (Ok(Reset), current),
        _ if current == written => (Ok(None), current),
        _ => (Err(DeviceError::BadLen), current),
    };
    let outcome = device.write(0x70, width, u64::from(written));
    assert!(outcome == result);
    assert!(device.read(0x70, width) == Ok(u64::from(next)));
    assert!(device.read(0xfc, 4) == Ok(0));
    assert!(device.read(0x100, 4) == Ok(0x0403_0201));
    let reset = outcome == Ok(Reset);
    assert!(device.read(QUEUE_NUM, 4) == Ok(if reset { 0 } else { u64::from(size) }));
    assert!(device.read(GUEST_FEATURES, 4) == Ok(if reset { 0 } else { features }));
    kani::cover!(outcome == Ok(None) && current == 11 && next == 15);
    kani::cover!(reset && next == status::FAILED);
    kani::cover!(reset && current == status::FAILED && written == 0);
}

#[kani::proof]
#[kani::unwind(2)]
fn queue_size_writes_accept_only_supported_sizes_on_unarmed_queues() {
    let mut device = MmioTransport::new(4096, 2, 0, vec![]);
    let size: u32 = kani::any();
    let previous: u16 = kani::any();
    let ready = kani::any();
    device.queues[0].num = previous;
    device.queues[0].ready = ready;

    let result = device.write(QUEUE_NUM, 4, u64::from(size));
    let valid = !ready && size.count_ones() == 1 && size <= 256;
    let expected = if valid {
        assert!(result == Ok(WriteOutcome::None));
        size
    } else {
        assert!(result == Err(DeviceError::BadQueue));
        u32::from(previous)
    };
    assert!(device.read(QUEUE_NUM, 4) == Ok(u64::from(expected)));
    assert!(device.read(QUEUE_READY, 4) == Ok(u64::from(ready)));
    kani::cover!(result.is_ok() && size == 256);
    kani::cover!(result.is_err() && ready && size == 256);
}

#[kani::proof]
#[kani::unwind(8)]
fn only_aligned_rings_in_ram_can_be_armed_and_their_addresses_stay_fixed() {
    let (ram, desc, avail, used, num) = kani::any();
    let mut device = MmioTransport::new(ram, 2, 0, vec![]);
    device.queues[0] = QueueRegs {
        desc,
        avail,
        used,
        num,
        ready: false,
    };
    let fits = |base: u64, align: u64, len: u128| {
        base != 0 && base % align == 0 && u128::from(base) + len <= u128::from(ram)
    };
    let n = u128::from(num);
    let valid =
        num > 0 && fits(desc, 16, 16 * n) && fits(avail, 2, 4 + 2 * n) && fits(used, 4, 4 + 8 * n);
    let result = device.arm_queue();
    assert!(result == valid.then_some(()).ok_or(DeviceError::BadQueue));
    assert!(device.queue_addrs_for(0) == valid.then_some((desc, avail, used, num)));
    if valid {
        for offset in [0x38, 0x80, 0x84, 0x90, 0x94, 0xa0, 0xa4] {
            assert!(device.write(offset, 4, kani::any()) == Err(DeviceError::BadQueue));
            assert!(device.queue_addrs_for(0) == Some((desc, avail, used, num)));
        }
        kani::cover!(num == 128 && desc + 16 * u64::from(num) == ram);
    }
}

#[kani::proof]
#[kani::unwind(2)]
fn feature_negotiation_preserves_state_on_rejection() {
    let selector = if kani::any() {
        HOST_FEATURES_SEL
    } else {
        GUEST_FEATURES_SEL
    };
    let old_bank = u32::from(kani::any::<bool>());
    let requested: u32 = kani::any();
    let word = u64::from(kani::any::<u32>());
    let host: u64 = kani::any();
    let guest = kani::any::<u64>() & host;
    let mut device = MmioTransport::new(4096, 2, host, vec![]);
    device.guest_features = guest;
    device.feature_sel = old_bank;

    let selection = device.write(selector, 4, u64::from(requested));
    let bank = if requested <= 1 {
        assert!(selection == Ok(WriteOutcome::None));
        requested
    } else {
        assert!(selection == Err(DeviceError::BadLen));
        old_bank
    };
    let shift = bank * 32;
    let mask = u64::from(u32::MAX);
    let offered = (host >> shift) & mask;
    assert!(device.read(HOST_FEATURES, 4) == Ok(offered));
    assert!(device.read(GUEST_FEATURES, 4) == Ok((guest >> shift) & mask));

    let result = device.write(GUEST_FEATURES, 4, word);
    let expected = if word & !offered == 0 {
        assert!(result == Ok(WriteOutcome::None));
        (guest & !(mask << shift)) | (word << shift)
    } else {
        assert!(result == Err(DeviceError::BadLen));
        guest
    };
    assert!(device.guest_features == expected);
    assert!(device.read(GUEST_FEATURES, 4) == Ok((expected >> shift) & mask));
    kani::cover!(selection.is_ok() && bank != old_bank);
    kani::cover!(selection.is_err() && requested == 2);
    kani::cover!(result.is_ok() && expected != guest);
    kani::cover!(result.is_err() && guest != 0);
}
