use super::codec::{
    ENTRY_BYTES, attr_out, create_flags, dirent_size, entry_out, fixed_owner, nodeless_entry_out,
    open_flags, open_out, push_dirent, split_name, statfs_out, timestamp, write_out,
};
use super::nodes::{
    DirectoryListing, Location, OpenDirectory, OpenHandle, clear_runtime, ensure_reachable,
    intern_node, locate, locate_opened, node_key, note_name_change, place_node, release_node,
    remove_name, take_id,
};
use super::{
    CACHED_ENTRY_TTL_SECS, DEVICE, MAX_DIRECTORIES, MAX_HANDLES, MAX_PRESSURE_RETRIES,
    MountIdentity, PRESSURE_RETRY_INTERVAL_NANOS, ReplyBody, Slots, State, wire, with_device_state,
    with_state,
};
use crate::terra::share::host;
use crate::wire::{u32_at, u64_at};
use std::sync::Arc;
use terra_device_transport::GuestBytes;
use wire::Request;

const MAX_READDIR_ENTRIES: usize = 64;

/// Table slots held for a request that mutates the host before it can insert its results, so a
/// full table refuses it before the host changes.
struct Reservation<'a> {
    mount: &'a MountIdentity,
    slots: Slots,
}

impl Reservation<'_> {
    fn commit<T>(mut self, operation: impl FnOnce(&mut State) -> Result<T, i32>) -> Result<T, i32> {
        self.mount.with_state(|state| {
            self.release(state);
            operation(state)
        })
    }

    fn release(&mut self, state: &mut State) {
        let slots = std::mem::take(&mut self.slots);
        state.reserved.nodes -= slots.nodes;
        state.reserved.handles -= slots.handles;
        state.reserved.directories -= slots.directories;
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if self.slots.nodes == 0 && self.slots.handles == 0 && self.slots.directories == 0 {
            return;
        }
        let _ = self.mount.with_state(|state| {
            self.release(state);
            Ok(())
        });
    }
}

/// The high-priority queue can deliver a FORGET while a request waits for room.
async fn retry_pressure<T>(
    mount: &MountIdentity,
    mut attempt: impl AsyncFnMut() -> Result<T, i32>,
) -> Result<T, i32> {
    let mut result = attempt().await;
    for _ in 0..MAX_PRESSURE_RETRIES {
        if !matches!(result, Err(wire::EMFILE | wire::ENFILE)) {
            break;
        }
        crate::wasi::clocks::monotonic_clock::wait_for(PRESSURE_RETRY_INTERVAL_NANOS).await;
        mount.with_state(|_| Ok(()))?;
        result = attempt().await;
    }
    result
}

async fn reserve(mount: &MountIdentity, slots: Slots) -> Result<Reservation<'_>, i32> {
    retry_pressure(mount, async || {
        mount.with_state(|state| {
            if state.handles.len() + state.reserved.handles + slots.handles > MAX_HANDLES
                || state.directories.len() + state.reserved.directories + slots.directories
                    > MAX_DIRECTORIES
                || !state.has_room_for(slots.nodes)
            {
                return Err(wire::EMFILE);
            }
            state.reserved.nodes += slots.nodes;
            state.reserved.handles += slots.handles;
            state.reserved.directories += slots.directories;
            Ok(())
        })
    })
    .await?;
    Ok(Reservation { mount, slots })
}

/// Adds what a request just created as `name` in `parent`.
fn insert_entry(
    state: &mut State,
    parent: u64,
    name: &str,
    stat: &host::FileStat,
) -> Result<(u64, Vec<u8>), i32> {
    let changes_seen = state.namespace_changes;
    let inode = intern_node(state, parent, name, &stat.object, changes_seen)?;
    Ok((inode, entry_out(stat, inode, state.entry_ttl_secs())))
}

fn insert_handle(
    state: &mut State,
    node: u64,
    opened: host::Opened,
    is_writable: bool,
) -> Result<u64, i32> {
    state.nodes.get_mut(&node).ok_or(wire::ENOENT)?.hold();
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
    Ok(id)
}

fn insert_directory(state: &mut State, node: u64, opened: host::Opened) -> Result<u64, i32> {
    state.nodes.get_mut(&node).ok_or(wire::ENOENT)?.hold();
    let id = take_id(&mut state.next_handle);
    state.directories.insert(
        id,
        OpenDirectory {
            node,
            opened: Arc::new(opened),
            snapshot: Arc::new(futures::lock::Mutex::new(None)),
        },
    );
    Ok(id)
}

/// Answers a request. `guest_data` is what a WRITE sends, or where a READ's reply data goes.
pub(super) async fn execute(
    request: &Request<'_>,
    guest_data: GuestBytes<'_>,
) -> Result<ReplyBody, i32> {
    let body = match request.opcode {
        wire::READ => return read_file(request, guest_data).await,
        wire::WRITE => write_file(request, guest_data).await?,
        wire::FSYNC | wire::FSYNCDIR => {
            let opened = with_state(|state| {
                if request.opcode == wire::FSYNCDIR {
                    clone_directory_handle(state, request)
                } else {
                    find_handle(state, request).map(|file| Arc::clone(&file.opened))
                }
            })?;
            host::sync(&opened).await?;
            Vec::new()
        }
        wire::INIT => with_device_state(|state| {
            let reply = wire::init(request.body)?;
            clear_runtime(state);
            state.mount = Some(MountIdentity::default());
            Ok(reply)
        })?,
        wire::DESTROY => with_device_state(|state| {
            if request.node != 0 || !request.body.is_empty() || request.payload_len != 0 {
                return Err(wire::EINVAL);
            }
            clear_runtime(state);
            Ok(Vec::new())
        })?,
        wire::RELEASE | wire::RELEASEDIR => with_state(|state| release(state, request))?,
        wire::GETLK..=wire::SETLKW | wire::FALLOCATE | wire::LSEEK | wire::SYNCFS => {
            return Err(wire::EOPNOTSUPP);
        }
        wire::GETATTR => {
            let (stat, _) = at_node(request.node, true, async |at| host::stat(at).await).await?;
            attr_out(&stat)
        }
        wire::LOOKUP => lookup_entry(request).await?,
        wire::READLINK => at_node(request.node, true, async |at| host::readlink(at).await)
            .await?
            .0
            .into_bytes(),
        wire::STATFS => {
            let (stat, _) = at_node(request.node, true, async |at| host::statfs(at).await).await?;
            statfs_out(&stat)
        }
        wire::READDIR | wire::READDIRPLUS => read_directory(request).await?,
        wire::SETATTR => set_attributes(request).await?,
        wire::MKDIR => create_directory(request).await?,
        wire::CREATE => create_file(request).await?,
        wire::UNLINK | wire::RMDIR => remove_entry(request).await?,
        wire::RENAME | wire::RENAME2 => rename_entry(request).await?,
        wire::LINK => link_entry(request).await?,
        wire::SYMLINK => create_symlink(request).await?,
        wire::OPEN => open_file(request).await?,
        wire::OPENDIR => open_directory(request).await?,
        _ => return Err(wire::ENOSYS),
    };
    Ok(ReplyBody::Bytes(body))
}

fn current_mount() -> Result<MountIdentity, i32> {
    with_state(|state| state.mount.clone().ok_or(wire::ENODEV))
}

/// Runs `attempt` on what `find` returns, and returns the [`State::namespace_changes`] it saw too. A
/// rename can move the object before the host looks, so a stale answer gets one more attempt with
/// renames held off, unless nothing has moved.
async fn on_current<F, T>(
    mount: &MountIdentity,
    find: impl Fn(&State) -> Result<F, i32>,
    attempt: impl AsyncFn(F) -> Result<T, i32>,
) -> Result<(T, u64), i32> {
    let mut stale_since = None;
    let mut _renames = None;
    loop {
        let (found, changes_seen) =
            mount.with_state(|state| Ok((find(state)?, state.namespace_changes)))?;
        if stale_since == Some(changes_seen) {
            return Err(wire::ESTALE);
        }
        match attempt(found).await {
            Err(wire::ESTALE) if stale_since.is_none() => {
                stale_since = Some(changes_seen);
                _renames = Some(mount.0.lock().await);
            }
            result => return Ok((result?, changes_seen)),
        }
    }
}

/// Runs `operation` on `name` in the directory `parent`.
async fn in_directory<T>(
    mount: &MountIdentity,
    parent: u64,
    name: &str,
    operation: impl AsyncFn(host::Location<'_>, String) -> Result<T, i32>,
) -> Result<(T, u64), i32> {
    let find = |state: &State| locate(state, parent);
    let operation = async |mut parent: Location| operation(parent.lend(), name.to_owned()).await;
    on_current(mount, find, operation).await
}

/// Keeps a node in `State::nodes` while an async request re-references its ID after awaiting.
struct NodePin {
    mount: MountIdentity,
    node: u64,
}

impl Drop for NodePin {
    fn drop(&mut self) {
        let _ = self.mount.with_state(|state| {
            release_node(state, self.node);
            Ok(())
        });
    }
}

/// Pins the node for an open, which the host takes for a file and a directory alike.
fn pin_node(id: u64, entry_type: host::EntryType) -> Result<NodePin, i32> {
    let mount = current_mount()?;
    mount.with_state(|state| {
        let record = state.nodes.get_mut(&id).ok_or(wire::ENOENT)?;
        let is_directory = record.object.kind == host::FileKind::Directory;
        match entry_type {
            host::EntryType::NonDirectory if is_directory => return Err(wire::EISDIR),
            host::EntryType::Directory if !is_directory => return Err(wire::ENOTDIR),
            host::EntryType::NonDirectory | host::EntryType::Directory => record.hold(),
        }
        Ok(())
    })?;
    Ok(NodePin { mount, node: id })
}

async fn at_node<T>(
    node: u64,
    allow_read_only: bool,
    operation: impl AsyncFn(host::Location<'_>) -> Result<T, i32>,
) -> Result<(T, u64), i32> {
    let find =
        |state: &State| locate_opened(state, node, |file| allow_read_only || file.is_writable);
    let call = async |mut at: Location| operation(at.lend()).await;
    on_current(&current_mount()?, find, call).await
}

async fn create_entry(
    parent: u64,
    name: &str,
    operation: impl AsyncFn(host::Location<'_>, String) -> Result<host::FileStat, i32>,
) -> Result<Vec<u8>, i32> {
    let mount = current_mount()?;
    mount.with_state(|state| ensure_reachable(state, parent, name))?;
    let reservation = reserve(
        &mount,
        Slots {
            nodes: 1,
            ..Slots::default()
        },
    )
    .await?;
    let (stat, _) = in_directory(&mount, parent, name, operation).await?;
    reservation.commit(|state| Ok(insert_entry(state, parent, name, &stat)?.1))
}

async fn lookup_entry(request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let (name, _) = split_name(request.body)?;
    let mount = current_mount()?;
    let look = async |parent: host::Location<'_>, name| match host::lookup(parent, name).await {
        Err(wire::ENOENT) => Ok(None),
        found => found.map(Some),
    };
    let (found, changes_seen) = in_directory(&mount, request.node, name, look).await?;
    let Some(stat) = found else {
        return Ok(nodeless_entry_out(CACHED_ENTRY_TTL_SECS));
    };
    retry_pressure(&mount, async || {
        mount.with_state(|state| {
            let inode = intern_node(state, request.node, name, &stat.object, changes_seen)?;
            Ok(entry_out(&stat, inode, state.entry_ttl_secs()))
        })
    })
    .await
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
    let changes = host::AttributeChanges {
        mode: (valid & 1 != 0).then_some(mode),
        size: (valid & 8 != 0).then_some(size),
        accessed: (valid & 16 != 0).then_some(atime),
        modified: (valid & 32 != 0).then_some(mtime),
    };
    let (stat, _) = at_node(request.node, changes.size.is_none(), async |at| {
        host::set_attributes(at, changes).await
    })
    .await?;
    Ok(attr_out(&stat))
}

async fn create_directory(request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let mode = u32_at(request.body, 0)?;
    let (name, _) = split_name(request.body.get(8..).unwrap_or_default())?;
    create_entry(request.node, name, async |parent, name| {
        host::mkdir(parent, name, mode).await
    })
    .await
}

async fn create_file(request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let flags = u32_at(request.body, 0)?;
    let mode = u32_at(request.body, 4)?;
    let (name, _) = split_name(request.body.get(16..).unwrap_or_default())?;
    let (access, disposition, truncate) = create_flags(flags)?;
    let mount = current_mount()?;
    mount.with_state(|state| ensure_reachable(state, request.node, name))?;
    let reservation = reserve(
        &mount,
        Slots {
            nodes: 1,
            handles: 1,
            directories: 0,
        },
    )
    .await?;
    let create = async |parent: host::Location<'_>, name| {
        host::create(parent, name, access, disposition, truncate, mode).await
    };
    let ((stat, opened), _) = retry_pressure(&mount, async || {
        in_directory(&mount, request.node, name, create).await
    })
    .await?;
    let is_writable = !matches!(access, host::Access::Read);
    reservation.commit(|state| {
        let (inode, mut out) = insert_entry(state, request.node, name, &stat)?;
        let handle = insert_handle(state, inode, opened, is_writable)?;
        out.extend_from_slice(&open_out(handle));
        Ok(out)
    })
}

async fn remove_entry(request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let (name, _) = split_name(request.body)?;
    let mount = current_mount()?;
    let entry_type = if request.opcode == wire::RMDIR {
        host::EntryType::Directory
    } else {
        host::EntryType::NonDirectory
    };
    let (removed, _) = in_directory(&mount, request.node, name, async |parent, name| {
        host::remove(parent, name, entry_type).await
    })
    .await?;
    mount.with_state(|state| {
        state.namespace_changes += 1;
        remove_name(state, request.node, name, &removed);
        Ok(Vec::new())
    })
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
    let mount = current_mount()?;
    let _renames = mount.0.lock().await;
    let (mut old_parent, mut new_parent) = mount.with_state(|state| {
        ensure_reachable(state, new_parent_id, new_name)?;
        Ok((locate(state, request.node)?, locate(state, new_parent_id)?))
    })?;
    let outcome = host::rename(
        old_parent.lend(),
        old_name.to_owned(),
        new_parent.lend(),
        new_name.to_owned(),
    )
    .await?;
    mount.with_state(|state| {
        state.namespace_changes += 1;
        let moved = node_key(&outcome.moved);
        // Renaming one link of a file over another changes nothing.
        if let Some(replaced) = &outcome.replaced
            && node_key(&replaced.object) != moved
        {
            remove_name(state, new_parent_id, new_name, replaced);
        }
        if let Some(&node) = state.node_id_by_object.get(&moved) {
            place_node(state, node, new_parent_id, new_name);
            note_name_change(state, node);
        }
        Ok(Vec::new())
    })
}

async fn link_entry(request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let old_inode = u64_at(request.body, 0)?;
    let (name, _) = split_name(request.body.get(8..).unwrap_or_default())?;
    let mount = current_mount()?;
    let find = |state: &State| {
        ensure_reachable(state, request.node, name)?;
        Ok((locate(state, old_inode)?, locate(state, request.node)?))
    };
    let link = async |(mut source, mut parent): (Location, Location)| {
        host::link(source.lend(), parent.lend(), name.to_owned()).await
    };
    // overlayfs gives the new name an identity of its own, which is then another node.
    let reservation = reserve(
        &mount,
        Slots {
            nodes: 1,
            ..Slots::default()
        },
    )
    .await?;
    let (stat, _) = on_current(&mount, find, link).await?;
    reservation.commit(|state| Ok(insert_entry(state, request.node, name, &stat)?.1))
}

async fn create_symlink(request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let (name, rest) = split_name(request.body)?;
    let target = rest.strip_suffix(&[0]).ok_or(wire::EINVAL)?;
    if target.len() > terra_limits::MAX_LINK_TARGET_BYTES {
        return Err(wire::ENAMETOOLONG);
    }
    let target = core::str::from_utf8(target).map_err(|_| wire::EILSEQ)?;
    create_entry(request.node, name, async |parent, name| {
        host::symlink(parent, name, target.to_owned()).await
    })
    .await
}

async fn open_node(
    pin: &NodePin,
    access: host::Access,
    truncate: bool,
) -> Result<host::Opened, i32> {
    let find = |state: &State| locate(state, pin.node);
    let open = async |mut at: Location| host::open(at.lend(), access, truncate).await;
    let (opened, _) = retry_pressure(&pin.mount, async || {
        on_current(&pin.mount, find, open).await
    })
    .await?;
    Ok(opened)
}

async fn open_file(request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let (access, truncate) = open_flags(u32_at(request.body, 0)?)?;
    let pin = pin_node(request.node, host::EntryType::NonDirectory)?;
    let reservation = reserve(
        &pin.mount,
        Slots {
            handles: 1,
            ..Slots::default()
        },
    )
    .await?;
    let opened = open_node(&pin, access, truncate).await?;
    let is_writable = !matches!(access, host::Access::Read);
    let handle =
        reservation.commit(|state| insert_handle(state, request.node, opened, is_writable))?;
    Ok(open_out(handle))
}

async fn open_directory(request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let pin = pin_node(request.node, host::EntryType::Directory)?;
    let reservation = reserve(
        &pin.mount,
        Slots {
            directories: 1,
            ..Slots::default()
        },
    )
    .await?;
    let opened = open_node(&pin, host::Access::Read, false).await?;
    let handle = reservation.commit(|state| insert_directory(state, request.node, opened))?;
    Ok(open_out(handle))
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
    let mount = current_mount()?;
    let (directory, changes_seen) = mount.with_state(|state| {
        let directory = state.directories.get(&handle).ok_or(wire::ENOENT)?;
        Ok((directory.clone(), state.namespace_changes))
    })?;
    let max_bytes = usize::try_from(size).map_err(|_| wire::EINVAL)?;
    let describe = |name: &str, stat: Option<&host::FileStat>| {
        mount.with_state(|state| {
            let list = |stat| list_node(state, directory.node, name, stat, changes_seen);
            Ok(stat.and_then(list).unwrap_or_else(|| nodeless_entry_out(0)))
        })
    };
    readdir(
        &mut *directory.snapshot.lock().await,
        &directory.opened,
        cookie,
        max_bytes,
        (request.opcode == wire::READDIRPLUS).then_some(&describe),
    )
    .await
}

/// Counts a lookup of a listed name, unless it needs a new node and half of the table is used: the
/// guest may never ask for the name, and then keeps its node.
fn list_node(
    state: &mut State,
    parent: u64,
    name: &str,
    stat: &host::FileStat,
    changes_seen: u64,
) -> Option<Vec<u8>> {
    let is_known = state
        .node_id_by_object
        .contains_key(&node_key(&stat.object));
    if !is_known && state.nodes.len() >= state.max_nodes / 2 {
        return None;
    }
    let node = intern_node(state, parent, name, &stat.object, changes_seen).ok()?;
    Some(entry_out(stat, node, state.entry_ttl_secs()))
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
    let count = read.await.ok_or(wire::EIO)??;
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
    write.await.ok_or(wire::EIO)??;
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

type DescribeEntry<'a> = dyn Fn(&str, Option<&host::FileStat>) -> Result<Vec<u8>, i32> + 'a;

/// Returns the encoded directory entries after `cookie`, an ordinal into the snapshot. Each follows
/// what `describe` returns for its name, if that is given.
async fn readdir(
    snapshot: &mut Option<DirectoryListing>,
    opened: &host::Opened,
    cookie: u64,
    max_bytes: usize,
    describe: Option<&DescribeEntry<'_>>,
) -> Result<Vec<u8>, i32> {
    let description_bytes = describe.map_or(0, |_| ENTRY_BYTES);
    let listed_bytes = |entry: &host::DirectoryEntry| description_bytes + dirent_size(entry);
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
            && let Some((index, entry)) = entries.next_if(|(_, entry)| listed_bytes(entry) <= room)
        {
            room -= listed_bytes(entry);
            page.push((index, entry));
        }
        if page.is_empty() {
            return Err(wire::EINVAL);
        }
        let names = page.iter().map(|(_, entry)| entry.name.clone()).collect();
        let stats = host::stats_at(opened, names).await?;
        for ((index, entry), stat) in page.into_iter().zip(stats) {
            let stat = match stat {
                Ok(stat) => Some(stat),
                // A name longer than the 255-byte `name_max` the share reports stays hidden.
                Err(wire::ENOENT | wire::ENAMETOOLONG) => continue,
                // see names_without_metadata_are_still_listed
                Err(_) => None,
            };
            if let Some(describe) = describe {
                out.append(&mut describe(&entry.name, stat.as_ref())?);
            }
            push_dirent(&mut out, entry, stat.as_ref(), index as u64 + 1);
        }
    }
    Ok(out)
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
        let mut snapshot = Some(super::super::nodes::tests::listing(
            ["skipped".to_owned(), name]
                .map(|name| host::DirectoryEntry {
                    name,
                    kind: host::FileKind::RegularFile,
                })
                .into(),
        ));
        // SAFETY: the handle is never used, and the value is forgotten so its drop never runs.
        let opened = std::mem::ManuallyDrop::new(unsafe { host::Opened::from_handle(1) });
        let result = futures::executor::block_on(readdir(&mut snapshot, &opened, 1, 8, None));
        assert_eq!(result, Err(wire::EINVAL));
        snapshot = Some(DirectoryListing::default());
        let result = futures::executor::block_on(readdir(&mut snapshot, &opened, 1, 8, None));
        assert_eq!(result, Ok(Vec::new()));
    }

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
