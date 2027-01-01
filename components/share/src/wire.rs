//! FUSE wire layout adapted from `containers/libkrun` (`src/devices/src/virtio/fs/fuse.rs`).

pub const HEADER: usize = 40;
pub const OUT_HEADER: usize = 16;
pub const INIT: u32 = 26;
pub const FORGET: u32 = 2;
pub const LOOKUP: u32 = 1;
pub const GETATTR: u32 = 3;
pub const SETATTR: u32 = 4;
pub const READLINK: u32 = 5;
pub const SYMLINK: u32 = 6;
pub const MKDIR: u32 = 9;
pub const UNLINK: u32 = 10;
pub const RMDIR: u32 = 11;
pub const RENAME: u32 = 12;
pub const LINK: u32 = 13;
pub const OPEN: u32 = 14;
pub const READ: u32 = 15;
pub const WRITE: u32 = 16;
pub const STATFS: u32 = 17;
pub const RELEASE: u32 = 18;
pub const FSYNC: u32 = 20;
pub const OPENDIR: u32 = 27;
pub const READDIR: u32 = 28;
pub const RELEASEDIR: u32 = 29;
pub const FSYNCDIR: u32 = 30;
pub const GETLK: u32 = 31;
pub const SETLKW: u32 = 33;
pub const CREATE: u32 = 35;
pub const DESTROY: u32 = 38;
pub const BATCH_FORGET: u32 = 42;
pub const FALLOCATE: u32 = 43;
pub const READDIRPLUS: u32 = 44;
pub const RENAME2: u32 = 45;
pub const LSEEK: u32 = 46;
pub const SYNCFS: u32 = 50;
pub const INIT_OUT: usize = 64;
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
/// `struct fuse_write_in`, which precedes a WRITE's payload.
pub const WRITE_IN: usize = 40;
const BATCH_FORGET_HEADER_BYTES: usize = 8;
const BATCH_FORGET_ENTRY_BYTES: usize = 16;
const MAX_BATCH_FORGETS: usize = 4096;
const _: () = assert!(
    (BATCH_FORGET_HEADER_BYTES + MAX_BATCH_FORGETS * BATCH_FORGET_ENTRY_BYTES) as u64
        <= WRITE_IN as u64 + terra_limits::MAX_GUEST_COPY_BYTES
);

pub struct Request<'a> {
    pub opcode: u32,
    pub unique: u64,
    pub node: u64,
    pub body: &'a [u8],
    /// Bytes after `body` that stayed in guest RAM.
    pub payload_len: usize,
}

pub(crate) fn u32_at(bytes: &[u8], start: usize) -> Result<u32, i32> {
    let end = start.checked_add(4).ok_or(EINVAL)?;
    bytes
        .get(start..end)
        .and_then(|b| b.try_into().ok())
        .map(u32::from_le_bytes)
        .ok_or(EINVAL)
}

pub(crate) fn u64_at(bytes: &[u8], start: usize) -> Result<u64, i32> {
    let end = start.checked_add(8).ok_or(EINVAL)?;
    bytes
        .get(start..end)
        .and_then(|b| b.try_into().ok())
        .map(u64::from_le_bytes)
        .ok_or(EINVAL)
}

pub fn opcode(bytes: &[u8]) -> Result<u32, i32> {
    u32_at(bytes, 4)
}

/// Parses the request that starts with `bytes` and holds up to `sent_len` bytes in guest RAM.
pub fn request(bytes: &[u8], sent_len: usize) -> Result<Request<'_>, i32> {
    let len = u32_at(bytes, 0)?;
    let len = usize::try_from(len).map_err(|_| EINVAL)?;
    if len < HEADER || len > sent_len {
        return Err(EINVAL);
    }
    let body = bytes.get(HEADER..len.min(bytes.len())).ok_or(EINVAL)?;
    Ok(Request {
        opcode: opcode(bytes)?,
        unique: u64_at(bytes, 8)?,
        node: u64_at(bytes, 16)?,
        body,
        payload_len: len - HEADER - body.len(),
    })
}

pub fn for_each_forget(request: &Request<'_>, mut forget: impl FnMut(u64, u64)) -> Result<(), i32> {
    if request.payload_len != 0 {
        return Err(EINVAL);
    }
    if request.opcode == FORGET {
        let count = request.body.try_into().map_err(|_| EINVAL)?;
        forget(request.node, u64::from_le_bytes(count));
        return Ok(());
    }
    let (header, body) = request
        .body
        .split_first_chunk::<BATCH_FORGET_HEADER_BYTES>()
        .ok_or(EINVAL)?;
    let count = usize::try_from(u32_at(header, 0)?).map_err(|_| EINVAL)?;
    let (entries, trailing) = body.as_chunks::<BATCH_FORGET_ENTRY_BYTES>();
    if request.opcode != BATCH_FORGET
        || count != entries.len()
        || count > MAX_BATCH_FORGETS
        || !trailing.is_empty()
    {
        return Err(EINVAL);
    }
    for entry in entries {
        let (node, count) = entry.split_first_chunk::<8>().ok_or(EINVAL)?;
        forget(u64::from_le_bytes(*node), u64_at(count, 0)?);
    }
    Ok(())
}

/// Encodes a reply, whose header also counts `in_guest` bytes that follow `body` in guest RAM.
#[must_use]
pub fn reply(unique: u64, error: i32, body: &[u8], in_guest: usize) -> Vec<u8> {
    let len = OUT_HEADER + body.len();
    let mut out = Vec::with_capacity(len);
    let len = u32::try_from(len.saturating_add(in_guest)).unwrap_or(u32::MAX);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&error.wrapping_neg().to_le_bytes());
    out.extend_from_slice(&unique.to_le_bytes());
    out.extend_from_slice(body);
    out
}

pub fn init(body: &[u8]) -> Result<Vec<u8>, i32> {
    let major = u32_at(body, 0)?;
    if major != 7 {
        return Err(EINVAL);
    }
    let minor = u32_at(body, 4)?;
    let flags = u32_at(body, 12)?;
    let mut out = vec![0; INIT_OUT];
    out[0..4].copy_from_slice(&7_u32.to_le_bytes());
    out[4..8].copy_from_slice(&minor.min(40).to_le_bytes());
    out[8..12].copy_from_slice(&MAX_TRANSFER.to_le_bytes());
    out[12..16].copy_from_slice(&(flags & SERVED_FEATURES).to_le_bytes());
    out[16..18].copy_from_slice(&64_u16.to_le_bytes());
    out[18..20].copy_from_slice(&48_u16.to_le_bytes());
    out[20..24].copy_from_slice(&MAX_TRANSFER.to_le_bytes());
    out[24..28].copy_from_slice(&1_u32.to_le_bytes());
    out[28..30].copy_from_slice(&MAX_TRANSFER_PAGES.to_le_bytes());
    Ok(out)
}

#[cfg(kani)]
mod proofs;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_reply_keeps_request_identity() {
        let reply = reply(17, ENOSYS, &[], 0);
        assert_eq!(u32_at(&reply, 0), Ok(u32::try_from(OUT_HEADER).unwrap()));
        assert_eq!(i32::from_le_bytes(reply[4..8].try_into().unwrap()), -ENOSYS);
        assert_eq!(u64_at(&reply, 8), Ok(17));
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
            opcode: BATCH_FORGET,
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
