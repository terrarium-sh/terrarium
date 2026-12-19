use super::{EINVAL, INIT_PRUNE, init, request};

fn le16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn le32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn le64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(core::array::from_fn(|index| bytes[at + index]))
}

/// Every guest message of up to 48 bytes is accepted exactly when it holds the 40-byte FUSE
/// header and its length field covers that header without passing the bytes received. An
/// accepted request's opcode, unique and node are its header's, and its body is exactly the
/// bytes after the header up to that length; anything else is EINVAL.
#[kani::proof]
#[kani::unwind(9)]
fn requests_are_framed_exactly_by_their_length() {
    let bytes: [u8; 48] = kani::any();
    let received = kani::any_where(|received: &usize| *received <= bytes.len());
    let declared = le32(&bytes, 0) as usize;
    let is_framed = received >= 40 && (40..=received).contains(&declared);
    match request(&bytes[..received]) {
        Ok(request) => {
            assert!(is_framed);
            assert!(request.opcode == le32(&bytes, 4));
            assert!(request.unique == le64(&bytes, 8) && request.node == le64(&bytes, 16));
            assert!(request.body.len() == declared - 40);
            assert!(core::ptr::eq(request.body.as_ptr(), bytes[40..].as_ptr()));
        }
        Err(error) => assert!(error == EINVAL && !is_framed),
    }
    kani::cover!(
        is_framed && declared < received,
        "bytes past the length are left out"
    );
    kani::cover!(
        received == 48 && !is_framed,
        "a whole header with a bad length is refused"
    );
}

/// Every INIT body of up to 20 bytes is accepted exactly when it holds the flags word and
/// major version 7. The reply then offers minor version min(requested, 40); of the requested
/// flags only INIT_EXT, BIG_WRITES and MAX_PAGES; pruning only when INIT_EXT and the prune
/// flag were both requested; 64 KiB writes and readahead, 16-page reads, 64 background
/// requests, a congestion threshold of 48 and 1 ns time granularity; and nothing in any other
/// field. Anything else is EINVAL. Flag values are FUSE's, written out to pin the kernel ABI.
#[kani::proof]
#[kani::unwind(30)]
fn init_offers_only_requested_and_supported_features() {
    let bytes: [u8; 20] = kani::any();
    let received = kani::any_where(|received: &usize| *received <= bytes.len());
    let flags = le32(&bytes, 12);
    let is_valid = received >= 16 && le32(&bytes, 0) == 7;
    match init(&bytes[..received]) {
        Ok(reply) => {
            assert!(is_valid && reply.len() == 64);
            assert!(le32(&reply, 0) == 7 && le32(&reply, 4) == le32(&bytes, 4).min(40));
            assert!(le32(&reply, 8) == 64 * 1024);
            assert!(le32(&reply, 12) == flags & (1 << 30 | 1 << 22 | 1 << 5));
            assert!(le16(&reply, 16) == 64 && le16(&reply, 18) == 48);
            assert!(le32(&reply, 20) == 64 * 1024 && le32(&reply, 24) == 1);
            assert!(le16(&reply, 28) == 16 && le16(&reply, 30) == 0);
            let prune = if flags & 1 << 30 != 0 && received >= 20 {
                le32(&bytes, 16) & INIT_PRUNE
            } else {
                0
            };
            assert!(le32(&reply, 32) == prune);
            assert!(reply[36..].iter().all(|byte| *byte == 0));
        }
        Err(error) => assert!(error == EINVAL && !is_valid),
    }
    kani::cover!(
        is_valid && received == 20 && flags & 1 << 30 != 0 && le32(&bytes, 16) == INIT_PRUNE,
        "pruning is offered when both requested"
    );
    kani::cover!(
        received == 20 && !is_valid,
        "a wrong major version is refused"
    );
}
