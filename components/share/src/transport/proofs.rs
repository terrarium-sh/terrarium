use super::codec::{create_flags, forget_batch, guest_inode, open_flags, prune_reply};
use super::{DeviceError, SplitRingDescriptor, host, reply_ranges, wire};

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

/// Every reply of up to eight bytes, over up to three descriptors of any address and length,
/// is split in order into pieces that each go to their own descriptor's address, fit its
/// length, and together are exactly the reply. It is refused exactly when the descriptors
/// cannot hold the whole reply, so no reply byte lands outside a descriptor.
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
    let output = &descriptors[..used];
    let bytes: [u8; 8] = kani::any();
    let length = kani::any_where(|length: &usize| *length <= bytes.len());
    let payload = &bytes[..length];
    let capacity: u64 = output
        .iter()
        .map(|descriptor| u64::from(descriptor.len))
        .sum();
    match reply_ranges(output, payload) {
        Ok(ranges) => {
            assert!(capacity >= length as u64 && ranges.len() <= used);
            let mut offset = 0;
            for (index, (address, piece)) in ranges.iter().enumerate() {
                assert!(*address == output[index].addr);
                assert!(piece.len() as u64 <= u64::from(output[index].len));
                assert!(core::ptr::eq(
                    piece.as_ptr(),
                    payload.as_ptr().wrapping_add(offset)
                ));
                offset += piece.len();
            }
            assert!(offset == length);
        }
        Err(error) => {
            assert!(matches!(error, DeviceError::TooLarge) && capacity < length as u64)
        }
    }
    kani::cover!(
        used == 3 && length == 8 && capacity >= 8,
        "a reply spans descriptors"
    );
    kani::cover!(
        capacity < length as u64,
        "a reply that does not fit is refused"
    );
}
