//! The disk messages of the kernel's `include/uapi/linux/virtio_blk.h`, with its field names. The
//! guest and Wasm are both little-endian.

use zerocopy::{FromBytes, Immutable, IntoBytes};

/// `virtio_blk_config` up to the discard limits.
#[derive(Default, IntoBytes, Immutable)]
#[repr(C)]
pub struct Config {
    pub capacity: u64,
    pub size_max: u32,
    pub seg_max: u32,
    pub cylinders: u16,
    pub heads: u8,
    pub sectors: u8,
    pub blk_size: u32,
    pub physical_block_exp: u8,
    pub alignment_offset: u8,
    pub min_io_size: u16,
    pub opt_io_size: u32,
    pub wce: u8,
    pub unused: u8,
    pub num_queues: u16,
    pub max_discard_sectors: u32,
    pub max_discard_seg: u32,
    pub discard_sector_alignment: u32,
}

/// `virtio_blk_outhdr`, which starts every request.
#[derive(FromBytes)]
#[repr(C)]
pub struct RequestHeader {
    pub type_: u32,
    _ioprio: u32,
    pub sector: u64,
}

/// `virtio_blk_discard_write_zeroes`.
#[derive(FromBytes)]
#[repr(C)]
pub struct DiscardRange {
    pub sector: u64,
    pub num_sectors: u32,
    pub flags: u32,
}

const _: () = {
    assert!(size_of::<Config>() == 48);
    assert!(size_of::<RequestHeader>() == 16);
    assert!(size_of::<DiscardRange>() == 16);
};
