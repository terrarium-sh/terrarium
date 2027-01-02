use super::{SUPERBLOCK_LEN, superblock_spans_device};

/// For every superblock prefix and choice of ext4 fields, skip resize only when the block
/// count matches the device rounded down to a 4, 16 or 64 KiB page, even with replay pending.
#[kani::proof]
#[kani::unwind(6)]
fn superblock_matches_the_rounded_device_size() {
    let len = kani::any_where(|len: &usize| *len <= SUPERBLOCK_LEN);
    let device_bytes: u64 = kani::any();
    let page_shift = kani::any_where(|bits: &u32| matches!(bits, 12 | 14 | 16));
    let magic: u16 = kani::any();
    let count: u64 = kani::any();
    let log_block_size: u32 = kani::any();
    let incompat: u32 = kani::any();
    let ro_compat: u32 = kani::any();
    let mut sb = [0; SUPERBLOCK_LEN];
    sb[4..8].copy_from_slice(&count.to_le_bytes()[..4]);
    sb[0x18..0x1c].copy_from_slice(&log_block_size.to_le_bytes());
    sb[0x38..0x3a].copy_from_slice(&magic.to_le_bytes());
    sb[0x60..0x64].copy_from_slice(&incompat.to_le_bytes());
    sb[0x64..0x68].copy_from_slice(&ro_compat.to_le_bytes());
    sb[0x150..0x154].copy_from_slice(&count.to_le_bytes()[4..]);

    let is_64_bit = incompat & 0x80 != 0;
    let required_bytes = if is_64_bit { 0x154 } else { 0x68 };
    let blocks = if is_64_bit {
        count
    } else {
        count & 0xffff_ffff
    };
    let rounded_bytes = (device_bytes >> page_shift) << page_shift;
    let expected = len >= required_bytes
        && magic == 0xef53
        && ro_compat & 0x200 == 0
        && log_block_size <= 6
        && blocks == rounded_bytes >> (10 + log_block_size);
    let skip = superblock_spans_device(&sb[..len], device_bytes, 1 << page_shift);
    assert!(skip == expected);
    kani::cover!(skip && blocks > u64::from(u32::MAX));
    kani::cover!(skip && incompat & 4 != 0 && device_bytes > rounded_bytes);
    kani::cover!(!skip && len == 0x40);
    kani::cover!(!skip && log_block_size == u32::MAX);
}
