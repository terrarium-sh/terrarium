//! Virtio-vsock header encoding and validation.

use zerocopy::{FromBytes, Immutable, IntoBytes};

pub const VSOCK_HEADER_BYTES: usize = size_of::<VsockHeader>();

/// The kernel's `virtio_vsock_hdr`; unpacked, Rust would pad it to 48 bytes. The guest and Wasm are
/// both little-endian.
#[derive(Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, Immutable)]
#[repr(C, packed(4))]
pub struct VsockHeader {
    pub src_cid: u64,
    pub dst_cid: u64,
    pub src_port: u32,
    pub dst_port: u32,
    pub len: u32,
    pub type_: u16,
    pub op: u16,
    pub flags: u32,
    pub buf_alloc: u32,
    pub fwd_cnt: u32,
}

impl VsockHeader {
    /// Splits a header off `bytes`; `None` means fewer than [`VSOCK_HEADER_BYTES`] bytes.
    #[must_use]
    pub fn parse(bytes: &[u8]) -> Option<(Self, &[u8])> {
        Self::read_from_prefix(bytes).ok()
    }

    #[must_use]
    pub fn encode(&self) -> [u8; VSOCK_HEADER_BYTES] {
        zerocopy::transmute!(*self)
    }
}

#[cfg(test)]
mod tests {
    use super::VsockHeader;

    #[test]
    fn header_uses_the_virtio_vsock_wire_layout() {
        let header = VsockHeader {
            src_cid: 0x0807_0605_0403_0201,
            dst_cid: 0x1817_1615_1413_1211,
            src_port: 0x2423_2221,
            dst_port: 0x3433_3231,
            len: 0x4443_4241,
            type_: 0x5251,
            op: 0x6261,
            flags: 0x7473_7271,
            buf_alloc: 0x8483_8281,
            fwd_cnt: 0x9493_9291,
        };
        assert_eq!(
            header.encode(),
            [
                1, 2, 3, 4, 5, 6, 7, 8, 17, 18, 19, 20, 21, 22, 23, 24, 33, 34, 35, 36, 49, 50, 51,
                52, 65, 66, 67, 68, 81, 82, 97, 98, 113, 114, 115, 116, 129, 130, 131, 132, 145,
                146, 147, 148,
            ]
        );
    }
}
