use super::{Opcode, Request, transfer, wire, write_transfer};

/// Every READ and WRITE size the guest sends stays within the 256 KiB that INIT advertises, so
/// no transfer exceeds the host call budget. A READ size is accepted exactly up to 256 KiB. A
/// WRITE is accepted exactly when its size is at most 256 KiB and equals the payload it
/// carries; anything else is EINVAL. Sizes and payload lengths are checked for every value.
#[kani::proof]
#[kani::unwind(2)]
fn transfers_stay_within_the_advertised_limits() {
    let size: u32 = kani::any();
    let mut body = [0_u8; 48];
    body[16..20].copy_from_slice(&size.to_le_bytes());
    let length = kani::any_where(|length: &usize| *length <= body.len());
    let payload_len: usize = kani::any();
    let request = Request {
        opcode: Some(Opcode::Read),
        unique: 0,
        node: 0,
        body: &body[..length],
        payload_len,
    };
    let limit = 256 * 1024;
    let expected_read = if length >= 40 && size <= limit {
        Ok(size)
    } else {
        Err(wire::EINVAL)
    };
    assert!(transfer(&request).map(|read| read.size) == expected_read);
    let expected_write = if length == 40 && size <= limit && payload_len == size as usize {
        Ok(size)
    } else {
        Err(wire::EINVAL)
    };
    assert!(write_transfer(&request).map(|write| write.size) == expected_write);
    kani::cover!(expected_write == Ok(limit), "a full-size write is accepted");
    kani::cover!(
        length == 40 && size > limit && payload_len == size as usize,
        "an oversized write that carries its payload is refused"
    );
}
