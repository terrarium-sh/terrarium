use std::sync::{LazyLock, Mutex};

use terra_device_transport::{
    DeviceError, GuestBytes, MmioTransport, SPLIT_RING_DESC_F_WRITE, SPLIT_RING_DESCRIPTOR_BYTES,
    SplitRingDescriptor, VIRTIO_F_VERSION_1, WriteOutcome, memory, read, read_guest_bytes,
    read_u16, resync_pending_queue_entries, ring_address, split_ring_chain, split_ring_descriptor,
    write, write_guest_bytes,
};
use terra_limits::MAX_GUEST_TRANSFER_RANGES;
use terra_vsock_device::{ConnectionId, Reply, VSOCK_HEADER_BYTES, VsockHeader};

use crate::relay;

const RX: usize = 0;
const TX: usize = 1;
const DESC_BYTES: u64 = SPLIT_RING_DESCRIPTOR_BYTES as u64;
/// The packet header and the most payload pieces that the host moves at once.
const MAX_CHAIN: usize = 1 + MAX_GUEST_TRANSFER_RANGES;
const MAX_PACKET: usize =
    VSOCK_HEADER_BYTES + terra_protocol::vsock::MAX_PACKET_DATA_BYTES as usize;
const NO_INTERRUPT: u16 = 1;
const NO_NOTIFY: u16 = 1;
/// Held-back TX completions that force an interrupt, well below a full TX ring.
const MAX_HELD_TX_COMPLETIONS: usize = 32;
/// How long a TX-only interrupt waits for an RX delivery to carry it.
pub const HELD_TX_INTERRUPT_NANOS: u64 = 250_000;

struct State {
    mmio: MmioTransport,
    next: [u16; 2],
    pending_rx: Option<Reply>,
    pending: [bool; 2],
    held_tx_completions: usize,
}

struct QueueBatch {
    size: u16,
    used_ring: u64,
    used_index: u16,
    /// `None` when the guest placed the table outside its RAM.
    descriptor_table: Option<Vec<u8>>,
    heads: Vec<u16>,
    completions: Vec<(u16, u32)>,
    has_more: bool,
}

impl QueueBatch {
    fn next_head(&self) -> Option<u16> {
        self.heads.get(self.completions.len()).copied()
    }

    fn has_remaining(&self) -> bool {
        self.next_head().is_some() || self.has_more
    }
}

fn reset_transport(state: &mut State) {
    state.next = [0; 2];
    state.pending_rx = None;
    state.pending = [false; 2];
    state.held_tx_completions = 0;
    super::network::reset();
    super::switch().reset_connections();
    super::wake_worker();
}

fn new_state() -> State {
    State {
        mmio: MmioTransport::new(
            memory::address_limit(),
            19,
            VIRTIO_F_VERSION_1,
            u64::from(terra_protocol::vsock::GUEST_CID)
                .to_le_bytes()
                .to_vec(),
        )
        .with_queue_count(3),
        next: [0; 2],
        pending_rx: None,
        pending: [false; 2],
        held_tx_completions: 0,
    }
}

static STATE: LazyLock<Mutex<Option<State>>> = LazyLock::new(|| Mutex::new(None));

#[cfg(test)]
pub(super) fn set_test_pending_reply(reply: Option<Reply>) {
    *STATE.lock().unwrap() = reply.map(|reply| State {
        mmio: MmioTransport::new(4096, 19, VIRTIO_F_VERSION_1, Vec::new()),
        next: [0; 2],
        pending_rx: Some(reply),
        pending: [false; 2],
        held_tx_completions: 0,
    });
}

fn state<T>(f: impl FnOnce(&mut State) -> Result<T, DeviceError>) -> Result<T, DeviceError> {
    let mut state = STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let state = state.as_mut().ok_or(DeviceError::NotReady)?;
    f(state)
}

fn capture_queue_batch(
    mmio: &MmioTransport,
    queue: usize,
    next: &mut u16,
    max_steps: usize,
    read_index: impl FnOnce(u64) -> Result<u16, DeviceError>,
    mut read_memory: impl FnMut(u64, u64) -> Result<Vec<u8>, DeviceError>,
) -> Result<Option<QueueBatch>, DeviceError> {
    let Some((descriptor_table, available_ring, used_ring, size)) = mmio.queue_addrs_for(queue)
    else {
        return Ok(None);
    };
    let available = read_index(ring_address(available_ring, 2)?)?;
    let count = resync_pending_queue_entries(next, available, size);
    if count == 0 {
        return Ok(None);
    }
    let entries = read_memory(ring_address(available_ring, 4)?, u64::from(size) * 2)?;
    let descriptor_table = match read_memory(descriptor_table, u64::from(size) * DESC_BYTES) {
        Ok(table) => Some(table),
        Err(DeviceError::Unmapped) => None,
        Err(error) => return Err(error),
    };
    let used_index = read_memory(ring_address(used_ring, 2)?, 2)?;
    let heads = available_heads(&entries, size, *next, usize::from(count).min(max_steps));
    Ok(Some(QueueBatch {
        size,
        used_ring,
        used_index: u16::from_le_bytes(used_index.try_into().map_err(|_| DeviceError::BadLen)?),
        descriptor_table,
        completions: Vec::with_capacity(heads.len()),
        has_more: usize::from(count) > heads.len(),
        heads,
    }))
}

/// The `count` heads from ring position `next` on, in an available ring of `size` entries.
fn available_heads(entries: &[u8], size: u16, next: u16, count: usize) -> Vec<u16> {
    let (entries, _) = entries.as_chunks::<2>();
    let start = usize::from(next % size);
    entries
        .iter()
        .cycle()
        .skip(start)
        .take(count)
        .map(|entry| u16::from_le_bytes(*entry))
        .collect()
}

/// `Ok(true)` means the guest wants an interrupt for the published completions.
fn publish_batch(
    state: &mut State,
    queue: usize,
    batch: &QueueBatch,
    mut write_memory: impl FnMut(u64, &[u8]) -> Result<(), DeviceError>,
    read_flags: impl FnOnce(u64) -> Result<u16, DeviceError>,
) -> Result<bool, DeviceError> {
    if batch.completions.is_empty() {
        return Ok(false);
    }
    // The used index goes last, after every entry it publishes.
    let mut used_index = batch.used_index;
    let mut completions = batch.completions.as_slice();
    while !completions.is_empty() {
        let slot = used_index % batch.size;
        let (run, rest) =
            completions.split_at(completions.len().min(usize::from(batch.size - slot)));
        let entries: Vec<u8> = run
            .iter()
            .flat_map(|&(head, len)| [u32::from(head), len])
            .flat_map(u32::to_le_bytes)
            .collect();
        write_memory(
            ring_address(batch.used_ring, 4 + u64::from(slot) * 8)?,
            &entries,
        )?;
        used_index =
            used_index.wrapping_add(u16::try_from(run.len()).map_err(|_| DeviceError::BadLen)?);
        completions = rest;
    }
    write_memory(ring_address(batch.used_ring, 2)?, &used_index.to_le_bytes())?;
    state.next[queue] = state.next[queue].wrapping_add(used_index.wrapping_sub(batch.used_index));
    let flags = state
        .mmio
        .queue_addrs_for(queue)
        .and_then(|(_, available_ring, _, _)| read_flags(available_ring).ok());
    Ok(flags.is_none_or(|flags| flags & NO_INTERRUPT == 0))
}

/// One interrupt makes the guest service every queue, so completions of header-only TX packets
/// (credit updates during bulk receive) ride on a later RX interrupt. A TX packet with payload
/// signals at once: holding a request delays a guest that idles until its reply.
#[must_use]
fn needs_interrupt_now(
    state: &mut State,
    is_rx_requested: bool,
    has_tx_payload: bool,
    tx_requested: usize,
) -> bool {
    state.held_tx_completions += tx_requested;
    let is_due =
        is_rx_requested || has_tx_payload || state.held_tx_completions >= MAX_HELD_TX_COMPLETIONS;
    if is_due {
        state.held_tx_completions = 0;
    }
    is_due
}

fn rx_used_len(capacity: usize, payload: &[u8]) -> Option<u32> {
    (capacity == VSOCK_HEADER_BYTES && !payload.is_empty()).then_some(0)
}

/// The header at the front of a guest packet; `None` when no connection can be named.
fn read_tx_header(
    table: &[u8],
    head: u16,
    size: u16,
    read_memory: impl FnOnce(u64, u64) -> Result<Vec<u8>, DeviceError>,
) -> Option<VsockHeader> {
    let first = split_ring_descriptor(table, head, size).ok()?;
    if first.flags & SPLIT_RING_DESC_F_WRITE != 0 || (first.len as usize) < VSOCK_HEADER_BYTES {
        return None;
    }
    let header = read_memory(first.addr, VSOCK_HEADER_BYTES as u64).ok()?;
    VsockHeader::parse(&header).map(|(header, _)| header)
}

/// The descriptors behind the packet header; `None` for a malformed chain.
fn tx_payload(chain: &[SplitRingDescriptor]) -> Option<GuestBytes<'_>> {
    let (first, payload) = chain.split_first()?;
    let is_readable = chain
        .iter()
        .all(|descriptor| descriptor.flags & SPLIT_RING_DESC_F_WRITE == 0);
    (first.len as usize == VSOCK_HEADER_BYTES && is_readable).then(|| GuestBytes::new(payload))
}

/// Returns whether the packet carried payload, as opposed to a header-only control packet.
fn process_tx(
    batch: &QueueBatch,
    head: u16,
    read_memory: impl FnOnce(u64, u64) -> Result<Vec<u8>, DeviceError>,
    read_payload: impl FnOnce(GuestBytes<'_>) -> Result<Vec<u8>, DeviceError>,
) -> bool {
    let Some(table) = batch.descriptor_table.as_deref() else {
        return false;
    };
    let Some(header) = read_tx_header(table, head, batch.size, read_memory) else {
        return false;
    };
    let chain = split_ring_chain(table, head, batch.size, MAX_CHAIN).unwrap_or_default();
    let payload = tx_payload(&chain);
    let touched = match payload {
        Some(payload) => receive_packet(&header, payload, read_payload),
        None => super::switch().refuse(&header),
    };
    if let Some(connection) = touched {
        super::network::notify_connection(connection);
    }
    payload.is_some_and(|payload| !payload.is_empty())
}

/// Passes the payload to the connection's endpoint, or buffers it while there is none.
fn receive_packet(
    header: &VsockHeader,
    payload: GuestBytes<'_>,
    read_payload: impl FnOnce(GuestBytes<'_>) -> Result<Vec<u8>, DeviceError>,
) -> Option<ConnectionId> {
    let connection = super::switch().connection_for(header.src_port, header.dst_port);
    let endpoint = connection
        .filter(|_| !payload.is_empty())
        .and_then(relay::endpoint);
    let Some(endpoint) = endpoint else {
        let bytes = read_payload(payload);
        let mut switch = super::switch();
        return match bytes {
            Ok(bytes) => switch.rx(header, &bytes),
            Err(_) => switch.refuse(header),
        };
    };
    let touched = super::switch().rx_direct(header, payload.len());
    let receiver = touched.filter(|connection| super::switch().is_current(*connection));
    if let Some(connection) = receiver
        && endpoint.write_from_guest(payload).is_err()
    {
        let _ = super::switch().reset_connection(connection);
    }
    touched
}

/// Fills the buffers behind `head` and returns how many bytes they got; `None` leaves them to the
/// guest until there is a packet.
fn process_rx(
    state: &mut State,
    batch: &QueueBatch,
    head: u16,
    write_packet: impl FnOnce(GuestBytes<'_>, &[u8]) -> Result<(), DeviceError>,
) -> Option<u32> {
    let Some(table) = batch.descriptor_table.as_deref() else {
        return Some(0);
    };
    let Ok(chain) = split_ring_chain(table, head, batch.size, MAX_CHAIN) else {
        return Some(0);
    };
    let targets = GuestBytes::new(&chain);
    if chain.iter().any(|d| d.flags & SPLIT_RING_DESC_F_WRITE == 0)
        || !(VSOCK_HEADER_BYTES as u64..=MAX_PACKET as u64).contains(&targets.len())
    {
        return Some(0);
    }
    let is_current = |reply: &Reply| super::switch().is_reply_current(reply);
    let pending = state.pending_rx.take().filter(is_current);
    let Some(mut reply) =
        pending.or_else(|| std::iter::from_fn(take_queued_reply).find(is_current))
    else {
        return write_direct_packet(targets, write_packet);
    };
    let written = write_rx_packet(&mut reply, targets, write_packet);
    if written.is_err() || !reply.payload.is_empty() {
        state.pending_rx = Some(reply);
    }
    Some(written.unwrap_or(0))
}

fn take_queued_reply() -> Option<Reply> {
    let reply = super::switch().take_reply(MAX_PACKET)?;
    let connection = super::switch().connection_for(reply.header.dst_port, reply.header.src_port);
    if let Some(connection) = connection {
        super::network::notify_connection(connection);
    }
    Some(reply)
}

/// Lets the host fill the payload part of `targets`, then writes the header in front of it.
fn write_direct_packet(
    targets: GuestBytes<'_>,
    write_packet: impl FnOnce(GuestBytes<'_>, &[u8]) -> Result<(), DeviceError>,
) -> Option<u32> {
    let (header_target, payload_target) = targets.split_at(VSOCK_HEADER_BYTES as u64);
    let written = relay::next_packet(payload_target)?.and_then(|header| {
        write_packet(header_target, &header.encode()).map_err(drop)?;
        u32::try_from(VSOCK_HEADER_BYTES + header.len as usize).map_err(drop)
    });
    Some(written.unwrap_or(0))
}

fn write_rx_packet(
    reply: &mut Reply,
    targets: GuestBytes<'_>,
    write_packet: impl FnOnce(GuestBytes<'_>, &[u8]) -> Result<(), DeviceError>,
) -> Result<u32, DeviceError> {
    let capacity = usize::try_from(targets.len()).map_err(|_| DeviceError::TooLarge)?;
    if let Some(len) = rx_used_len(capacity, &reply.payload) {
        return Ok(len);
    }
    let take = (capacity - VSOCK_HEADER_BYTES).min(reply.payload.len());
    let mut header = reply.header;
    header.len = u32::try_from(take).map_err(|_| DeviceError::TooLarge)?;
    let mut packet = Vec::with_capacity(VSOCK_HEADER_BYTES + take);
    packet.extend_from_slice(&header.encode());
    packet.extend_from_slice(&reply.payload[..take]);
    write_packet(targets, &packet)?;
    reply.payload.drain(..take);
    u32::try_from(packet.len()).map_err(|_| DeviceError::TooLarge)
}

pub fn configure() {
    *STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(new_state());
}

pub fn mmio_read(addr: u64, width: u8) -> Result<u64, DeviceError> {
    state(|state| state.mmio.read(addr, width))
}

pub fn mmio_write(addr: u64, width: u8, value: u64) -> Result<(), DeviceError> {
    state(|state| write_transport(state, addr, width, value))
}

fn write_transport(state: &mut State, addr: u64, width: u8, value: u64) -> Result<(), DeviceError> {
    match state.mmio.write(addr, width, value)? {
        WriteOutcome::None => {}
        WriteOutcome::QueueNotify(queue) => {
            let queue = usize::from(queue);
            if queue < state.pending.len() {
                state.pending[queue] = true;
            }
            super::wake_worker();
        }
        WriteOutcome::Reset => reset_transport(state),
    }
    Ok(())
}

fn suppress_tx_notifications(
    state: &mut State,
    write_memory: impl FnOnce(u64, &[u8]) -> Result<(), DeviceError>,
) {
    if let Some((_, _, used_ring, _)) = state.mmio.queue_addrs_for(TX)
        && write_memory(used_ring, &NO_NOTIFY.to_le_bytes()).is_ok()
    {
        state.pending[TX] = true;
    }
}

fn rearm_tx_notifications(
    state: &mut State,
    mut read_index: impl FnMut(u64) -> Result<u16, DeviceError>,
    write_memory: impl FnOnce(u64, &[u8]) -> Result<(), DeviceError>,
) -> Result<bool, DeviceError> {
    let Some((_, available_ring, used_ring, size)) = state.mmio.queue_addrs_for(TX) else {
        state.pending[TX] = false;
        return Ok(false);
    };
    if let Err(error) = write_memory(used_ring, &0_u16.to_le_bytes())
        && read_index(used_ring).is_ok_and(|flags| flags & NO_NOTIFY != 0)
    {
        return Err(error);
    }
    let available = read_index(ring_address(available_ring, 2)?)?;
    state.pending[TX] = resync_pending_queue_entries(&mut state.next[TX], available, size) != 0;
    Ok(state.pending[TX])
}

pub fn suppress_transmit_notifications() -> Result<(), DeviceError> {
    state(|state| {
        suppress_tx_notifications(state, write);
        Ok(())
    })
}

/// `Ok(true)` means advertised TX heads still need processing.
pub fn rearm_transmit_notifications() -> Result<bool, DeviceError> {
    state(|state| rearm_tx_notifications(state, read_u16, write))
}

fn capture_pending_batches(
    state: &mut State,
    max_steps: usize,
    mut read_index: impl FnMut(u64) -> Result<u16, DeviceError>,
    mut read_memory: impl FnMut(u64, u64) -> Result<Vec<u8>, DeviceError>,
) -> Result<[Option<QueueBatch>; 2], DeviceError> {
    let mut batches: [Option<QueueBatch>; 2] = [None, None];
    for queue in [TX, RX] {
        if state.pending[queue]
            || (queue == RX
                && batches[TX]
                    .as_ref()
                    .and_then(QueueBatch::next_head)
                    .is_some())
        {
            batches[queue] = capture_queue_batch(
                &state.mmio,
                queue,
                &mut state.next[queue],
                max_steps,
                &mut read_index,
                &mut read_memory,
            )?;
        }
    }
    Ok(batches)
}

pub fn process_pending(max_steps: usize) -> Result<bool, DeviceError> {
    state(|state| {
        let mut batches = capture_pending_batches(state, max_steps, read_u16, read)?;
        let mut rx_enabled = state.pending[RX]
            || batches[TX]
                .as_ref()
                .and_then(QueueBatch::next_head)
                .is_some();
        let mut progressed = false;
        let mut has_tx_payload = false;
        for _ in 0..max_steps {
            let mut moved = false;
            if let Some(batch) = batches[TX].as_mut()
                && let Some(head) = batch.next_head()
            {
                has_tx_payload |= process_tx(batch, head, read, read_guest_bytes);
                batch.completions.push((head, 0));
                moved = true;
                rx_enabled = true;
            }
            if rx_enabled
                && let Some(batch) = batches[RX].as_mut()
                && let Some(head) = batch.next_head()
            {
                if let Some(len) = process_rx(state, batch, head, write_guest_bytes) {
                    batch.completions.push((head, len));
                    moved = true;
                } else {
                    rx_enabled = false;
                }
            }
            progressed |= moved;
            if !moved {
                break;
            }
        }
        let mut is_interrupt_requested = [false; 2];
        for queue in [TX, RX] {
            state.pending[queue] = batches[queue]
                .as_ref()
                .is_some_and(|batch| batch.has_remaining() && (queue == TX || rx_enabled));
            if let Some(batch) = batches[queue].as_ref() {
                is_interrupt_requested[queue] =
                    publish_batch(state, queue, batch, write, read_u16)?;
            }
        }
        let tx_requested = batches[TX]
            .as_ref()
            .filter(|_| is_interrupt_requested[TX])
            .map_or(0, |batch| batch.completions.len());
        if needs_interrupt_now(
            state,
            is_interrupt_requested[RX],
            has_tx_payload,
            tx_requested,
        ) {
            state.mmio.signal_used();
        }
        Ok(progressed)
    })
}

pub fn has_pending_reply_for(connection: terra_vsock_device::ConnectionId) -> bool {
    state(|state| {
        Ok(state.pending_rx.as_ref().is_some_and(|reply| {
            reply.header.src_port == connection.host_port
                && reply.header.dst_port == connection.guest_port
                && super::switch().is_reply_current(reply)
        }))
    })
    .unwrap_or(false)
}

#[must_use]
pub fn has_held_interrupt() -> bool {
    state(|state| Ok(state.held_tx_completions != 0)).unwrap_or(false)
}

pub fn flush_held_interrupt() -> Result<(), DeviceError> {
    state(|state| {
        if state.held_tx_completions != 0 {
            state.held_tx_completions = 0;
            state.mmio.signal_used();
        }
        Ok(())
    })
}

/// Marks the RX queue for service and wakes the worker to fill it.
pub fn schedule_receive_queue() {
    let _ = state(|state| {
        state.pending[RX] = true;
        Ok(())
    });
    super::wake_worker();
}

pub fn close() {
    super::WORK.close();
    *STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    super::switch().reset_connections();
}

#[cfg(feature = "fuzzing")]
pub fn fuzz_tx_descriptors(bytes: &[u8], head: u16, queue_size: u16) {
    let _ = read_tx_header(bytes, head, queue_size, |address, len| {
        let start = usize::try_from(address).map_err(|_| DeviceError::Unmapped)?;
        let len = usize::try_from(len).map_err(|_| DeviceError::TooLarge)?;
        let end = start.checked_add(len).ok_or(DeviceError::Unmapped)?;
        bytes
            .get(start..end)
            .map(<[u8]>::to_vec)
            .ok_or(DeviceError::Unmapped)
    });
    if let Ok(chain) = split_ring_chain(bytes, head, queue_size, MAX_CHAIN) {
        let _ = tx_payload(&chain);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use terra_device_transport::{GuestRange, SPLIT_RING_DESC_F_NEXT};
    use terra_protocol::vsock::MAX_PACKET_DATA_BYTES;
    use terra_protocol::vsock::{AGENT_PORT, AGENT_UPSTREAM_BYTES, GUEST_CID, HOST_CID};

    fn header(len: u32) -> VsockHeader {
        VsockHeader {
            src_cid: GUEST_CID.into(),
            dst_cid: HOST_CID.into(),
            src_port: AGENT_PORT,
            dst_port: AGENT_PORT,
            len,
            type_: 1,
            op: 5,
            flags: 0,
            buf_alloc: AGENT_UPSTREAM_BYTES,
            fwd_cnt: 0,
        }
    }

    /// Guest memory of an 8-entry queue whose head `i` is one writable header-sized buffer at
    /// `100 + i`.
    fn read_queue_memory(address: u64, len: u64) -> Vec<u8> {
        let bytes: Vec<u8> = match address {
            0x1000 | 0x4000 => (0..8_u64)
                .flat_map(|index| {
                    let mut descriptor = [0; SPLIT_RING_DESCRIPTOR_BYTES];
                    descriptor[..8].copy_from_slice(&(100 + index).to_le_bytes());
                    descriptor[8..12]
                        .copy_from_slice(&u32::try_from(VSOCK_HEADER_BYTES).unwrap().to_le_bytes());
                    descriptor[12..14].copy_from_slice(&SPLIT_RING_DESC_F_WRITE.to_le_bytes());
                    descriptor
                })
                .collect(),
            0x2004 | 0x5004 => (0..8_u16).flat_map(u16::to_le_bytes).collect(),
            0x3002 | 0x6002 => vec![0; 2],
            _ => panic!("unexpected read at {address:#x}"),
        };
        assert_eq!(bytes.len() as u64, len);
        bytes
    }

    fn capture(
        queue: usize,
        next: &mut u16,
        available: u16,
        max_steps: usize,
    ) -> Option<QueueBatch> {
        let mmio = notification_state().mmio;
        capture_queue_batch(
            &mmio,
            queue,
            next,
            max_steps,
            |_| Ok(available),
            |address, len| Ok(read_queue_memory(address, len)),
        )
        .unwrap()
    }

    fn queue_mmio(size: u16) -> MmioTransport {
        let mut mmio =
            MmioTransport::new(65536, 19, VIRTIO_F_VERSION_1, Vec::new()).with_queue_count(3);
        for (offset, value) in [
            (0x38, u32::from(size)),
            (0x80, 0x1000),
            (0x90, 0x2000),
            (0xa0, 0x3000),
            (0x44, 1),
        ] {
            mmio.write(offset, 4, u64::from(value)).unwrap();
        }
        mmio
    }

    fn notification_state() -> State {
        let mut mmio = queue_mmio(8);
        for (offset, value) in [
            (0x30, 1_u32),
            (0x38, 8),
            (0x80, 0x4000),
            (0x90, 0x5000),
            (0xa0, 0x6000),
            (0x44, 1),
        ] {
            mmio.write(offset, 4, u64::from(value)).unwrap();
        }
        State {
            mmio,
            next: [0; 2],
            pending_rx: None,
            pending: [false; 2],
            held_tx_completions: 0,
        }
    }

    fn completed_batch(queue: usize) -> QueueBatch {
        let mut batch = capture(queue, &mut 0, 1, 32).unwrap();
        batch.completions.push((0, 44));
        batch
    }

    /// Header-only TX completions wait for an RX interrupt to carry them; a TX packet with payload
    /// (a request whose sender idles until its reply) and a burst large enough that the guest could
    /// run short of TX buffers both signal at once.
    #[test]
    fn header_only_tx_interrupts_ride_on_rx_and_payload_signals() {
        let mut state = notification_state();
        assert!(!needs_interrupt_now(&mut state, false, false, 1));
        assert_eq!(state.held_tx_completions, 1);
        assert!(needs_interrupt_now(&mut state, true, false, 0));
        assert_eq!(state.held_tx_completions, 0);

        assert!(needs_interrupt_now(&mut state, false, true, 1));
        assert_eq!(state.held_tx_completions, 0);

        assert!(!needs_interrupt_now(
            &mut state,
            false,
            false,
            MAX_HELD_TX_COMPLETIONS - 1
        ));
        assert!(needs_interrupt_now(&mut state, false, false, 1));
        assert_eq!(state.held_tx_completions, 0);
    }

    /// An arrival whose kick was suppressed remains visible when notifications are reenabled.
    #[test]
    fn tx_notification_rearm_checks_availability_after_clearing_the_hint() {
        let mut state = notification_state();
        let flags = std::cell::Cell::new(0_u16);
        let available = std::cell::Cell::new(0_u16);
        let order = std::cell::RefCell::new(Vec::new());
        suppress_tx_notifications(&mut state, |address, bytes| {
            assert_eq!(
                (address, bytes),
                (0x6000, NO_NOTIFY.to_le_bytes().as_slice())
            );
            flags.set(NO_NOTIFY);
            order.borrow_mut().push("suppress");
            Ok(())
        });
        assert!(state.pending[TX]);
        assert!(
            rearm_tx_notifications(
                &mut state,
                |address| {
                    assert_eq!(address, 0x5002);
                    assert_eq!(flags.get(), 0);
                    order.borrow_mut().push("index");
                    Ok(available.get())
                },
                |address, bytes| {
                    assert_eq!((address, bytes), (0x6000, 0_u16.to_le_bytes().as_slice()));
                    available.set(1);
                    flags.set(0);
                    order.borrow_mut().push("enable");
                    Ok(())
                }
            )
            .unwrap()
        );
        assert_eq!(*order.borrow(), ["suppress", "enable", "index"]);
        assert!(state.pending[TX]);
        assert_eq!(state.next[TX], 0);
        assert!(!state.pending[RX]);
    }

    /// Active turns poll suppressed TX arrivals, but an empty TX queue does not poll idle RX buffers.
    #[test]
    fn tx_suppression_polls_each_active_turn_without_empty_rx_work() {
        let mut state = notification_state();
        for available in [0, 1] {
            state.pending = [false; 2];
            suppress_tx_notifications(&mut state, |address, bytes| {
                assert_eq!(
                    (address, bytes),
                    (0x6000, NO_NOTIFY.to_le_bytes().as_slice())
                );
                Ok(())
            });
            assert!(state.pending[TX]);
            let mut indices = Vec::new();
            let mut snapshots = Vec::new();
            let batches = capture_pending_batches(
                &mut state,
                32,
                |address| {
                    indices.push(address);
                    Ok(if address == 0x5002 { available } else { 8 })
                },
                |address, len| {
                    snapshots.push(address);
                    Ok(read_queue_memory(address, len))
                },
            )
            .unwrap();
            if available == 0 {
                assert_eq!(indices, [0x5002]);
                assert_eq!(snapshots, [] as [u64; 0]);
                assert!(batches.iter().all(Option::is_none));
                assert!(
                    !rearm_tx_notifications(
                        &mut state,
                        |address| {
                            assert_eq!(address, 0x5002);
                            Ok(0)
                        },
                        |address, bytes| {
                            assert_eq!((address, bytes), (0x6000, 0_u16.to_le_bytes().as_slice()));
                            Ok(())
                        }
                    )
                    .unwrap()
                );
                assert!(!state.pending[TX]);
            } else {
                assert_eq!(indices, [0x5002, 0x2002]);
                assert_eq!(snapshots, [0x5004, 0x4000, 0x6002, 0x2004, 0x1000, 0x3002]);
                assert_eq!(batches[TX].as_ref().unwrap().heads, [0]);
                assert_eq!(batches[RX].as_ref().unwrap().heads.len(), 8);
            }
        }
    }

    #[test]
    fn tx_notification_rearm_handles_wrap_idle_and_impossible_indices() {
        for (next, available, pending, expected_next) in [
            (u16::MAX, 1_u16, true, u16::MAX),
            (4, 4, false, 4),
            (0, 9, false, 9),
        ] {
            let mut state = notification_state();
            state.next[TX] = next;
            state.pending[TX] = true;
            assert_eq!(
                rearm_tx_notifications(
                    &mut state,
                    |address| {
                        assert_eq!(address, 0x5002);
                        Ok(available)
                    },
                    |address, bytes| {
                        assert_eq!((address, bytes), (0x6000, 0_u16.to_le_bytes().as_slice()));
                        Ok(())
                    }
                )
                .unwrap(),
                pending
            );
            assert_eq!(state.pending[TX], pending);
            assert_eq!(state.next[TX], expected_next);
        }
    }

    #[test]
    fn tx_notification_helpers_use_current_queue_addresses_and_skip_disabled_or_reset_queues() {
        for reset in [false, true] {
            let mut state = notification_state();
            state.pending[TX] = true;
            state
                .mmio
                .write(if reset { 0x70 } else { 0x44 }, 4, 0)
                .unwrap();
            suppress_tx_notifications(&mut state, |_, _| {
                panic!("inactive TX queue must not write")
            });
            assert!(
                !rearm_tx_notifications(
                    &mut state,
                    |_| panic!("inactive TX queue must not read"),
                    |_, _| panic!("inactive TX queue must not write")
                )
                .unwrap()
            );
            assert!(!state.pending[TX]);
            for (offset, value) in [
                (0x30, 1_u32),
                (0x38, 8),
                (0x80, 0x7000),
                (0x90, 0x8000),
                (0xa0, 0x9000),
                (0x44, 1),
            ] {
                state.mmio.write(offset, 4, u64::from(value)).unwrap();
            }
            suppress_tx_notifications(&mut state, |address, _| {
                assert_eq!(address, 0x9000);
                Ok(())
            });
            assert!(state.pending[TX]);
            assert!(
                rearm_tx_notifications(
                    &mut state,
                    |address| {
                        assert_eq!(address, 0x8002);
                        Ok(1)
                    },
                    |address, _| {
                        assert_eq!(address, 0x9000);
                        Ok(())
                    }
                )
                .unwrap()
            );
        }
    }

    /// Advisory RAM holes remain recoverable; a readable hint that cannot be cleared prevents sleep.
    #[test]
    fn tx_advisory_write_failures_preserve_progress_without_a_stuck_suppression_hint() {
        let mut state = notification_state();
        suppress_tx_notifications(&mut state, |_, _| Err(DeviceError::Unmapped));
        assert!(!state.pending[TX]);
        for hint in [Err(DeviceError::Unmapped), Ok(0)] {
            assert!(
                rearm_tx_notifications(
                    &mut state,
                    |address| {
                        if address == 0x6000 {
                            hint
                        } else {
                            assert_eq!(address, 0x5002);
                            Ok(1)
                        }
                    },
                    |_, _| Err(DeviceError::Unmapped)
                )
                .unwrap()
            );
            assert!(state.pending[TX]);
        }
        assert_eq!(
            rearm_tx_notifications(
                &mut state,
                |address| {
                    assert_eq!(address, 0x6000);
                    Ok(NO_NOTIFY)
                },
                |_, _| Err(DeviceError::Unmapped)
            ),
            Err(DeviceError::Unmapped)
        );
        assert_eq!(
            rearm_tx_notifications(
                &mut state,
                |address| {
                    assert_eq!(address, 0x5002);
                    Err(DeviceError::Unmapped)
                },
                |_, _| Ok(())
            ),
            Err(DeviceError::Unmapped)
        );
    }

    /// Guest callback reenabling must be observed after publishing the final used index.
    #[test]
    fn reenabling_during_publication_requests_an_interrupt() {
        let mut state = notification_state();
        let batch = completed_batch(RX);
        let flags = std::cell::Cell::new(NO_INTERRUPT);
        let order = std::cell::RefCell::new(Vec::new());
        let is_interrupt_requested = publish_batch(
            &mut state,
            RX,
            &batch,
            |address, bytes| {
                if address == 0x3002 {
                    assert_eq!(bytes, 1_u16.to_le_bytes());
                    flags.set(0);
                }
                order.borrow_mut().push(address);
                Ok(())
            },
            |address| {
                assert_eq!(address, 0x2000);
                order.borrow_mut().push(address);
                Ok(flags.get())
            },
        )
        .unwrap();
        assert_eq!(*order.borrow(), [0x3004, 0x3002, 0x2000]);
        assert_eq!(state.next[RX], 1);
        assert!(is_interrupt_requested);
    }

    #[test]
    fn suppressed_completions_advance_the_queue_without_an_interrupt() {
        let mut state = notification_state();
        assert_eq!(
            publish_batch(
                &mut state,
                RX,
                &completed_batch(RX),
                |_, _| Ok(()),
                |_| Ok(NO_INTERRUPT),
            ),
            Ok(false)
        );
        assert_eq!(state.next[RX], 1);
    }

    #[test]
    fn each_queue_reads_its_own_hint_and_either_queue_can_request_notification() {
        let mut state = notification_state();
        for (queue, available_ring, flags) in [(TX, 0x5000, NO_INTERRUPT), (RX, 0x2000, 0)] {
            let is_interrupt_requested = publish_batch(
                &mut state,
                queue,
                &completed_batch(queue),
                |_, _| Ok(()),
                |address| {
                    assert_eq!(address, available_ring);
                    Ok(flags)
                },
            )
            .unwrap();
            assert_eq!(is_interrupt_requested, queue == RX);
        }
        assert_eq!(state.next, [1; 2]);
    }

    #[test]
    fn unreadable_interrupt_hints_notify_conservatively() {
        let mut state = notification_state();
        assert_eq!(
            publish_batch(
                &mut state,
                RX,
                &completed_batch(RX),
                |_, _| Ok(()),
                |_| Err(DeviceError::Unmapped),
            ),
            Ok(true)
        );
    }

    #[test]
    fn failed_or_empty_completion_does_not_read_the_interrupt_hint() {
        let mut state = notification_state();
        assert_eq!(
            publish_batch(
                &mut state,
                RX,
                &completed_batch(RX),
                |_, _| Err(DeviceError::Unmapped),
                |_| panic!("failed publication must not read flags"),
            ),
            Err(DeviceError::Unmapped)
        );
        let batch = capture(RX, &mut 0, 1, 32).unwrap();
        assert_eq!(
            publish_batch(
                &mut state,
                RX,
                &batch,
                |_, _| panic!("empty batch must not write"),
                |_| panic!("empty batch must not read flags"),
            ),
            Ok(false)
        );
        assert_eq!(state.next, [0; 2]);
    }

    /// Queue memory read before the index could predate the entries that the index publishes.
    #[test]
    fn queue_batch_reads_the_available_index_before_the_queue_memory() {
        let order = std::cell::RefCell::new(Vec::new());
        let batch = capture_queue_batch(
            &queue_mmio(8),
            RX,
            &mut 0,
            32,
            |address| {
                order.borrow_mut().push(address);
                Ok(2)
            },
            |address, len| {
                order.borrow_mut().push(address);
                if address == 0x3002 {
                    return Ok(7_u16.to_le_bytes().to_vec());
                }
                Ok(read_queue_memory(address, len))
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(*order.borrow(), [0x2002, 0x2004, 0x1000, 0x3002]);
        assert_eq!(batch.heads, [0, 1]);
        assert!(!batch.has_more);
        assert_eq!(batch.used_index, 7);
        assert_eq!(
            split_ring_chain(batch.descriptor_table.as_deref().unwrap(), 0, 8, MAX_CHAIN).unwrap()
                [0]
            .addr,
            100
        );
    }

    #[test]
    fn queue_batch_wraps_indices_and_keeps_the_step_limit() {
        let mut next = u16::MAX - 1;
        let mut batch = capture(RX, &mut next, 2, 3).unwrap();
        assert_eq!(batch.heads, [6, 7, 0]);
        assert!(batch.has_more);
        for head in [6, 7, 0] {
            assert_eq!(batch.next_head(), Some(head));
            batch.completions.push((head, 0));
        }
        assert_eq!(batch.next_head(), None);
        assert!(batch.has_remaining());
        assert_eq!(next, u16::MAX - 1);
    }

    #[test]
    fn queue_batch_resynchronizes_impossible_publication_without_reading_the_queue() {
        let mut next = 0;
        for _ in 0..2 {
            let batch = capture_queue_batch(
                &queue_mmio(8),
                RX,
                &mut next,
                32,
                |_| Ok(9),
                |_, _| panic!("empty queue must not copy descriptor metadata"),
            );
            assert!(batch.unwrap().is_none());
            assert_eq!(next, 9);
        }
    }

    /// An unmapped descriptor table completes captured heads with zero bytes and retains replies.
    #[test]
    fn unmapped_descriptor_table_keeps_valid_queue_metadata_recoverable() {
        let mut batch = capture_queue_batch(
            &queue_mmio(8),
            RX,
            &mut 0,
            32,
            |_| Ok(2),
            |address, len| match address {
                0x1000 => Err(DeviceError::Unmapped),
                0x3002 => Ok(6_u16.to_le_bytes().to_vec()),
                _ => Ok(read_queue_memory(address, len)),
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(batch.heads, [0, 1]);
        assert_eq!(batch.used_index, 6);
        assert!(batch.descriptor_table.is_none());
        let mut state = State {
            mmio: queue_mmio(8),
            next: [0; 2],
            pending_rx: Some(Reply {
                connection_number: 0,
                header: header(0),
                payload: Vec::new(),
            }),
            pending: [true; 2],
            held_tx_completions: 0,
        };
        for head in [0, 1] {
            assert_eq!(
                process_rx(&mut state, &batch, head, |_, _| panic!(
                    "unmapped table must not write"
                )),
                Some(0)
            );
            batch.completions.push((head, 0));
        }
        assert!(state.pending_rx.is_some());
        assert!(!batch.has_remaining());
        let mut last_write = Vec::new();
        publish_batch(
            &mut state,
            RX,
            &batch,
            |_, bytes| {
                last_write = bytes.to_vec();
                Ok(())
            },
            |_| Ok(0),
        )
        .unwrap();
        assert_eq!(last_write, 8_u16.to_le_bytes());
    }

    /// Used entries cross the ring boundary in at most two writes; the wrapped index is last.
    #[test]
    fn wrapped_completions_publish_entries_before_the_index() {
        let mut batch = completed_batch(RX);
        batch.used_index = u16::MAX;
        batch.completions = vec![(3, 44), (4, 48), (5, 52)];
        let mut writes = Vec::new();
        publish_batch(
            &mut notification_state(),
            RX,
            &batch,
            |address, bytes| {
                writes.push((address, bytes.to_vec()));
                Ok(())
            },
            |_| Ok(0),
        )
        .unwrap();
        let used_entry = |head: u32, len: u32| [head.to_le_bytes(), len.to_le_bytes()].concat();
        let entry_address = |slot| batch.used_ring + 4 + slot * 8_u64;
        assert_eq!(
            writes,
            [
                (entry_address(7), used_entry(3, 44)),
                (
                    entry_address(0),
                    [used_entry(4, 48), used_entry(5, 52)].concat()
                ),
                (batch.used_ring + 2, 2_u16.to_le_bytes().to_vec()),
            ]
        );
    }

    #[test]
    fn invalid_batch_heads_and_rx_write_failures_preserve_pending_control() {
        let pending = Reply {
            connection_number: 0,
            header: VsockHeader {
                src_port: u32::MAX,
                dst_port: u32::MAX,
                len: 0,
                op: 3,
                ..header(0)
            },
            payload: Vec::new(),
        };
        let mut state = State {
            mmio: queue_mmio(8),
            next: [0; 2],
            pending_rx: Some(pending.clone()),
            pending: [true; 2],
            held_tx_completions: 0,
        };
        let batch = capture(RX, &mut 0, 1, 32).unwrap();
        assert_eq!(
            process_rx(&mut state, &batch, 8, |_, _| panic!(
                "invalid head must not write"
            )),
            Some(0)
        );
        assert_eq!(state.pending_rx.as_ref().unwrap().header, pending.header);
        assert_eq!(
            process_rx(&mut state, &batch, 0, |_, _| Err(DeviceError::Unmapped)),
            Some(0)
        );
        assert_eq!(state.pending_rx.as_ref().unwrap().header, pending.header);
        let mut written = Vec::new();
        assert_eq!(
            process_rx(&mut state, &batch, 0, |_, bytes| {
                written.extend_from_slice(bytes);
                Ok(())
            }),
            Some(44)
        );
        assert_eq!(written, pending.header.encode());
        assert!(state.pending_rx.is_none());
    }

    #[test]
    fn partial_rx_packet_drains_only_after_every_write_succeeds() {
        let mut reply = Reply {
            connection_number: 0,
            header: header(5),
            payload: b"abcde".to_vec(),
        };
        let descriptors = [
            SplitRingDescriptor {
                addr: 0,
                len: 44,
                flags: SPLIT_RING_DESC_F_NEXT | SPLIT_RING_DESC_F_WRITE,
                next: 1,
            },
            SplitRingDescriptor {
                addr: 100,
                len: 2,
                flags: SPLIT_RING_DESC_F_WRITE,
                next: 0,
            },
        ];
        assert!(
            write_rx_packet(&mut reply, GuestBytes::new(&descriptors), |_, _| {
                Err(DeviceError::Unmapped)
            })
            .is_err()
        );
        assert_eq!(reply.payload, b"abcde");
        let mut written = Vec::new();
        assert_eq!(
            write_rx_packet(&mut reply, GuestBytes::new(&descriptors), |_, bytes| {
                written.extend_from_slice(bytes);
                Ok(())
            })
            .unwrap(),
            46
        );
        assert_eq!(VsockHeader::parse(&written).unwrap().0.len, 2);
        assert_eq!(&written[VSOCK_HEADER_BYTES..], b"ab");
        assert_eq!(reply.payload, b"cde");
    }

    #[derive(Default)]
    struct ReceivedRanges(Mutex<Vec<GuestRange>>);

    impl relay::Endpoint for std::sync::Arc<ReceivedRanges> {
        fn write_from_guest(&self, sources: GuestBytes<'_>) -> Result<(), ()> {
            self.0.lock().unwrap().extend(sources.ranges());
            Ok(())
        }

        fn read_into_guest(&self, _: GuestBytes<'_>) -> Result<u64, ()> {
            panic!("a sent packet reads no output")
        }
    }

    /// A queue whose only packet is a header at `100` followed by `payload` descriptors, given as
    /// lengths and extra flags, at multiples of `0x1_0000`.
    fn tx_batch(payload: &[(u32, u16)]) -> QueueBatch {
        let header = (100, u32::try_from(VSOCK_HEADER_BYTES).unwrap(), 0);
        let pieces = (1_u64..).zip(payload);
        let pieces = pieces.map(|(index, &(len, flags))| (index << 16, len, flags));
        let mut table = Vec::new();
        for (index, (address, len, flags)) in (0_u16..).zip(std::iter::once(header).chain(pieces)) {
            let has_next = usize::from(index) < payload.len();
            let next_flag = if has_next { SPLIT_RING_DESC_F_NEXT } else { 0 };
            table.extend(address.to_le_bytes());
            table.extend(len.to_le_bytes());
            table.extend((flags | next_flag).to_le_bytes());
            table.extend((index + 1).to_le_bytes());
        }
        QueueBatch {
            size: u16::try_from(payload.len() + 1).unwrap(),
            used_ring: 0,
            used_index: 0,
            descriptor_table: Some(table),
            heads: vec![0],
            completions: Vec::new(),
            has_more: false,
        }
    }

    /// Sends `batch`'s packet with a header that claims `claimed_len` bytes on a new agent
    /// connection. Returns whether it carried payload, the ranges its endpoint got, and whether the
    /// connection survived without a reset for the guest.
    fn send_packet(batch: &QueueBatch, claimed_len: u32) -> (bool, Vec<GuestRange>, bool) {
        const OP_RST: u16 = 3;
        *crate::switch() = terra_vsock_device::VsockSwitch::new();
        let request = VsockHeader { op: 1, ..header(0) };
        let connection = crate::switch().rx(&request, &[]).unwrap();
        let received = std::sync::Arc::new(ReceivedRanges::default());
        let attached = relay::Attached::new(connection, received.clone()).unwrap();
        let has_payload = process_tx(
            batch,
            0,
            |address, len| {
                assert_eq!((address, len), (100, VSOCK_HEADER_BYTES as u64));
                Ok(header(claimed_len).encode().to_vec())
            },
            read_guest_bytes,
        );
        drop(attached);
        let is_reset = crate::switch()
            .take_replies()
            .iter()
            .any(|reply| reply.header.op == OP_RST);
        let is_current = crate::switch().is_current(connection);
        assert_ne!(
            is_current, is_reset,
            "the guest learns that its connection ended"
        );
        let ranges = std::mem::take(&mut *received.0.lock().unwrap());
        (has_payload, ranges, is_current)
    }

    /// Linux sends 64 KiB from fragmented memory as 16 single pages behind the header.
    #[test]
    fn a_full_packet_in_scattered_pages_reaches_its_endpoint() {
        let _guard = crate::SWITCH_TEST.lock().unwrap();
        for pieces in [1, 16, MAX_GUEST_TRANSFER_RANGES] {
            let len = MAX_PACKET_DATA_BYTES / u32::try_from(pieces).unwrap();
            let expected: Vec<_> = (1..=pieces as u64)
                .map(|index| GuestRange {
                    offset: index << 16,
                    len: len.into(),
                })
                .collect();
            let sent = send_packet(&tx_batch(&vec![(len, 0); pieces]), MAX_PACKET_DATA_BYTES);
            assert_eq!(sent, (true, expected, true));
        }
    }

    /// The guest is told that every packet was sent, so a dropped one would leave a silent hole in
    /// its stream.
    #[test]
    fn a_packet_that_cannot_be_taken_resets_its_connection() {
        let _guard = crate::SWITCH_TEST.lock().unwrap();
        let too_many = vec![(1, 0); MAX_GUEST_TRANSFER_RANGES + 1];
        for (payload, claimed_len) in [
            (too_many.as_slice(), u32::try_from(too_many.len()).unwrap()),
            (&[(5, SPLIT_RING_DESC_F_WRITE)], 5),
            (&[(5, 0)], 0),
            (&[(5, 0)], 4),
            (&[(5, 0)], 6),
            (&[], 5),
            (&[(MAX_PACKET_DATA_BYTES + 1, 0)], MAX_PACKET_DATA_BYTES + 1),
        ] {
            let (_, ranges, is_current) = send_packet(&tx_batch(payload), claimed_len);
            assert!(ranges.is_empty(), "{claimed_len} bytes in {payload:?}");
            assert!(!is_current, "{claimed_len} bytes in {payload:?}");
        }
        let mut long_header = tx_batch(&[(5, 0)]);
        let table = long_header.descriptor_table.as_mut().unwrap();
        let len = u32::try_from(VSOCK_HEADER_BYTES).unwrap() + 1;
        table[8..12].copy_from_slice(&len.to_le_bytes());
        assert!(!send_packet(&long_header, 5).2);
    }

    #[test]
    fn an_unreadable_buffered_payload_resets_its_connection() {
        let _guard = crate::SWITCH_TEST.lock().unwrap();
        *crate::switch() = terra_vsock_device::VsockSwitch::new();
        let request = VsockHeader { op: 1, ..header(0) };
        let connection = crate::switch().rx(&request, &[]).unwrap();
        process_tx(
            &tx_batch(&[(5, 0)]),
            0,
            |_, _| Ok(header(5).encode().to_vec()),
            |_| Err(DeviceError::Unmapped),
        );
        assert!(!crate::switch().is_current(connection));
    }

    #[test]
    fn a_packet_without_a_readable_header_is_dropped() {
        let short = u32::try_from(VSOCK_HEADER_BYTES).unwrap() - 1;
        for (len, flags) in [(short, 0), (short + 1, SPLIT_RING_DESC_F_WRITE)] {
            let mut batch = tx_batch(&[]);
            let table = batch.descriptor_table.as_mut().unwrap();
            table[8..12].copy_from_slice(&len.to_le_bytes());
            table[12..14].copy_from_slice(&flags.to_le_bytes());
            assert!(!process_tx(
                &batch,
                0,
                |_, _| panic!("invalid header"),
                |_| panic!("no packet")
            ));
        }
        assert!(!process_tx(
            &tx_batch(&[]),
            0,
            |_, _| Err(DeviceError::Unmapped),
            |_| panic!("no packet")
        ));
    }

    #[test]
    fn header_only_rx_keeps_payload_for_a_writable_buffer() {
        assert_eq!(rx_used_len(VSOCK_HEADER_BYTES, b"x"), Some(0));
        assert_eq!(rx_used_len(VSOCK_HEADER_BYTES + 1, b"x"), None);
    }
    #[test]
    fn guest_status_reset_wakes_role_retirement_without_a_queue_bell() {
        use terra_vsock_device::{Role, VsockSwitch};

        let _guard = crate::SWITCH_TEST.lock().unwrap();
        for bytes in [vec![0], 0_u32.to_le_bytes().to_vec()] {
            *super::super::switch() = VsockSwitch::new();
            for port in [
                terra_protocol::vsock::AGENT_PORT,
                terra_protocol::vsock::CONTROL_PORT,
            ] {
                let request = VsockHeader {
                    op: 1,
                    len: 0,
                    src_port: port,
                    dst_port: port,
                    ..header(0)
                };
                super::super::switch().rx(&request, &[]);
            }
            let mut state = State {
                mmio: MmioTransport::new(
                    4096,
                    19,
                    VIRTIO_F_VERSION_1,
                    u64::from(GUEST_CID).to_le_bytes().to_vec(),
                )
                .with_queue_count(3),
                next: [7, 9],
                pending_rx: None,
                pending: [true, true],
                held_tx_completions: 0,
            };
            let _ = super::super::WORK.take();
            write_transport(&mut state, 0x70, u8::try_from(bytes.len()).unwrap(), 0).unwrap();
            assert_ne!(super::super::WORK.take(), 0);
            assert_eq!(state.next, [0, 0]);
            assert_eq!(state.pending, [false, false]);
            assert!(super::super::switch().connection(Role::Agent).is_none());
            assert!(super::super::switch().connection(Role::Control).is_none());
            assert_eq!(super::super::switch().retirements().count(), 2);
        }
    }
}
