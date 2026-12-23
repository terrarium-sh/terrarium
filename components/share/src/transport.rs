mod codec;
mod nodes;
mod requests;

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::task::Waker;

use futures::future::{Either, select};

use terra_device_transport::{
    DeviceError, GuestBytes, MmioTransport, QUEUE_SIZE, RequestDevice, SPLIT_RING_DESC_F_WRITE,
    SplitRingDescriptor, VIRTIO_F_VERSION_1, memory, read_guest_bytes,
};
use terra_limits::{MAX_GUEST_COPY_BYTES, MAX_SHARE_NODES};

use self::codec::{dirent_size, forget_batch, guest_inode, host_error, push_dirent};
use self::nodes::{
    DirectoryListing, NodeKey, NodeRecord, OpenDirectory, OpenHandle, forget, node_key,
};
use crate::terra::share::host;
use crate::wire;
use crate::wire::u64_at;

const DEVICE_ID: u32 = 26;
const WRITE_PAYLOAD_START: u64 = (wire::HEADER + wire::WRITE_IN) as u64;
const MAX_HANDLES: usize = 2048;
const MAX_DIRECTORIES: usize = 2048;
const CLOSE_FLUSH_TIMEOUT: u64 = 1_000_000_000;
const PRESSURE_RETRY_INTERVAL: u64 = 10_000_000;
const PRESSURE_RETRIES: u32 = 200;
const MAX_READDIR_ENTRIES: usize = 64;

/// What follows the reply header.
enum ReplyBody {
    Bytes(Vec<u8>),
    /// This many bytes, which the host already copied behind the header's place in guest RAM.
    InGuest(u32),
}

/// Returns the encoded directory entries after `cookie`, an ordinal into the snapshot.
async fn readdir(
    snapshot: &mut Option<DirectoryListing>,
    opened: &host::Opened,
    parent: &host::Descriptor,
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
    // A page of hidden names must not look like the end of the directory.
    while out.is_empty() && entries.peek().is_some() {
        let mut room = max_bytes;
        let mut page = Vec::new();
        while page.len() < MAX_READDIR_ENTRIES
            && let Some((index, entry)) = entries.next_if(|(_, entry)| dirent_size(entry) <= room)
        {
            room -= dirent_size(entry);
            page.push((index, entry));
        }
        if page.is_empty() {
            return Err(wire::EINVAL);
        }
        let names = page.iter().map(|(_, entry)| entry.name.clone()).collect();
        let identities = host::identities_at(parent, names)
            .await
            .map_err(host_error)?;
        for ((index, entry), identity) in page.into_iter().zip(identities) {
            let inode = match identity {
                Ok(identity) => guest_inode(&identity),
                // see names_holding_a_colon_or_backslash_are_listed_but_refused
                Err(host::Error::Invalid) => u64::MAX,
                // A name longer than the 255-byte `name_max` the share reports stays hidden.
                Err(host::Error::Missing | host::Error::NameTooLong) => continue,
                Err(error) => return Err(host_error(error)),
            };
            push_dirent(&mut out, entry, inode, index as u64 + 1);
        }
    }
    Ok(out)
}

#[derive(Default)]
struct State {
    /// The guest's one request that waits for nodes to forget.
    prune_receiver: Option<Waker>,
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

static STATE: Mutex<Option<State>> = Mutex::new(None);
pub static DEVICE: RequestDevice = RequestDevice::new();

/// Runs `operation` on the live state; fails once the device closed.
fn with_state<T>(operation: impl FnOnce(&mut State) -> Result<T, i32>) -> Result<T, i32> {
    let mut state = STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    operation(state.as_mut().ok_or(wire::EIO)?)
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
    if wire::opcode(&bytes) != Ok(wire::WRITE) {
        // Every other request the device serves is far shorter than one copy.
        let (body, _) = rest.split_at(MAX_GUEST_COPY_BYTES);
        bytes.append(&mut read_guest_bytes(body)?);
    }
    Ok(RequestBuffers {
        bytes,
        input,
        output: GuestBytes::new(output),
    })
}

/// Answers one request and returns how many bytes of its buffers were written.
async fn answer(_queue: usize, chain: Vec<SplitRingDescriptor>) -> u32 {
    let Ok(RequestBuffers {
        bytes,
        input,
        output,
    }) = read_request_buffers(&chain)
    else {
        return 0;
    };
    let parsed = wire::request(&bytes, usize::try_from(input.len()).unwrap_or(usize::MAX));
    let is_forget = parsed
        .as_ref()
        .is_ok_and(|request| with_state(|state| Ok(forget_request(state, request))) == Ok(true));
    if is_forget || output.is_empty() {
        return 0;
    }
    let unique = parsed.as_ref().map_or(0, |request| request.unique);
    let result = match parsed {
        Ok(request) => {
            let guest_data = if request.opcode == wire::WRITE {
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
    let limit = memory::address_limit();
    DEVICE.configure(
        MmioTransport::new(limit, DEVICE_ID, VIRTIO_F_VERSION_1, config).with_queue_count(2),
    );
    Ok(())
}

pub async fn run() {
    // Both rings, since the guest cancels its prune request even while all others stall.
    DEVICE.serve(2 * usize::from(QUEUE_SIZE), answer).await;
}

pub async fn close() -> Result<(), DeviceError> {
    DEVICE.close();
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
