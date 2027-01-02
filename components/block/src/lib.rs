#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

#[allow(unsafe_code, clippy::same_length_and_capacity)]
mod bindings {
    wit_bindgen::generate!({
        world: "block-device",
        path: "wit",
        generate_all,
        with: {
            "terra:host/memory@0.1.0": terra_device_transport::memory,
            "terra:host/interrupt@0.1.0": terra_device_transport::interrupt,
            "terra:mmio/types@0.1.0": terra_device_transport::types,
        },
    });
}

mod messages;

use bindings::exports::terra::host::device_api::Guest;
use bindings::{terra::host::disk, wit_stream};
use messages::{Config, DiscardRange, RequestHeader};
use terra_device_transport::{
    DeviceError, GUEST_COPIES, GuestBytes, MmioTransport, REG_STATUS, RequestDevice,
    SPLIT_RING_DESC_F_WRITE, SplitRingDescriptor, VIRTIO_F_VERSION_1, memory, read,
    read_guest_bytes,
};
use zerocopy::{FromBytes, IntoBytes};

terra_device_transport::mmio_device!(
    Block,
    |offset, width| DEVICE.mmio_read(offset, width),
    |offset, width, value| DEVICE.mmio_write(offset, width, value),
    close
);

const SECTOR_BYTES: u64 = 512;
const STATUS_OK: u8 = 0;
const STATUS_IOERR: u8 = 1;
const STATUS_UNSUPP: u8 = 2;
const T_IN: u32 = 0;
const T_OUT: u32 = 1;
const T_FLUSH: u32 = 4;
const T_DISCARD: u32 = 11;
const VIRTIO_BLK_F_SIZE_MAX: u32 = 1;
const VIRTIO_BLK_F_SEG_MAX: u32 = 2;
const VIRTIO_BLK_F_RO: u32 = 5;
const VIRTIO_BLK_F_FLUSH: u32 = 9;
const VIRTIO_BLK_F_TOPOLOGY: u32 = 10;
const VIRTIO_BLK_F_DISCARD: u32 = 13;
/// One page, so a request holds the full transfer limit however its pages are scattered.
const MAX_SEGMENT_BYTES: u64 = terra_limits::RAM_PAGE_SIZE;
const MAX_DISCARD: u64 = terra_limits::MAX_GUEST_DISCARD_BYTES;
const MAX_RANGES: usize = terra_limits::MAX_GUEST_TRANSFER_RANGES;
/// Linux reads ahead twice this. Without it, Linux reads 8 MiB ahead, as it takes a virtio disk for a
/// spinning one, and fills the guest's memory with pages nobody asked for.
const OPTIMAL_BYTES: u64 = terra_limits::MAX_GUEST_TRANSFER_BYTES;

fn build_block_configuration(capacity: u64, readonly: bool) -> Result<(u64, Vec<u8>), DeviceError> {
    let to_u32 = |value: u64| u32::try_from(value).map_err(|_| DeviceError::TooLarge);
    let mut config = Config {
        capacity: capacity / SECTOR_BYTES,
        size_max: to_u32(MAX_SEGMENT_BYTES)?,
        seg_max: to_u32(MAX_RANGES as u64)?,
        opt_io_size: to_u32(OPTIMAL_BYTES / SECTOR_BYTES)?,
        ..Config::default()
    };
    let mut features = (1u64 << VIRTIO_BLK_F_SIZE_MAX)
        | (1u64 << VIRTIO_BLK_F_SEG_MAX)
        | (1u64 << VIRTIO_BLK_F_FLUSH)
        | (1u64 << VIRTIO_BLK_F_TOPOLOGY)
        | VIRTIO_F_VERSION_1;
    if readonly {
        features |= 1u64 << VIRTIO_BLK_F_RO;
    } else {
        features |= 1u64 << VIRTIO_BLK_F_DISCARD;
        config.max_discard_sectors = to_u32(MAX_DISCARD / SECTOR_BYTES)?;
        config.max_discard_seg = 1;
        config.discard_sector_alignment = 1;
    }
    Ok((features, config.as_bytes().to_vec()))
}

fn parse_discard_range(bytes: &[u8], capacity: u64) -> Result<(u64, u64), u8> {
    let range = DiscardRange::read_from_bytes(bytes).map_err(|_| STATUS_IOERR)?;
    if range.flags != 0 {
        return Err(STATUS_UNSUPP);
    }
    let sectors = u64::from(range.num_sectors);
    if sectors > MAX_DISCARD / SECTOR_BYTES {
        return Err(STATUS_IOERR);
    }
    sector_start(
        range.sector,
        sectors.checked_mul(SECTOR_BYTES).ok_or(STATUS_IOERR)?,
        capacity,
    )
    .map(|offset| (offset, sectors * SECTOR_BYTES))
    .ok_or(STATUS_IOERR)
}

static DEVICE: RequestDevice = RequestDevice::new();

fn sector_start(sector: u64, total: u64, capacity: u64) -> Option<u64> {
    let start = sector.checked_mul(SECTOR_BYTES)?;
    let end = start.checked_add(total)?;
    if total == 0 || !total.is_multiple_of(SECTOR_BYTES) || end > capacity {
        return None;
    }
    Some(start)
}

fn read_request_header(descriptor: &SplitRingDescriptor) -> Result<RequestHeader, u8> {
    const HEADER_BYTES: usize = size_of::<RequestHeader>();
    if (descriptor.len as usize) < HEADER_BYTES || descriptor.flags & SPLIT_RING_DESC_F_WRITE != 0 {
        return Err(STATUS_IOERR);
    }
    let bytes = read(descriptor.addr, HEADER_BYTES as u64).map_err(|_| STATUS_IOERR)?;
    RequestHeader::read_from_bytes(&bytes).map_err(|_| STATUS_IOERR)
}

async fn answer(_queue: usize, buffers: Vec<SplitRingDescriptor>) -> u32 {
    let [header, data @ .., status] = buffers.as_slice() else {
        return 0;
    };
    if status.len != 1 || status.flags & SPLIT_RING_DESC_F_WRITE == 0 {
        return 0;
    }
    let (code, data_len) = match execute(header, data).await {
        Ok(data_len) => (STATUS_OK, data_len),
        Err(code) => (code, 0),
    };
    let status = GuestBytes::new(std::slice::from_ref(status));
    DEVICE
        .write_reply(status, &[code])
        .map_or(0, |()| data_len + 1)
}

/// Runs one request and returns how many data bytes the guest got, or the status that refuses it.
async fn execute(header: &SplitRingDescriptor, data: &[SplitRingDescriptor]) -> Result<u32, u8> {
    let RequestHeader { type_, sector, .. } = read_request_header(header)?;
    let is_guest_filled = !matches!(type_, T_OUT | T_DISCARD);
    if data
        .iter()
        .any(|part| (part.flags & SPLIT_RING_DESC_F_WRITE != 0) != is_guest_filled)
    {
        return Err(STATUS_IOERR);
    }
    let guest = GuestBytes::new(data);
    let disk_offset = || sector_start(sector, guest.len(), disk::capacity()).ok_or(STATUS_IOERR);
    let (outcome, filled) = match type_ {
        T_IN => {
            let copy = disk::read_into_guest(disk_offset()?, guest.ranges());
            (DEVICE.copy(copy).await, guest.len())
        }
        T_OUT => {
            let copy = disk::write_from_guest(disk_offset()?, guest.ranges());
            (DEVICE.copy(copy).await, 0)
        }
        T_FLUSH if sector == 0 && guest.is_empty() => (Some(disk::sync().await), 0),
        T_FLUSH => (None, 0),
        T_DISCARD => {
            let bytes = read_guest_bytes(guest).map_err(|_| STATUS_IOERR)?;
            let (offset, len) = parse_discard_range(&bytes, disk::capacity())?;
            (Some(disk::discard(offset, len).await), 0)
        }
        _ => return Err(STATUS_UNSUPP),
    };
    match outcome {
        Some(Ok(())) => u32::try_from(filled).map_err(|_| STATUS_IOERR),
        Some(Err(())) | None => Err(STATUS_IOERR),
    }
}

async fn close() -> Result<(), DeviceError> {
    // Resetting first lets running writes finish before the sync that makes them durable.
    let _ = DEVICE.mmio_write(REG_STATUS, 4, 0);
    GUEST_COPIES.wait_finished().await;
    DEVICE.close();
    disk::sync().await.map_err(|()| DeviceError::Io)
}

struct Block;

impl Guest for Block {
    #[allow(clippy::unused_async_trait_impl)]
    async fn configure(readonly: bool) -> Result<(), DeviceError> {
        let (features, config) = build_block_configuration(disk::capacity(), readonly)?;
        let limit = memory::address_limit();
        DEVICE.configure(MmioTransport::new(limit, 2, features, config));
        Ok(())
    }

    async fn run() -> Result<(), DeviceError> {
        DEVICE
            .serve(terra_limits::MAX_ACTIVE_DISK_REQUESTS, answer)
            .await;
        Ok(())
    }
}

#[cfg(kani)]
mod proofs;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writable_configuration_advertises_one_bounded_discard_segment() {
        let (features, config) = build_block_configuration(16 * 1024, false).unwrap();
        assert_ne!(features & (1 << VIRTIO_BLK_F_DISCARD), 0);
        let read_u32 =
            |offset: usize| u32::from_le_bytes(config[offset..offset + 4].try_into().unwrap());
        let limits = [
            MAX_SEGMENT_BYTES,
            MAX_RANGES as u64,
            OPTIMAL_BYTES / SECTOR_BYTES,
        ];
        assert_eq!([8, 12, 28].map(read_u32).map(u64::from), limits);
        let discard = [MAX_DISCARD / SECTOR_BYTES, 1, 1];
        assert_eq!([36, 40, 44].map(read_u32).map(u64::from), discard);
        let (readonly_features, _) = build_block_configuration(16 * 1024, true).unwrap();
        assert_eq!(readonly_features & (1 << VIRTIO_BLK_F_DISCARD), 0);
    }
}
