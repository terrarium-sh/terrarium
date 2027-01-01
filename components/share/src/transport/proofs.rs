use super::codec::{create_flags, guest_inode, open_flags};
use super::{GuestBytes, SplitRingDescriptor, host, wire};

/// The guest's readdir hides inode 0. Single-word identities keep their value except for
/// zero, which maps to `u64::MAX`.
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
    if identity.high == 0 && identity.volume == 0 {
        let low = identity.low;
        let expected = if low == 0 { u64::MAX } else { low };
        assert!(inode == expected);
        kani::cover!(low == 0);
        kani::cover!(low != 0);
    }
}

/// Every flag word maps exactly onto host access, both when opening and when creating. The
/// access-mode bits pick the access, so a read-only open never asks the host for write access
/// unless O_TRUNC makes it change the file. Truncation follows O_TRUNC, and exclusive creation follows O_EXCL. Any other bit,
/// such as O_PATH, O_TMPFILE or O_DIRECTORY, and access mode 3 are refused with EINVAL. The
/// flag values are the Linux UAPI's, written out to pin the guest kernel's ABI.
#[kani::proof]
#[kani::unwind(2)]
fn flags_map_exactly_onto_host_access() {
    let flags: u32 = kani::any();
    let access = match flags & 0o3 {
        0 if flags & 0o1000 != 0 => Some(host::Access::ReadWrite),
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
