use std::collections::BTreeSet;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use super::State;
use super::codec::{CACHE_TIMEOUT_SECONDS, host_error, kind_mode, prune_reply};
use crate::terra::share::host;
use crate::wire;

const PRUNE_FORGET_TIMEOUT: u64 = 1_000_000_000;
const PRUNE_RESEND_INTERVAL: u64 = 10_000_000_000;
const MAX_DIRECTORY_CACHE_BYTES: usize = 4 << 20;

pub(super) type IdentityKey = (u64, u64, u64);

fn identity_key(identity: &host::Identity) -> IdentityKey {
    (identity.volume, identity.high, identity.low)
}

pub(super) type NodeKey = (IdentityKey, u32);

pub(super) fn node_key(identity: &host::Identity, kind: host::FileKind) -> NodeKey {
    (identity_key(identity), kind_mode(kind) >> 12)
}

pub(super) struct NodeRecord {
    pub descriptor: Arc<host::Descriptor>,
    pub key: NodeKey,
    pub lookups: u64,
    pub in_flight: u64,
    last_used: u64,
    pub prune: PruneRequest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PruneRequest {
    NotRequested,
    Queued,
    Sent { at: u64 },
}

impl PruneRequest {
    fn can_queue(self, now: u64) -> bool {
        match self {
            Self::NotRequested => true,
            Self::Queued => false,
            Self::Sent { at } => now.saturating_sub(at) >= PRUNE_RESEND_INTERVAL,
        }
    }
}

impl NodeRecord {
    pub fn new(key: NodeKey, descriptor: Arc<host::Descriptor>, now: u64) -> Self {
        Self {
            descriptor,
            key,
            lookups: 1,
            in_flight: 0,
            last_used: now,
            prune: PruneRequest::NotRequested,
        }
    }

    pub fn touch(&mut self, now: u64) {
        self.last_used = now;
        self.prune = PruneRequest::NotRequested;
    }
}

pub(super) struct OpenHandle {
    pub node: u64,
    pub is_writable: bool,
    pub opened: Arc<host::Opened>,
}

pub(super) struct OpenDirectory {
    pub node: u64,
    pub opened: Arc<host::Opened>,
    pub snapshot: Arc<futures::lock::Mutex<Option<DirectoryListing>>>,
}

static DIRECTORY_CACHE_BYTES: AtomicUsize = AtomicUsize::new(0);

/// A directory listing that holds its share of the cache budget until dropped.
#[derive(Default)]
pub(super) struct DirectoryListing {
    pub entries: Vec<host::DirectoryEntry>,
    reserved_bytes: usize,
}

impl DirectoryListing {
    fn reserve(&mut self, bytes: usize) -> Result<(), i32> {
        DIRECTORY_CACHE_BYTES
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                current
                    .checked_add(bytes)
                    .filter(|next| *next <= MAX_DIRECTORY_CACHE_BYTES)
            })
            .map_err(|_| wire::EMFILE)?;
        self.reserved_bytes += bytes;
        Ok(())
    }

    pub async fn read(opened: &host::Opened) -> Result<Self, i32> {
        let (mut stream, completion) = host::read_directory(opened).map_err(host_error)?;
        let mut listing = Self::default();
        loop {
            let (stream_result, batch) = stream.read(Vec::with_capacity(64)).await;
            listing.reserve(
                batch
                    .iter()
                    .map(|entry| entry.name.capacity() + 2 * std::mem::size_of_val(entry))
                    .sum(),
            )?;
            listing.entries.extend(batch);
            if !matches!(
                stream_result,
                wit_bindgen::rt::async_support::StreamResult::Complete(_)
            ) {
                break;
            }
        }
        drop(stream);
        completion.await.map_err(host_error)?;
        Ok(listing)
    }
}

impl Drop for DirectoryListing {
    fn drop(&mut self) {
        DIRECTORY_CACHE_BYTES.fetch_sub(self.reserved_bytes, Ordering::Release);
    }
}

/// Takes the next node or handle ID from `counter`, which starts at 2 because 1 is the root and 0
/// means none, and wraps back to 2.
pub(super) fn take_id(counter: &mut u64) -> u64 {
    let id = (*counter).max(2);
    *counter = id.wrapping_add(1).max(2);
    id
}

/// Returns the node for `key`, or `None` when a new node does not fit.
pub(super) fn intern_node(
    state: &mut State,
    key: NodeKey,
    descriptor: Arc<host::Descriptor>,
) -> Option<u64> {
    if let Some(&id) = state.node_id_by_identity.get(&key) {
        increment_lookup(state, id);
        return Some(id);
    }
    if !state.has_room_for(1) {
        return None;
    }
    let id = take_id(&mut state.next_node);
    let now = crate::wasi::clocks::monotonic_clock::now();
    state
        .nodes
        .insert(id, NodeRecord::new(key, descriptor, now));
    state.node_id_by_identity.insert(key, id);
    Some(id)
}

pub(super) fn forget(state: &mut State, id: u64, count: u64) {
    if let Some(record) = state.nodes.get_mut(&id) {
        record.lookups = record.lookups.saturating_sub(count);
    }
    remove_if_unused(state, id);
}

fn iter_held_node_ids(state: &State) -> impl Iterator<Item = u64> + '_ {
    state
        .handles
        .values()
        .map(|handle| handle.node)
        .chain(state.directories.values().map(|directory| directory.node))
}

pub(super) fn release_node(state: &mut State, id: u64) {
    if let Some(record) = state.nodes.get_mut(&id)
        && record.lookups > 0
    {
        record.touch(crate::wasi::clocks::monotonic_clock::now());
    }
    remove_if_unused(state, id);
}

pub(super) fn unpin_node(state: &mut State, id: u64) {
    if let Some(record) = state.nodes.get_mut(&id) {
        record.in_flight = record.in_flight.saturating_sub(1);
    }
    remove_if_unused(state, id);
}

fn remove_if_unused(state: &mut State, id: u64) {
    if id != 1
        && state
            .nodes
            .get(&id)
            .is_some_and(|record| record.lookups == 0 && record.in_flight == 0)
        && !iter_held_node_ids(state).any(|held| held == id)
        && let Some(record) = state.nodes.remove(&id)
    {
        state.node_id_by_identity.remove(&record.key);
    }
}

/// Returns whether a prune on its way to the guest may free room.
pub(super) fn queue_pressure_prunes(state: &mut State, now: u64) -> bool {
    if !state.is_prune_enabled {
        return false;
    }
    let is_prune_pending = state.nodes.values().any(|record| match record.prune {
        PruneRequest::NotRequested => false,
        PruneRequest::Queued => true,
        PruneRequest::Sent { at } => now.saturating_sub(at) < PRUNE_FORGET_TIMEOUT,
    });
    if is_prune_pending {
        return true;
    }
    let held = iter_held_node_ids(state).collect::<BTreeSet<_>>();
    let mut cached = state
        .nodes
        .iter()
        .filter(|&(id, record)| {
            *id != 1
                && record.lookups > 0
                && record.in_flight == 0
                && record.prune.can_queue(now)
                && !held.contains(id)
        })
        .map(|(&id, record)| (record.last_used, std::cmp::Reverse(id)))
        .collect::<Vec<_>>();
    cached.sort_unstable();
    cached.truncate((state.max_nodes / 8).max(wire::MAX_PRUNE_NODES));
    // No node is still `Queued` after `is_prune_pending` returned false, so only stale IDs remain.
    state.queued_prunes.clear();
    for &(_, std::cmp::Reverse(id)) in &cached {
        if let Some(record) = state.nodes.get_mut(&id) {
            record.prune = PruneRequest::Queued;
            state.queued_prunes.push_back(id);
        }
    }
    if cached.is_empty() {
        return false;
    }
    let _ = super::send_queued_prunes(state, now);
    true
}

/// Marks the next queued prune requests as sent and encodes their node IDs as the parked
/// request's reply. Reads the clock once, and only when a request is queued.
pub(super) fn take_prune_reply(state: &mut State, mut now: impl FnMut() -> u64) -> Option<Vec<u8>> {
    let mut ids = Vec::new();
    let mut sent_at = None;
    while ids.len() < wire::MAX_PRUNE_NODES
        && let Some(id) = state.queued_prunes.pop_front()
    {
        let Some(record) = state.nodes.get_mut(&id) else {
            continue;
        };
        if id == 1
            || record.lookups == 0
            || record.in_flight > 0
            || record.prune != PruneRequest::Queued
        {
            continue;
        }
        record.prune = PruneRequest::Sent {
            at: *sent_at.get_or_insert_with(&mut now),
        };
        ids.push(id);
    }
    (!ids.is_empty()).then(|| prune_reply(&ids).to_vec())
}

pub(super) fn increment_lookup(state: &mut State, id: u64) {
    let now = crate::wasi::clocks::monotonic_clock::now();
    if let Some(record) = state.nodes.get_mut(&id) {
        record.lookups = record.lookups.saturating_add(1);
        record.touch(now);
    }
}

pub(super) fn choose_entry_timeout(state: &State) -> u64 {
    if state.nodes.len() >= state.max_nodes - state.max_nodes / 4 {
        0
    } else {
        CACHE_TIMEOUT_SECONDS
    }
}

pub(super) fn clear_runtime(state: &mut State) {
    let max_nodes = state.max_nodes;
    let root = state.nodes.remove(&1);
    *state = State::new(max_nodes);
    if let Some(root) = root {
        state.set_root(root);
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::wire::{u32_at, u64_at};

    pub(in crate::transport) fn listing(entries: Vec<host::DirectoryEntry>) -> DirectoryListing {
        DirectoryListing {
            entries,
            reserved_bytes: 0,
        }
    }

    /// A descriptor that is never used or dropped through the host: clones may drop, and the
    /// extra reference leaked here keeps the last drop from ever running.
    #[allow(unsafe_code)]
    pub(in crate::transport) fn placeholder_descriptor() -> Arc<host::Descriptor> {
        // SAFETY: the host is never called with the handle, and the leaked clone prevents its drop.
        let placeholder = Arc::new(unsafe { host::Descriptor::from_handle(1) });
        std::mem::forget(Arc::clone(&placeholder));
        placeholder
    }

    #[test]
    fn directory_cache_budget_is_shared() {
        let baseline = DIRECTORY_CACHE_BYTES.load(Ordering::Acquire);
        let mut first = DirectoryListing::default();
        assert!(first.reserve(MAX_DIRECTORY_CACHE_BYTES - 1).is_ok());
        let mut second = DirectoryListing::default();
        assert_eq!(second.reserve(2), Err(wire::EMFILE));
        drop(first);
        assert!(second.reserve(1).is_ok());
        assert_eq!(DIRECTORY_CACHE_BYTES.load(Ordering::Acquire), baseline + 1);
        drop(second);
        assert_eq!(DIRECTORY_CACHE_BYTES.load(Ordering::Acquire), baseline);
    }

    /// A LOOKUP that finds a new identity is refused while reservations fill the node table, so
    /// an in-flight MKDIR, CREATE or SYMLINK keeps the slot it reserved.
    #[test]
    fn a_new_node_does_not_take_a_reserved_slot() {
        let mut state = State::new(2);
        state.reserved_nodes = 1;
        assert!(state.has_room_for(1));
        state.reserved_nodes = 2;
        assert_eq!(
            intern_node(&mut state, ((0, 0, 1), 8), placeholder_descriptor()),
            None
        );
    }

    /// 33 queued prune requests leave in two replies, the first of 32 IDs, and each ID is marked
    /// sent so it is not offered again. The reply layout is proved by
    /// `prune_replies_hold_exactly_their_ids`.
    #[test]
    fn prune_replies_carry_at_most_one_batch_and_mark_it_sent() {
        let descriptor = placeholder_descriptor();
        let mut state = State::new(100);
        for id in 2..35 {
            let mut record = NodeRecord::new(((0, 0, id), 8), Arc::clone(&descriptor), 0);
            record.prune = PruneRequest::Queued;
            state.nodes.insert(id, record);
            state.queued_prunes.push_back(id);
        }
        let reply = take_prune_reply(&mut state, || 7).unwrap();
        assert_eq!(u32_at(&reply, 0), Ok(32));
        let ids = reply[8..]
            .as_chunks::<8>()
            .0
            .iter()
            .map(|id| u64::from_le_bytes(*id))
            .collect::<Vec<_>>();
        assert_eq!(ids, (2..34).collect::<Vec<_>>());
        for (id, record) in &state.nodes {
            let expected = if *id < 34 {
                PruneRequest::Sent { at: 7 }
            } else {
                PruneRequest::Queued
            };
            assert_eq!(record.prune, expected);
        }
        let rest = take_prune_reply(&mut state, || 8).unwrap();
        assert_eq!(u32_at(&rest, 0), Ok(1));
        assert_eq!(u64_at(&rest, 8), Ok(34));
        assert_eq!(take_prune_reply(&mut state, || unreachable!()), None);
    }

    /// A host inode reused by another kind of file gets its own node: the table here is full, so
    /// the new kind is refused instead of sharing the old kind's node and descriptor.
    #[test]
    fn a_reused_inode_of_another_kind_is_not_the_old_node() {
        let mut state = State::new(1);
        let identity = host::Identity {
            volume: 0,
            high: 0,
            low: 1,
        };
        let file = node_key(&identity, host::FileKind::RegularFile);
        let directory = node_key(&identity, host::FileKind::Directory);
        assert_eq!(file.0, directory.0);
        assert_ne!(file, directory);
        let record = NodeRecord::new(file, placeholder_descriptor(), 0);
        state.node_id_by_identity.insert(file, 2);
        state.nodes.insert(2, record);
        assert_eq!(
            intern_node(&mut state, directory, placeholder_descriptor()),
            None
        );
    }

    #[test]
    fn take_prune_reply_preserves_queue_order_and_skips_stale_ids() {
        let descriptor = placeholder_descriptor();
        let mut state = State::new(100);
        for id in [10, 2, 3, 5, 6] {
            let mut record = NodeRecord::new(((0, 0, id), 8), Arc::clone(&descriptor), 0);
            record.prune = PruneRequest::Queued;
            state.nodes.insert(id, record);
            state.queued_prunes.push_back(id);
        }
        state.queued_prunes.push_back(4);
        state.nodes.get_mut(&3).unwrap().prune = PruneRequest::NotRequested;
        state.nodes.get_mut(&5).unwrap().in_flight = 1;
        state.nodes.get_mut(&6).unwrap().lookups = 0;

        let reply = take_prune_reply(&mut state, || 9).unwrap();
        assert_eq!(u32_at(&reply, 0), Ok(2));
        assert_eq!(u64_at(&reply, 8), Ok(10));
        assert_eq!(u64_at(&reply, 16), Ok(2));
        assert_eq!(take_prune_reply(&mut state, || unreachable!()), None);
    }

    #[test]
    fn forget_defers_removal_while_node_is_in_flight() {
        let mut state = State::new(10);
        state.is_prune_enabled = true;
        let key = ((0, 0, 2), 8);
        let mut record = NodeRecord::new(key, placeholder_descriptor(), 0);
        record.in_flight = 1;
        state.nodes.insert(2, record);
        state.node_id_by_identity.insert(key, 2);

        assert!(!queue_pressure_prunes(&mut state, 1));
        forget(&mut state, 2, 1);
        assert!(state.nodes.contains_key(&2));
        assert!(state.node_id_by_identity.contains_key(&key));

        unpin_node(&mut state, 2);
        assert!(!state.nodes.contains_key(&2));
        assert!(!state.node_id_by_identity.contains_key(&key));
    }

    #[test]
    fn ids_start_at_two_and_wrap_back_to_two() {
        let mut counter = 0;
        assert_eq!([take_id(&mut counter), take_id(&mut counter)], [2, 3]);
        counter = u64::MAX;
        assert_eq!(
            [take_id(&mut counter), take_id(&mut counter)],
            [u64::MAX, 2]
        );
    }
}
