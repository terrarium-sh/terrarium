use super::{Request, read_size, wire, write_size};

/// Every READ and WRITE size the guest sends stays within the 64 KiB that INIT advertises, so
/// no transfer exceeds the host call budget. A READ size is accepted exactly up to 64 KiB. A
/// WRITE is accepted exactly when its size is at most 64 KiB and equals the payload it
/// carries; anything else is EINVAL. Sizes are checked for every u32, and payloads up to 8
/// bytes past the limit.
#[kani::proof]
#[kani::unwind(2)]
fn transfers_stay_within_the_advertised_limits() {
    let size: u32 = kani::any();
    let mut body = vec![0_u8; 40 + 64 * 1024 + 8];
    body[16..20].copy_from_slice(&size.to_le_bytes());
    let length = kani::any_where(|length: &usize| *length <= body.len());
    let request = Request {
        opcode: wire::READ,
        unique: 0,
        node: 0,
        body: &body[..length],
    };
    let limit = 64 * 1024;
    let expected_read = if length >= 20 && size <= limit {
        Ok(size as usize)
    } else {
        Err(wire::EINVAL)
    };
    assert!(read_size(&request) == expected_read);
    let expected_write = if length >= 40 && size <= limit && length - 40 == size as usize {
        Ok(length - 40)
    } else {
        Err(wire::EINVAL)
    };
    assert!(write_size(&request) == expected_write);
    kani::cover!(
        expected_write == Ok(64 * 1024),
        "a full-size write is accepted"
    );
    kani::cover!(
        length >= 40 && size > limit && length - 40 == size as usize,
        "an oversized write that carries its payload is refused"
    );
}
