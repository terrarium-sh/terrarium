mod codec;
mod nodes;
mod requests;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use futures::future::{Either, select};

use terra_device_transport::{
    DeviceError, GuestBytes, MmioTransport, QUEUE_SIZE, REG_STATUS, RequestDevice,
    SPLIT_RING_DESC_F_WRITE, SplitRingDescriptor, VIRTIO_F_VERSION_1, memory, read_guest_bytes,
};
use terra_limits::{MAX_GUEST_COPY_BYTES, MAX_SHARE_NODES};
use zerocopy::{Immutable, IntoBytes};

use self::nodes::{NodeKey, NodeRecord, OpenHandle, ROOT, forget, node_key};
use crate::terra::share::host;
use crate::wire::{self, Opcode};

const DEVICE_ID: u32 = 26;
const MAX_TAG_BYTES: usize = 36;
const WRITE_PAYLOAD_START: u64 = (wire::HEADER + wire::WRITE_IN) as u64;
const CLOSE_FLUSH_TIMEOUT_NANOS: u64 = 1_000_000_000;
const PRESSURE_RETRY_INTERVAL_NANOS: u64 = 5_000_000;
const MAX_PRESSURE_RETRIES: usize = 2;
const CACHED_ENTRY_TTL_SECS: u64 = 1;

/// The kernel's `virtio_fs_config`, with its field names.
#[derive(IntoBytes, Immutable)]
#[repr(C)]
struct Config {
    tag: [u8; MAX_TAG_BYTES],
    num_request_queues: u32,
}

/// What follows the reply header.
enum ReplyBody {
    Bytes(Vec<u8>),
    /// This many bytes, which the host already copied behind the header's place in guest RAM.
    InGuest(u32),
}

#[derive(Default)]
struct State {
    mount: Option<MountIdentity>,
    max_nodes: usize,
    nodes: BTreeMap<u64, NodeRecord>,
    node_id_by_object: BTreeMap<NodeKey, u64>,
    /// Counts the renames and removals that have finished.
    namespace_changes: u64,
    handles: BTreeMap<(u64, u64), OpenHandle>,
    /// Places that requests hold for the nodes they are about to add.
    reserved_nodes: usize,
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

    fn has_room_for_a_node(&self) -> bool {
        self.nodes.len() + self.reserved_nodes < self.max_nodes
    }

    fn set_root(&mut self, root: host::Object) {
        self.node_id_by_object.insert(node_key(&root), ROOT);
        self.nodes.insert(ROOT, NodeRecord::new(root));
    }

    /// The guest kernel keeps an unused name that is still valid, but drops one that is not. The
    /// last quarter of the table therefore stays free for the nodes the guest is using.
    fn entry_ttl_secs(&self) -> u64 {
        if self.nodes.len() <= self.max_nodes / 4 * 3 {
            CACHED_ENTRY_TTL_SECS
        } else {
            0
        }
    }
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
pub static DEVICE: RequestDevice = RequestDevice::new();

fn lock_state() -> MutexGuard<'static, Option<State>> {
    STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Runs `operation` on an initialized FUSE mount.
fn with_state<T>(operation: impl FnOnce(&mut State) -> Result<T, i32>) -> Result<T, i32> {
    with_device_state(|state| {
        if state.mount.is_none() {
            return Err(wire::ENODEV);
        }
        operation(state)
    })
}

fn with_device_state<T>(operation: impl FnOnce(&mut State) -> Result<T, i32>) -> Result<T, i32> {
    operation(lock_state().as_mut().ok_or(wire::EIO)?)
}

/// Tells one mount from the next. Its lock is held while a rename changes paths.
#[derive(Clone, Default)]
struct MountIdentity(Arc<futures::lock::Mutex<()>>);

impl MountIdentity {
    fn with_state<T>(
        &self,
        operation: impl FnOnce(&mut State) -> Result<T, i32>,
    ) -> Result<T, i32> {
        with_state(|state| {
            if !state
                .mount
                .as_ref()
                .is_some_and(|mount| Arc::ptr_eq(&self.0, &mount.0))
            {
                return Err(wire::ENODEV);
            }
            operation(state)
        })
    }
}

struct RequestBuffers<'a> {
    /// The request up to a WRITE's payload, or up to a length no other served request reaches.
    bytes: Vec<u8>,
    input: GuestBytes<'a>,
    output: GuestBytes<'a>,
}

fn read_request_buffers(chain: &[SplitRingDescriptor]) -> Result<RequestBuffers<'_>, DeviceError> {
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
    let input = GuestBytes::new(input);
    let (head, rest) = input.split_at(WRITE_PAYLOAD_START);
    let mut bytes = read_guest_bytes(head)?;
    if wire::opcode(&bytes) != Some(Opcode::Write) {
        let (body, _) = rest.split_at(MAX_GUEST_COPY_BYTES);
        bytes.append(&mut read_guest_bytes(body)?);
    }
    Ok(RequestBuffers {
        bytes,
        input,
        output: GuestBytes::new(output),
    })
}

async fn answer(_queue: usize, chain: Vec<SplitRingDescriptor>) -> u32 {
    let Ok(RequestBuffers {
        bytes,
        input,
        output,
    }) = read_request_buffers(&chain)
    else {
        return 0;
    };
    let request = wire::request(&bytes, usize::try_from(input.len()).unwrap_or(usize::MAX));
    if let Ok(request) = &request
        && matches!(request.opcode, Some(Opcode::Forget | Opcode::BatchForget))
    {
        let _ = with_state(|state| {
            wire::for_each_forget(request, |node, count| forget(state, node, count))
        });
        return 0;
    }
    if output.is_empty() {
        return 0;
    }
    let unique = request.as_ref().map_or(0, |request| request.unique);
    let result = match request {
        Ok(request) => {
            let guest_data = if request.opcode == Some(Opcode::Write) {
                input.split_at(WRITE_PAYLOAD_START).1
            } else {
                output.split_at(wire::OUT_HEADER as u64).1
            };
            requests::execute(&request, guest_data).await
        }
        Err(errno) => Err(errno),
    };
    let (errno, body, in_guest) = match result {
        Ok(ReplyBody::Bytes(body)) => (0, body, 0),
        Ok(ReplyBody::InGuest(count)) => (0, Vec::new(), count),
        Err(errno) => (errno, Vec::new(), 0),
    };
    let reply = wire::reply(unique, errno, &body, in_guest as usize);
    // A reply the guest cannot receive completes the request empty.
    DEVICE.write_reply(output, &reply).map_or(0, |()| {
        u32::try_from(reply.len())
            .unwrap_or(0)
            .saturating_add(in_guest)
    })
}

pub async fn configure(tag: &str, max_nodes: u32) -> Result<(), DeviceError> {
    let max_nodes = usize::try_from(max_nodes).map_err(|_| DeviceError::BadLen)?;
    if tag.is_empty() || tag.len() > MAX_TAG_BYTES || !(1..=MAX_SHARE_NODES).contains(&max_nodes) {
        return Err(DeviceError::BadLen);
    }
    let mut config = Config {
        tag: [0; MAX_TAG_BYTES],
        num_request_queues: 1,
    };
    config.tag[..tag.len()].copy_from_slice(tag.as_bytes());
    let root = host::root().await.map_err(|_| DeviceError::Io)?;
    let mut state = State::new(max_nodes);
    state.set_root(root);
    *lock_state() = Some(state);
    let limit = memory::address_limit();
    DEVICE.configure(
        MmioTransport::new(
            limit,
            DEVICE_ID,
            VIRTIO_F_VERSION_1,
            config.as_bytes().into(),
        )
        .with_queue_count(2),
    );
    Ok(())
}

pub async fn run() {
    // Both rings so the high-priority queue can deliver FORGET while requests await room.
    DEVICE.serve(2 * usize::from(QUEUE_SIZE), answer).await;
}

pub fn mmio_write(offset: u64, width: u8, value: u64) -> Result<(), DeviceError> {
    DEVICE.mmio_write(offset, width, value)?;
    if offset == REG_STATUS
        && DEVICE.is_retired()
        && let Some(state) = lock_state().as_mut()
    {
        // Reset can skip DESTROY. Only the writers still need a shutdown flush.
        state.handles.retain(|_, open| open.kind.is_writable());
        *state = State {
            handles: std::mem::take(&mut state.handles),
            ..State::default()
        };
    }
    Ok(())
}

pub async fn close() -> Result<(), DeviceError> {
    DEVICE.close();
    let flush = async {
        let Some(state) = lock_state().take() else {
            return Ok(());
        };
        let results = futures::future::join_all(
            state
                .handles
                .values()
                .filter(|handle| handle.kind.is_writable())
                .map(|handle| host::sync(&handle.opened)),
        )
        .await;
        if results.iter().any(Result::is_err) {
            Err(DeviceError::Io)
        } else {
            Ok(())
        }
    };
    let deadline = crate::wasi::clocks::monotonic_clock::wait_for(CLOSE_FLUSH_TIMEOUT_NANOS);
    futures::pin_mut!(flush, deadline);
    match select(flush, deadline).await {
        Either::Left((result, _)) => result,
        Either::Right(((), _)) => Err(DeviceError::Io),
    }
}

#[cfg(kani)]
mod proofs;
