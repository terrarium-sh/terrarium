use terra_limits::MAX_SHARE_NODES;

use crate::terra::share::host;
use crate::wire;
use crate::wire::u32_at;

pub(super) const CACHE_TIMEOUT_SECONDS: u64 = 1;
const ATTR_BYTES: usize = 88;
const FIXED_OWNER: u32 = 1000;

const O_ACCMODE: u32 = 3;
const O_CREAT: u32 = 0o100;
const O_EXCL: u32 = 0o200;
const O_TRUNC: u32 = 0o1000;
const O_APPEND: u32 = 0o2000;
const O_NONBLOCK: u32 = 0o4000;
const O_LARGEFILE: u32 = 0o100_000;
const O_NOFOLLOW: u32 = 0o400_000;
const O_CLOEXEC: u32 = 0o2_000_000;
const FMODE_EXEC: u32 = 0x20;
const ACCEPTED_OPEN_FLAGS: u32 =
    O_ACCMODE | O_TRUNC | O_APPEND | O_NONBLOCK | O_LARGEFILE | O_NOFOLLOW | O_CLOEXEC | FMODE_EXEC;

/// The inode the guest sees in directory entries and attributes; see
/// `directory_entry_inodes_are_never_zero` for why 0 becomes `u64::MAX`.
pub(super) fn guest_inode(identity: &host::Identity) -> u64 {
    match identity.low ^ identity.high.rotate_left(17) ^ identity.volume.rotate_left(41) {
        0 => u64::MAX,
        inode => inode,
    }
}

/// Encodes `struct fuse_terra_prune_out`; IDs past [`wire::MAX_PRUNE_NODES`] are dropped.
pub(super) fn prune_reply(ids: &[u64]) -> [u8; wire::PRUNE_REPLY_BYTES] {
    let count = ids.len().min(wire::MAX_PRUNE_NODES);
    let mut reply = [0; wire::PRUNE_REPLY_BYTES];
    reply[..4].copy_from_slice(&u32::try_from(count).unwrap_or(u32::MAX).to_le_bytes());
    for slot in 0..wire::MAX_PRUNE_NODES {
        let id = if slot < count { ids[slot] } else { 0 };
        reply[8 + 8 * slot..16 + 8 * slot].copy_from_slice(&id.to_le_bytes());
    }
    reply
}

pub(super) fn dirent_size(entry: &host::DirectoryEntry) -> usize {
    (24 + entry.name.len()).next_multiple_of(8)
}

pub(super) fn push_dirent(out: &mut Vec<u8>, entry: &host::DirectoryEntry, inode: u64, next: u64) {
    out.extend_from_slice(&inode.to_le_bytes());
    out.extend_from_slice(&next.to_le_bytes());
    out.extend_from_slice(
        &u32::try_from(entry.name.len())
            .unwrap_or(u32::MAX)
            .to_le_bytes(),
    );
    out.extend_from_slice(&(kind_mode(entry.kind) >> 12).to_le_bytes());
    out.extend_from_slice(entry.name.as_bytes());
    out.resize(out.len().next_multiple_of(8), 0);
}

/// Splits `bytes` after the first NUL into a UTF-8 name and what follows it. A name past
/// [`wire::MAX_NAME_BYTES`] is refused here, as lifting it into a host call could exhaust the
/// store's hostcall budget; the host refuses the other names it cannot hold.
pub(super) fn split_name(bytes: &[u8]) -> Result<(String, &[u8]), i32> {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .ok_or(wire::EINVAL)?;
    if end > wire::MAX_NAME_BYTES {
        return Err(wire::ENAMETOOLONG);
    }
    let name = core::str::from_utf8(&bytes[..end]).map_err(|_| wire::EILSEQ)?;
    Ok((name.to_owned(), &bytes[end + 1..]))
}

pub(super) fn host_error(error: host::Error) -> i32 {
    match error {
        host::Error::Access => wire::EACCES,
        host::Error::NotPermitted => wire::EPERM,
        host::Error::ReadOnly => wire::EROFS,
        host::Error::Missing => wire::ENOENT,
        host::Error::Stale => wire::ESTALE,
        host::Error::NotDirectory => wire::ENOTDIR,
        host::Error::IsDirectory => wire::EISDIR,
        host::Error::Exists => wire::EEXIST,
        host::Error::NotEmpty => wire::ENOTEMPTY,
        host::Error::Loop => wire::ELOOP,
        host::Error::Invalid => wire::EINVAL,
        host::Error::NameTooLong => wire::ENAMETOOLONG,
        host::Error::Unsupported => wire::EOPNOTSUPP,
        host::Error::CrossDevice => wire::EXDEV,
        host::Error::Busy => wire::EBUSY,
        host::Error::NoSpace => wire::ENOSPC,
        host::Error::TooManyLinks => wire::EMLINK,
        host::Error::BadDescriptor => wire::EBADF,
        host::Error::Overflow => wire::EOVERFLOW,
        host::Error::MessageSize => wire::EMSGSIZE,
        host::Error::DescriptorBudget => wire::ENFILE,
        host::Error::LogicalCapacity => wire::EMFILE,
        host::Error::OutOfMemory => wire::ENOMEM,
        host::Error::FileTooLarge => wire::EFBIG,
        host::Error::TextFileBusy => wire::ETXTBSY,
        host::Error::Io => wire::EIO,
    }
}

pub(super) fn fixed_owner(uid: Option<u32>, gid: Option<u32>) -> bool {
    uid.is_none_or(|value| value == FIXED_OWNER) && gid.is_none_or(|value| value == FIXED_OWNER)
}

pub(super) fn flush_body(body: &[u8]) -> Result<(), i32> {
    (body.len() == 24).ok_or(wire::EINVAL)
}

pub(super) fn kind_mode(kind: host::FileKind) -> u32 {
    match kind {
        host::FileKind::Directory => 0o040_755,
        host::FileKind::SymbolicLink => 0o120_777,
        host::FileKind::RegularFile => 0o100_755,
        host::FileKind::BlockDevice => 0o060_000,
        host::FileKind::CharacterDevice => 0o020_000,
        host::FileKind::Fifo => 0o010_000,
        host::FileKind::Socket => 0o140_000,
        host::FileKind::Other => 0,
    }
}

fn attr(stat: &host::FileStat) -> [u8; ATTR_BYTES] {
    let mut out = [0; ATTR_BYTES];
    out[0..8].copy_from_slice(&guest_inode(&stat.identity).to_le_bytes());
    out[8..16].copy_from_slice(&stat.size.to_le_bytes());
    out[16..24].copy_from_slice(&stat.size.div_ceil(512).to_le_bytes());
    for (index, time) in [stat.accessed, stat.modified, stat.changed]
        .into_iter()
        .enumerate()
    {
        let (seconds, nanoseconds) = time.map_or((0, 0), |time| {
            (
                u64::try_from(time.seconds).unwrap_or_default(),
                time.nanoseconds,
            )
        });
        out[24 + 8 * index..32 + 8 * index].copy_from_slice(&seconds.to_le_bytes());
        out[48 + 4 * index..52 + 4 * index].copy_from_slice(&nanoseconds.to_le_bytes());
    }
    let mode = stat.mode.unwrap_or_else(|| kind_mode(stat.kind));
    out[60..64].copy_from_slice(&mode.to_le_bytes());
    out[64..68].copy_from_slice(
        &u32::try_from(stat.link_count)
            .unwrap_or(u32::MAX)
            .to_le_bytes(),
    );
    out[68..72].copy_from_slice(&FIXED_OWNER.to_le_bytes());
    out[72..76].copy_from_slice(&FIXED_OWNER.to_le_bytes());
    out
}

pub(super) fn attr_out(stat: &host::FileStat) -> Vec<u8> {
    let mut out = vec![0; 16 + ATTR_BYTES];
    out[..8].copy_from_slice(&CACHE_TIMEOUT_SECONDS.to_le_bytes());
    out[16..].copy_from_slice(&attr(stat));
    out
}

pub(super) fn entry_out(stat: &host::FileStat, node: u64, entry_timeout: u64) -> Vec<u8> {
    let mut out = vec![0; 128];
    out[..8].copy_from_slice(&node.to_le_bytes());
    out[16..24].copy_from_slice(&entry_timeout.to_le_bytes());
    out[24..32].copy_from_slice(&CACHE_TIMEOUT_SECONDS.to_le_bytes());
    out[40..].copy_from_slice(&attr(stat));
    out
}

pub(super) fn timestamp(seconds: u64, nanoseconds: u32) -> host::Instant {
    host::Instant {
        seconds: i64::try_from(seconds).unwrap_or(i64::MAX),
        nanoseconds,
    }
}

pub(super) fn open_out(handle: u64) -> Vec<u8> {
    let mut out = vec![0; 16];
    out[..8].copy_from_slice(&handle.to_le_bytes());
    out
}

pub(super) fn write_out(size: u32) -> Vec<u8> {
    let mut out = vec![0; 8];
    out[..4].copy_from_slice(&size.to_le_bytes());
    out
}

fn access_from(flags: u32, accepted: u32) -> Result<host::Access, i32> {
    if flags & !accepted != 0 {
        return Err(wire::EINVAL);
    }
    match flags & O_ACCMODE {
        0 => Ok(host::Access::Read),
        1 => Ok(host::Access::Write),
        2 => Ok(host::Access::ReadWrite),
        _ => Err(wire::EINVAL),
    }
}

pub(super) fn create_flags(flags: u32) -> Result<(host::Access, host::Disposition, bool), i32> {
    let access = access_from(flags, ACCEPTED_OPEN_FLAGS | O_CREAT | O_EXCL)?;
    let disposition = if flags & O_EXCL != 0 {
        host::Disposition::Exclusive
    } else {
        host::Disposition::Create
    };
    Ok((access, disposition, flags & O_TRUNC != 0))
}

pub(super) fn open_flags(flags: u32) -> Result<(host::Access, bool), i32> {
    Ok((
        access_from(flags, ACCEPTED_OPEN_FLAGS)?,
        flags & O_TRUNC != 0,
    ))
}

pub(super) fn statfs_out(stat: &host::FilesystemStat) -> Vec<u8> {
    let mut out = vec![0; 80];
    out[0..8].copy_from_slice(&stat.blocks.to_le_bytes());
    out[8..16].copy_from_slice(&stat.blocks_free.to_le_bytes());
    out[16..24].copy_from_slice(&stat.blocks_available.to_le_bytes());
    out[24..32].copy_from_slice(&stat.files.to_le_bytes());
    out[32..40].copy_from_slice(&stat.files_free.to_le_bytes());
    out[40..44].copy_from_slice(&stat.block_size.to_le_bytes());
    out[44..48].copy_from_slice(&stat.name_max.to_le_bytes());
    out[48..52].copy_from_slice(&stat.block_size.to_le_bytes());
    out
}

/// The (node, lookup count) pairs of a `FORGET_MULTI` body, which must hold exactly the number of
/// pairs it declares, at most [`MAX_SHARE_NODES`].
pub(super) fn forget_batch(body: &[u8]) -> Result<impl Iterator<Item = (u64, u64)> + '_, i32> {
    let count = usize::try_from(u32_at(body, 0)?).map_err(|_| wire::EINVAL)?;
    if count > MAX_SHARE_NODES || body.len() != 8 + count.saturating_mul(16) {
        return Err(wire::EINVAL);
    }
    let (pairs, _) = body[8..].as_chunks::<16>();
    Ok(pairs.iter().map(|pair| {
        let word = |start: usize| u64::from_le_bytes(std::array::from_fn(|at| pair[start + at]));
        (word(0), word(8))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(ino: u64, mode: u32) -> host::FileStat {
        host::FileStat {
            identity: host::Identity {
                volume: 0,
                high: 0,
                low: ino,
            },
            kind: host::FileKind::RegularFile,
            mode: Some(mode),
            link_count: 1,
            size: 4,
            accessed: None,
            modified: None,
            changed: None,
        }
    }

    /// Each host error keeps its own errno, so the guest kernel can tell a stale node from a
    /// missing one and a full descriptor table from a full node table.
    #[test]
    fn keeps_host_error_precision() {
        for (error, errno) in [
            (host::Error::Stale, wire::ESTALE),
            (host::Error::Missing, wire::ENOENT),
            (host::Error::DescriptorBudget, wire::ENFILE),
            (host::Error::LogicalCapacity, wire::EMFILE),
            (host::Error::OutOfMemory, wire::ENOMEM),
            (host::Error::FileTooLarge, wire::EFBIG),
            (host::Error::TextFileBusy, wire::ETXTBSY),
            (host::Error::NotPermitted, wire::EPERM),
            (host::Error::Access, wire::EACCES),
            (host::Error::BadDescriptor, wire::EBADF),
            (host::Error::CrossDevice, wire::EXDEV),
            (host::Error::NameTooLong, wire::ENAMETOOLONG),
            (host::Error::Overflow, wire::EOVERFLOW),
            (host::Error::Busy, wire::EBUSY),
            (host::Error::TooManyLinks, wire::EMLINK),
            (host::Error::MessageSize, wire::EMSGSIZE),
            (host::Error::ReadOnly, wire::EROFS),
            (host::Error::IsDirectory, wire::EISDIR),
            (host::Error::Loop, wire::ELOOP),
            (host::Error::NotDirectory, wire::ENOTDIR),
        ] {
            assert_eq!(host_error(error), errno);
        }
        for (errno, value) in [
            (wire::ESTALE, 116),
            (wire::ENOENT, 2),
            (wire::ENFILE, 23),
            (wire::EMFILE, 24),
            (wire::ENOMEM, 12),
            (wire::ETXTBSY, 26),
            (wire::EFBIG, 27),
            (wire::EPERM, 1),
            (wire::EACCES, 13),
            (wire::EBADF, 9),
            (wire::EROFS, 30),
            (wire::EISDIR, 21),
            (wire::ELOOP, 40),
            (wire::ENOTDIR, 20),
        ] {
            assert_eq!(errno, value);
        }
    }

    #[test]
    fn attr_out_has_its_cache_timeout_prefix() {
        let out = attr_out(&stat(9, 0));
        assert_eq!(out.len(), 104);
        assert_eq!(&out[..8], &CACHE_TIMEOUT_SECONDS.to_le_bytes());
        assert_eq!(&out[8..16], &[0; 8]);
        assert_eq!(&out[16..24], &9_u64.to_le_bytes());
    }

    #[test]
    fn entry_out_reports_the_node_handle_apart_from_the_stat_inode() {
        let stat = stat(99, 0o120_777);
        let entry_for_node_2 = entry_out(&stat, 2, 0);
        let entry_for_node_3 = entry_out(&stat, 3, CACHE_TIMEOUT_SECONDS);
        assert_eq!(&entry_for_node_2[..8], &2_u64.to_le_bytes());
        assert_eq!(&entry_for_node_3[..8], &3_u64.to_le_bytes());
        assert_eq!(&entry_for_node_2[40..48], &99_u64.to_le_bytes());
        assert_eq!(&entry_for_node_3[40..48], &99_u64.to_le_bytes());
        assert_eq!(&entry_for_node_2[16..24], &0_u64.to_le_bytes());
        assert_eq!(
            &entry_for_node_3[16..24],
            &CACHE_TIMEOUT_SECONDS.to_le_bytes()
        );
    }

    /// Past the length cap, the component only splits at the NUL and checks UTF-8; the host refuses
    /// the other bad names.
    #[test]
    fn names_split_at_the_nul_and_must_be_utf8() {
        assert_eq!(split_name(b"unterminated"), Err(wire::EINVAL));
        assert_eq!(split_name(&[0xff, 0]), Err(wire::EILSEQ));
        assert_eq!(
            split_name(b"old\0new\0"),
            Ok(("old".to_owned(), &b"new\0"[..]))
        );
    }

    #[test]
    fn sized_replies_include_the_kernel_padding() {
        assert_eq!(write_out(3), [3, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn flush_is_a_noop_without_lock_support() {
        assert_eq!(flush_body(&[0; 24]), Ok(()));
        assert_eq!(flush_body(&[]), Err(wire::EINVAL));
    }

    #[test]
    fn fixed_owner_requests_do_not_need_host_mutation() {
        assert!(fixed_owner(Some(FIXED_OWNER), Some(FIXED_OWNER)));
        assert!(fixed_owner(None, Some(FIXED_OWNER)));
        assert!(fixed_owner(Some(FIXED_OWNER), None));
        assert!(!fixed_owner(Some(0), Some(FIXED_OWNER)));
        assert!(!fixed_owner(Some(FIXED_OWNER), Some(0)));
    }

    /// The directory entry types are the kernel's `DT_*` values.
    #[test]
    fn dirent_types_are_the_kernel_values() {
        for (kind, dirent_type) in [
            (host::FileKind::Directory, 4),
            (host::FileKind::RegularFile, 8),
            (host::FileKind::SymbolicLink, 10),
            (host::FileKind::BlockDevice, 6),
            (host::FileKind::CharacterDevice, 2),
            (host::FileKind::Fifo, 1),
            (host::FileKind::Socket, 12),
            (host::FileKind::Other, 0),
        ] {
            assert_eq!(kind_mode(kind) >> 12, dirent_type);
        }
    }

    /// The proof `directory_entry_inodes_are_never_zero` pins non-zero; this pins the value.
    #[test]
    fn directory_entry_inode_zero_is_remapped_to_max() {
        let zero = host::Identity {
            volume: 0,
            high: 0,
            low: 0,
        };
        assert_eq!(guest_inode(&zero), u64::MAX);
        assert_eq!(guest_inode(&host::Identity { low: 1, ..zero }), 1);
    }
}
