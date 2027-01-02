use super::{EINVAL, Opcode, Request, for_each_forget, init, request};

fn le16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn le32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn le64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(core::array::from_fn(|index| bytes[at + index]))
}

/// The operations of the kernel's `enum fuse_opcode` that the share knows.
fn is_known(opcode: u32) -> bool {
    matches!(opcode, 1..=6 | 9..=18 | 20 | 26..=33 | 35 | 38 | 42..=46 | 50)
}

/// Every guest message of which up to 48 bytes were read is accepted exactly when they hold the
/// 40-byte FUSE header and its length field covers that header without passing the bytes sent. An
/// accepted request's opcode, unique and node are its header's, its body is exactly the bytes read
/// after the header up to that length, and its payload is the rest of that length; anything else
/// is EINVAL.
#[kani::proof]
#[kani::unwind(9)]
fn requests_are_framed_exactly_by_their_length() {
    let bytes: [u8; 48] = kani::any();
    let read = kani::any_where(|read: &usize| *read <= bytes.len());
    let sent = kani::any_where(|sent: &usize| *sent >= read);
    let declared = le32(&bytes, 0) as usize;
    let is_framed = read >= 40 && (40..=sent).contains(&declared);
    match request(&bytes[..read], sent) {
        Ok(request) => {
            assert!(is_framed);
            let opcode = le32(&bytes, 4);
            assert!(request.opcode.is_none_or(|known| known as u32 == opcode));
            assert!(request.opcode.is_some() == is_known(opcode));
            assert!(request.unique == le64(&bytes, 8) && request.node == le64(&bytes, 16));
            assert!(request.body.len() == declared.min(read) - 40);
            assert!(core::ptr::eq(request.body.as_ptr(), bytes[40..].as_ptr()));
            assert!(request.payload_len == declared.saturating_sub(read));
        }
        Err(error) => assert!(error == EINVAL && !is_framed),
    }
    kani::cover!(
        is_framed && declared < read,
        "bytes past the length are left out"
    );
    kani::cover!(is_framed && declared > read, "a payload stays unread");
    kani::cover!(
        read == 48 && !is_framed,
        "a whole header with a bad length is refused"
    );
}

/// Every INIT body of up to 20 bytes is accepted exactly when it holds the flags word and
/// major version 7. The reply then offers minor version min(requested, 40); of the requested
/// flags only ASYNC_READ, ATOMIC_O_TRUNC, BIG_WRITES, DO_READDIRPLUS, READDIRPLUS_AUTO,
/// PARALLEL_DIROPS and MAX_PAGES; 256 KiB writes and readahead, 64-page reads, 64 background
/// requests, a congestion threshold of 48 and 1 ns time granularity; and nothing in any other
/// field, the extended flags word included. Flag literals pin the kernel ABI.
#[kani::proof]
#[kani::unwind(34)]
fn init_offers_only_requested_and_supported_features() {
    let bytes: [u8; 20] = kani::any();
    let received = kani::any_where(|received: &usize| *received <= bytes.len());
    let flags = le32(&bytes, 12);
    let served = 1 | 1 << 3 | 1 << 5 | 1 << 13 | 1 << 14 | 1 << 18 | 1 << 22;
    let is_valid = received >= 16 && le32(&bytes, 0) == 7;
    match init(&bytes[..received]) {
        Ok(reply) => {
            assert!(is_valid && reply.len() == 64);
            assert!(le32(&reply, 0) == 7 && le32(&reply, 4) == le32(&bytes, 4).min(40));
            assert!(le32(&reply, 8) == 256 * 1024);
            assert!(le32(&reply, 12) == flags & served);
            assert!(le16(&reply, 16) == 64 && le16(&reply, 18) == 48);
            assert!(le32(&reply, 20) == 256 * 1024 && le32(&reply, 24) == 1);
            assert!(le16(&reply, 28) == 64 && le16(&reply, 30) == 0);
            assert!(reply[32..].iter().all(|byte| *byte == 0));
        }
        Err(error) => assert!(error == EINVAL && !is_valid),
    }
    kani::cover!(
        is_valid && flags & 1 << 30 != 0 && received == 20,
        "an extended offer is left unanswered"
    );
    kani::cover!(
        received == 20 && !is_valid,
        "a wrong major version is refused"
    );
}

#[kani::proof]
#[kani::unwind(10)]
fn forget_lists_are_validated_before_changing_references() {
    let bytes: [u8; 40] = kani::any();
    let len = kani::any_where(|len: &usize| *len <= bytes.len());
    let opcode = if kani::any() {
        Opcode::Forget
    } else {
        Opcode::BatchForget
    };
    let node = kani::any();
    let unread = kani::any();
    let request = Request {
        opcode: Some(opcode),
        unique: 1,
        node,
        body: &bytes[..len],
        payload_len: unread,
    };
    let count = le32(&bytes, 0) as usize;
    let expected = if unread != 0 {
        None
    } else if opcode == Opcode::Forget {
        (len == 8).then_some(1)
    } else {
        (count <= 2 && len == 8 + count * 16).then_some(count)
    };
    let mut calls = 0;
    let result = for_each_forget(&request, |entry_node, entry_count| {
        assert!(calls < 2);
        if opcode == Opcode::Forget {
            assert!(entry_node == node);
            assert!(entry_count == le64(&bytes, 0));
        } else {
            assert!(entry_node == le64(&bytes, 8 + 16 * calls));
            assert!(entry_count == le64(&bytes, 16 + 16 * calls));
        }
        calls += 1;
    });
    match expected {
        Some(entries) => {
            assert!(result == Ok(()) && calls == entries);
        }
        None => {
            assert!(result == Err(EINVAL) && calls == 0);
        }
    }
    kani::cover!(opcode == Opcode::Forget && expected == Some(1));
    kani::cover!(opcode == Opcode::BatchForget && expected == Some(2));
    kani::cover!(opcode == Opcode::BatchForget && len == 40 && count == 3 && result == Err(EINVAL));
}
