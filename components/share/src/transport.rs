mod codec;
mod io;
mod nodes;
mod requests;

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use futures::future::{Either, poll_fn, select};

use terra_device_transport::{
    DeviceError, Doorbell, GuestBytes, MmioTransport, REG_STATUS, SPLIT_RING_DESC_F_NEXT,
    SPLIT_RING_DESC_F_WRITE, SplitRingDescriptor, VIRTIO_F_VERSION_1, WriteOutcome,
    complete_split_ring_entry, memory, read, read_guest_bytes, read_split_ring_available, read_u16,
    split_ring_chain, write, write_guest_bytes,
};
use terra_limits::{MAX_GUEST_COPY_BYTES, MAX_SHARE_NODES};

use self::codec::{dirent_size, forget_batch, guest_inode, host_error, push_dirent};
use self::nodes::{
    DirectoryListing, NodeKey, NodeRecord, OpenDirectory, OpenHandle, clear_runtime, forget,
    node_key, take_prune_reply,
};
use crate::terra::share::host;
use crate::wire;
use crate::wire::u64_at;

const QUEUE_SIZE: u16 = 256;
const DEVICE_ID: u32 = 26;
/// The pages of the largest transfer, and one buffer each for both headers and both argument blocks.
const MAX_CHAIN: usize = wire::MAX_TRANSFER_PAGES as usize + 4;
const WRITE_PAYLOAD_START: u64 = (wire::HEADER + wire::WRITE_IN) as u64;
const MAX_HANDLES: usize = 2048;
const MAX_DIRECTORIES: usize = 2048;
const CLOSE_FLUSH_TIMEOUT: u64 = 1_000_000_000;
const PRESSURE_RETRY_INTERVAL: u64 = 10_000_000;
const PRESSURE_RETRIES: u32 = 200;
const MAX_READDIR_ENTRIES: usize = 64;
const MAX_READDIR_IDENTITY_CONCURRENCY: usize = 8;

#[derive(Clone)]
struct PendingReply {
    queue: usize,
    head: u16,
    output: Vec<SplitRingDescriptor>,
    unique: u64,
    reset_count: u64,
}

/// What follows the reply header.
enum ReplyBody {
    Bytes(Vec<u8>),
    /// This many bytes, which the host already copied behind the header's place in guest RAM.
    InGuest(u32),
}

impl PendingReply {
    /// Answers the request unless the device reset since it arrived; a reply the guest cannot
    /// receive completes the chain empty.
    fn send(&self, result: Result<ReplyBody, i32>) -> Result<(), DeviceError> {
        if current_reset_count()? != self.reset_count {
            return Ok(());
        }
        let (errno, body, in_guest) = match result {
            Ok(ReplyBody::Bytes(body)) => (0, body, 0),
            Ok(ReplyBody::InGuest(count)) => (0, Vec::new(), count as usize),
            Err(errno) => (errno, Vec::new(), 0),
        };
        let reply = wire::reply(self.unique, errno, &body, in_guest);
        let is_written = write_guest_bytes(GuestBytes::new(&self.output), &reply).is_ok();
        let used = if is_written {
            reply.len() + in_guest
        } else {
            0
        };
        complete(
            self.queue,
            self.head,
            u32::try_from(used).map_err(|_| DeviceError::TooLarge)?,
        )
    }
}

/// Returns the encoded directory entries after `cookie`, an ordinal into the snapshot.
async fn readdir(
    snapshot: &mut Option<DirectoryListing>,
    opened: &host::Opened,
    parent: &Arc<host::Descriptor>,
    cookie: u64,
    max_bytes: usize,
) -> Result<Vec<u8>, i32> {
    let listing = match snapshot.take().filter(|_| cookie != 0) {
        Some(listing) => snapshot.insert(listing),
        None => snapshot.insert(DirectoryListing::read(opened).await?),
    };
    let skipped = usize::try_from(cookie).map_err(|_| wire::EINVAL)?;
    let mut entries = listing.entries.iter().enumerate().skip(skipped).peekable();
    let mut out = Vec::new();
    let mut listed = 0;
    loop {
        let mut batch = Vec::new();
        let mut batch_bytes = out.len();
        while listed + batch.len() < MAX_READDIR_ENTRIES
            && let Some(&(index, entry)) = entries.peek()
        {
            let size = dirent_size(entry);
            if size > max_bytes.saturating_sub(batch_bytes) {
                break;
            }
            entries.next();
            batch_bytes += size;
            batch.push((index, entry));
        }
        if batch.is_empty() {
            if out.is_empty() && entries.peek().is_some() {
                return Err(wire::EINVAL);
            }
            return Ok(out);
        }
        for chunk in batch.chunks(MAX_READDIR_IDENTITY_CONCURRENCY) {
            let lookups = chunk.iter().map(|&(index, entry)| {
                let parent = Arc::clone(parent);
                let name = entry.name.clone();
                async move { (index, entry, host::identity_at(&parent, name).await) }
            });
            for (index, entry, identity) in futures::future::join_all(lookups).await {
                let inode = match identity {
                    Ok(identity) => guest_inode(&identity),
                    // see names_holding_a_colon_or_backslash_are_listed_but_refused
                    Err(host::Error::Invalid) => u64::MAX,
                    // A name longer than the 255-byte `name_max` the share reports stays hidden.
                    Err(host::Error::Missing | host::Error::NameTooLong) => continue,
                    Err(error) => return Err(host_error(error)),
                };
                let next = u64::try_from(index + 1).map_err(|_| wire::EINVAL)?;
                push_dirent(&mut out, entry, inode, next);
                listed += 1;
            }
        }
    }
}

#[derive(Default)]
struct State {
    parked_prune: Option<PendingReply>,
    is_prune_enabled: bool,
    max_nodes: usize,
    nodes: BTreeMap<u64, NodeRecord>,
    node_id_by_identity: BTreeMap<NodeKey, u64>,
    queued_prunes: VecDeque<u64>,
    handles: BTreeMap<u64, OpenHandle>,
    directories: BTreeMap<u64, OpenDirectory>,
    reserved_nodes: usize,
    reserved_handles: usize,
    next_handle: u64,
    next_node: u64,
}

impl State {
    fn new(max_nodes: usize) -> Self {
        Self {
            max_nodes,
            ..Self::default()
        }
    }

    /// Returns whether `count` more nodes fit beside the live and reserved ones.
    fn has_room_for(&self, count: usize) -> bool {
        self.nodes.len() + self.reserved_nodes + count <= self.max_nodes
    }

    fn set_root(&mut self, root: NodeRecord) {
        self.node_id_by_identity.insert(root.key, 1);
        self.nodes.insert(1, root);
    }
}

struct Transport {
    mmio: MmioTransport,
    next: [u16; 2],
    reset_count: u64,
}

// The component is single-threaded: its tasks interleave only at `.await`.
static STATE: Mutex<Option<State>> = Mutex::new(None);
static TRANSPORT: Mutex<Option<Transport>> = Mutex::new(None);
static WORK: Doorbell = Doorbell::new();

fn transport<T>(
    f: impl FnOnce(&mut Transport) -> Result<T, DeviceError>,
) -> Result<T, DeviceError> {
    let mut transport = TRANSPORT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let transport = transport.as_mut().ok_or(DeviceError::NotReady)?;
    f(transport)
}

fn current_reset_count() -> Result<u64, DeviceError> {
    transport(|transport| Ok(transport.reset_count))
}

/// Answers the parked prune request with the queued prune requests, if there are any, and keeps
/// it parked otherwise.
fn send_queued_prunes(state: &mut State, now: u64) -> Result<(), DeviceError> {
    let Some(reply) = state.parked_prune.take() else {
        return Ok(());
    };
    let Some(payload) = take_prune_reply(state, || now) else {
        state.parked_prune = Some(reply);
        return Ok(());
    };
    reply.send(Ok(ReplyBody::Bytes(payload)))
}

/// Takes the next available request chain off `queue`, returning its head, descriptor table and
/// queue size.
fn take_available(queue: usize) -> Result<Option<(u16, u64, u16)>, DeviceError> {
    transport(|transport| {
        if transport.mmio.negotiated() & VIRTIO_F_VERSION_1 == 0 {
            return Err(DeviceError::NotReady);
        }
        let (desc, avail, _, size) = transport
            .mmio
            .queue_addrs_for(queue)
            .ok_or(DeviceError::NotReady)?;
        let mut next = transport.next[queue];
        let (_, head) = read_split_ring_available(avail, size, &mut next, read_u16)?;
        transport.next[queue] = next.wrapping_add(u16::from(head.is_some()));
        Ok(head.map(|head| (head, desc, size)))
    })
}

fn complete(queue: usize, head: u16, used: u32) -> Result<(), DeviceError> {
    transport(|transport| {
        let (_, _, used_ring, size) = transport
            .mmio
            .queue_addrs_for(queue)
            .ok_or(DeviceError::NotReady)?;
        complete_split_ring_entry(used_ring, size, head, used, read_u16, write)?;
        transport.mmio.signal_used();
        Ok(())
    })
}

/// Applies a FORGET or `FORGET_MULTI`, which the guest sends no reply for, and returns whether the
/// request was one.
fn forget_request(state: &mut State, request: &wire::Request<'_>) -> bool {
    match request.opcode {
        wire::FORGET => forget(state, request.node, u64_at(request.body, 0).unwrap_or(0)),
        wire::FORGET_MULTI => {
            if let Ok(batch) = forget_batch(request.body) {
                for (id, count) in batch {
                    forget(state, id, count);
                }
            }
        }
        _ => return false,
    }
    true
}

struct RequestBuffers {
    /// The request up to a WRITE's payload, or up to a length no other served request reaches.
    bytes: Vec<u8>,
    input: Vec<SplitRingDescriptor>,
    output: Vec<SplitRingDescriptor>,
}

fn read_request_buffers(desc: u64, head: u16, size: u16) -> Result<RequestBuffers, DeviceError> {
    let table = read(
        desc,
        u64::from(size) * terra_device_transport::SPLIT_RING_DESCRIPTOR_BYTES as u64,
    )?;
    let chain = split_ring_chain(
        &table,
        head,
        size,
        MAX_CHAIN,
        SPLIT_RING_DESC_F_NEXT | SPLIT_RING_DESC_F_WRITE,
    )?;
    let (input, output) = chain.split_at(
        chain
            .iter()
            .position(|descriptor| descriptor.flags & SPLIT_RING_DESC_F_WRITE != 0)
            .unwrap_or(chain.len()),
    );
    if input.is_empty()
        || output
            .iter()
            .any(|descriptor| descriptor.flags & SPLIT_RING_DESC_F_WRITE == 0)
    {
        return Err(DeviceError::BadLen);
    }
    let (head, rest) = GuestBytes::new(input).split_at(WRITE_PAYLOAD_START);
    let mut bytes = read_guest_bytes(head)?;
    if wire::opcode(&bytes) != Ok(wire::WRITE) {
        // Every other request the device serves is far shorter than one copy.
        let (body, _) = rest.split_at(MAX_GUEST_COPY_BYTES);
        bytes.append(&mut read_guest_bytes(body)?);
    }
    Ok(RequestBuffers {
        bytes,
        input: input.to_vec(),
        output: output.to_vec(),
    })
}

/// The errno that refuses a `RECEIVE_PRUNE`, or `None` when the request may be parked.
fn prune_receiver_refusal(
    state: &State,
    node: u64,
    body: &[u8],
    output: &[SplitRingDescriptor],
) -> Option<i32> {
    let reply_capacity = GuestBytes::new(output).len();
    if !state.is_prune_enabled {
        Some(wire::ENODEV)
    } else if state.parked_prune.is_some() {
        Some(wire::EBUSY)
    } else if node != 1
        || !body.is_empty()
        || reply_capacity < (wire::OUT_HEADER + wire::PRUNE_REPLY_BYTES) as u64
    {
        Some(wire::EINVAL)
    } else {
        None
    }
}

/// Takes one request chain off `queue` and answers it or hands it to the scheduler. Returns
/// whether it took a chain.
fn process_request(
    state: &mut State,
    scheduler: &mut io::IoScheduler,
    queue: usize,
) -> Result<bool, DeviceError> {
    let reset_count = current_reset_count()?;
    let Some((head, desc, size)) = take_available(queue)? else {
        return Ok(false);
    };
    let Ok(RequestBuffers {
        mut bytes,
        input,
        output,
    }) = read_request_buffers(desc, head, size)
    else {
        complete(queue, head, 0)?;
        return Ok(true);
    };
    let input = GuestBytes::new(&input);
    let parsed = wire::request(&bytes, usize::try_from(input.len()).unwrap_or(usize::MAX));
    let reply = PendingReply {
        queue,
        head,
        output,
        unique: parsed.as_ref().map_or(0, |request| request.unique),
        reset_count,
    };
    if parsed
        .as_ref()
        .is_ok_and(|request| forget_request(state, request))
        || reply.output.is_empty()
    {
        complete(queue, head, 0)?;
        return Ok(true);
    }
    let wire::Request {
        opcode,
        unique,
        node,
        body,
        payload_len,
    } = match parsed {
        Ok(request) => request,
        Err(errno) => {
            reply.send(Err(errno))?;
            return Ok(true);
        }
    };
    if opcode == wire::RECEIVE_PRUNE {
        if let Some(errno) = prune_receiver_refusal(state, node, body, &reply.output) {
            reply.send(Err(errno))?;
        } else {
            state.parked_prune = Some(reply);
            send_queued_prunes(state, crate::wasi::clocks::monotonic_clock::now())?;
        }
        return Ok(true);
    }
    if opcode == wire::CANCEL_PRUNE {
        state.is_prune_enabled = false;
        if let Some(parked) = state.parked_prune.take() {
            parked.send(Err(wire::ENODEV))?;
        }
        reply.send(Ok(ReplyBody::Bytes(Vec::new())))?;
        return Ok(true);
    }
    let request_len = wire::HEADER + body.len();
    bytes.truncate(request_len);
    let request = requests::OwnedRequest {
        opcode,
        node,
        unique,
        bytes,
        payload_len,
    };
    let guest_data = if opcode == wire::WRITE {
        input.split_at(WRITE_PAYLOAD_START).1
    } else {
        GuestBytes::new(&reply.output)
            .split_at(wire::OUT_HEADER as u64)
            .1
    };
    execute_request(state, scheduler, request, guest_data, &reply)?;
    Ok(true)
}

/// Answers `request` at once or leaves its reply to the scheduler.
fn execute_request(
    state: &mut State,
    scheduler: &mut io::IoScheduler,
    request: requests::OwnedRequest,
    guest_data: GuestBytes<'_>,
    reply: &PendingReply,
) -> Result<(), DeviceError> {
    if request.opcode == wire::INIT && scheduler.has_work_from_reset_count(reply.reset_count) {
        return reply.send(Err(wire::EBUSY));
    }
    match requests::dispatch(state, request, guest_data, reply.reset_count) {
        Ok(requests::Dispatch::Reply(body)) => reply.send(Ok(ReplyBody::Bytes(body))),
        Ok(requests::Dispatch::Io(operation)) => {
            match scheduler.enqueue(operation, reply.clone()) {
                Ok(()) => Ok(()),
                Err(errno) => reply.send(Err(errno)),
            }
        }
        Err(errno) => reply.send(Err(errno)),
    }
}

pub async fn configure(tag: &str, max_nodes: u32) -> Result<(), DeviceError> {
    let max_nodes = usize::try_from(max_nodes).map_err(|_| DeviceError::BadLen)?;
    if tag.is_empty() || tag.len() > 36 || !(1..=MAX_SHARE_NODES).contains(&max_nodes) {
        return Err(DeviceError::BadLen);
    }
    let mut config = vec![0; 40];
    config[..tag.len()].copy_from_slice(tag.as_bytes());
    config[36..40].copy_from_slice(&1_u32.to_le_bytes());
    let entry = host::root().await.map_err(|_| DeviceError::Io)?;
    let root = NodeRecord::new(
        node_key(&entry.stat.identity, host::FileKind::Directory),
        Arc::new(entry.descriptor),
        crate::wasi::clocks::monotonic_clock::now(),
    );
    let mut state = State::new(max_nodes);
    state.set_root(root);
    *STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(state);
    *TRANSPORT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some(new_transport(memory::address_limit(), config));
    WORK.reset();
    Ok(())
}

fn new_transport(ram_size: u64, config: Vec<u8>) -> Transport {
    Transport {
        mmio: MmioTransport::new(ram_size, DEVICE_ID, VIRTIO_F_VERSION_1, QUEUE_SIZE, config)
            .with_queue_count(2),
        next: [0; 2],
        reset_count: 0,
    }
}

pub fn mmio_read(addr: u64, width: u8) -> Result<u64, DeviceError> {
    transport(|transport| transport.mmio.read(addr, width).map_err(DeviceError::from))
}

pub fn mmio_write(addr: u64, width: u8, value: u64) -> Result<(), DeviceError> {
    transport(|transport| write_register(transport, addr, width, value))
}

fn write_register(
    transport: &mut Transport,
    addr: u64,
    width: u8,
    value: u64,
) -> Result<(), DeviceError> {
    match transport.mmio.write(addr, width, value)? {
        WriteOutcome::None => {}
        WriteOutcome::QueueNotify(queue) => WORK.ring(1 << queue),
        WriteOutcome::Reset => {
            transport.reset_count = transport.reset_count.wrapping_add(1);
            transport.next = [0; 2];
            WORK.clear();
            WORK.ring(0);
        }
    }
    Ok(())
}

struct ReadyWork {
    completed: Option<io::CompletedIo>,
    queues: u32,
}

fn poll_work(
    context: &mut Context<'_>,
    scheduler: &mut io::IoScheduler,
    known_reset_count: u64,
) -> Poll<ReadyWork> {
    WORK.register(context.waker());
    let completed = scheduler.poll_complete(context);
    let queues = WORK.take();
    if completed.is_some()
        || queues != 0
        || WORK.is_closed()
        || current_reset_count().ok() != Some(known_reset_count)
    {
        Poll::Ready(ReadyWork { completed, queues })
    } else {
        Poll::Pending
    }
}

pub async fn run() -> Result<(), DeviceError> {
    let mut scheduler = io::IoScheduler::default();
    let Ok(mut known_reset_count) = current_reset_count() else {
        return Ok(());
    };
    while !WORK.is_closed() {
        let ReadyWork { completed, queues } =
            poll_fn(|context| poll_work(context, &mut scheduler, known_reset_count)).await;
        if let Some(completed) = completed {
            let _ = completed.reply.send(completed.result);
        }
        {
            let mut state = STATE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Ok(observed_reset_count) = current_reset_count() else {
                break;
            };
            if observed_reset_count != known_reset_count {
                scheduler.discard_pending();
                if let Some(state) = state.as_mut() {
                    clear_runtime(state);
                }
                known_reset_count = observed_reset_count;
            }
            if let Some(state) = state.as_mut() {
                for queue in (0..2).filter(|queue| queues & (1 << queue) != 0) {
                    // Wait for reset or another doorbell when the queue is unready or guest memory fails.
                    if let Ok(true) = process_request(state, &mut scheduler, queue) {
                        WORK.ring(1 << queue);
                    }
                }
            }
        }
        wit_bindgen::rt::async_support::yield_async().await;
    }
    Ok(())
}

pub fn reset() {
    let _ = mmio_write(REG_STATUS, 4, 0);
}

pub async fn close() -> Result<(), DeviceError> {
    reset();
    WORK.close();
    *TRANSPORT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    let flush = async {
        let Some(state) = STATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        else {
            return Ok(());
        };
        let results = futures::future::join_all(
            state
                .handles
                .values()
                .filter(|handle| handle.is_writable)
                .map(|handle| host::sync_data(&handle.opened)),
        )
        .await;
        if results.iter().any(Result::is_err) {
            Err(DeviceError::Io)
        } else {
            Ok(())
        }
    };
    let deadline = crate::wasi::clocks::monotonic_clock::wait_for(CLOSE_FLUSH_TIMEOUT);
    futures::pin_mut!(flush, deadline);
    match select(flush, deadline).await {
        Either::Left((result, _)) => result,
        Either::Right(((), _)) => Err(DeviceError::Io),
    }
}

#[cfg(kani)]
mod proofs;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_discards_pending_indices() {
        let mut transport = new_transport(65536, Vec::new());
        transport.next = [3, 7];
        transport.reset_count = 11;
        write_register(&mut transport, REG_STATUS, 4, 0).unwrap();
        assert_eq!(transport.reset_count, 12);
        assert_eq!(transport.next, [0, 0]);
    }

    /// A `RECEIVE_PRUNE` that arrives once pruning is off (`CANCEL_PRUNE` came first) gets ENODEV,
    /// the errno the guest kernel treats as a quiet stop.
    #[test]
    fn receive_prune_after_cancel_is_enodev() {
        let output = [SplitRingDescriptor {
            addr: 0,
            len: 4096,
            flags: SPLIT_RING_DESC_F_WRITE,
            next: 0,
        }];
        let mut state = State::new(1);
        state.is_prune_enabled = true;
        assert_eq!(prune_receiver_refusal(&state, 1, &[], &output), None);
        state.is_prune_enabled = false;
        assert_eq!(
            prune_receiver_refusal(&state, 1, &[], &output),
            Some(wire::ENODEV)
        );
    }

    /// A buffer too small for one entry is an error; an empty reply would read as the end of the
    /// directory.
    #[allow(unsafe_code)]
    #[test]
    fn readdir_refuses_a_buffer_too_small_for_one_entry() {
        let name = "a".to_owned();
        let mut snapshot = Some(nodes::tests::listing(
            ["skipped".to_owned(), name]
                .map(|name| host::DirectoryEntry {
                    name,
                    kind: host::FileKind::RegularFile,
                })
                .into(),
        ));
        let parent = nodes::tests::placeholder_descriptor();
        // SAFETY: the handle is never used, and the value is forgotten so its drop never runs.
        let opened = std::mem::ManuallyDrop::new(unsafe { host::Opened::from_handle(1) });
        let result = futures::executor::block_on(readdir(&mut snapshot, &opened, &parent, 1, 8));
        assert_eq!(result, Err(wire::EINVAL));
        snapshot = Some(DirectoryListing::default());
        let result = futures::executor::block_on(readdir(&mut snapshot, &opened, &parent, 1, 8));
        assert_eq!(result, Ok(Vec::new()));
    }
}
