use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use super::State;
use terra_limits::{MAX_DIRECTORY_LISTING_BYTES, MAX_SHARE_PATH_BYTES, MAX_VM_OPEN_FILES};

use crate::terra::share::host;
use crate::wire;

pub(super) const ROOT: u64 = 1;

pub(super) type NodeKey = ((u64, u64, u64), host::FileKind);

pub(super) fn node_key(object: &host::Object) -> NodeKey {
    let identity = &object.identity;
    ((identity.low, identity.high, identity.volume), object.kind)
}

/// The name a node was last seen under. Paths follow these links, so a renamed directory takes the
/// nodes below it along.
struct Place {
    parent: u64,
    name: Box<str>,
}

impl Place {
    fn is(&self, parent: u64, name: &str) -> bool {
        self.parent == parent && *self.name == *name
    }
}

pub(super) struct NodeRecord {
    pub object: host::Object,
    /// `None` for the root, and for a node whose last known name is gone.
    place: Option<Place>,
    pub lookups: u64,
    /// The guest's open handles on this node.
    holds: u16,
    /// The nodes whose place names this one; they keep it in the table.
    children: u32,
    /// [`State::namespace_changes`] when a rename or removal last changed this node's names.
    renamed_at: u64,
}

const _: () = assert!(MAX_VM_OPEN_FILES <= u16::MAX as usize);

impl NodeRecord {
    pub fn new(object: host::Object) -> Self {
        Self {
            object,
            place: None,
            lookups: 1,
            holds: 0,
            children: 0,
            renamed_at: 0,
        }
    }

    pub fn hold(&mut self) {
        self.holds += 1;
    }

    fn is_unused(&self) -> bool {
        self.lookups == 0 && self.holds == 0 && self.children == 0
    }
}

/// Where the host finds a node: a path below an open handle, which stays open until the request
/// ends, or below the share root.
pub(super) struct Location {
    base: Option<Arc<host::Opened>>,
    path: String,
    pub object: host::Object,
}

impl Location {
    /// Moves the path into the one request this location was made for.
    pub fn lend(&mut self) -> host::Location<'_> {
        host::Location {
            base: self.base.as_deref(),
            path: std::mem::take(&mut self.path),
            object: self.object,
        }
    }
}

/// Returns where the node was last seen, below the nearest directory the guest has open, which
/// stays right when the host moves that directory. A node without a name is stale, as is one below
/// it.
pub(super) fn locate(state: &State, id: u64) -> Result<Location, i32> {
    let object = state.nodes.get(&id).ok_or(wire::ENOENT)?.object;
    let mut names = Vec::new();
    let mut path_bytes = 0;
    let mut base = None;
    let mut current = id;
    while current != ROOT {
        let record = state.nodes.get(&current).ok_or(wire::ESTALE)?;
        if record.object.kind == host::FileKind::Directory
            && let Some(directory) = open_handle_on(state, current, record, HandleAccess::Any)
        {
            base = Some(Arc::clone(&directory.opened));
            break;
        }
        let place = record.place.as_ref().ok_or(wire::ESTALE)?;
        path_bytes += place.name.len() + usize::from(!names.is_empty());
        if path_bytes > MAX_SHARE_PATH_BYTES {
            return Err(wire::ENAMETOOLONG);
        }
        names.push(&*place.name);
        current = place.parent;
    }
    names.reverse();
    Ok(Location {
        base,
        path: names.join("/"),
        object,
    })
}

#[derive(Clone, Copy)]
pub(super) enum HandleAccess {
    Any,
    Writable,
}

pub(super) fn locate_opened(state: &State, id: u64, access: HandleAccess) -> Result<Location, i32> {
    let record = state.nodes.get(&id).ok_or(wire::ENOENT)?;
    if let Some(open) = open_handle_on(state, id, record, access) {
        return Ok(Location {
            base: Some(Arc::clone(&open.opened)),
            path: String::new(),
            object: record.object,
        });
    }
    locate(state, id)
}

fn open_handle_on<'a>(
    state: &'a State,
    node: u64,
    record: &NodeRecord,
    access: HandleAccess,
) -> Option<&'a OpenHandle> {
    if record.holds == 0 {
        return None;
    }
    state
        .handles
        .range((node, 0)..=(node, u64::MAX))
        .map(|(_, handle)| handle)
        .find(|handle| match access {
            HandleAccess::Any => true,
            HandleAccess::Writable => handle.kind.is_writable(),
        })
}

/// Refuses a new `name` in `parent` that [`locate`] could not return once no directory above it is
/// open.
pub(super) fn ensure_reachable(state: &State, parent: u64, name: &str) -> Result<(), i32> {
    let mut path_bytes = name.len();
    let mut current = parent;
    while current != ROOT
        && let Some(record) = state.nodes.get(&current)
        && let Some(place) = &record.place
    {
        path_bytes += place.name.len() + 1;
        current = place.parent;
    }
    if path_bytes > MAX_SHARE_PATH_BYTES {
        return Err(wire::ENAMETOOLONG);
    }
    Ok(())
}

/// An open file or directory.
pub(super) struct OpenHandle {
    pub opened: Arc<host::Opened>,
    pub kind: OpenKind,
}

pub(super) enum OpenKind {
    File { is_writable: bool },
    Directory(Arc<futures::lock::Mutex<Option<DirectoryListing>>>),
}

impl OpenKind {
    pub fn is_writable(&self) -> bool {
        matches!(self, Self::File { is_writable: true })
    }

    pub fn matches_entry_type(&self, entry_type: host::EntryType) -> bool {
        matches!(
            (self, entry_type),
            (Self::File { .. }, host::EntryType::NonDirectory)
                | (Self::Directory(_), host::EntryType::Directory)
        )
    }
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
                    .filter(|next| *next <= MAX_DIRECTORY_LISTING_BYTES)
            })
            .map_err(|_| wire::EMFILE)?;
        self.reserved_bytes += bytes;
        Ok(())
    }

    pub async fn read(opened: &host::Opened) -> Result<Self, i32> {
        // Listings are counted only once they arrived, and several at once would not fit in memory.
        static ARRIVING: futures::lock::Mutex<()> = futures::lock::Mutex::new(());
        let _arriving = ARRIVING.lock().await;
        let mut listing = Self::default();
        listing.entries = host::read_directory(opened).await?;
        let bytes = |entry: &host::DirectoryEntry| size_of_val(entry) + entry.name.len();
        listing.reserve(listing.entries.iter().map(bytes).sum())?;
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

/// Counts a lookup of `name` in `parent`, where the host found `object`, and returns its node.
/// `changes_seen` is [`State::namespace_changes`] from before the host looked.
pub(super) fn intern_node(
    state: &mut State,
    parent: u64,
    name: &str,
    object: &host::Object,
    changes_seen: u64,
) -> Result<u64, i32> {
    if !state.nodes.contains_key(&parent) {
        return Err(wire::ENOENT);
    }
    let key = node_key(object);
    if let Some(&id) = state.node_id_by_object.get(&key) {
        increment_lookup(state, id);
        // A rename that finished meanwhile knows the newer name.
        if state
            .nodes
            .get(&id)
            .is_some_and(|node| node.place.is_none() || node.renamed_at <= changes_seen)
        {
            place_node(state, id, parent, name);
        }
        return Ok(id);
    }
    if !state.has_room_for_a_node() {
        return Err(wire::EMFILE);
    }
    let id = take_id(&mut state.next_node);
    state.nodes.insert(id, NodeRecord::new(*object));
    state.node_id_by_object.insert(key, id);
    place_node(state, id, parent, name);
    Ok(id)
}

/// Records that the node is now `name` in `parent`. A directory mounted below itself keeps its old
/// place, as the links must lead to the root.
pub(super) fn place_node(state: &mut State, id: u64, parent: u64, name: &str) {
    let Some(record) = state.nodes.get(&id) else {
        return;
    };
    if id == ROOT
        || record
            .place
            .as_ref()
            .is_some_and(|old| old.is(parent, name))
        || (record.object.kind == host::FileKind::Directory && is_at_or_below(state, parent, id))
    {
        return;
    }
    let Some(new_parent) = state.nodes.get_mut(&parent) else {
        return;
    };
    new_parent.children += 1;
    set_place(
        state,
        id,
        Some(Place {
            parent,
            name: name.into(),
        }),
    );
}

fn is_at_or_below(state: &State, start: u64, ancestor: u64) -> bool {
    let mut next = Some(start);
    while let Some(id) = next {
        if id == ancestor {
            return true;
        }
        let record = state.nodes.get(&id);
        next = record
            .and_then(|record| record.place.as_ref())
            .map(|place| place.parent);
    }
    false
}

fn set_place(state: &mut State, id: u64, place: Option<Place>) {
    let old = match state.nodes.get_mut(&id) {
        Some(record) => std::mem::replace(&mut record.place, place),
        None => None,
    };
    if let Some(old) = old
        && let Some(parent) = state.nodes.get_mut(&old.parent)
    {
        parent.children -= 1;
        remove_if_unused(state, old.parent);
    }
}

pub(super) fn note_name_change(state: &mut State, id: u64) {
    if let Some(record) = state.nodes.get_mut(&id) {
        record.renamed_at = state.namespace_changes;
    }
}

/// Records that `name` in `parent` no longer holds `removed`, as the host described it before.
pub(super) fn remove_name(state: &mut State, parent: u64, name: &str, removed: &host::FileStat) {
    let key = node_key(&removed.object);
    let Some(&id) = state.node_id_by_object.get(&key).filter(|id| **id != ROOT) else {
        return;
    };
    let is_gone = removed.link_count <= 1 || removed.object.kind == host::FileKind::Directory;
    if is_gone {
        // The host may give the same identity to a new object at once.
        state.node_id_by_object.remove(&key);
    }
    note_name_change(state, id);
    let place = state.nodes.get(&id).and_then(|node| node.place.as_ref());
    if is_gone || place.is_some_and(|place| place.is(parent, name)) {
        set_place(state, id, None);
    }
}

pub(super) fn forget(state: &mut State, id: u64, count: u64) {
    if id != ROOT
        && let Some(record) = state.nodes.get_mut(&id)
        && let Some(lookups) = record.lookups.checked_sub(count)
    {
        record.lookups = lookups;
        remove_if_unused(state, id);
    }
}

pub(super) fn release_node(state: &mut State, id: u64) {
    if let Some(record) = state.nodes.get_mut(&id) {
        record.holds -= 1;
        remove_if_unused(state, id);
    }
}

/// Removes an unused node, and then each parent that only its child kept.
fn remove_if_unused(state: &mut State, id: u64) {
    let mut next = Some(id);
    while let Some(id) = next
        && id != ROOT
        && state.nodes.get(&id).is_some_and(NodeRecord::is_unused)
        && let Some(record) = state.nodes.remove(&id)
    {
        let key = node_key(&record.object);
        if state.node_id_by_object.get(&key) == Some(&id) {
            state.node_id_by_object.remove(&key);
        }
        next = record.place.map(|place| place.parent);
        if let Some(parent) = next.and_then(|parent| state.nodes.get_mut(&parent)) {
            parent.children -= 1;
        }
    }
}

fn increment_lookup(state: &mut State, id: u64) {
    if let Some(record) = state.nodes.get_mut(&id) {
        record.lookups = record.lookups.saturating_add(1);
    }
}

pub(super) fn clear_runtime(state: &mut State) {
    let root = state.nodes.remove(&ROOT);
    *state = State::new(state.max_nodes);
    if let Some(root) = root {
        state.set_root(root.object);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_cache_budget_is_shared() {
        let baseline = DIRECTORY_CACHE_BYTES.load(Ordering::Acquire);
        let mut first = DirectoryListing::default();
        assert!(first.reserve(MAX_DIRECTORY_LISTING_BYTES - 1).is_ok());
        let mut second = DirectoryListing::default();
        assert_eq!(second.reserve(2), Err(wire::EMFILE));
        drop(first);
        assert!(second.reserve(1).is_ok());
        assert_eq!(DIRECTORY_CACHE_BYTES.load(Ordering::Acquire), baseline + 1);
        drop(second);
        assert_eq!(DIRECTORY_CACHE_BYTES.load(Ordering::Acquire), baseline);
    }

    fn object(low: u64, kind: host::FileKind) -> host::Object {
        host::Object {
            identity: host::Identity {
                volume: 0,
                high: 0,
                low,
            },
            kind,
        }
    }

    fn directory(low: u64) -> host::Object {
        object(low, host::FileKind::Directory)
    }

    fn file(low: u64) -> host::Object {
        object(low, host::FileKind::RegularFile)
    }

    fn mounted(max_nodes: usize) -> State {
        let mut state = State::new(max_nodes);
        state.set_root(directory(1));
        state
    }

    fn intern(state: &mut State, parent: u64, name: &str, object: host::Object) -> u64 {
        let changes_seen = state.namespace_changes;
        intern_node(state, parent, name, &object, changes_seen).unwrap()
    }

    fn path(state: &State, id: u64) -> Result<String, i32> {
        locate(state, id).map(|location| location.path)
    }

    fn removed(object: host::Object, link_count: u64) -> host::FileStat {
        host::FileStat {
            object,
            mode: None,
            link_count,
            size: 0,
            accessed: None,
            modified: None,
            changed: None,
        }
    }

    /// A LOOKUP that finds a new object is refused while reservations fill the node table, so an
    /// in-flight MKDIR, CREATE or SYMLINK keeps the slot it reserved.
    #[test]
    fn a_new_node_does_not_take_a_reserved_slot() {
        let mut state = mounted(2);
        state.reserved_nodes = 1;
        assert_eq!(
            intern_node(&mut state, ROOT, "a", &file(2), 0),
            Err(wire::EMFILE)
        );
        state.reserved_nodes = 0;
        assert!(intern_node(&mut state, ROOT, "a", &file(2), 0).is_ok());
    }

    /// A host inode reused by another kind of file, or by a later regular file, gets its own node.
    #[test]
    fn a_reused_number_of_another_kind_or_birth_time_is_not_the_old_node() {
        let mut state = mounted(8);
        let old = intern(&mut state, ROOT, "a", file(2));
        let other_kind = intern(&mut state, ROOT, "a", directory(2));
        let mut later = file(2);
        later.identity.high = 1;
        let other_birth_time = intern(&mut state, ROOT, "a", later);
        assert_ne!(old, other_kind);
        assert_ne!(old, other_birth_time);
        assert_eq!(intern(&mut state, ROOT, "a", file(2)), old);
    }

    #[test]
    fn forget_defers_removal_while_node_is_held() {
        let mut state = mounted(10);
        let node = intern(&mut state, ROOT, "a", file(2));
        state.nodes.get_mut(&node).unwrap().hold();

        forget(&mut state, node, 1);
        assert!(state.nodes.contains_key(&node));
        assert!(state.node_id_by_object.contains_key(&node_key(&file(2))));

        release_node(&mut state, node);
        assert!(!state.nodes.contains_key(&node));
        assert!(!state.node_id_by_object.contains_key(&node_key(&file(2))));
    }

    /// The links must keep leading to the root, or `locate` and the forget walk would loop.
    #[test]
    fn a_directory_placed_below_itself_keeps_its_old_place() {
        let mut state = mounted(8);
        let outer = intern(&mut state, ROOT, "outer", directory(2));
        let inner = intern(&mut state, outer, "inner", directory(3));
        place_node(&mut state, outer, inner, "loop");
        place_node(&mut state, outer, outer, "self");
        assert_eq!(path(&state, inner), Ok("outer/inner".to_owned()));
        assert_eq!(state.nodes[&inner].children, 0);
        forget(&mut state, outer, 1);
        forget(&mut state, inner, 1);
        assert_eq!(state.nodes.len(), 1);
    }

    /// The host may give the identity of a removed object to a new one at once.
    #[test]
    fn removal_retires_the_identity_so_the_same_key_gets_a_new_node() {
        for object in [file(2), directory(2)] {
            let mut state = mounted(8);
            let old = intern(&mut state, ROOT, "a", object);
            remove_name(&mut state, ROOT, "a", &removed(object, 1));
            assert_eq!(path(&state, old), Err(wire::ESTALE));
            let new = intern(&mut state, ROOT, "b", object);
            assert_ne!(new, old);
            assert_eq!(path(&state, old), Err(wire::ESTALE));
            forget(&mut state, old, 1);
            assert_eq!(intern(&mut state, ROOT, "b", object), new);
        }
    }

    #[test]
    fn removing_one_of_several_links_keeps_the_node_for_the_others() {
        let mut state = mounted(8);
        let node = intern(&mut state, ROOT, "a", file(2));
        assert_eq!(intern(&mut state, ROOT, "b", file(2)), node);
        remove_name(&mut state, ROOT, "a", &removed(file(2), 2));
        assert_eq!(path(&state, node), Ok("b".to_owned()));
        remove_name(&mut state, ROOT, "b", &removed(file(2), 2));
        assert_eq!(path(&state, node), Err(wire::ESTALE));
        assert_eq!(intern(&mut state, ROOT, "c", file(2)), node);
        assert_eq!(path(&state, node), Ok("c".to_owned()));
    }

    #[test]
    fn forgetting_the_last_child_frees_its_forgotten_ancestors() {
        for order in [[0, 1, 2], [2, 1, 0], [1, 0, 2]] {
            let mut state = mounted(8);
            let a = intern(&mut state, ROOT, "a", directory(2));
            let b = intern(&mut state, a, "b", directory(3));
            let c = intern(&mut state, b, "c", directory(4));
            let leaf = intern(&mut state, c, "leaf", file(5));
            for index in order {
                forget(&mut state, [a, b, c][index], 1);
            }
            assert_eq!(state.nodes.len(), 5);
            assert_eq!(path(&state, leaf), Ok("a/b/c/leaf".to_owned()));
            forget(&mut state, leaf, 1);
            assert_eq!(state.nodes.len(), 1);
            assert_eq!(state.node_id_by_object.len(), 1);
        }
    }

    /// A LOOKUP that finishes after a rename of the same node found the name as it was before.
    #[test]
    fn a_lookup_from_before_a_rename_of_its_node_does_not_move_it() {
        let mut state = mounted(8);
        let node = intern(&mut state, ROOT, "old", file(2));
        state.namespace_changes = 1;
        place_node(&mut state, node, ROOT, "new");
        note_name_change(&mut state, node);
        assert_eq!(intern_node(&mut state, ROOT, "old", &file(2), 0), Ok(node));
        assert_eq!(path(&state, node), Ok("new".to_owned()));
        assert_eq!(state.nodes[&node].lookups, 2);
    }

    /// Otherwise a file that the host moved would stay stale while the guest renames others.
    #[test]
    fn a_lookup_moves_its_node_while_other_names_change() {
        let mut state = mounted(8);
        let node = intern(&mut state, ROOT, "old", file(2));
        let other = intern(&mut state, ROOT, "other", file(3));
        state.namespace_changes = 1;
        place_node(&mut state, other, ROOT, "elsewhere");
        note_name_change(&mut state, other);
        assert_eq!(intern_node(&mut state, ROOT, "new", &file(2), 0), Ok(node));
        assert_eq!(path(&state, node), Ok("new".to_owned()));
    }

    /// The removal of one hard link can overtake the LOOKUP of another.
    #[test]
    fn a_lookup_names_a_node_that_lost_its_name_meanwhile() {
        let mut state = mounted(8);
        let node = intern(&mut state, ROOT, "gone", file(2));
        state.namespace_changes = 1;
        remove_name(&mut state, ROOT, "gone", &removed(file(2), 2));
        assert_eq!(intern_node(&mut state, ROOT, "kept", &file(2), 0), Ok(node));
        assert_eq!(path(&state, node), Ok("kept".to_owned()));
    }

    #[test]
    fn entries_stop_being_cached_once_three_quarters_of_the_table_are_used() {
        let mut state = mounted(4);
        intern(&mut state, ROOT, "a", file(2));
        intern(&mut state, ROOT, "b", file(3));
        assert_eq!(state.entry_ttl_secs(), 1);
        let last = intern(&mut state, ROOT, "c", file(4));
        assert_eq!(state.entry_ttl_secs(), 0);
        forget(&mut state, last, 1);
        assert_eq!(state.entry_ttl_secs(), 1);
    }

    #[test]
    fn locate_bounds_the_path() {
        let mut state = mounted(8);
        let parent_name = "p".repeat(MAX_SHARE_PATH_BYTES - 2);
        let parent = intern(&mut state, ROOT, &parent_name, directory(2));
        let fits = intern(&mut state, parent, "a", file(3));
        let too_long = intern(&mut state, parent, "ab", file(4));
        assert_eq!(
            path(&state, fits).map(|path| path.len()),
            Ok(MAX_SHARE_PATH_BYTES)
        );
        assert_eq!(path(&state, too_long), Err(wire::ENAMETOOLONG));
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
