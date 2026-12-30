use super::codec::{
    attr_out, create_flags, entry_out, fixed_owner, flush_body, host_error, open_flags, open_out,
    split_name, statfs_out, timestamp, write_out,
};
use super::nodes::{
    NodeRecord, OpenDirectory, OpenHandle, choose_entry_timeout, clear_runtime, increment_lookup,
    intern_node, node_key, queue_pressure_prunes, release_node, take_id, take_prune_reply,
    unpin_node, wake_prune_receiver,
};
use super::{
    DEVICE, MAX_DIRECTORIES, MAX_HANDLES, MountIdentity, PRESSURE_RETRIES, PRESSURE_RETRY_INTERVAL,
    ReplyBody, State, readdir, wire, with_state,
};
use crate::terra::share::host;
use crate::wire::{u32_at, u64_at};
use std::future::poll_fn;
use std::sync::Arc;
use std::task::Poll;
use terra_device_transport::GuestBytes;
use wire::Request;

/// Table slots held for a request that mutates the host before it can insert its results, so a
/// full table refuses it before the host changes.
struct Reservation<'a> {
    mount: &'a MountIdentity,
    nodes: usize,
    handles: usize,
}

impl Reservation<'_> {
    fn commit<T>(mut self, operation: impl FnOnce(&mut State) -> Result<T, i32>) -> Result<T, i32> {
        self.mount.with_state(|state| {
            self.release(state);
            operation(state)
        })
    }

    fn release(&mut self, state: &mut State) {
        state.reserved_nodes -= std::mem::take(&mut self.nodes);
        state.reserved_handles -= std::mem::take(&mut self.handles);
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if self.nodes == 0 && self.handles == 0 {
            return;
        }
        let _ = self.mount.with_state(|state| {
            self.release(state);
            Ok(())
        });
    }
}

/// Runs `attempt` until it yields a value, waiting for pruning to free room while it yields
/// `None`. Gives up with `EMFILE` once no prune is on its way or the retries are spent.
async fn with_room<T>(
    mount: &MountIdentity,
    mut attempt: impl FnMut(&mut State) -> Result<Option<T>, i32>,
) -> Result<T, i32> {
    let mut retries = 0;
    loop {
        if let Some(value) = mount.with_state(&mut attempt)? {
            return Ok(value);
        }
        if retries == PRESSURE_RETRIES
            || !mount.with_state(|state| {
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

async fn reserve(
    mount: &MountIdentity,
    nodes: usize,
    handles: usize,
) -> Result<Reservation<'_>, i32> {
    with_room(mount, |state| {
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
        mount,
        nodes,
        handles,
    })
}

fn insert_entry(state: &mut State, entry: host::Entry) -> Result<(u64, Vec<u8>), i32> {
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

/// Answers a request. `guest_data` is what a WRITE sends, or where a READ's reply data goes.
pub(super) async fn execute(
    request: &Request<'_>,
    guest_data: GuestBytes<'_>,
) -> Result<ReplyBody, i32> {
    let body = match request.opcode {
        wire::READ => return read_file(request, guest_data).await,
        wire::WRITE => write_file(request, guest_data).await?,
        wire::FSYNC => {
            let file =
                with_state(|state| find_handle(state, request).map(|file| file.opened.clone()))?;
            host::sync_data(&file).await.map_err(host_error)?;
            Vec::new()
        }
        wire::FSYNCDIR => {
            let opened = with_state(|state| clone_directory_handle(state, request))?;
            host::sync_directory(&opened).await.map_err(host_error)?;
            Vec::new()
        }
        wire::INIT => with_state(|state| {
            let reply = wire::init(request.body)?;
            clear_runtime(state);
            state.is_prune_enabled = u32_at(&reply, 32).unwrap_or(0) & wire::INIT_PRUNE != 0;
            Ok(reply)
        })?,
        wire::RELEASE | wire::RELEASEDIR => with_state(|state| release(state, request))?,
        wire::FLUSH => {
            flush_body(request.body)?;
            Vec::new()
        }
        wire::GETLK..=wire::SETLKW | wire::FALLOCATE | wire::LSEEK | wire::SYNCFS => {
            return Err(wire::EOPNOTSUPP);
        }
        wire::GETATTR => get_attributes(request).await?,
        wire::LOOKUP => lookup_entry(request).await?,
        wire::READLINK => read_link(request).await?,
        wire::STATFS => get_filesystem_statistics(request).await?,
        wire::READDIR => read_directory(request).await?,
        wire::SETATTR => set_attributes(request).await?,
        wire::MKDIR => create_directory(request).await?,
        wire::CREATE => create_file(request).await?,
        wire::UNLINK | wire::RMDIR => remove_entry(request).await?,
        wire::RENAME | wire::RENAME2 => rename_entry(request).await?,
        wire::LINK => link_entry(request).await?,
        wire::SYMLINK => create_symlink(request).await?,
        wire::OPEN => open_file(request).await?,
        wire::OPENDIR => open_directory(request).await?,
        wire::RECEIVE_PRUNE => receive_prunes(request, guest_data.len()).await?,
        wire::CANCEL_PRUNE => with_state(|state| {
            state.is_prune_enabled = false;
            wake_prune_receiver(state);
            Ok(Vec::new())
        })?,
        _ => return Err(wire::ENOSYS),
    };
    Ok(ReplyBody::Bytes(body))
}

/// Waits until nodes are queued for pruning and returns the reply that names them.
async fn receive_prunes(request: &Request<'_>, reply_capacity: u64) -> Result<Vec<u8>, i32> {
    let mount = with_state(|state| {
        if !state.is_prune_enabled {
            Err(wire::ENODEV)
        } else if state.prune_receiver.is_some() {
            Err(wire::EBUSY)
        } else if request.node != 1
            || !request.body.is_empty()
            || reply_capacity < wire::PRUNE_REPLY_BYTES as u64
        {
            Err(wire::EINVAL)
        } else {
            Ok(state.mount.clone())
        }
    })?;
    poll_fn(|context| {
        let taken = mount.with_state(|state| {
            if !state.is_prune_enabled {
                return Err(wire::ENODEV);
            }
            let reply = take_prune_reply(state, crate::wasi::clocks::monotonic_clock::now());
            if reply.is_none() {
                state.prune_receiver = Some(context.waker().clone());
            }
            Ok(reply)
        });
        taken.transpose().map_or(Poll::Pending, Poll::Ready)
    })
    .await
}

fn touch_record(state: &mut State, id: u64) -> Result<&mut NodeRecord, i32> {
    let record = state.nodes.get_mut(&id).ok_or(wire::ENOENT)?;
    record.touch(crate::wasi::clocks::monotonic_clock::now());
    Ok(record)
}

fn touch_node(id: u64) -> Result<Arc<host::Descriptor>, i32> {
    with_state(|state| Ok(Arc::clone(&touch_record(state, id)?.descriptor)))
}

fn touch_node_on_mount(id: u64) -> Result<(Arc<host::Descriptor>, MountIdentity), i32> {
    with_state(|state| {
        let descriptor = Arc::clone(&touch_record(state, id)?.descriptor);
        Ok((descriptor, state.mount.clone()))
    })
}

/// Keeps a node in `State::nodes` while an async request re-references its ID after awaiting.
struct NodePin {
    mount: MountIdentity,
    node: u64,
}

impl Drop for NodePin {
    fn drop(&mut self) {
        let _ = self.mount.with_state(|state| {
            unpin_node(state, self.node);
            Ok(())
        });
    }
}

fn pin_node(id: u64) -> Result<(Arc<host::Descriptor>, NodePin), i32> {
    with_state(|state| {
        let record = touch_record(state, id)?;
        record.in_flight = record.in_flight.checked_add(1).ok_or(wire::EOVERFLOW)?;
        let descriptor = Arc::clone(&record.descriptor);
        let pin = NodePin {
            mount: state.mount.clone(),
            node: id,
        };
        Ok((descriptor, pin))
    })
}

async fn get_attributes(request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let descriptor = touch_node(request.node)?;
    let stat = host::stat(&descriptor).await.map_err(host_error)?;
    Ok(attr_out(&stat))
}

async fn lookup_entry(request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let (name, _) = split_name(request.body)?;
    let (directory, mount) = touch_node_on_mount(request.node)?;
    let host::Entry { descriptor, stat } =
        host::lookup(&directory, name).await.map_err(host_error)?;
    let descriptor = Arc::new(descriptor);
    with_room(&mount, |state| {
        let inode = intern_node(
            state,
            node_key(&stat.identity, stat.kind),
            Arc::clone(&descriptor),
        );
        Ok(inode.map(|id| entry_out(&stat, id, choose_entry_timeout(state))))
    })
    .await
}

async fn read_link(request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let descriptor = touch_node(request.node)?;
    let target = host::readlink(&descriptor).await.map_err(host_error)?;
    Ok(target.into_bytes())
}

async fn set_attributes(request: &Request<'_>) -> Result<Vec<u8>, i32> {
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
    let descriptor = touch_node(request.node)?;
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

async fn create_directory(request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let mode = u32_at(request.body, 0)?;
    let (name, _) = split_name(request.body.get(8..).unwrap_or_default())?;
    let (directory, mount) = touch_node_on_mount(request.node)?;
    let reservation = reserve(&mount, 1, 0).await?;
    let entry = host::mkdir(&directory, name, mode)
        .await
        .map_err(host_error)?;
    reservation.commit(|state| Ok(insert_entry(state, entry)?.1))
}

async fn create_file(request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let flags = u32_at(request.body, 0)?;
    let mode = u32_at(request.body, 4)?;
    let (name, _) = split_name(request.body.get(16..).unwrap_or_default())?;
    let (access, disposition, truncate) = create_flags(flags)?;
    let (directory, mount) = touch_node_on_mount(request.node)?;
    let reservation = reserve(&mount, 1, 1).await?;
    let (entry, opened) = host::create(&directory, name, access, disposition, truncate, mode)
        .await
        .map_err(host_error)?;
    let is_writable = !matches!(access, host::Access::Read);
    reservation.commit(|state| {
        let (inode, mut out) = insert_entry(state, entry)?;
        let handle = insert_handle(state, inode, opened, is_writable);
        out.extend_from_slice(&open_out(handle));
        Ok(out)
    })
}

async fn remove_entry(request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let (name, _) = split_name(request.body)?;
    let directory = touch_node(request.node)?;
    if request.opcode == wire::RMDIR {
        host::rmdir(&directory, name).await.map_err(host_error)?;
    } else {
        host::unlink(&directory, name).await.map_err(host_error)?;
    }
    Ok(Vec::new())
}

async fn rename_entry(request: &Request<'_>) -> Result<Vec<u8>, i32> {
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
    let old_parent = touch_node(request.node)?;
    let new_parent = touch_node(new_parent_id)?;
    host::rename(&old_parent, old_name, &new_parent, new_name)
        .await
        .map_err(host_error)?;
    Ok(Vec::new())
}

async fn link_entry(request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let old_inode = u64_at(request.body, 0)?;
    let (name, _) = split_name(request.body.get(8..).unwrap_or_default())?;
    let (source, source_pin) = pin_node(old_inode)?;
    let parent = touch_node(request.node)?;
    let stat = host::link(&source, &parent, name)
        .await
        .map_err(host_error)?;
    source_pin.mount.with_state(|state| {
        increment_lookup(state, old_inode);
        Ok(entry_out(&stat, old_inode, choose_entry_timeout(state)))
    })
}

async fn create_symlink(request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let (name, rest) = split_name(request.body)?;
    let target = rest.strip_suffix(&[0]).ok_or(wire::EINVAL)?;
    if target.len() > terra_limits::MAX_LINK_TARGET_BYTES {
        return Err(wire::ENAMETOOLONG);
    }
    let target = core::str::from_utf8(target)
        .map_err(|_| wire::EILSEQ)?
        .to_owned();
    let (directory, mount) = touch_node_on_mount(request.node)?;
    let reservation = reserve(&mount, 1, 0).await?;
    let entry = host::symlink(&directory, name, target)
        .await
        .map_err(host_error)?;
    reservation.commit(|state| Ok(insert_entry(state, entry)?.1))
}

async fn open_file(request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let (access, truncate) = open_flags(u32_at(request.body, 0)?)?;
    let (descriptor, pin) = pin_node(request.node)?;
    let reservation = reserve(&pin.mount, 0, 1).await?;
    let opened = host::open(&descriptor, access, truncate)
        .await
        .map_err(host_error)?;
    let is_writable = !matches!(access, host::Access::Read);
    let handle =
        reservation.commit(|state| Ok(insert_handle(state, request.node, opened, is_writable)))?;
    Ok(open_out(handle))
}

async fn open_directory(request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let (descriptor, pin) = pin_node(request.node)?;
    let opened = host::open_directory(&descriptor)
        .await
        .map_err(host_error)?;
    let handle = pin.mount.with_state(|state| {
        if state.directories.len() >= MAX_DIRECTORIES {
            return Err(wire::EMFILE);
        }
        let handle = take_id(&mut state.next_handle);
        state.directories.insert(
            handle,
            OpenDirectory {
                node: request.node,
                opened: Arc::new(opened),
                snapshot: Arc::new(futures::lock::Mutex::new(None)),
            },
        );
        Ok(handle)
    })?;
    Ok(open_out(handle))
}

async fn get_filesystem_statistics(request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let descriptor = touch_node(request.node)?;
    let stat = host::statfs(&descriptor).await.map_err(host_error)?;
    Ok(statfs_out(&stat))
}

fn release(state: &mut State, request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let handle = u64_at(request.body, 0)?;
    let node = if request.opcode == wire::RELEASEDIR {
        state
            .directories
            .remove(&handle)
            .map(|directory| directory.node)
    } else {
        state.handles.remove(&handle).map(|handle| handle.node)
    };
    if let Some(node) = node {
        release_node(state, node);
    }
    Ok(Vec::new())
}

async fn read_directory(request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let handle = u64_at(request.body, 0)?;
    let cookie = u64_at(request.body, 8)?;
    let size = u32_at(request.body, 16)?;
    let directory =
        with_state(|state| state.directories.get(&handle).cloned().ok_or(wire::ENOENT))?;
    let max_bytes = usize::try_from(size).map_err(|_| wire::EINVAL)?;
    readdir(
        &mut *directory.snapshot.lock().await,
        &directory.opened,
        cookie,
        max_bytes,
    )
    .await
}

fn clone_directory_handle(state: &State, request: &Request<'_>) -> Result<Arc<host::Opened>, i32> {
    let handle = u64_at(request.body, 0)?;
    let directory = state.directories.get(&handle).ok_or(wire::EBADF)?;
    Ok(Arc::clone(&directory.opened))
}

fn find_handle<'a>(state: &'a State, request: &Request<'_>) -> Result<&'a OpenHandle, i32> {
    state
        .handles
        .get(&u64_at(request.body, 0)?)
        .ok_or(wire::EBADF)
}

async fn read_file(request: &Request<'_>, guest_data: GuestBytes<'_>) -> Result<ReplyBody, i32> {
    let opened = with_state(|state| Ok(find_handle(state, request)?.opened.clone()))?;
    let offset = u64_at(request.body, 8)?;
    let targets = guest_data.split_at(read_size(request)?).0.ranges();
    let read = DEVICE.copy(host::read_into_guest(&opened, offset, targets));
    let count = read.await.ok_or(wire::EIO)?.map_err(host_error)?;
    Ok(ReplyBody::InGuest(
        u32::try_from(count).map_err(|_| wire::EIO)?,
    ))
}

async fn write_file(request: &Request<'_>, guest_data: GuestBytes<'_>) -> Result<Vec<u8>, i32> {
    let opened = with_state(|state| {
        let file = find_handle(state, request)?;
        file.is_writable
            .then(|| file.opened.clone())
            .ok_or(wire::EBADF)
    })?;
    let offset = u64_at(request.body, 8)?;
    let size = write_size(request)?;
    let sources = guest_data.split_at(size.into()).0.ranges();
    let write = DEVICE.copy(host::write_from_guest(&opened, offset, sources));
    write.await.ok_or(wire::EIO)?.map_err(host_error)?;
    Ok(write_out(size))
}

fn read_size(request: &Request<'_>) -> Result<u64, i32> {
    let size = u32_at(request.body, 16)?;
    if size > wire::MAX_TRANSFER {
        return Err(wire::EINVAL);
    }
    Ok(size.into())
}

/// The payload size of a WRITE, which must not exceed [`wire::MAX_TRANSFER`] and must match the
/// bytes the request carries after its `fuse_write_in`.
fn write_size(request: &Request<'_>) -> Result<u32, i32> {
    let size = u32_at(request.body, 16)?;
    if request.body.len() != wire::WRITE_IN
        || size > wire::MAX_TRANSFER
        || usize::try_from(size) != Ok(request.payload_len)
    {
        return Err(wire::EINVAL);
    }
    Ok(size)
}

#[cfg(kani)]
mod proofs;

#[cfg(test)]
mod tests {
    use super::super::DirectoryListing;
    use super::*;

    /// Releasing a directory returns its listing budget even while a sync holds the open handle.
    #[allow(unsafe_code)]
    #[test]
    fn directory_sync_only_keeps_the_open_handle() {
        let mut state = State::new(1);
        // SAFETY: the dummy handle is only cloned and the last reference is never dropped.
        let opened = std::mem::ManuallyDrop::new(Arc::new(unsafe { host::Opened::from_handle(1) }));
        let snapshot = Arc::new(futures::lock::Mutex::new(Some(DirectoryListing::default())));
        let cached = Arc::downgrade(&snapshot);
        let handle = 2_u64;
        state.directories.insert(
            handle,
            OpenDirectory {
                node: 1,
                opened: Arc::clone(&opened),
                snapshot,
            },
        );
        let request = Request {
            opcode: wire::FSYNCDIR,
            unique: 1,
            node: 1,
            body: &handle.to_le_bytes(),
            payload_len: 0,
        };
        let sync = clone_directory_handle(&state, &request).unwrap();
        release(
            &mut state,
            &Request {
                opcode: wire::RELEASEDIR,
                ..request
            },
        )
        .unwrap();
        assert!(cached.upgrade().is_none());
        assert!(Arc::ptr_eq(&sync, &opened));
    }
}
