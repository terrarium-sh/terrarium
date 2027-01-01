//! The request queues of a device, from the guest's doorbell to the used ring.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::task::Poll;

use futures::stream::{FuturesUnordered, StreamExt as _};

use crate::{
    DeviceError, Doorbell, GUEST_COPIES, GuestBytes, MmioTransport, SPLIT_RING_DESCRIPTOR_BYTES,
    SplitRingDescriptor, WriteOutcome, complete_split_ring_entry, read, read_split_ring_available,
    read_u16, split_ring_chain, write, write_guest_bytes,
};

/// The pages of the largest transfer, and one buffer each for the headers around them.
const MAX_REQUEST_DESCRIPTORS: usize = terra_limits::MAX_GUEST_TRANSFER_RANGES + 4;
const REQUESTS_PER_TURN: usize = 64;

struct Registers {
    mmio: MmioTransport,
    next: Vec<u16>,
    /// Linux stops a driver that has run only to shut down, so the device stays off from then on and
    /// no request can outlive its driver.
    is_retired: bool,
}

/// A device whose guest requests are each answered by one future.
pub struct RequestDevice {
    registers: Mutex<Option<Registers>>,
    doorbell: Doorbell,
}

impl RequestDevice {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            registers: Mutex::new(None),
            doorbell: Doorbell::new(),
        }
    }

    fn registers(&self) -> MutexGuard<'_, Option<Registers>> {
        self.registers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub fn configure(&self, mmio: MmioTransport) {
        *self.registers() = Some(Registers {
            next: vec![0; mmio.queues.len()],
            mmio,
            is_retired: false,
        });
    }

    pub fn mmio<T>(&self, f: impl FnOnce(&mut MmioTransport) -> T) -> Result<T, DeviceError> {
        let mut registers = self.registers();
        let registers = registers.as_mut().ok_or(DeviceError::NotReady)?;
        Ok(f(&mut registers.mmio))
    }

    pub fn mmio_read(&self, offset: u64, width: u8) -> Result<u64, DeviceError> {
        self.mmio(|mmio| mmio.read(offset, width))?
    }

    #[must_use]
    pub fn is_retired(&self) -> bool {
        self.registers()
            .as_ref()
            .is_some_and(|registers| registers.is_retired)
    }

    pub fn mmio_write(&self, offset: u64, width: u8, value: u64) -> Result<(), DeviceError> {
        let mut registers = self.registers();
        let registers = registers.as_mut().ok_or(DeviceError::NotReady)?;
        if registers.is_retired {
            return Ok(());
        }
        let was_running = registers.mmio.is_driver_running();
        match registers.mmio.write(offset, width, value)? {
            WriteOutcome::None | WriteOutcome::Reset => {}
            WriteOutcome::QueueNotify(queue) => self.doorbell.ring(1 << queue),
        }
        registers.is_retired = was_running && !registers.mmio.is_driver_running();
        Ok(())
    }

    /// Takes no more requests and answers none that still run.
    pub fn close(&self) {
        *self.registers() = None;
        self.doorbell.close();
    }

    fn is_running(&self) -> bool {
        self.mmio(|mmio| mmio.is_driver_running()) == Ok(true)
    }

    /// Runs a host copy into or out of guest buffers; `None` once the guest took them back.
    pub async fn copy<T>(&self, copy: impl Future<Output = T>) -> Option<T> {
        if !self.is_running() {
            return None;
        }
        Some(GUEST_COPIES.track(copy).await)
    }

    pub fn write_reply(&self, target: GuestBytes<'_>, bytes: &[u8]) -> Result<(), DeviceError> {
        if !self.is_running() {
            return Err(DeviceError::NotReady);
        }
        write_guest_bytes(target, bytes)
    }

    /// The next request's head and buffers, which are empty when the guest chained them wrongly.
    fn take(&self, queue: usize) -> Option<(u16, Vec<SplitRingDescriptor>)> {
        let mut registers = self.registers();
        let registers = registers.as_mut()?;
        if !registers.mmio.is_driver_running() {
            return None;
        }
        let (table, available_ring, _, size) = registers.mmio.queue_addrs_for(queue)?;
        let next = registers.next.get_mut(queue)?;
        // An unaddressable ring cannot be served; wait for another doorbell.
        let head = read_split_ring_available(available_ring, size, next, read_u16).ok()??;
        *next = next.wrapping_add(1);
        let descriptors = read(table, u64::from(size) * SPLIT_RING_DESCRIPTOR_BYTES as u64)
            .ok()
            .and_then(|table| split_ring_chain(&table, head, size, MAX_REQUEST_DESCRIPTORS).ok());
        Some((head, descriptors.unwrap_or_default()))
    }

    fn complete(&self, queue: usize, head: u16, used: u32) {
        let _ = self.mmio(|mmio| {
            if let Some((_, _, used_ring, size)) = mmio.queue_addrs_for(queue)
                && complete_split_ring_entry(used_ring, size, head, used, read_u16, write).is_ok()
            {
                mmio.signal_used();
            }
        });
    }

    /// Answers up to `limit` requests side by side until the device closes, and leaves the others in
    /// their ring. `answer` gets a queue and the buffers of one request, and returns how many bytes
    /// it wrote into them.
    pub async fn serve<F: Future<Output = u32>>(
        &self,
        limit: usize,
        answer: impl Fn(usize, Vec<SplitRingDescriptor>) -> F,
    ) {
        let mut active = FuturesUnordered::new();
        let mut rung = 0_u32;
        let mut answered = 0;
        while !self.doorbell.is_closed() {
            while rung != 0 && active.len() < limit {
                let queue = rung.trailing_zeros() as usize;
                let Some((head, buffers)) = self.take(queue) else {
                    rung &= rung - 1;
                    continue;
                };
                let answer = answer(queue, buffers);
                active.push(async move { self.complete(queue, head, answer.await) });
            }
            let mut has_answered = false;
            rung |= std::future::poll_fn(|context| {
                while let Poll::Ready(Some(())) = active.poll_next_unpin(context) {
                    has_answered = true;
                    answered += 1;
                }
                match self.doorbell.poll_wait(context) {
                    Poll::Pending if has_answered => Poll::Ready(0),
                    rung => rung,
                }
            })
            .await;
            // A guest that never lets the queues run dry must not keep register accesses waiting.
            if answered >= REQUESTS_PER_TURN {
                answered = 0;
                wit_bindgen::rt::async_support::yield_async().await;
            }
        }
    }
}

impl Default for RequestDevice {
    fn default() -> Self {
        Self::new()
    }
}
