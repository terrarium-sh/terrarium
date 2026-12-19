use super::codec::{
    attr_out, create_flags, entry_out, fixed_owner, flush_body, host_error, open_flags, open_out,
    split_name, statfs_out, timestamp, write_out,
};
use super::io::{OrderingKeys, PreparedIo};
use super::nodes::{
    IdentityKey, OpenDirectory, OpenHandle, choose_entry_timeout, clear_runtime, increment_lookup,
    intern_node, node_key, queue_pressure_prunes, release_node, take_id, unpin_node,
};
use super::{
    MAX_DIRECTORIES, MAX_HANDLES, PRESSURE_RETRIES, PRESSURE_RETRY_INTERVAL, State, readdir, wire,
};
use crate::terra::share::host;
use crate::wire::{u32_at, u64_at};
use futures::FutureExt;
use std::sync::Arc;
use wire::Request;

/// Table slots held for a request that mutates the host before it can insert its results, so a
/// full table refuses it before the host changes.
struct Reservation {
    request: RequestState,
    nodes: usize,
    handles: usize,
}

impl Reservation {
    fn release(&mut self, state: &mut State) {
        state.reserved_nodes -= std::mem::take(&mut self.nodes);
        state.reserved_handles -= std::mem::take(&mut self.handles);
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let _ = self.request.with(|state| {
            self.release(state);
            Ok(())
        });
    }
}

/// Runs `attempt` until it yields a value, waiting for pruning to free room while it yields
/// `None`. Gives up with `EMFILE` once no prune is on its way or the retries are spent.
async fn with_room<T>(
    request: RequestState,
    mut attempt: impl FnMut(&mut State) -> Result<Option<T>, i32>,
) -> Result<T, i32> {
    let mut retries = 0;
    loop {
        if let Some(value) = request.with(&mut attempt)? {
            return Ok(value);
        }
        if retries == PRESSURE_RETRIES
            || !request.with(|state| {
                Ok(queue_pressure_prunes(
                    state,
                    crate::wasi::clocks::monotonic_clock::now(),
                ))
            })?
        {
            return Err(wire::EMFILE);
        }
        retries += 1;
        crate::wasi::clocks::monotonic_clock::wait_for(PRESSURE_RETRY_INTERVAL).await;
    }
}

async fn reserve(request: RequestState, nodes: usize, handles: usize) -> Result<Reservation, i32> {
    with_room(request, |state| {
        if state.handles.len() + state.reserved_handles + handles > MAX_HANDLES {
            return Err(wire::EMFILE);
        }
        if !state.has_room_for(nodes) {
            return Ok(None);
        }
        state.reserved_nodes += nodes;
        state.reserved_handles += handles;
        Ok(Some(()))
    })
    .await?;
    Ok(Reservation {
        request,
        nodes,
        handles,
    })
}

fn insert_entry(
    state: &mut State,
    reservation: &mut Reservation,
    entry: host::Entry,
) -> Result<(u64, Vec<u8>), i32> {
    reservation.release(state);
    let host::Entry { descriptor, stat } = entry;
    let inode = intern_node(
        state,
        node_key(&stat.identity, stat.kind),
        Arc::new(descriptor),
    )
    .ok_or(wire::EMFILE)?;
    Ok((inode, entry_out(&stat, inode, choose_entry_timeout(state))))
}

fn insert_handle(state: &mut State, node: u64, opened: host::Opened, is_writable: bool) -> u64 {
    let id = take_id(&mut state.next_handle);
    let opened = Arc::new(opened);
    state.handles.insert(
        id,
        OpenHandle {
            node,
            is_writable,
            opened,
        },
    );
    id
}

pub(super) enum Dispatch {
    Reply(Vec<u8>),
    Io(PreparedIo),
}

/// Answers a request at once, or prepares its host work. Opcodes the server does not serve
/// are refused before their bodies are read.
pub(super) fn dispatch(
    state: &mut State,
    request: OwnedRequest,
    reset_count: u64,
) -> Result<Dispatch, i32> {
    let node = request.node;
    let ordering = |state: &State| file_identity(state, node).map(OrderingKeys::one);
    let pair_ordering = |state: &State, body: &[u8]| {
        let first = file_identity(state, node)?;
        let second = file_identity(state, u64_at(body, 0)?)?;
        Ok::<_, i32>(OrderingKeys::pair(first, second))
    };
    Ok(match request.opcode {
        wire::INIT => {
            let reply = wire::init(request.borrow().body)?;
            clear_runtime(state);
            state.is_prune_enabled = u32_at(&reply, 32).unwrap_or(0) & wire::INIT_PRUNE != 0;
            Dispatch::Reply(reply)
        }
        wire::RELEASE => Dispatch::Reply(release_file(state, &request.borrow())),
        wire::RELEASEDIR => Dispatch::Reply(release_directory(state, &request.borrow())),
        wire::FLUSH => {
            flush_body(request.borrow().body)?;
            Dispatch::Reply(Vec::new())
        }
        wire::SETXATTR..=wire::REMOVEXATTR => return Err(wire::ENOSYS),
        wire::GETLK..=wire::SETLKW | wire::FALLOCATE | wire::LSEEK | wire::SYNCFS => {
            return Err(wire::EOPNOTSUPP);
        }
        wire::GETATTR => defer_to_host(OrderingKeys::NONE, request, reset_count, get_attributes),
        wire::LOOKUP => defer_to_host(OrderingKeys::NONE, request, reset_count, lookup_entry),
        wire::READLINK => defer_to_host(OrderingKeys::NONE, request, reset_count, read_link),
        wire::STATFS => defer_to_host(
            OrderingKeys::NONE,
            request,
            reset_count,
            get_filesystem_statistics,
        ),
        wire::READDIR => defer_to_host(OrderingKeys::NONE, request, reset_count, read_directory),
        wire::SETATTR => defer_to_host(ordering(state)?, request, reset_count, set_attributes),
        wire::MKDIR => defer_to_host(ordering(state)?, request, reset_count, create_directory),
        wire::CREATE => defer_to_host(ordering(state)?, request, reset_count, create_file),
        wire::UNLINK | wire::RMDIR => {
            defer_to_host(ordering(state)?, request, reset_count, remove_entry)
        }
        wire::RENAME | wire::RENAME2 => {
            let keys = pair_ordering(state, request.borrow().body)?;
            defer_to_host(keys, request, reset_count, rename_entry)
        }
        wire::LINK => {
            let keys = pair_ordering(state, request.borrow().body)?;
            defer_to_host(keys, request, reset_count, link_entry)
        }
        wire::SYMLINK => defer_to_host(ordering(state)?, request, reset_count, create_symlink),
        wire::OPEN => defer_to_host(ordering(state)?, request, reset_count, open_file),
        wire::OPENDIR => defer_to_host(ordering(state)?, request, reset_count, open_directory),
        wire::READ | wire::WRITE | wire::FSYNC | wire::FSYNCDIR => {
            Dispatch::Io(prepare_file_io(state, request)?)
        }
        _ => return Err(wire::ENOSYS),
    })
}

fn defer_to_host(
    keys: OrderingKeys,
    request: OwnedRequest,
    reset_count: u64,
    operation: impl AsyncFn(RequestState, &Request<'_>) -> Result<Vec<u8>, i32> + 'static,
) -> Dispatch {
    Dispatch::Io(PreparedIo {
        keys,
        work: async move { operation(RequestState(reset_count), &request.borrow()).await }
            .boxed_local(),
    })
}

#[derive(Clone, Copy)]
pub(super) struct RequestState(pub u64);

impl RequestState {
    pub fn with<T>(self, operation: impl FnOnce(&mut State) -> Result<T, i32>) -> Result<T, i32> {
        let mut state = super::STATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if super::current_reset_count().ok() != Some(self.0) {
            return Err(wire::EIO);
        }
        operation(state.as_mut().ok_or(wire::EIO)?)
    }
}

fn touch_node(state: RequestState, id: u64) -> Result<Arc<host::Descriptor>, i32> {
    state.with(|state| {
        let now = crate::wasi::clocks::monotonic_clock::now();
        let record = state.nodes.get_mut(&id).ok_or(wire::ENOENT)?;
        record.touch(now);
        Ok(Arc::clone(&record.descriptor))
    })
}

/// Keeps a node in `State::nodes` while an async request re-references its ID after awaiting.
struct NodePin {
    request: RequestState,
    node: u64,
}

impl Drop for NodePin {
    fn drop(&mut self) {
        let _ = self.request.with(|state| {
            unpin_node(state, self.node);
            Ok(())
        });
    }
}

fn pin_node(state: RequestState, id: u64) -> Result<(Arc<host::Descriptor>, NodePin), i32> {
    let descriptor = state.with(|state| {
        let now = crate::wasi::clocks::monotonic_clock::now();
        let record = state.nodes.get_mut(&id).ok_or(wire::ENOENT)?;
        record.touch(now);
        record.in_flight = record.in_flight.checked_add(1).ok_or(wire::EOVERFLOW)?;
        Ok(Arc::clone(&record.descriptor))
    })?;
    Ok((
        descriptor,
        NodePin {
            request: state,
            node: id,
        },
    ))
}

async fn get_attributes(state: RequestState, request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let descriptor = touch_node(state, request.node)?;
    let stat = host::stat(&descriptor).await.map_err(host_error)?;
    Ok(attr_out(&stat))
}

async fn lookup_entry(state: RequestState, request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let (name, _) = split_name(request.body)?;
    let directory = touch_node(state, request.node)?;
    let host::Entry { descriptor, stat } =
        host::lookup(&directory, name).await.map_err(host_error)?;
    let descriptor = Arc::new(descriptor);
    let inode = with_room(state, |state| {
        Ok(intern_node(
            state,
            node_key(&stat.identity, stat.kind),
            Arc::clone(&descriptor),
        ))
    })
    .await?;
    state.with(|state| Ok(entry_out(&stat, inode, choose_entry_timeout(state))))
}

async fn read_link(state: RequestState, request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let descriptor = touch_node(state, request.node)?;
    let target = host::readlink(&descriptor).await.map_err(host_error)?;
    Ok(target.into_bytes())
}

async fn set_attributes(state: RequestState, request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let valid = u32_at(request.body, 0)?;
    let size = u64_at(request.body, 16)?;
    let atime = timestamp(u64_at(request.body, 32)?, u32_at(request.body, 56)?);
    let mtime = timestamp(u64_at(request.body, 40)?, u32_at(request.body, 60)?);
    let mode = u32_at(request.body, 68)?;
    let uid = u32_at(request.body, 76)?;
    let gid = u32_at(request.body, 80)?;
    if !fixed_owner(
        (valid & 2 != 0).then_some(uid),
        (valid & 4 != 0).then_some(gid),
    ) {
        return Err(wire::EOPNOTSUPP);
    }
    let descriptor = touch_node(state, request.node)?;
    let changes = host::AttributeChanges {
        mode: (valid & 1 != 0).then_some(mode),
        size: (valid & 8 != 0).then_some(size),
        accessed: (valid & 16 != 0).then_some(atime),
        modified: (valid & 32 != 0).then_some(mtime),
    };
    let stat = host::set_attributes(&descriptor, changes)
        .await
        .map_err(host_error)?;
    Ok(attr_out(&stat))
}

async fn create_directory(state: RequestState, request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let mode = u32_at(request.body, 0)?;
    let (name, _) = split_name(request.body.get(8..).unwrap_or_default())?;
    let directory = touch_node(state, request.node)?;
    let mut reservation = reserve(state, 1, 0).await?;
    let entry = host::mkdir(&directory, name, mode)
        .await
        .map_err(host_error)?;
    state.with(|state| Ok(insert_entry(state, &mut reservation, entry)?.1))
}

async fn create_file(state: RequestState, request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let flags = u32_at(request.body, 0)?;
    let mode = u32_at(request.body, 4)?;
    let (name, _) = split_name(request.body.get(16..).unwrap_or_default())?;
    let (access, disposition, truncate) = create_flags(flags)?;
    let directory = touch_node(state, request.node)?;
    let mut reservation = reserve(state, 1, 1).await?;
    let (entry, opened) = host::create(&directory, name, access, disposition, truncate, mode)
        .await
        .map_err(host_error)?;
    let is_writable = !matches!(access, host::Access::Read);
    state.with(|state| {
        let (inode, mut out) = insert_entry(state, &mut reservation, entry)?;
        let handle = insert_handle(state, inode, opened, is_writable);
        out.extend_from_slice(&open_out(handle));
        Ok(out)
    })
}

async fn remove_entry(state: RequestState, request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let (name, _) = split_name(request.body)?;
    let directory = touch_node(state, request.node)?;
    if request.opcode == wire::RMDIR {
        host::rmdir(&directory, name).await.map_err(host_error)?;
    } else {
        host::unlink(&directory, name).await.map_err(host_error)?;
    }
    Ok(Vec::new())
}

async fn rename_entry(state: RequestState, request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let new_parent_id = u64_at(request.body, 0)?;
    let (flags, offset) = if request.opcode == wire::RENAME2 {
        (u32_at(request.body, 8)?, 16)
    } else {
        (0, 8)
    };
    let (old_name, rest) = split_name(request.body.get(offset..).unwrap_or_default())?;
    let (new_name, _) = split_name(rest)?;
    if flags != 0 {
        return Err(if flags <= 2 {
            wire::EOPNOTSUPP
        } else {
            wire::ENOSYS
        });
    }
    let old_parent = touch_node(state, request.node)?;
    let new_parent = touch_node(state, new_parent_id)?;
    host::rename(&old_parent, old_name, &new_parent, new_name)
        .await
        .map_err(host_error)?;
    Ok(Vec::new())
}

async fn link_entry(state: RequestState, request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let old_inode = u64_at(request.body, 0)?;
    let (name, _) = split_name(request.body.get(8..).unwrap_or_default())?;
    let (source, _source_pin) = pin_node(state, old_inode)?;
    let parent = touch_node(state, request.node)?;
    let stat = host::link(&source, &parent, name)
        .await
        .map_err(host_error)?;
    state.with(|state| {
        increment_lookup(state, old_inode);
        Ok(entry_out(&stat, old_inode, choose_entry_timeout(state)))
    })
}

async fn create_symlink(state: RequestState, request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let (name, rest) = split_name(request.body)?;
    let target = rest.strip_suffix(&[0]).ok_or(wire::EINVAL)?;
    if target.len() > wire::MAX_LINK_TARGET_BYTES {
        return Err(wire::ENAMETOOLONG);
    }
    let target = core::str::from_utf8(target)
        .map_err(|_| wire::EILSEQ)?
        .to_owned();
    let directory = touch_node(state, request.node)?;
    let mut reservation = reserve(state, 1, 0).await?;
    let entry = host::symlink(&directory, name, target)
        .await
        .map_err(host_error)?;
    state.with(|state| Ok(insert_entry(state, &mut reservation, entry)?.1))
}

async fn open_file(state: RequestState, request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let (access, truncate) = open_flags(u32_at(request.body, 0)?)?;
    let (descriptor, _pin) = pin_node(state, request.node)?;
    let mut reservation = reserve(state, 0, 1).await?;
    let opened = host::open(&descriptor, access, truncate)
        .await
        .map_err(host_error)?;
    let is_writable = !matches!(access, host::Access::Read);
    let handle = state.with(|state| {
        reservation.release(state);
        Ok(insert_handle(state, request.node, opened, is_writable))
    })?;
    Ok(open_out(handle))
}

async fn open_directory(state: RequestState, request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let (descriptor, _pin) = pin_node(state, request.node)?;
    let opened = Arc::new(
        host::open_directory(&descriptor)
            .await
            .map_err(host_error)?,
    );
    let handle = state.with(|state| {
        if state.directories.len() >= MAX_DIRECTORIES {
            return Err(wire::EMFILE);
        }
        let handle = take_id(&mut state.next_handle);
        state.directories.insert(
            handle,
            OpenDirectory {
                node: request.node,
                opened,
                snapshot: Arc::new(futures::lock::Mutex::new(None)),
            },
        );
        Ok(handle)
    })?;
    Ok(open_out(handle))
}

async fn get_filesystem_statistics(
    state: RequestState,
    request: &Request<'_>,
) -> Result<Vec<u8>, i32> {
    let descriptor = touch_node(state, request.node)?;
    let stat = host::statfs(&descriptor).await.map_err(host_error)?;
    Ok(statfs_out(&stat))
}

fn release_file(state: &mut State, request: &Request<'_>) -> Vec<u8> {
    if let Ok(id) = u64_at(request.body, 0)
        && let Some(released) = state.handles.remove(&id)
    {
        release_node(state, released.node);
    }
    Vec::new()
}

fn release_directory(state: &mut State, request: &Request<'_>) -> Vec<u8> {
    if let Ok(handle) = u64_at(request.body, 0)
        && let Some(released) = state.directories.remove(&handle)
    {
        release_node(state, released.node);
    }
    Vec::new()
}

async fn read_directory(state: RequestState, request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let handle = u64_at(request.body, 0)?;
    let cookie = u64_at(request.body, 8)?;
    let size = u32_at(request.body, 16)?;
    let (opened, snapshot, parent) = state.with(|state| {
        let directory = state.directories.get(&handle).ok_or(wire::ENOENT)?;
        let node = state.nodes.get(&directory.node).ok_or(wire::EIO)?;
        Ok((
            Arc::clone(&directory.opened),
            Arc::clone(&directory.snapshot),
            Arc::clone(&node.descriptor),
        ))
    })?;
    let max_bytes = usize::try_from(size).map_err(|_| wire::EINVAL)?;
    readdir(
        &mut *snapshot.lock().await,
        &opened,
        &parent,
        cookie,
        max_bytes,
    )
    .await
}

pub(super) struct OwnedRequest {
    pub opcode: u32,
    pub node: u64,
    pub unique: u64,
    pub bytes: Vec<u8>,
}

impl OwnedRequest {
    pub fn borrow(&self) -> Request<'_> {
        Request {
            opcode: self.opcode,
            node: self.node,
            unique: self.unique,
            body: self.bytes.get(wire::HEADER..).unwrap_or_default(),
        }
    }
}

fn prepare_file_io(state: &State, owned_request: OwnedRequest) -> Result<PreparedIo, i32> {
    let request = owned_request.borrow();
    let id = u64_at(request.body, 0)?;
    let (node, opened, is_writable) = if request.opcode == wire::FSYNCDIR {
        let directory = state.directories.get(&id).ok_or(wire::EBADF)?;
        (directory.node, Arc::clone(&directory.opened), false)
    } else {
        let open = state.handles.get(&id).ok_or(wire::EBADF)?;
        (open.node, Arc::clone(&open.opened), open.is_writable)
    };
    let keys = OrderingKeys::one(file_identity(state, node)?);
    let work = match request.opcode {
        wire::READ => {
            let offset = u64_at(request.body, 8)?;
            let size = read_size(&request)?;
            let length = u64::try_from(size).map_err(|_| wire::EINVAL)?;
            async move {
                host::read(&opened, offset, length)
                    .await
                    .map_err(host_error)
            }
            .boxed_local()
        }
        wire::WRITE => {
            let offset = u64_at(request.body, 8)?;
            let size = write_size(&request)?;
            if !is_writable {
                return Err(wire::EBADF);
            }
            let reply = write_out(u32::try_from(size).map_err(|_| wire::EINVAL)?);
            let request_bytes = take_write_payload(owned_request.bytes, size);
            async move {
                host::write(&opened, offset, request_bytes)
                    .await
                    .map_err(host_error)?;
                Ok(reply)
            }
            .boxed_local()
        }
        wire::FSYNC => async move {
            host::sync_data(&opened).await.map_err(host_error)?;
            Ok(Vec::new())
        }
        .boxed_local(),
        wire::FSYNCDIR => async move {
            host::sync_directory(&opened).await.map_err(host_error)?;
            Ok(Vec::new())
        }
        .boxed_local(),
        _ => return Err(wire::ENOSYS),
    };
    Ok(PreparedIo { keys, work })
}

fn read_size(request: &Request<'_>) -> Result<usize, i32> {
    let size = usize::try_from(u32_at(request.body, 16)?).map_err(|_| wire::EINVAL)?;
    if size > wire::MAX_READ {
        return Err(wire::EINVAL);
    }
    Ok(size)
}

/// The payload size of a WRITE, which must not exceed [`wire::MAX_WRITE`] and must match the
/// bytes the request carries.
fn write_size(request: &Request<'_>) -> Result<usize, i32> {
    let size = u32_at(request.body, 16)?;
    let payload = request.body.get(wire::WRITE_IN..).ok_or(wire::EINVAL)?;
    if size > wire::MAX_WRITE || usize::try_from(size) != Ok(payload.len()) {
        return Err(wire::EINVAL);
    }
    Ok(payload.len())
}

fn take_write_payload(mut request_bytes: Vec<u8>, payload_len: usize) -> Vec<u8> {
    let payload_start = wire::HEADER + wire::WRITE_IN;
    let payload_end = payload_start + payload_len;
    if request_bytes.capacity() > payload_end {
        return request_bytes[payload_start..payload_end].to_vec();
    }
    request_bytes.truncate(payload_end);
    request_bytes.drain(..payload_start);
    request_bytes
}

fn file_identity(state: &State, node: u64) -> Result<IdentityKey, i32> {
    let record = state.nodes.get(&node).ok_or(wire::ENOENT)?;
    Ok(record.key.0)
}

#[cfg(kani)]
mod proofs;

#[cfg(test)]
mod tests {
    use super::take_write_payload;
    use crate::wire;

    #[test]
    fn write_payload_reuses_tight_request_allocation() {
        let mut request_bytes = Vec::with_capacity(wire::HEADER + wire::WRITE_IN + 7);
        request_bytes.resize(wire::HEADER + wire::WRITE_IN, 0);
        request_bytes.extend_from_slice(b"payload");
        let allocation = request_bytes.as_ptr();

        let payload = take_write_payload(request_bytes, 7);

        assert_eq!(payload, b"payload");
        assert_eq!(payload.as_ptr(), allocation);
        assert_eq!(payload.capacity(), wire::HEADER + wire::WRITE_IN + 7);
    }

    #[test]
    fn write_payload_discards_padded_request_capacity() {
        let mut request_bytes = Vec::with_capacity(4096);
        request_bytes.resize(wire::HEADER + wire::WRITE_IN, 0);
        request_bytes.extend_from_slice(b"payload");
        request_bytes.extend_from_slice(b"trailing");
        let allocation = request_bytes.as_ptr();

        let payload = take_write_payload(request_bytes, 7);

        assert_eq!(payload, b"payload");
        assert_ne!(payload.as_ptr(), allocation);
        assert!(payload.capacity() <= 7);
    }
}
