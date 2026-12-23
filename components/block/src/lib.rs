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

use bindings::exports::terra::host::device_api::Guest;
use bindings::{exports, terra::host::disk, wit_stream};
use terra_device_transport::{
    DeviceError, GUEST_COPIES, GuestBytes, MmioTransport, REG_STATUS, RequestDevice,
    SPLIT_RING_DESC_F_WRITE, SplitRingDescriptor, VIRTIO_F_VERSION_1, memory, read,
    read_guest_bytes,
    types::{Reply, Request},
};

mod mmio {
    use super::{DEVICE, close};

    terra_device_transport::mmio_device!(
        |offset, width| DEVICE.mmio_read(offset, width),
        |offset, width, value| DEVICE.mmio_write(offset, width, value),
        close
    );
}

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
const CONFIG_SIZE_MAX: usize = 8;
const CONFIG_SEG_MAX: usize = 12;
const CONFIG_OPT_IO_SIZE: usize = 28;
const CONFIG_MAX_DISCARD_SECTORS: usize = 36;
const CONFIG_MAX_DISCARD_SEG: usize = 40;
const CONFIG_DISCARD_SECTOR_ALIGNMENT: usize = 44;
const CONFIG_BYTES: usize = 48;
/// One page, so a request holds the full transfer limit however its pages are scattered.
const MAX_SEGMENT_BYTES: u64 = terra_limits::RAM_PAGE_SIZE;
const MAX_DISCARD: u64 = terra_limits::MAX_GUEST_DISCARD_BYTES;
const MAX_RANGES: usize = terra_limits::MAX_GUEST_TRANSFER_RANGES;
/// Linux reads ahead twice this. Without it, Linux reads 8 MiB ahead, as it takes a virtio disk for a
/// spinning one, and fills the guest's memory with pages nobody asked for.
const OPTIMAL_BYTES: u64 = terra_limits::MAX_GUEST_TRANSFER_BYTES;
const DISCARD_BYTES: usize = 16;
const DISCARD_SECTOR_ALIGNMENT: u32 = 1;

fn build_block_configuration(capacity: u64, readonly: bool) -> Result<(u64, Vec<u8>), DeviceError> {
    let mut config = vec![0u8; CONFIG_BYTES];
    config[..8].copy_from_slice(&(capacity / SECTOR_BYTES).to_le_bytes());
    let mut set = |offset: usize, value: u64| {
        let value = u32::try_from(value).map_err(|_| DeviceError::TooLarge)?;
        config[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        Ok::<_, DeviceError>(())
    };
    set(CONFIG_SIZE_MAX, MAX_SEGMENT_BYTES)?;
    set(CONFIG_SEG_MAX, MAX_RANGES as u64)?;
    set(CONFIG_OPT_IO_SIZE, OPTIMAL_BYTES / SECTOR_BYTES)?;
    let mut features = (1u64 << VIRTIO_BLK_F_SIZE_MAX)
        | (1u64 << VIRTIO_BLK_F_SEG_MAX)
        | (1u64 << VIRTIO_BLK_F_FLUSH)
        | (1u64 << VIRTIO_BLK_F_TOPOLOGY)
        | VIRTIO_F_VERSION_1;
    if readonly {
        features |= 1u64 << VIRTIO_BLK_F_RO;
    } else {
        features |= 1u64 << VIRTIO_BLK_F_DISCARD;
        set(CONFIG_MAX_DISCARD_SECTORS, MAX_DISCARD / SECTOR_BYTES)?;
        set(CONFIG_MAX_DISCARD_SEG, 1)?;
        set(
            CONFIG_DISCARD_SECTOR_ALIGNMENT,
            DISCARD_SECTOR_ALIGNMENT.into(),
        )?;
    }
    Ok((features, config))
}

fn parse_discard_range(bytes: &[u8], capacity: u64) -> Result<(u64, u64), u8> {
    let bytes: &[u8; DISCARD_BYTES] = bytes.try_into().map_err(|_| STATUS_IOERR)?;
    let sector = u64::from_le_bytes(bytes[..8].try_into().map_err(|_| STATUS_IOERR)?);
    let sectors = u64::from(u32::from_le_bytes(
        bytes[8..12].try_into().map_err(|_| STATUS_IOERR)?,
    ));
    let flags = u32::from_le_bytes(bytes[12..].try_into().map_err(|_| STATUS_IOERR)?);
    if flags != 0 {
        return Err(STATUS_UNSUPP);
    }
    if sectors > MAX_DISCARD / SECTOR_BYTES {
        return Err(STATUS_IOERR);
    }
    sector_start(
        sector,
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

fn request_type(header: &SplitRingDescriptor) -> Result<(u32, u64), u8> {
    if header.len < 16 || header.flags & SPLIT_RING_DESC_F_WRITE != 0 {
        return Err(STATUS_IOERR);
    }
    let bytes = read(header.addr, 16).map_err(|_| STATUS_IOERR)?;
    Ok((
        u32::from_le_bytes(bytes[0..4].try_into().map_err(|_| STATUS_IOERR)?),
        u64::from_le_bytes(bytes[8..16].try_into().map_err(|_| STATUS_IOERR)?),
    ))
}

/// Answers one request and returns how many bytes of its buffers were written.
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
    let (request_type, sector) = request_type(header)?;
    let is_guest_filled = !matches!(request_type, T_OUT | T_DISCARD);
    if data
        .iter()
        .any(|part| (part.flags & SPLIT_RING_DESC_F_WRITE != 0) != is_guest_filled)
    {
        return Err(STATUS_IOERR);
    }
    let guest = GuestBytes::new(data);
    let disk_offset = || sector_start(sector, guest.len(), disk::capacity()).ok_or(STATUS_IOERR);
    let (outcome, filled) = match request_type {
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

impl exports::terra::mmio::device::Guest for Block {
    async fn serve(
        requests: wit_bindgen::rt::async_support::StreamReader<Request>,
    ) -> wit_bindgen::rt::async_support::StreamReader<Reply> {
        mmio::serve(requests).await
    }
}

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

#[cfg(target_arch = "wasm32")]
#[allow(unsafe_code)]
mod component_export {
    use super::{Block, bindings};

    bindings::export!(Block with_types_in bindings);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn discard_segment(sector: u64, sectors: u32, flags: u32) -> [u8; DISCARD_BYTES] {
        let mut bytes = [0; DISCARD_BYTES];
        bytes[..8].copy_from_slice(&sector.to_le_bytes());
        bytes[8..12].copy_from_slice(&sectors.to_le_bytes());
        bytes[12..].copy_from_slice(&flags.to_le_bytes());
        bytes
    }

    #[test]
    fn writable_configuration_advertises_one_bounded_discard_segment() {
        let (features, config) = build_block_configuration(16 * 1024, false).unwrap();
        assert_ne!(features & (1 << VIRTIO_BLK_F_DISCARD), 0);
        assert_eq!(
            u32::from_le_bytes(
                config[CONFIG_MAX_DISCARD_SECTORS..CONFIG_MAX_DISCARD_SECTORS + 4]
                    .try_into()
                    .unwrap()
            ),
            u32::try_from(MAX_DISCARD / SECTOR_BYTES).unwrap()
        );
        assert_eq!(
            u32::from_le_bytes(
                config[CONFIG_MAX_DISCARD_SEG..CONFIG_MAX_DISCARD_SEG + 4]
                    .try_into()
                    .unwrap()
            ),
            1
        );
        assert_eq!(
            u32::from_le_bytes(
                config[CONFIG_DISCARD_SECTOR_ALIGNMENT..CONFIG_DISCARD_SECTOR_ALIGNMENT + 4]
                    .try_into()
                    .unwrap()
            ),
            DISCARD_SECTOR_ALIGNMENT
        );
        let (readonly_features, _) = build_block_configuration(16 * 1024, true).unwrap();
        assert_eq!(readonly_features & (1 << VIRTIO_BLK_F_DISCARD), 0);
    }

    #[test]
    fn parse_discard_range_rejects_invalid_segment() {
        assert_eq!(
            parse_discard_range(&discard_segment(2, 4, 0), 16 * 512),
            Ok((1024, 2048))
        );
        assert_eq!(
            parse_discard_range(&discard_segment(0, 0, 0), 16 * 512),
            Err(STATUS_IOERR)
        );
        assert_eq!(
            parse_discard_range(&discard_segment(0, 1, 1), 16 * 512),
            Err(STATUS_UNSUPP)
        );
        assert_eq!(
            parse_discard_range(&discard_segment(u64::MAX, 1, 0), u64::MAX),
            Err(STATUS_IOERR)
        );
        assert_eq!(
            parse_discard_range(
                &discard_segment(0, u32::try_from(MAX_DISCARD / SECTOR_BYTES).unwrap() + 1, 0),
                u64::MAX,
            ),
            Err(STATUS_IOERR)
        );
        assert_eq!(
            parse_discard_range(&discard_segment(15, 2, 0), 16 * 512),
            Err(STATUS_IOERR)
        );
        assert_eq!(parse_discard_range(&[0; 15], 16 * 512), Err(STATUS_IOERR));
    }
}
