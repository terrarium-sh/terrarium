use super::{STATUS_IOERR, STATUS_UNSUPP, parse_discard_range};
use terra_limits::MAX_GUEST_DISCARD_BYTES;

/// Across lengths 0 through 17, only a single 16-byte virtio discard segment with no flags
/// and a nonempty, bounded range inside the disk yields an offset and length.
#[kani::proof]
#[kani::unwind(18)]
fn discard_decodes_exactly_one_bounded_range() {
    let packet: [u8; 17] = kani::any();
    let len = kani::any_where(|len: &usize| *len <= packet.len());
    let capacity: u64 = kani::any();
    let parsed = parse_discard_range(&packet[..len], capacity);

    let offset = u128::from(u64::from_le_bytes(packet[..8].try_into().unwrap())) * 512;
    let size = u128::from(u32::from_le_bytes(packet[8..12].try_into().unwrap())) * 512;
    let limit = u128::from(MAX_GUEST_DISCARD_BYTES);
    let expected = if len != 16 {
        Err(STATUS_IOERR)
    } else if packet[12..16] != [0; 4] {
        Err(STATUS_UNSUPP)
    } else if size == 0 || size > limit || offset + size > u128::from(capacity) {
        Err(STATUS_IOERR)
    } else {
        Ok((offset as u64, size as u64))
    };
    assert!(parsed == expected);
    kani::cover!(parsed.is_ok() && size == limit && offset + size == u128::from(capacity));
    kani::cover!(parsed == Err(STATUS_UNSUPP));
    kani::cover!(len == 16 && parsed == Err(STATUS_IOERR));
    kani::cover!(len == 17 && parsed == Err(STATUS_IOERR));
}
