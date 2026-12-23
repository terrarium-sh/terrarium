use super::codec::{create_flags, forget_batch, guest_inode, open_flags, prune_reply};
use super::{GuestBytes, SplitRingDescriptor, host, wire};

/// Every list of up to 32 node IDs encodes as the kernel's fixed 264-byte prune reply: the
/// count, zero padding, each ID little endian in order, and every unused slot zero.
#[kani::proof]
#[kani::unwind(35)]
fn prune_replies_hold_exactly_their_ids() {
    let ids: [u64; wire::MAX_PRUNE_NODES] = kani::any();
    let length = kani::any_where(|length: &usize| *length <= wire::MAX_PRUNE_NODES);
    let reply = prune_reply(&ids[..length]);
    assert!(reply.len() == 264);
    assert!(u32::from_le_bytes([reply[0], reply[1], reply[2], reply[3]]) as usize == length);
    assert!(reply[4..8].iter().all(|byte| *byte == 0));
    for slot in 0..wire::MAX_PRUNE_NODES {
        let expected = if slot < length { ids[slot] } else { 0 };
        assert!(reply[8 + 8 * slot..16 + 8 * slot] == expected.to_le_bytes());
    }
    kani::cover!(length == 0, "an empty list encodes");
    kani::cover!(length == wire::MAX_PRUNE_NODES, "a full list encodes");
}

/// No identity gets directory entry inode 0, which the guest's readdir would hide.
#[kani::proof]
#[kani::unwind(2)]
fn directory_entry_inodes_are_never_zero() {
    let identity = host::Identity {
        volume: kani::any(),
        high: kani::any(),
        low: kani::any(),
    };
    let inode = guest_inode(&identity);
    assert!(inode != 0);
    kani::cover!(
        identity.low == 0 && identity.high == 0 && identity.volume == 0,
        "the all-zero identity is remapped"
    );
}

/// Every flag word maps exactly onto host access, both when opening and when creating. The
/// access-mode bits alone pick the access, so a read-only open never asks the host for write
/// access. Truncation follows O_TRUNC, and exclusive creation follows O_EXCL. Any other bit,
/// such as O_PATH, O_TMPFILE or O_DIRECTORY, and access mode 3 are refused with EINVAL. The
/// flag values are the Linux UAPI's, written out to pin the guest kernel's ABI.
#[kani::proof]
#[kani::unwind(2)]
fn flags_map_exactly_onto_host_access() {
    let flags: u32 = kani::any();
    let access = match flags & 0o3 {
        0 => Some(host::Access::Read),
        1 => Some(host::Access::Write),
        2 => Some(host::Access::ReadWrite),
        _ => None,
    };
    let opens_with = 0o3 | 0o1000 | 0o2000 | 0o4000 | 0o100_000 | 0o400_000 | 0o2_000_000 | 0x20;
    let creates_with = opens_with | 0o100 | 0o200;
    let truncate = flags & 0o1000 != 0;
    let disposition = if flags & 0o200 == 0 {
        host::Disposition::Create
    } else {
        host::Disposition::Exclusive
    };
    let expected_open = match access {
        Some(access) if flags & !opens_with == 0 => Ok((access, truncate)),
        _ => Err(wire::EINVAL),
    };
    let expected_create = match access {
        Some(access) if flags & !creates_with == 0 => Ok((access, disposition, truncate)),
        _ => Err(wire::EINVAL),
    };
    assert!(open_flags(flags) == expected_open);
    assert!(create_flags(flags) == expected_create);
    kani::cover!(
        matches!(expected_open, Ok((host::Access::Read, false))),
        "a read-only open is accepted"
    );
    kani::cover!(flags == 0o10_000_000, "a bare O_PATH open is refused");
    kani::cover!(
        matches!(expected_create, Ok((_, host::Disposition::Exclusive, _))),
        "an exclusive create is accepted"
    );
}

/// Every `FORGET_MULTI` body of up to 56 bytes (three pairs) is accepted exactly when its
/// declared count matches the pairs it holds, and then yields exactly those pairs in order;
/// anything else is EINVAL.
#[kani::proof]
#[kani::unwind(10)]
fn forget_batches_yield_exactly_their_declared_pairs() {
    let bytes: [u8; 56] = kani::any();
    let length = kani::any_where(|length: &usize| *length <= bytes.len());
    let le64 = |at: usize| u64::from_le_bytes(core::array::from_fn(|index| bytes[at + index]));
    let declared = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let pairs = length.saturating_sub(8) / 16;
    let holds = length >= 8 && (length - 8) % 16 == 0 && declared as usize == pairs;
    match forget_batch(&bytes[..length]) {
        Ok(batch) => {
            assert!(holds);
            let mut yielded = 0;
            for (index, (id, count)) in batch.enumerate() {
                assert!(id == le64(8 + 16 * index) && count == le64(16 + 16 * index));
                yielded += 1;
            }
            assert!(yielded == pairs);
        }
        Err(error) => assert!(error == wire::EINVAL && !holds),
    }
    kani::cover!(holds && pairs == 3, "three pairs are accepted");
    kani::cover!(length == 56 && !holds, "a miscounted batch is refused");
}

/// Any part of any chain of up to three descriptors of any address and length is split in order
/// into ranges that each start where the previous one ended, stay inside their descriptor, and
/// together hold as much as the chain can of the wanted length. A payload goes nowhere else.
#[kani::proof]
#[kani::unwind(5)]
fn replies_fill_their_descriptors_in_order() {
    let descriptors: [SplitRingDescriptor; 3] = core::array::from_fn(|_| SplitRingDescriptor {
        addr: kani::any(),
        len: kani::any(),
        flags: 0,
        next: 0,
    });
    let used = kani::any_where(|used: &usize| *used <= descriptors.len());
    let output = GuestBytes::new(&descriptors[..used]);
    let start: u64 = kani::any();
    let length: u64 = kani::any();
    let ranges = output.split_at(start).1.split_at(length).0.ranges();
    let mut skip = start.min(output.len());
    let mut index = 0;
    let mut held = 0;
    for range in &ranges {
        while skip >= u64::from(descriptors[index].len) {
            skip -= u64::from(descriptors[index].len);
            index += 1;
        }
        let descriptor = descriptors[index];
        let available = u64::from(descriptor.len) - skip;
        assert!(index < used && range.offset == descriptor.addr.saturating_add(skip));
        assert!(range.len != 0 && range.len <= available);
        assert!(held + range.len == length || range.len == available);
        held += range.len;
        skip = 0;
        index += 1;
    }
    assert!(held == length.min(output.len().saturating_sub(start)));
    kani::cover!(
        ranges.len() == 3 && held == length,
        "a reply spans descriptors"
    );
    kani::cover!(
        start > u64::from(descriptors[0].len) && held == length && length > 0,
        "a payload starts past the first descriptor"
    );
    kani::cover!(held < length, "a chain that is too short is used up");
}
