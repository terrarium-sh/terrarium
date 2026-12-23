use std::ops::Range as ByteRange;

use terra_device_transport::{
    DeviceError, GuestBytes, MmioTransport, RequestDevice, SPLIT_RING_DESC_F_WRITE,
    SplitRingDescriptor, VIRTIO_F_VERSION_1, memory,
};

use crate::terra::mem::host;

const REPORT: usize = 2;
const QUEUE_COUNT: u16 = 3;
const VIRTIO_BALLOON_F_PAGE_POISON: u64 = 1 << 4;
const VIRTIO_BALLOON_F_PAGE_REPORTING: u64 = 1 << 5;
const HOST_FEATURES: u64 =
    VIRTIO_F_VERSION_1 | VIRTIO_BALLOON_F_PAGE_POISON | VIRTIO_BALLOON_F_PAGE_REPORTING;
const CONFIG_BASE: u64 = 0x100;
const CONFIG_BYTES: usize = 16;
const CONFIG_ACTUAL: ByteRange<usize> = 4..8;
const CONFIG_POISON: ByteRange<usize> = 12..16;

pub static DEVICE: RequestDevice = RequestDevice::new();

/// Writes `num_pages`/`actual` or `poison_val`, the only driver-writable config fields.
fn config_write(config: &mut [u8], offset: u64, data: &[u8]) -> Result<(), DeviceError> {
    let start = usize::try_from(offset).map_err(|_| DeviceError::BadLen)?;
    let field = start..start.checked_add(data.len()).ok_or(DeviceError::BadLen)?;
    let is_writable = [CONFIG_ACTUAL, CONFIG_POISON]
        .iter()
        .any(|writable| writable.start <= field.start && field.end <= writable.end);
    if !is_writable || !matches!(data.len(), 1 | 2 | 4) {
        return Err(DeviceError::BadLen);
    }
    config[field].copy_from_slice(data);
    Ok(())
}

fn poison_is_zero(config: &[u8]) -> bool {
    config
        .get(CONFIG_POISON)
        .is_some_and(|poison| poison.iter().all(|byte| *byte == 0))
}

/// Offers the free pages of a report to the host, which checks them.
fn discard_report(pages: &[SplitRingDescriptor]) {
    // A nonzero poison value means freed pages must keep it, so discarding would zero them.
    let may_zero = DEVICE.mmio(|mmio| poison_is_zero(mmio.config())) == Ok(true);
    if may_zero
        && pages
            .iter()
            .all(|page| page.flags & SPLIT_RING_DESC_F_WRITE != 0)
    {
        host::discard(&GuestBytes::new(pages).ranges());
    }
}

pub fn configure() {
    let config = vec![0; CONFIG_BYTES];
    DEVICE.configure(
        MmioTransport::new(memory::address_limit(), 5, HOST_FEATURES, config)
            .with_queue_count(QUEUE_COUNT),
    );
}

pub fn mmio_write(addr: u64, width: u8, value: u64) -> Result<(), DeviceError> {
    let Some(offset) = addr.checked_sub(CONFIG_BASE) else {
        return DEVICE.mmio_write(addr, width, value);
    };
    let bytes = value.to_le_bytes();
    let data = bytes.get(..usize::from(width)).ok_or(DeviceError::BadLen)?;
    DEVICE.mmio(|mmio| config_write(mmio.config_mut(), offset, data))?
}

pub async fn run() {
    DEVICE
        .serve(1, async |queue, buffers| {
            if queue == REPORT {
                discard_report(&buffers);
            }
            0
        })
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_writes_reach_only_driver_fields_and_read_back_through_the_transport() {
        assert_ne!(HOST_FEATURES & VIRTIO_BALLOON_F_PAGE_POISON, 0);
        let mut mmio = MmioTransport::new(0, 5, HOST_FEATURES, vec![0; CONFIG_BYTES]);
        assert!(poison_is_zero(mmio.config()));
        let actual = CONFIG_ACTUAL.start as u64;
        let poison = CONFIG_POISON.start as u64;
        for offset in [actual, actual + 1, poison] {
            assert_eq!(config_write(mmio.config_mut(), offset, &[0]), Ok(()));
        }
        assert_eq!(
            config_write(mmio.config_mut(), actual, &[1, 2, 3, 4]),
            Ok(())
        );
        assert_eq!(mmio.read(CONFIG_BASE + actual, 4), Ok(0x0403_0201));
        assert_eq!(
            config_write(mmio.config_mut(), poison + 1, &[0xaa, 0xbb]),
            Ok(())
        );
        assert_eq!(mmio.read(CONFIG_BASE + poison, 4), Ok(0x00bb_aa00));
        assert!(!poison_is_zero(mmio.config()));
        assert_eq!(config_write(mmio.config_mut(), poison, &[0; 4]), Ok(()));
        assert!(poison_is_zero(mmio.config()));
        for (offset, data) in [
            (poison, &[0; 8][..]),
            (actual + 3, &[0, 0][..]),
            (0, &[0; 4][..]),
            (u64::MAX, &[0, 0][..]),
            (poison, &[0; 3][..]),
        ] {
            assert_eq!(
                config_write(mmio.config_mut(), offset, data),
                Err(DeviceError::BadLen),
                "{offset:#x} {data:?}"
            );
        }
    }
}
