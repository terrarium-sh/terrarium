//! Portable modern virtio-MMIO transport state.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};

use futures::task::AtomicWaker;

pub use bindings::terra::{host::interrupt, host::memory, mmio::types};
pub use memory::GuestRange;
pub use types::DeviceError;

/// The interfaces every device component imports.
#[allow(unsafe_code, clippy::same_length_and_capacity)]
mod bindings {
    wit_bindgen::generate!({
        inline: "
            package terra:device-transport;
            world device {
                import terra:host/memory@0.1.0;
                import terra:host/interrupt@0.1.0;
                import terra:mmio/types@0.1.0;
            }
        ",
        path: "../wit/terra",
        generate_all,
        additional_derives: [PartialEq, Eq],
    });
}

/// Coalesced work bits and closure notification for one waiting task.
#[derive(Default)]
pub struct Doorbell {
    bits: AtomicU32,
    closed: AtomicBool,
    waker: AtomicWaker,
}

impl Doorbell {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            bits: AtomicU32::new(0),
            closed: AtomicBool::new(false),
            waker: AtomicWaker::new(),
        }
    }

    pub fn ring(&self, bits: u32) {
        self.bits.fetch_or(bits, Ordering::Release);
        self.waker.wake();
    }

    /// Returns whether the doorbell was already closed.
    pub fn close(&self) -> bool {
        let was_closed = self.closed.swap(true, Ordering::AcqRel);
        self.waker.wake();
        was_closed
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn reset(&self) {
        self.clear();
        self.closed.store(false, Ordering::Release);
    }

    pub fn clear(&self) {
        self.bits.store(0, Ordering::Release);
    }

    #[must_use]
    pub fn take(&self) -> u32 {
        self.bits.swap(0, Ordering::AcqRel)
    }

    pub fn register(&self, waker: &Waker) {
        self.waker.register(waker);
    }

    pub fn poll_wait(&self, context: &mut Context<'_>) -> Poll<u32> {
        self.register(context.waker());
        let bits = self.take();
        if bits != 0 || self.is_closed() {
            Poll::Ready(bits)
        } else {
            Poll::Pending
        }
    }

    pub async fn wait(&self) -> u32 {
        std::future::poll_fn(|context| self.poll_wait(context)).await
    }
}

pub fn read(address: u64, len: u64) -> Result<Vec<u8>, DeviceError> {
    let source = GuestRange {
        offset: address,
        len,
    };
    memory::read(&[source]).map_err(|()| DeviceError::Unmapped)
}

pub fn write(address: u64, bytes: &[u8]) -> Result<(), DeviceError> {
    let target = GuestRange {
        offset: address,
        len: bytes.len() as u64,
    };
    memory::write(&[target], bytes).map_err(|()| DeviceError::Unmapped)
}

/// Reads an aligned ring index or flags.
pub fn read_u16(address: u64) -> Result<u16, DeviceError> {
    memory::read_u16(address).map_err(|()| DeviceError::Unmapped)
}

/// Bytes of a guest buffer that a descriptor chain scatters over guest RAM.
#[derive(Clone, Copy)]
pub struct GuestBytes<'a> {
    descriptors: &'a [SplitRingDescriptor],
    skip: u64,
    len: u64,
}

impl<'a> GuestBytes<'a> {
    #[must_use]
    pub fn new(descriptors: &'a [SplitRingDescriptor]) -> Self {
        Self {
            descriptors,
            skip: 0,
            len: descriptors
                .iter()
                .map(|descriptor| u64::from(descriptor.len))
                .sum(),
        }
    }

    #[must_use]
    pub fn len(self) -> u64 {
        self.len
    }

    #[must_use]
    pub fn is_empty(self) -> bool {
        self.len == 0
    }

    /// The first `at` bytes, or all when there are fewer, and the rest.
    #[must_use]
    pub fn split_at(self, at: u64) -> (Self, Self) {
        let at = at.min(self.len);
        let first = Self { len: at, ..self };
        let rest = Self {
            skip: self.skip + at,
            len: self.len - at,
            ..self
        };
        (first, rest)
    }

    /// Each contiguous piece, none of them empty.
    #[must_use]
    pub fn ranges(self) -> Vec<GuestRange> {
        let (mut skip, mut left) = (self.skip, self.len);
        let pieces = self.descriptors.iter().filter_map(|descriptor| {
            let start = skip.min(descriptor.len.into());
            let len = (u64::from(descriptor.len) - start).min(left);
            skip -= start;
            left -= len;
            // An address past the end of guest RAM stays there, so the host refuses it.
            let offset = descriptor.addr.saturating_add(start);
            (len != 0).then_some(GuestRange { offset, len })
        });
        pieces.collect()
    }
}

pub fn read_guest_bytes(source: GuestBytes<'_>) -> Result<Vec<u8>, DeviceError> {
    if source.is_empty() {
        return Ok(Vec::new());
    }
    memory::read(&source.ranges()).map_err(|()| DeviceError::Unmapped)
}

/// Writes all of `bytes` to the front of `target`; refused when they do not fit.
pub fn write_guest_bytes(target: GuestBytes<'_>, bytes: &[u8]) -> Result<(), DeviceError> {
    let (target, _) = target.split_at(bytes.len() as u64);
    memory::write(&target.ranges(), bytes).map_err(|()| DeviceError::Unmapped)
}

/// Host copies between guest RAM and a file or disk that are still running. The guest reuses its
/// buffers once a reset completes, so a reset waits for them.
pub struct GuestCopies {
    running: AtomicUsize,
    waker: AtomicWaker,
}

pub static GUEST_COPIES: GuestCopies = GuestCopies::new();

struct RunningCopy<'a>(&'a GuestCopies);

impl Drop for RunningCopy<'_> {
    fn drop(&mut self) {
        if self.0.running.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.waker.wake();
        }
    }
}

impl GuestCopies {
    const fn new() -> Self {
        Self {
            running: AtomicUsize::new(0),
            waker: AtomicWaker::new(),
        }
    }

    pub async fn track<T>(&self, copy: impl Future<Output = T>) -> T {
        self.running.fetch_add(1, Ordering::AcqRel);
        let _running = RunningCopy(self);
        copy.await
    }

    pub async fn wait_finished(&self) {
        std::future::poll_fn(|context| {
            self.waker.register(context.waker());
            if self.running.load(Ordering::Acquire) == 0 {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }
}

/// Withdraws an interrupt the guest has not answered.
pub fn clear_interrupt() {
    if cfg!(target_arch = "wasm32") {
        interrupt::clear();
    }
}

mod status {
    pub const RESET: u8 = 0;
    pub const ACKNOWLEDGE: u8 = 1;
    pub const DRIVER: u8 = 2;
    pub const DRIVER_OK: u8 = 4;
    pub const FEATURES_OK: u8 = 8;
    pub const DEVICE_NEEDS_RESET: u8 = 64;
    pub const FAILED: u8 = 128;
}

const MAGIC: u32 = 0x7472_6976;
const VERSION: u32 = 2;
const VENDOR_ID: u32 = 0x5445_5252;
pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;
const REGION_BYTES: u64 = 0x200;

impl From<MmioError> for DeviceError {
    fn from(error: MmioError) -> Self {
        match error {
            MmioError::Unmapped => Self::Unmapped,
            MmioError::BadQueue => Self::BadQueue,
            MmioError::NotReady => Self::NotReady,
            MmioError::BadLen
            | MmioError::Unaligned
            | MmioError::BadFeatures
            | MmioError::BadStatus
            | MmioError::ReadOnly => Self::BadLen,
        }
    }
}

impl From<SplitRingError> for DeviceError {
    fn from(error: SplitRingError) -> Self {
        match error {
            SplitRingError::BadDescriptor => Self::BadLen,
            SplitRingError::ChainTooLong => Self::TooLarge,
        }
    }
}

/// Adapts a device's operations to the MMIO request and reply streams.
// The stream constructors belong to the invoking component's bindings.
#[allow(clippy::crate_in_macro_def)]
#[macro_export]
macro_rules! mmio_device {
    ($read:path, $write:path, $reset:path, $close:path) => {
        use $crate::types::{DeviceError, Operation, Reply, Request};

        async fn handle(request: Request) -> (Reply, bool) {
            let terminal = matches!(request.operation, Operation::Close);
            let result: Result<u64, DeviceError> = match request.operation {
                Operation::Read => $read(request.offset, request.width),
                Operation::Write => {
                    let written = $write(request.offset, request.width, request.value);
                    if request.offset == $crate::REG_STATUS {
                        $crate::GUEST_COPIES.wait_finished().await;
                    }
                    written.map(|()| 0)
                }
                Operation::Reset => {
                    $reset();
                    $crate::GUEST_COPIES.wait_finished().await;
                    Ok(0)
                }
                Operation::Close => $close().await.map(|_| 0),
            };
            let (value, error) = match result {
                Ok(value) => (value, None),
                Err(error) => (0, Some(error)),
            };
            (
                Reply {
                    sequence: request.sequence,
                    value,
                    error,
                },
                terminal,
            )
        }

        pub async fn serve(
            requests: wit_bindgen::StreamReader<Request>,
        ) -> wit_bindgen::StreamReader<Reply> {
            let (mut writer, reader) = crate::wit_stream::new::<Reply>();
            wit_bindgen::spawn_local(async move {
                let mut requests = requests;
                while let Some(request) = requests.next().await {
                    let (reply, terminal) = handle(request).await;
                    if writer.write_one(reply).await.is_some() || terminal {
                        break;
                    }
                }
            });
            reader
        }
    };
}

pub fn resync_pending_queue_entries(next: &mut u16, available: u16, size: u16) -> u16 {
    let count = available.wrapping_sub(*next);
    if size != 0 && count <= size {
        count
    } else {
        *next = available;
        0
    }
}

/// Returns the published available index and the next descriptor head.
pub fn read_split_ring_available<E: From<MmioError>>(
    available_ring: u64,
    size: u16,
    next: &mut u16,
    read: impl Fn(u64) -> Result<u16, E>,
) -> Result<(u16, Option<u16>), E> {
    if size == 0 {
        return Err(MmioError::BadQueue.into());
    }
    let available = read(ring_address(available_ring, 2)?)?;
    if resync_pending_queue_entries(next, available, size) == 0 {
        return Ok((available, None));
    }
    let offset = 4 + u64::from(*next % size) * 2;
    read(ring_address(available_ring, offset)?).map(|head| (available, Some(head)))
}

pub fn complete_split_ring_entry<E: From<MmioError>>(
    used_ring: u64,
    size: u16,
    head: u16,
    len: u32,
    read: impl Fn(u64) -> Result<u16, E>,
    write: impl Fn(u64, &[u8]) -> Result<(), E>,
) -> Result<(), E> {
    if size == 0 {
        return Err(MmioError::BadQueue.into());
    }
    let index = read(ring_address(used_ring, 2)?)?;
    let slot = ring_address(used_ring, 4 + u64::from(index % size) * 8)?;
    let mut entry = [0; 8];
    entry[..4].copy_from_slice(&u32::from(head).to_le_bytes());
    entry[4..].copy_from_slice(&len.to_le_bytes());
    write(slot, &entry)?;
    write(
        ring_address(used_ring, 2)?,
        &index.wrapping_add(1).to_le_bytes(),
    )
}

fn ring_address(base: u64, offset: u64) -> Result<u64, MmioError> {
    base.checked_add(offset).ok_or(MmioError::Unmapped)
}

pub const SPLIT_RING_DESCRIPTOR_BYTES: usize = 16;
pub const SPLIT_RING_DESC_F_NEXT: u16 = 1;
pub const SPLIT_RING_DESC_F_WRITE: u16 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SplitRingDescriptor {
    pub addr: u64,
    pub len: u32,
    pub flags: u16,
    pub next: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitRingError {
    BadDescriptor,
    ChainTooLong,
}

pub fn split_ring_chain(
    table: &[u8],
    mut index: u16,
    size: u16,
    max_descriptors: usize,
    allowed_flags: u16,
) -> Result<Vec<SplitRingDescriptor>, SplitRingError> {
    if size == 0 || max_descriptors == 0 {
        return Err(SplitRingError::BadDescriptor);
    }
    let mut chain = Vec::with_capacity(max_descriptors);
    let mut visited = vec![false; usize::from(size)];
    for _ in 0..max_descriptors {
        if index >= size || visited[usize::from(index)] {
            return Err(SplitRingError::BadDescriptor);
        }
        visited[usize::from(index)] = true;
        let offset = usize::from(index) * SPLIT_RING_DESCRIPTOR_BYTES;
        let bytes: &[u8; SPLIT_RING_DESCRIPTOR_BYTES] = table
            .get(offset..offset + SPLIT_RING_DESCRIPTOR_BYTES)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or(SplitRingError::BadDescriptor)?;
        let &[
            a0,
            a1,
            a2,
            a3,
            a4,
            a5,
            a6,
            a7,
            l0,
            l1,
            l2,
            l3,
            f0,
            f1,
            n0,
            n1,
        ] = bytes;
        let flags = u16::from_le_bytes([f0, f1]);
        if flags & !allowed_flags != 0 {
            return Err(SplitRingError::BadDescriptor);
        }
        let descriptor = SplitRingDescriptor {
            addr: u64::from_le_bytes([a0, a1, a2, a3, a4, a5, a6, a7]),
            len: u32::from_le_bytes([l0, l1, l2, l3]),
            flags,
            next: u16::from_le_bytes([n0, n1]),
        };
        let has_next = descriptor.flags & SPLIT_RING_DESC_F_NEXT != 0;
        chain.push(descriptor);
        if !has_next {
            return Ok(chain);
        }
        if descriptor.next >= size || visited[usize::from(descriptor.next)] {
            return Err(SplitRingError::BadDescriptor);
        }
        index = descriptor.next;
    }
    Err(SplitRingError::ChainTooLong)
}

const MAGIC_VALUE: u64 = 0x000;
const REG_VERSION: u64 = 0x004;
const DEVICE_ID: u64 = 0x008;
const VENDOR: u64 = 0x00c;
const HOST_FEATURES: u64 = 0x010;
const HOST_FEATURES_SEL: u64 = 0x014;
const GUEST_FEATURES: u64 = 0x020;
const GUEST_FEATURES_SEL: u64 = 0x024;
const QUEUE_SEL: u64 = 0x030;
const QUEUE_NUM_MAX: u64 = 0x034;
const QUEUE_NUM: u64 = 0x038;
const QUEUE_READY: u64 = 0x044;
const QUEUE_NOTIFY: u64 = 0x050;
pub const REG_STATUS: u64 = 0x070;
const QUEUE_DESC_LOW: u64 = 0x080;
const QUEUE_DESC_HIGH: u64 = 0x084;
const QUEUE_AVAIL_LOW: u64 = 0x090;
const QUEUE_AVAIL_HIGH: u64 = 0x094;
const QUEUE_USED_LOW: u64 = 0x0a0;
const QUEUE_USED_HIGH: u64 = 0x0a4;
const CONFIG_GENERATION: u64 = 0x0fc;
const CONFIG_BASE: u64 = 0x100;
const MAX_QUEUE_SIZE: u16 = 32_768;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOutcome {
    None,
    QueueNotify(u16),
    Reset,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MmioError {
    Unmapped,
    BadLen,
    Unaligned,
    BadFeatures,
    BadStatus,
    BadQueue,
    NotReady,
    ReadOnly,
}

#[derive(Clone, Copy, Default)]
struct QueueRegs {
    num: u16,
    ready: bool,
    desc: u64,
    avail: u64,
    used: u64,
}

/// A device's modern virtio-MMIO state.
pub struct MmioTransport {
    ram_size: u64,
    device_id: u32,
    host_features: u64,
    guest_features: u64,
    feature_sel: u32,
    status: u8,
    queue_max: u16,
    selected: usize,
    queues: Vec<QueueRegs>,
    config: Vec<u8>,
}

impl MmioTransport {
    #[must_use]
    pub fn new(
        ram_size: u64,
        device_id: u32,
        host_features: u64,
        queue_max: u16,
        config: Vec<u8>,
    ) -> Self {
        Self {
            ram_size,
            device_id,
            host_features,
            guest_features: 0,
            feature_sel: 0,
            status: 0,
            queue_max,
            selected: 0,
            queues: vec![QueueRegs::default()],
            config,
        }
    }

    #[must_use]
    pub fn with_queue_count(mut self, count: u16) -> Self {
        self.queues = vec![QueueRegs::default(); usize::from(count.max(1))];
        self
    }
    #[must_use]
    pub fn negotiated(&self) -> u64 {
        self.guest_features & self.host_features
    }
    /// Device config space; MMIO writes to it are refused, so writable fields go through here.
    pub fn config_mut(&mut self) -> &mut [u8] {
        &mut self.config
    }
    #[must_use]
    pub fn config(&self) -> &[u8] {
        &self.config
    }
    #[must_use]
    pub fn queue_addrs_for(&self, queue: usize) -> Option<(u64, u64, u64, u16)> {
        let r = self.queues.get(queue)?;
        r.ready.then_some((r.desc, r.avail, r.used, r.num))
    }
    fn check(offset: u64, width: u8) -> Result<(), MmioError> {
        if !matches!(width, 1 | 2 | 4 | 8) {
            return Err(MmioError::BadLen);
        }
        let end = offset
            .checked_add(u64::from(width))
            .ok_or(MmioError::Unmapped)?;
        if offset >= REGION_BYTES || end > REGION_BYTES {
            return Err(MmioError::Unmapped);
        }
        if !offset.is_multiple_of(4) && offset < CONFIG_BASE {
            return Err(MmioError::Unaligned);
        }
        Ok(())
    }

    pub fn read(&self, offset: u64, width: u8) -> Result<u64, MmioError> {
        Self::check(offset, width)?;
        if offset < CONFIG_BASE && offset != REG_STATUS && width != 4 {
            return Err(MmioError::BadLen);
        }
        let value = match offset {
            MAGIC_VALUE => MAGIC,
            REG_VERSION => VERSION,
            DEVICE_ID => self.device_id,
            VENDOR => VENDOR_ID,
            HOST_FEATURES => self.feature_word(self.host_features)?,
            GUEST_FEATURES => self.feature_word(self.guest_features)?,
            QUEUE_NUM_MAX => u32::from(self.queue_max),
            QUEUE_NUM => u32::from(self.selected_regs().num),
            QUEUE_READY => u32::from(self.selected_regs().ready),
            REG_STATUS if width == 1 || width == 4 => u32::from(self.status),
            CONFIG_GENERATION => 0,
            _ if offset >= CONFIG_BASE => return self.config_read(offset - CONFIG_BASE, width),
            _ => return Err(MmioError::Unmapped),
        };
        Ok(u64::from(value))
    }

    fn feature_word(&self, features: u64) -> Result<u32, MmioError> {
        match self.feature_sel {
            0 => u32::try_from(features & u64::from(u32::MAX)).map_err(|_| MmioError::BadFeatures),
            1 => u32::try_from(features >> 32).map_err(|_| MmioError::BadFeatures),
            _ => Err(MmioError::BadFeatures),
        }
    }
    fn config_read(&self, offset: u64, width: u8) -> Result<u64, MmioError> {
        if !matches!(width, 1 | 2 | 4) {
            return Err(MmioError::BadLen);
        }
        let offset = usize::try_from(offset).map_err(|_| MmioError::Unmapped)?;
        let end = offset
            .checked_add(usize::from(width))
            .ok_or(MmioError::Unmapped)?;
        let bytes = self.config.get(offset..end).ok_or(MmioError::Unmapped)?;
        let mut value = [0; 8];
        value[..bytes.len()].copy_from_slice(bytes);
        Ok(u64::from_le_bytes(value))
    }

    pub fn write(&mut self, offset: u64, width: u8, value: u64) -> Result<WriteOutcome, MmioError> {
        Self::check(offset, width)?;
        if offset < CONFIG_BASE && offset != REG_STATUS && width != 4 {
            return Err(MmioError::Unmapped);
        }
        let word = u32::try_from(value & u64::from(u32::MAX)).map_err(|_| MmioError::BadLen)?;
        match offset {
            HOST_FEATURES_SEL | GUEST_FEATURES_SEL => {
                let selected = word;
                if selected > 1 {
                    return Err(MmioError::BadFeatures);
                }
                self.feature_sel = selected;
            }
            GUEST_FEATURES => {
                let value = u64::from(word);
                let features = match self.feature_sel {
                    0 => self.guest_features & 0xffff_ffff_0000_0000 | value,
                    1 => self.guest_features & 0xffff_ffff | value << 32,
                    _ => return Err(MmioError::BadFeatures),
                };
                if features & !self.host_features != 0 {
                    return Err(MmioError::BadFeatures);
                }
                self.guest_features = features;
            }
            QUEUE_SEL => {
                let selected = usize::try_from(word).map_err(|_| MmioError::BadQueue)?;
                if selected >= self.queues.len() {
                    return Err(MmioError::BadQueue);
                }
                self.selected = selected;
            }
            QUEUE_NUM => {
                let num = u16::try_from(word).map_err(|_| MmioError::BadQueue)?;
                if self.selected_regs().ready || !valid_queue_size(self.queue_max, num) {
                    return Err(MmioError::BadQueue);
                }
                self.selected_regs_mut()?.num = num;
            }
            QUEUE_READY => match word {
                0 => self.selected_regs_mut()?.ready = false,
                1 => self.arm_queue()?,
                _ => return Err(MmioError::BadQueue),
            },
            QUEUE_NOTIFY => {
                let bell = self.ring_bell(word)?;
                return Ok(WriteOutcome::QueueNotify(bell));
            }
            REG_STATUS if width == 1 || width == 4 => {
                self.status = drive_status(self.status, value.to_le_bytes()[0])?;
                if self.status == 0 || self.status & status::FAILED != 0 {
                    self.reset_device();
                    return Ok(WriteOutcome::Reset);
                }
            }
            QUEUE_DESC_LOW | QUEUE_DESC_HIGH => {
                self.update_addr(|r| &mut r.desc, word, offset == QUEUE_DESC_HIGH)?;
            }
            QUEUE_AVAIL_LOW | QUEUE_AVAIL_HIGH => {
                self.update_addr(|r| &mut r.avail, word, offset == QUEUE_AVAIL_HIGH)?;
            }
            QUEUE_USED_LOW | QUEUE_USED_HIGH => {
                self.update_addr(|r| &mut r.used, word, offset == QUEUE_USED_HIGH)?;
            }
            _ if offset >= CONFIG_BASE => return Err(MmioError::ReadOnly),
            _ => return Err(MmioError::Unmapped),
        }
        Ok(WriteOutcome::None)
    }

    fn update_addr(
        &mut self,
        field: impl FnOnce(&mut QueueRegs) -> &mut u64,
        value: u32,
        high: bool,
    ) -> Result<(), MmioError> {
        let regs = self.selected_regs_mut()?;
        if regs.ready {
            return Err(MmioError::BadQueue);
        }
        let addr = field(regs);
        *addr = if high {
            *addr & 0xffff_ffff | u64::from(value) << 32
        } else {
            *addr & 0xffff_ffff_0000_0000 | u64::from(value)
        };
        Ok(())
    }
    fn selected_regs(&self) -> QueueRegs {
        self.queues.get(self.selected).copied().unwrap_or_default()
    }
    fn selected_regs_mut(&mut self) -> Result<&mut QueueRegs, MmioError> {
        self.queues
            .get_mut(self.selected)
            .ok_or(MmioError::BadQueue)
    }
    fn ring_bell(&self, value: u32) -> Result<u16, MmioError> {
        let queue = u16::try_from(value).map_err(|_| MmioError::BadQueue)?;
        let regs = self
            .queues
            .get(usize::from(queue))
            .ok_or(MmioError::BadQueue)?;
        if !regs.ready {
            return Err(MmioError::NotReady);
        }
        Ok(queue)
    }
    fn arm_queue(&mut self) -> Result<(), MmioError> {
        let ram_size = self.ram_size;
        let r = self.selected_regs_mut()?;
        let size = u64::from(r.num);
        let rings = [
            (r.desc, 16, size * SPLIT_RING_DESCRIPTOR_BYTES as u64),
            (r.avail, 2, 4 + size * 2),
            (r.used, 4, 4 + size * 8),
        ];
        if r.num == 0
            || rings
                .into_iter()
                .any(|(addr, alignment, len): (u64, u64, u64)| {
                    addr == 0
                        || !addr.is_multiple_of(alignment)
                        || addr.checked_add(len).is_none_or(|end| end > ram_size)
                })
        {
            return Err(MmioError::BadQueue);
        }
        r.ready = true;
        Ok(())
    }
    fn reset_device(&mut self) {
        self.queues.fill(QueueRegs::default());
        self.selected = 0;
        self.guest_features = 0;
        clear_interrupt();
    }

    /// Interrupts the guest for used-ring entries the caller has already published.
    pub fn signal_used(&self) {
        if cfg!(target_arch = "wasm32") && self.is_driver_running() {
            interrupt::raise();
        }
    }

    fn is_driver_running(&self) -> bool {
        self.status & (status::DRIVER_OK | status::FAILED) == status::DRIVER_OK
    }
}

fn valid_queue_size(max: u16, size: u16) -> bool {
    max != 0
        && max <= MAX_QUEUE_SIZE
        && max.is_power_of_two()
        && size != 0
        && size <= max
        && size.is_power_of_two()
}

fn drive_status(current: u8, written: u8) -> Result<u8, MmioError> {
    if written == status::RESET || written == current {
        return Ok(written);
    }
    if current & status::FAILED != 0 || written & status::DEVICE_NEEDS_RESET != 0 {
        return Err(MmioError::BadStatus);
    }
    if written & status::FAILED != 0 {
        return Ok(current | status::FAILED);
    }
    let steps = [
        status::ACKNOWLEDGE,
        status::DRIVER,
        status::FEATURES_OK,
        status::DRIVER_OK,
    ];
    let Some(next) = steps.into_iter().find(|bit| current & bit == 0) else {
        return Err(MmioError::BadStatus);
    };
    (written == current | next)
        .then_some(written)
        .ok_or(MmioError::BadStatus)
}

#[cfg(test)]
mod tests {
    #[test]
    fn corrupt_available_index_resyncs_before_accepting_new_work() {
        let mut next = 4;
        assert_eq!(super::resync_pending_queue_entries(&mut next, 261, 256), 0);
        assert_eq!(next, 261);
        assert_eq!(super::resync_pending_queue_entries(&mut next, 262, 256), 1);
        assert_eq!(next, 261);
        assert_eq!(super::resync_pending_queue_entries(&mut next, 0, 256), 0);
        assert_eq!(next, 0);
    }

    #[test]
    fn split_ring_helpers_advance_available_and_used_entries() {
        let memory = std::cell::RefCell::new(vec![0; 64]);
        let writes = std::cell::RefCell::new(Vec::new());
        memory.borrow_mut()[2..4].copy_from_slice(&1_u16.to_le_bytes());
        memory.borrow_mut()[4..6].copy_from_slice(&7_u16.to_le_bytes());
        let read = |address| {
            let address = usize::try_from(address).unwrap();
            Ok::<_, MmioError>(u16::from_le_bytes(
                memory.borrow()[address..address + 2].try_into().unwrap(),
            ))
        };
        let mut next = 0;
        let size = 8;
        assert_eq!(
            read_split_ring_available(0, size, &mut next, read),
            Ok((1, Some(7)))
        );
        complete_split_ring_entry(32, size, 7, 12, read, |address, bytes| {
            writes.borrow_mut().push((address, bytes.len()));
            let address = usize::try_from(address).unwrap();
            memory.borrow_mut()[address..address + bytes.len()].copy_from_slice(bytes);
            Ok(())
        })
        .unwrap();
        assert_eq!(*writes.borrow(), [(36, 8), (34, 2)]);
        let memory = memory.borrow();
        assert_eq!(&memory[36..40], &7_u32.to_le_bytes());
        assert_eq!(&memory[40..44], &12_u32.to_le_bytes());
        assert_eq!(&memory[34..36], &1_u16.to_le_bytes());
    }

    #[test]
    fn available_snapshot_handles_wrap_and_resynchronizes_overfull_ring() {
        for (start, available, head, expected_next) in [
            (u16::MAX, 0_u16, Some(7), u16::MAX),
            (0, 9, None, 9),
            (5, 5, None, 5),
        ] {
            let mut next = start;
            let result = read_split_ring_available(0, 8, &mut next, |address| match address {
                2 => Ok::<_, MmioError>(available),
                18 => Ok(7),
                _ => panic!("unexpected available-ring read"),
            });
            assert_eq!(result, Ok((available, head)));
            assert_eq!(next, expected_next);
        }
    }

    #[test]
    fn failed_used_entry_write_does_not_publish_completion() {
        for failed_address in [36, 34] {
            let memory = std::cell::RefCell::new(vec![0; 64]);
            let result = complete_split_ring_entry(
                32,
                8,
                7,
                12,
                |_| Ok(0_u16),
                |address, bytes| {
                    if address == failed_address {
                        return Err(MmioError::Unmapped);
                    }
                    let address = usize::try_from(address).unwrap();
                    memory.borrow_mut()[address..address + bytes.len()].copy_from_slice(bytes);
                    Ok(())
                },
            );
            assert_eq!(result, Err(MmioError::Unmapped));
            assert_eq!(&memory.borrow()[34..36], &[0; 2]);
        }
        assert_eq!(
            read_split_ring_available(u64::MAX, 8, &mut 0, |_| panic!(
                "overflow must fail before reading"
            )),
            Err(MmioError::Unmapped)
        );
    }

    #[test]
    fn scalar_mmio_validates_width_and_bounds() {
        let transport = MmioTransport::new(4096, 2, 1, 256, vec![0x11, 0x22, 0x33, 0x44]);
        for (width, value) in [(1, 0x11), (2, 0x2211), (4, 0x4433_2211)] {
            assert_eq!(transport.read(CONFIG_BASE, width), Ok(value));
        }
        for width in [0, 3, 5, 7, 9, 255] {
            assert_eq!(transport.read(0, width), Err(MmioError::BadLen));
        }
        assert_eq!(transport.read(1, 4), Err(MmioError::Unaligned));
        assert_eq!(
            transport.read(REGION_BYTES - 1, 2),
            Err(MmioError::Unmapped)
        );
        assert_eq!(transport.read(u64::MAX, 4), Err(MmioError::Unmapped));
    }

    #[test]
    fn doorbell_coalesces_work_and_wakes_on_ring_and_close() {
        struct WakeCount(std::sync::atomic::AtomicUsize);
        impl std::task::Wake for WakeCount {
            fn wake(self: std::sync::Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let count = std::sync::Arc::new(WakeCount(std::sync::atomic::AtomicUsize::new(0)));
        let waker = Waker::from(count.clone());
        let mut context = Context::from_waker(&waker);
        let bell = Doorbell::new();
        assert_eq!(bell.poll_wait(&mut context), Poll::Pending);
        bell.ring(1);
        bell.ring(4);
        assert!(count.0.load(Ordering::Relaxed) > 0);
        assert_eq!(bell.poll_wait(&mut context), Poll::Ready(5));
        assert_eq!(bell.poll_wait(&mut context), Poll::Pending);
        let before_close = count.0.load(Ordering::Relaxed);
        assert!(!bell.close());
        assert!(count.0.load(Ordering::Relaxed) > before_close);
        assert_eq!(bell.poll_wait(&mut context), Poll::Ready(0));
        assert!(bell.close());
        bell.reset();
        assert!(!bell.is_closed());
        assert_eq!(bell.poll_wait(&mut context), Poll::Pending);
    }

    fn descriptor(addr: u64, len: u64) -> SplitRingDescriptor {
        SplitRingDescriptor {
            addr,
            len: u32::try_from(len).unwrap(),
            flags: 0,
            next: 0,
        }
    }

    #[test]
    fn guest_bytes_split_across_descriptors_and_skip_empty_ones() {
        let chain = [
            descriptor(100, 4),
            descriptor(300, 0),
            descriptor(200, 6),
            descriptor(u64::MAX - 1, 5),
        ];
        let pieces = |bytes: GuestBytes<'_>| {
            let ranges = bytes.ranges();
            ranges
                .iter()
                .map(|range| (range.offset, range.len))
                .collect::<Vec<_>>()
        };
        let bytes = GuestBytes::new(&chain);
        assert_eq!(bytes.len(), 15);
        let (header, rest) = bytes.split_at(3);
        assert_eq!(pieces(header), [(100, 3)]);
        assert_eq!(pieces(rest), [(103, 1), (200, 6), (u64::MAX - 1, 5)]);
        let (middle, last) = rest.split_at(4);
        assert_eq!(pieces(middle), [(103, 1), (200, 3)]);
        assert_eq!(
            pieces(last.split_at(6).1),
            [(u64::MAX, 2)],
            "an address past RAM must not wrap into it"
        );
        let (all, none) = bytes.split_at(16);
        assert_eq!((all.len(), none.len()), (15, 0));
        assert_eq!(pieces(none), []);
    }

    /// A reset must not complete while a host copy may still touch the guest's old buffers.
    #[test]
    fn a_reset_waits_until_every_guest_copy_finished_or_was_dropped() {
        let copies = GuestCopies::new();
        let mut context = Context::from_waker(Waker::noop());
        let mut finished = std::pin::pin!(copies.wait_finished());
        assert!(finished.as_mut().poll(&mut context).is_ready());

        let (finish, copying) = futures::channel::oneshot::channel::<()>();
        let mut first = std::pin::pin!(copies.track(copying));
        let mut second = Box::pin(copies.track(std::future::pending::<()>()));
        assert!(first.as_mut().poll(&mut context).is_pending());
        assert!(second.as_mut().poll(&mut context).is_pending());
        let mut finished = std::pin::pin!(copies.wait_finished());
        assert!(finished.as_mut().poll(&mut context).is_pending());
        finish.send(()).unwrap();
        assert!(first.as_mut().poll(&mut context).is_ready());
        assert!(finished.as_mut().poll(&mut context).is_pending());
        drop(second);
        assert!(finished.as_mut().poll(&mut context).is_ready());
    }

    #[test]
    fn device_errors_preserve_size_limits() {
        assert_eq!(
            DeviceError::from(SplitRingError::BadDescriptor),
            DeviceError::BadLen
        );
        assert_eq!(
            DeviceError::from(SplitRingError::ChainTooLong),
            DeviceError::TooLarge
        );
        assert_eq!(
            DeviceError::from(MmioError::NotReady),
            DeviceError::NotReady
        );
    }

    #[test]
    fn pending_entries_handle_wraparound_and_reject_ring_overruns() {
        for (start, available, size, count, next) in [
            (4, 4, 256, 0, 4),
            (4, 260, 256, 256, 4),
            (u16::MAX - 1, 1, 256, 3, u16::MAX - 1),
            (4, 261, 256, 0, 261),
            (4, 3, 256, 0, 3),
            (0, 0, 0, 0, 0),
        ] {
            let mut resulting_next = start;
            assert_eq!(
                resync_pending_queue_entries(&mut resulting_next, available, size),
                count
            );
            assert_eq!(resulting_next, next);
        }
    }

    #[test]
    fn split_ring_chain_rejects_cycles_and_unknown_flags() {
        let mut table = [0_u8; 32];
        table[12..14].copy_from_slice(&SPLIT_RING_DESC_F_NEXT.to_le_bytes());
        table[14..16].copy_from_slice(&1_u16.to_le_bytes());
        table[28..30].copy_from_slice(&SPLIT_RING_DESC_F_NEXT.to_le_bytes());
        assert_eq!(
            split_ring_chain(&table, 0, 2, 2, SPLIT_RING_DESC_F_NEXT),
            Err(SplitRingError::BadDescriptor)
        );
        table[12..14].copy_from_slice(&4_u16.to_le_bytes());
        assert_eq!(
            split_ring_chain(&table, 0, 2, 2, SPLIT_RING_DESC_F_NEXT),
            Err(SplitRingError::BadDescriptor)
        );
    }
    use super::*;

    #[test]
    fn device_status_enforces_sequence_failure_and_reset() {
        for (current, written, expected) in [
            (0, 1, Some(1)),
            (0, 2, None),
            (1, 3, Some(3)),
            (3, 3, Some(3)),
            (3, 15, None),
            (3, 11, Some(11)),
            (11, 15, Some(15)),
            (15, 0, Some(0)),
            (0, 0, Some(0)),
            (1, 65, None),
            (1, 129, Some(129)),
            (129, 3, None),
            (129, 129, Some(129)),
            (129, 0, Some(0)),
            (1, 2, None),
        ] {
            assert_eq!(
                drive_status(current, written).ok(),
                expected,
                "{current} -> {written}"
            );
        }
    }

    #[test]
    fn queue_sizes_match_virtio_queue_rules() {
        for (max, size, valid) in [
            (0, 0, false),
            (3, 1, false),
            (MAX_QUEUE_SIZE + 1, 1, false),
            (256, 0, false),
            (256, 3, false),
            (256, 512, false),
            (256, 1, true),
            (256, 256, true),
            (MAX_QUEUE_SIZE, MAX_QUEUE_SIZE, true),
        ] {
            assert_eq!(valid_queue_size(max, size), valid);
        }
    }

    #[test]
    fn rejected_features_preserve_the_last_valid_selection() {
        let mut transport = MmioTransport::new(4096, 2, 1, 256, vec![]);
        transport
            .write(GUEST_FEATURES, 4, u64::from(1_u32))
            .unwrap();
        assert_eq!(
            transport.write(GUEST_FEATURES, 4, u64::from(2_u32)),
            Err(MmioError::BadFeatures)
        );
        assert_eq!(transport.read(GUEST_FEATURES, 4).unwrap(), 1);
        assert_eq!(
            transport.write(GUEST_FEATURES_SEL, 4, u64::from(2_u32)),
            Err(MmioError::BadFeatures)
        );
        assert_eq!(transport.read(GUEST_FEATURES, 4).unwrap(), 1);
    }

    #[test]
    fn arm_queue_takes_only_aligned_rings_inside_ram() {
        const RAM_BYTES: u64 = 0x4000;
        let mut transport = MmioTransport::new(RAM_BYTES, 2, 0, 256, vec![]);
        let size = 128_u16;
        let last_desc = RAM_BYTES - u64::from(size) * 16;
        let last_avail = RAM_BYTES - (4 + u64::from(size) * 2);
        let last_used = RAM_BYTES - (4 + u64::from(size) * 8);
        for (desc, avail, used, expected) in [
            (last_desc, 0x100, 0x100, Ok(())),
            (0x100, last_avail, 0x100, Ok(())),
            (0x100, 0x100, last_used, Ok(())),
            (last_desc + 16, 0x100, 0x100, Err(MmioError::BadQueue)),
            (0x100, last_avail + 2, 0x100, Err(MmioError::BadQueue)),
            (0x100, 0x100, last_used + 4, Err(MmioError::BadQueue)),
            (0x108, 0x100, 0x100, Err(MmioError::BadQueue)),
            (0x100, 0x101, 0x100, Err(MmioError::BadQueue)),
            (0x100, 0x100, 0x102, Err(MmioError::BadQueue)),
        ] {
            transport.queues[0] = QueueRegs {
                desc,
                avail,
                used,
                num: size,
                ready: false,
            };
            assert_eq!(
                transport.arm_queue(),
                expected,
                "{desc:#x} {avail:#x} {used:#x}"
            );
        }
    }

    #[test]
    fn arms_notifies_and_resets() {
        let mut transport = MmioTransport::new(0x10_000, 2, VIRTIO_F_VERSION_1, 256, vec![]);
        for status in [1u8, 3, 11, 15] {
            assert!(!transport.is_driver_running());
            transport.write(0x70, 1, u64::from(status)).unwrap();
        }
        transport.write(0x38, 4, u64::from(128u32)).unwrap();
        for (offset, addr) in [(0x80, 0x1000u32), (0x90, 0x2000), (0xa0, 0x3000)] {
            transport.write(offset, 4, u64::from(addr)).unwrap();
        }
        transport.write(0x44, 4, u64::from(1u32)).unwrap();
        assert_eq!(
            transport.write(0x50, 4, u64::from(0u32)),
            Ok(WriteOutcome::QueueNotify(0))
        );
        assert!(transport.is_driver_running());
        assert_eq!(transport.write(0x70, 1, 0), Ok(WriteOutcome::Reset));
        assert!(!transport.is_driver_running());
        assert_eq!(transport.queue_addrs_for(0), None);
    }

    #[test]
    fn write_reports_resets_without_changing_configuration() {
        let config = vec![1, 2, 3, 4];
        for width in [1, 4] {
            let mut transport = MmioTransport::new(0x10_000, 2, 0, 256, config.clone());
            for (status, expected) in [
                (0, Ok(WriteOutcome::Reset)),
                (0, Ok(WriteOutcome::Reset)),
                (1, Ok(WriteOutcome::None)),
                (2, Err(MmioError::BadStatus)),
                (status::FAILED, Ok(WriteOutcome::Reset)),
                (
                    status::ACKNOWLEDGE | status::FAILED,
                    Ok(WriteOutcome::Reset),
                ),
                (3, Err(MmioError::BadStatus)),
                (0, Ok(WriteOutcome::Reset)),
                (1, Ok(WriteOutcome::None)),
            ] {
                assert_eq!(transport.write(0x70, width, u64::from(status)), expected);
                assert_eq!(transport.read(0xfc, 4).unwrap(), 0);
                assert_eq!(transport.read(0x100, 4).unwrap(), 0x0403_0201);
            }
        }
    }

    #[test]
    fn armed_queue_rejects_size_changes() {
        let mut transport = MmioTransport::new(0x10_000, 2, 0, 256, vec![]);
        transport.queues[0] = QueueRegs {
            num: 128,
            desc: 0x1000,
            avail: 0x2000,
            used: 0x3000,
            ready: false,
        };
        transport.arm_queue().unwrap();

        assert_eq!(
            transport.write(QUEUE_NUM, 4, u64::from(256_u32)),
            Err(MmioError::BadQueue)
        );
        assert_eq!(
            transport.queue_addrs_for(0),
            Some((0x1000, 0x2000, 0x3000, 128))
        );
    }

    #[test]
    fn armed_queue_rejects_address_changes() {
        let mut transport = MmioTransport::new(0x10_000, 2, 0, 256, vec![]);
        transport.queues[0] = QueueRegs {
            num: 128,
            desc: 0x1000,
            avail: 0x2000,
            used: 0x3000,
            ready: false,
        };
        transport.arm_queue().unwrap();

        for offset in [
            QUEUE_DESC_LOW,
            QUEUE_DESC_HIGH,
            QUEUE_AVAIL_LOW,
            QUEUE_AVAIL_HIGH,
            QUEUE_USED_LOW,
            QUEUE_USED_HIGH,
        ] {
            assert_eq!(
                transport.write(offset, 4, u64::from(0xffff_ffff_u32)),
                Err(MmioError::BadQueue)
            );
        }
        assert_eq!(
            transport.queue_addrs_for(0),
            Some((0x1000, 0x2000, 0x3000, 128))
        );
    }
}
