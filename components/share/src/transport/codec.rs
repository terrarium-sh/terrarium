use crate::terra::share::host;
use crate::wire;

const ATTRIBUTE_TTL_SECS: u64 = 1;
const ATTR_BYTES: usize = 88;
pub(super) const ENTRY_BYTES: usize = 40 + ATTR_BYTES;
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

pub(super) fn dirent_size(entry: &host::DirectoryEntry) -> usize {
    (24 + entry.name.len()).next_multiple_of(8)
}

pub(super) fn push_dirent(
    out: &mut Vec<u8>,
    entry: &host::DirectoryEntry,
    stat: Option<&host::FileStat>,
    next: u64,
) {
    let (inode, kind) = match stat {
        Some(stat) => (guest_inode(&stat.object.identity), stat.object.kind),
        None => (u64::MAX, entry.kind),
    };
    out.extend_from_slice(&inode.to_le_bytes());
    out.extend_from_slice(&next.to_le_bytes());
    out.extend_from_slice(
        &u32::try_from(entry.name.len())
            .unwrap_or(u32::MAX)
            .to_le_bytes(),
    );
    out.extend_from_slice(&(kind_mode(kind) >> 12).to_le_bytes());
    out.extend_from_slice(entry.name.as_bytes());
    out.resize(out.len().next_multiple_of(8), 0);
}

/// Splits `bytes` after the first NUL into a UTF-8 name and what follows it. A name past
/// [`wire::MAX_NAME_BYTES`] is refused here, as lifting it into a host call could exhaust the
/// store's hostcall budget; the host refuses the other names it cannot hold.
pub(super) fn split_name(bytes: &[u8]) -> Result<(&str, &[u8]), i32> {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .ok_or(wire::EINVAL)?;
    if end > wire::MAX_NAME_BYTES {
        return Err(wire::ENAMETOOLONG);
    }
    let name = core::str::from_utf8(&bytes[..end]).map_err(|_| wire::EILSEQ)?;
    Ok((name, &bytes[end + 1..]))
}

pub(super) fn fixed_owner(uid: Option<u32>, gid: Option<u32>) -> bool {
    uid.is_none_or(|value| value == FIXED_OWNER) && gid.is_none_or(|value| value == FIXED_OWNER)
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
    out[0..8].copy_from_slice(&guest_inode(&stat.object.identity).to_le_bytes());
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
    let mode = stat.mode.unwrap_or_else(|| kind_mode(stat.object.kind));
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
    out[..8].copy_from_slice(&ATTRIBUTE_TTL_SECS.to_le_bytes());
    out[16..].copy_from_slice(&attr(stat));
    out
}

pub(super) fn entry_out(stat: &host::FileStat, node: u64, entry_ttl_secs: u64) -> Vec<u8> {
    let mut out = nodeless_entry_out(entry_ttl_secs);
    out[..8].copy_from_slice(&node.to_le_bytes());
    out[24..32].copy_from_slice(&ATTRIBUTE_TTL_SECS.to_le_bytes());
    out[40..].copy_from_slice(&attr(stat));
    out
}

/// For a LOOKUP, the name is missing and the guest remembers that for `entry_ttl_secs`. In a
/// listing, the guest looks the name up when it needs it.
pub(super) fn nodeless_entry_out(entry_ttl_secs: u64) -> Vec<u8> {
    let mut out = vec![0; ENTRY_BYTES];
    out[16..24].copy_from_slice(&entry_ttl_secs.to_le_bytes());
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
        // Linux also truncates a file that is opened to read, which takes the right to write it.
        0 if flags & O_TRUNC != 0 => Ok(host::Access::ReadWrite),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(ino: u64, mode: u32) -> host::FileStat {
        host::FileStat {
            object: host::Object {
                identity: host::Identity {
                    volume: 0,
                    high: 0,
                    low: ino,
                },
                generation: 0,
                kind: host::FileKind::RegularFile,
            },
            mode: Some(mode),
            link_count: 1,
            size: 4,
            accessed: None,
            modified: None,
            changed: None,
        }
    }

    #[test]
    fn attr_out_has_its_cache_timeout_prefix() {
        let out = attr_out(&stat(9, 0));
        assert_eq!(out.len(), 104);
        assert_eq!(&out[..8], &ATTRIBUTE_TTL_SECS.to_le_bytes());
        assert_eq!(&out[8..16], &[0; 8]);
        assert_eq!(&out[16..24], &9_u64.to_le_bytes());
    }

    #[test]
    fn entry_out_reports_the_node_handle_apart_from_the_stat_inode() {
        let stat = stat(99, 0o120_777);
        let entry_for_node_2 = entry_out(&stat, 2, 0);
        let entry_for_node_3 = entry_out(&stat, 3, 1);
        assert_eq!(&entry_for_node_2[..8], &2_u64.to_le_bytes());
        assert_eq!(&entry_for_node_3[..8], &3_u64.to_le_bytes());
        assert_eq!(&entry_for_node_2[40..48], &99_u64.to_le_bytes());
        assert_eq!(&entry_for_node_3[40..48], &99_u64.to_le_bytes());
        assert_eq!(&entry_for_node_2[16..24], &[0; 8]);
        assert_eq!(&entry_for_node_2[24..32], &ATTRIBUTE_TTL_SECS.to_le_bytes());
        assert_eq!(&entry_for_node_2[32..40], &[0; 8]);
        assert_eq!(&entry_for_node_3[16..24], &1_u64.to_le_bytes());
        assert_eq!(&entry_for_node_3[24..32], &ATTRIBUTE_TTL_SECS.to_le_bytes());
        assert_eq!(&entry_for_node_3[32..40], &[0; 8]);
    }

    /// Past the length cap, the component only splits at the NUL and checks UTF-8; the host refuses
    /// the other bad names.
    #[test]
    fn names_split_at_the_nul_and_must_be_utf8() {
        assert_eq!(split_name(b"unterminated"), Err(wire::EINVAL));
        assert_eq!(split_name(&[0xff, 0]), Err(wire::EILSEQ));
        assert_eq!(split_name(b"old\0new\0"), Ok(("old", &b"new\0"[..])));
    }

    #[test]
    fn sized_replies_include_the_kernel_padding() {
        assert_eq!(write_out(3), [3, 0, 0, 0, 0, 0, 0, 0]);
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
}
