//! FUSE wire layout adapted from `containers/libkrun` (`src/devices/src/virtio/fs/fuse.rs`).

pub const HEADER: usize = 40;
pub const OUT_HEADER: usize = 16;
pub const INIT: u32 = 26;
pub const RECEIVE_PRUNE: u32 = 4096;
pub const CANCEL_PRUNE: u32 = 4097;
pub const MAX_PRUNE_NODES: usize = 32;
/// `struct fuse_terra_prune_out`: a count, padding, then [`MAX_PRUNE_NODES`] node IDs.
pub const PRUNE_REPLY_BYTES: usize = 8 + MAX_PRUNE_NODES * 8;
pub const INIT_PRUNE: u32 = 1 << 31;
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
pub const SETXATTR: u32 = 21;
pub const REMOVEXATTR: u32 = 24;
pub const FLUSH: u32 = 25;
pub const OPENDIR: u32 = 27;
pub const READDIR: u32 = 28;
pub const RELEASEDIR: u32 = 29;
pub const FSYNCDIR: u32 = 30;
pub const GETLK: u32 = 31;
pub const SETLKW: u32 = 33;
pub const CREATE: u32 = 35;
pub const FORGET_MULTI: u32 = 42;
pub const FALLOCATE: u32 = 43;
pub const RENAME2: u32 = 45;
pub const LSEEK: u32 = 46;
pub const SYNCFS: u32 = 50;
pub const INIT_OUT: usize = 64;
pub const EPERM: i32 = 1;
pub const ENOENT: i32 = 2;
pub const EIO: i32 = 5;
pub const EBADF: i32 = 9;
pub const ENOMEM: i32 = 12;
pub const EACCES: i32 = 13;
pub const EBUSY: i32 = 16;
pub const EEXIST: i32 = 17;
pub const EXDEV: i32 = 18;
pub const ENODEV: i32 = 19;
pub const ENOTDIR: i32 = 20;
pub const EISDIR: i32 = 21;
pub const EINVAL: i32 = 22;
pub const ENFILE: i32 = 23;
pub const EMFILE: i32 = 24;
pub const ETXTBSY: i32 = 26;
pub const EFBIG: i32 = 27;
pub const ENOSPC: i32 = 28;
pub const EROFS: i32 = 30;
pub const EMLINK: i32 = 31;
pub const ENAMETOOLONG: i32 = 36;
pub const ENOSYS: i32 = 38;
pub const ENOTEMPTY: i32 = 39;
pub const ELOOP: i32 = 40;
pub const EOVERFLOW: i32 = 75;
pub const EILSEQ: i32 = 84;
pub const EMSGSIZE: i32 = 90;
pub const EOPNOTSUPP: i32 = 95;
pub const ESTALE: i32 = 116;
const INIT_EXT: u32 = 1 << 30;
const BIG_WRITES: u32 = 1 << 5;
const MAX_PAGES: u32 = 1 << 22;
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
/// `PATH_MAX` less its NUL: no symlink request the kernel sends holds a longer target.
pub const MAX_LINK_TARGET_BYTES: usize = 4095;
/// `struct fuse_write_in`, which precedes a WRITE's payload.
pub const WRITE_IN: usize = 40;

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
    let extended = flags & INIT_EXT != 0;
    let mut out = vec![0; INIT_OUT];
    out[0..4].copy_from_slice(&7_u32.to_le_bytes());
    out[4..8].copy_from_slice(&minor.min(40).to_le_bytes());
    out[8..12].copy_from_slice(&MAX_TRANSFER.to_le_bytes());
    out[12..16].copy_from_slice(&(flags & (INIT_EXT | BIG_WRITES | MAX_PAGES)).to_le_bytes());
    out[16..18].copy_from_slice(&64_u16.to_le_bytes());
    out[18..20].copy_from_slice(&48_u16.to_le_bytes());
    out[20..24].copy_from_slice(&MAX_TRANSFER.to_le_bytes());
    out[24..28].copy_from_slice(&1_u32.to_le_bytes());
    out[28..30].copy_from_slice(&MAX_TRANSFER_PAGES.to_le_bytes());
    if extended {
        out[32..36].copy_from_slice(&(u32_at(body, 16).unwrap_or(0) & INIT_PRUNE).to_le_bytes());
    }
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
}
