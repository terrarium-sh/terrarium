//! FUSE wire layout adapted from `containers/libkrun` (`src/devices/src/virtio/fs/fuse.rs`).

mod messages;

pub use messages::*;
use zerocopy::{FromBytes, IntoBytes};

pub const HEADER: usize = size_of::<InHeader>();
pub const OUT_HEADER: usize = size_of::<OutHeader>();
pub const FATTR_MODE: u32 = 1 << 0;
pub const FATTR_UID: u32 = 1 << 1;
pub const FATTR_GID: u32 = 1 << 2;
pub const FATTR_SIZE: u32 = 1 << 3;
pub const FATTR_ATIME: u32 = 1 << 4;
pub const FATTR_MTIME: u32 = 1 << 5;
pub const RENAME_NOREPLACE: u32 = 1 << 0;
pub const RENAME_EXCHANGE: u32 = 1 << 1;
pub use terra_limits::errno::*;
const ASYNC_READ: u32 = 1 << 0;
const ATOMIC_O_TRUNC: u32 = 1 << 3;
const BIG_WRITES: u32 = 1 << 5;
const DO_READDIRPLUS: u32 = 1 << 13;
const READDIRPLUS_AUTO: u32 = 1 << 14;
const PARALLEL_DIROPS: u32 = 1 << 18;
const MAX_PAGES: u32 = 1 << 22;
const SERVED_FEATURES: u32 = ASYNC_READ
    | ATOMIC_O_TRUNC
    | BIG_WRITES
    | DO_READDIRPLUS
    | READDIRPLUS_AUTO
    | PARALLEL_DIROPS
    | MAX_PAGES;
/// The most pages one READ or WRITE moves. `init` caps the kernel's reads here, because
/// the kernel zero-fills a short buffered reply and truncates its cached file size
/// (`fuse_short_read`; this server negotiates no writeback cache).
#[allow(clippy::cast_possible_truncation)]
pub const MAX_TRANSFER_PAGES: u16 = terra_limits::MAX_GUEST_TRANSFER_RANGES as u16;
/// The most bytes one READ or WRITE moves, as `init` advertises.
#[allow(clippy::cast_possible_truncation)]
pub const MAX_TRANSFER: u32 = terra_limits::MAX_GUEST_TRANSFER_BYTES as u32;
/// The kernel's `FUSE_NAME_MAX`: no request it sends holds a longer name.
pub const MAX_NAME_BYTES: usize = 1024;
/// What precedes a WRITE's payload.
pub const WRITE_IN: usize = size_of::<TransferIn>();
const MAX_BATCH_FORGETS: usize = 4096;
const _: () = assert!(
    (size_of::<BatchForgetIn>() + MAX_BATCH_FORGETS * size_of::<ForgetOne>()) as u64
        <= WRITE_IN as u64 + terra_limits::MAX_GUEST_COPY_BYTES
);

pub struct Request<'a> {
    /// `None` is an operation this server does not know.
    pub opcode: Option<Opcode>,
    pub unique: u64,
    pub node: u64,
    pub body: &'a [u8],
    /// Bytes after `body` that stayed in guest RAM.
    pub payload_len: usize,
}

/// Copies the structure that `bytes` start with, and returns what follows it.
pub fn take<T: FromBytes>(bytes: &[u8]) -> Result<(T, &[u8]), i32> {
    T::read_from_prefix(bytes).map_err(|_| EINVAL)
}

pub fn opcode(bytes: &[u8]) -> Option<Opcode> {
    let (header, _) = take::<InHeader>(bytes).ok()?;
    zerocopy::try_transmute!(header.opcode).ok()
}

/// Parses the request that starts with `bytes` and holds up to `sent_len` bytes in guest RAM.
pub fn request(bytes: &[u8], sent_len: usize) -> Result<Request<'_>, i32> {
    let (header, received) = take::<InHeader>(bytes)?;
    let len = usize::try_from(header.len).map_err(|_| EINVAL)?;
    if len > sent_len {
        return Err(EINVAL);
    }
    let body_len = len.checked_sub(HEADER).ok_or(EINVAL)?;
    let body = &received[..body_len.min(received.len())];
    Ok(Request {
        opcode: opcode(bytes),
        unique: header.unique,
        node: header.node,
        body,
        payload_len: body_len - body.len(),
    })
}

pub fn for_each_forget(request: &Request<'_>, mut forget: impl FnMut(u64, u64)) -> Result<(), i32> {
    if request.payload_len != 0 {
        return Err(EINVAL);
    }
    if request.opcode == Some(Opcode::Forget) {
        let ForgetIn { lookups } = ForgetIn::read_from_bytes(request.body).map_err(|_| EINVAL)?;
        forget(request.node, lookups);
        return Ok(());
    }
    let (BatchForgetIn { count, .. }, entries) = take(request.body)?;
    let entries = <[ForgetOne]>::ref_from_bytes(entries).map_err(|_| EINVAL)?;
    if request.opcode != Some(Opcode::BatchForget)
        || usize::try_from(count) != Ok(entries.len())
        || entries.len() > MAX_BATCH_FORGETS
    {
        return Err(EINVAL);
    }
    for entry in entries {
        forget(entry.node.get(), entry.lookups.get());
    }
    Ok(())
}

/// Encodes a reply, whose header also counts `in_guest` bytes that follow `body` in guest RAM.
#[must_use]
pub fn reply(unique: u64, error: i32, body: &[u8], in_guest: usize) -> Vec<u8> {
    let len = (OUT_HEADER + body.len()).saturating_add(in_guest);
    let header = OutHeader {
        len: u32::try_from(len).unwrap_or(u32::MAX),
        error: error.wrapping_neg(),
        unique,
    };
    [header.as_bytes(), body].concat()
}

pub fn init(body: &[u8]) -> Result<Vec<u8>, i32> {
    let (offered, _) = take::<InitIn>(body)?;
    if offered.major != 7 {
        return Err(EINVAL);
    }
    let accepted = InitOut {
        major: 7,
        minor: offered.minor.min(40),
        max_readahead: MAX_TRANSFER,
        flags: offered.flags & SERVED_FEATURES,
        max_background: 64,
        congestion_threshold: 48,
        max_write: MAX_TRANSFER,
        time_granularity_nanos: 1,
        max_pages: MAX_TRANSFER_PAGES,
        ..InitOut::default()
    };
    Ok(accepted.as_bytes().to_vec())
}

#[cfg(kani)]
mod proofs;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_reply_keeps_request_identity() {
        let reply = reply(17, ENOSYS, &[], 0);
        assert_eq!(reply[..4], 16_u32.to_le_bytes());
        assert_eq!(reply[4..8], (-ENOSYS).to_le_bytes());
        assert_eq!(reply[8..], 17_u64.to_le_bytes());
    }

    #[test]
    fn batch_forget_refuses_batches_over_the_entry_limit() {
        let body = |count: usize| {
            let mut body = vec![0; 8 + 16 * count];
            body[..4].copy_from_slice(&u32::try_from(count).unwrap().to_le_bytes());
            body
        };
        let accepted = body(MAX_BATCH_FORGETS);
        let refused = body(MAX_BATCH_FORGETS + 1);
        let mut request = Request {
            opcode: Some(Opcode::BatchForget),
            unique: 1,
            node: 0,
            body: &accepted,
            payload_len: 0,
        };
        let mut calls = 0;
        assert_eq!(for_each_forget(&request, |_, _| calls += 1), Ok(()));
        assert_eq!(calls, MAX_BATCH_FORGETS);
        request.body = &refused;
        assert_eq!(
            for_each_forget(&request, |_, _| unreachable!()),
            Err(EINVAL)
        );
    }
}
