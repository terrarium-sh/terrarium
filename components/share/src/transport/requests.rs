use super::codec::{
    attr_out, create_flags, dirent_size, entry_out, fixed_owner, nodeless_entry_out, open_flags,
    open_out, push_dirent, split_name, statfs_out,
};
use super::nodes::{
    DirectoryListing, HandleAccess, Location, OpenHandle, OpenKind, clear_runtime,
    ensure_reachable, intern_node, locate, locate_opened, node_key, note_name_change, place_node,
    release_node, remove_name, take_id,
};
use super::{
    CACHED_ENTRY_TTL_SECS, DEVICE, MAX_PRESSURE_RETRIES, MountIdentity,
    PRESSURE_RETRY_INTERVAL_NANOS, ReplyBody, State, wire, with_device_state, with_state,
};
use crate::terra::share::host;
use std::sync::Arc;
use terra_device_transport::GuestBytes;
use wire::{
    AttrOut, CreateIn, CreateOut, EntryOut, LinkIn, MkdirIn, Opcode, OpenIn, OpenOut, Rename2In,
    RenameIn, Request, SetattrIn, TransferIn, WriteOut,
};
use zerocopy::IntoBytes;

const MAX_READDIR_ENTRIES: usize = 64;

/// A place in the node table, held for a request that changes the host before it can add its node,
/// so a full table refuses it before the host changes.
struct ReservedNode<'a> {
    mount: &'a MountIdentity,
    active: bool,
}

impl ReservedNode<'_> {
    fn commit<T>(mut self, operation: impl FnOnce(&mut State) -> Result<T, i32>) -> Result<T, i32> {
        self.active = false;
        self.mount.with_state(|state| {
            state.reserved_nodes -= 1;
            operation(state)
        })
    }
}

impl Drop for ReservedNode<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let _ = self.mount.with_state(|state| {
            state.reserved_nodes -= 1;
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

async fn reserve_node(mount: &MountIdentity) -> Result<ReservedNode<'_>, i32> {
    retry_pressure(mount, async || {
        mount.with_state(|state| {
            if !state.has_room_for_a_node() {
                return Err(wire::EMFILE);
            }
            state.reserved_nodes += 1;
            Ok(())
        })
    })
    .await?;
    Ok(ReservedNode {
        mount,
        active: true,
    })
}

/// Adds what `name` in `parent` was when `changes_seen` changes had finished.
fn insert_entry(
    state: &mut State,
    parent: u64,
    name: &str,
    stat: &host::FileStat,
    changes_seen: u64,
) -> Result<EntryOut, i32> {
    let node = intern_node(state, parent, name, &stat.object, changes_seen)?;
    Ok(entry_out(stat, node, state.entry_ttl_secs()))
}

fn insert_handle(
    state: &mut State,
    node: u64,
    opened: host::Opened,
    kind: OpenKind,
) -> Result<u64, i32> {
    state.nodes.get_mut(&node).ok_or(wire::ENOENT)?.hold();
    let id = take_id(&mut state.next_handle);
    let handle = OpenHandle {
        opened: Arc::new(opened),
        kind,
    };
    state.handles.insert((node, id), handle);
    Ok(id)
}

/// Answers a request. `guest_data` is what a WRITE sends, or where a READ's reply data goes.
pub(super) async fn execute(
    request: &Request<'_>,
    guest_data: GuestBytes<'_>,
) -> Result<ReplyBody, i32> {
    use host::EntryType::{Directory, NonDirectory};
    let node = request.node;
    let body = match request.opcode.ok_or(wire::ENOSYS)? {
        Opcode::Read => return read_file(request, guest_data).await,
        Opcode::Write => write_file(request, guest_data).await?.as_bytes().into(),
        Opcode::Fsync => sync(request, NonDirectory).await?,
        Opcode::Fsyncdir => sync(request, Directory).await?,
        Opcode::Init => with_device_state(|state| {
            let reply = wire::init(request.body)?;
            clear_runtime(state);
            state.mount = Some(MountIdentity::default());
            Ok(reply)
        })?,
        Opcode::Destroy => with_device_state(|state| {
            if node != 0 || !request.body.is_empty() || request.payload_len != 0 {
                return Err(wire::EINVAL);
            }
            clear_runtime(state);
            Ok(Vec::new())
        })?,
        Opcode::Release => with_state(|state| release(state, request, NonDirectory))?,
        Opcode::Releasedir => with_state(|state| release(state, request, Directory))?,
        Opcode::Getlk
        | Opcode::Setlk
        | Opcode::Setlkw
        | Opcode::Fallocate
        | Opcode::Lseek
        | Opcode::Syncfs => return Err(wire::EOPNOTSUPP),
        // `answer` takes these, as they get no reply.
        Opcode::Forget | Opcode::BatchForget => return Err(wire::EINVAL),
        Opcode::Getattr => {
            let stat = at_node(node, HandleAccess::Any, host::stat).await?;
            attr_out(&stat).as_bytes().into()
        }
        Opcode::Lookup => lookup_entry(request).await?.as_bytes().into(),
        Opcode::Readlink => at_node(node, HandleAccess::Any, host::readlink)
            .await?
            .into_bytes(),
        Opcode::Statfs => {
            let stat = at_node(node, HandleAccess::Any, host::statfs).await?;
            statfs_out(&stat).as_bytes().into()
        }
        Opcode::Readdir | Opcode::Readdirplus => read_directory(request).await?,
        Opcode::Setattr => set_attributes(request).await?.as_bytes().into(),
        Opcode::Mkdir => create_directory(request).await?.as_bytes().into(),
        Opcode::Create => create_file(request).await?.as_bytes().into(),
        Opcode::Unlink => remove_entry(request, NonDirectory).await?,
        Opcode::Rmdir => remove_entry(request, Directory).await?,
        Opcode::Rename => {
            let (RenameIn { new_parent }, names) = wire::take(request.body)?;
            rename_entry(node, new_parent, 0, names).await?
        }
        Opcode::Rename2 => {
            let (rename, names) = wire::take::<Rename2In>(request.body)?;
            rename_entry(node, rename.new_parent, rename.flags, names).await?
        }
        Opcode::Link => link_entry(request).await?.as_bytes().into(),
        Opcode::Symlink => create_symlink(request).await?.as_bytes().into(),
        Opcode::Open => open_file(request).await?.as_bytes().into(),
        Opcode::Opendir => open_directory(request).await?.as_bytes().into(),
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
    let (found, changes_seen) =
        mount.with_state(|state| Ok((find(state)?, state.namespace_changes)))?;
    let first = attempt(found).await;
    if !matches!(first, Err(wire::ESTALE)) {
        return Ok((first?, changes_seen));
    }
    let _renames = mount.0.lock().await;
    let (found, changes_seen) = mount.with_state(|state| {
        if changes_seen == state.namespace_changes {
            return Err(wire::ESTALE);
        }
        Ok((find(state)?, state.namespace_changes))
    })?;
    Ok((attempt(found).await?, changes_seen))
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

async fn at_node<T>(
    node: u64,
    access: HandleAccess,
    operation: impl AsyncFn(host::Location<'_>) -> Result<T, i32>,
) -> Result<T, i32> {
    let find = |state: &State| locate_opened(state, node, access);
    let call = async |mut at: Location| operation(at.lend()).await;
    on_current(&current_mount()?, find, call)
        .await
        .map(|(result, _)| result)
}

async fn create_entry(
    parent: u64,
    name: &str,
    operation: impl AsyncFn(host::Location<'_>, String) -> Result<host::FileStat, i32>,
) -> Result<EntryOut, i32> {
    let mount = current_mount()?;
    mount.with_state(|state| ensure_reachable(state, parent, name))?;
    let reservation = reserve_node(&mount).await?;
    let (stat, changes_seen) = in_directory(&mount, parent, name, operation).await?;
    reservation.commit(|state| insert_entry(state, parent, name, &stat, changes_seen))
}

async fn lookup_entry(request: &Request<'_>) -> Result<EntryOut, i32> {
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
        mount.with_state(|state| insert_entry(state, request.node, name, &stat, changes_seen))
    })
    .await
}

async fn set_attributes(request: &Request<'_>) -> Result<AttrOut, i32> {
    let (wanted, _) = wire::take::<SetattrIn>(request.body)?;
    let is_set = |flag| wanted.valid & flag != 0;
    if !fixed_owner(
        is_set(wire::FATTR_UID).then_some(wanted.uid),
        is_set(wire::FATTR_GID).then_some(wanted.gid),
    ) {
        return Err(wire::EOPNOTSUPP);
    }
    let changes = host::AttributeChanges {
        mode: is_set(wire::FATTR_MODE).then_some(wanted.mode),
        size: is_set(wire::FATTR_SIZE).then_some(wanted.size),
        accessed: is_set(wire::FATTR_ATIME).then_some(host::Instant {
            seconds: wanted.accessed_secs,
            nanoseconds: wanted.accessed_nanos,
        }),
        modified: is_set(wire::FATTR_MTIME).then_some(host::Instant {
            seconds: wanted.modified_secs,
            nanoseconds: wanted.modified_nanos,
        }),
    };
    let access = if changes.size.is_some() {
        HandleAccess::Writable
    } else {
        HandleAccess::Any
    };
    let stat = at_node(request.node, access, async |at| {
        host::set_attributes(at, changes).await
    })
    .await?;
    Ok(attr_out(&stat))
}

async fn create_directory(request: &Request<'_>) -> Result<EntryOut, i32> {
    let (MkdirIn { mode, .. }, name) = wire::take(request.body)?;
    let (name, _) = split_name(name)?;
    create_entry(request.node, name, async |parent, name| {
        host::mkdir(parent, name, mode).await
    })
    .await
}

async fn create_file(request: &Request<'_>) -> Result<CreateOut, i32> {
    let (CreateIn { flags, mode, .. }, name) = wire::take(request.body)?;
    let (name, _) = split_name(name)?;
    let (access, disposition, truncate) = create_flags(flags)?;
    let mount = current_mount()?;
    mount.with_state(|state| ensure_reachable(state, request.node, name))?;
    let reservation = reserve_node(&mount).await?;
    let create = async |parent: host::Location<'_>, name| {
        host::create(parent, name, access, disposition, truncate, mode).await
    };
    let ((stat, opened), changes_seen) = retry_pressure(&mount, async || {
        in_directory(&mount, request.node, name, create).await
    })
    .await?;
    let is_writable = !matches!(access, host::Access::Read);
    reservation.commit(|state| {
        let entry = insert_entry(state, request.node, name, &stat, changes_seen)?;
        let handle = insert_handle(state, entry.node, opened, OpenKind::File { is_writable })?;
        let open = open_out(handle);
        Ok(CreateOut { entry, open })
    })
}

async fn remove_entry(request: &Request<'_>, entry_type: host::EntryType) -> Result<Vec<u8>, i32> {
    let (name, _) = split_name(request.body)?;
    let mount = current_mount()?;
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

async fn rename_entry(
    old_parent_id: u64,
    new_parent_id: u64,
    flags: u32,
    names: &[u8],
) -> Result<Vec<u8>, i32> {
    let (old_name, rest) = split_name(names)?;
    let (new_name, _) = split_name(rest)?;
    if flags != 0 {
        return Err(
            if flags & !(wire::RENAME_NOREPLACE | wire::RENAME_EXCHANGE) == 0 {
                wire::EOPNOTSUPP
            } else {
                wire::ENOSYS
            },
        );
    }
    let mount = current_mount()?;
    let _renames = mount.0.lock().await;
    let (mut old_parent, mut new_parent) = mount.with_state(|state| {
        ensure_reachable(state, new_parent_id, new_name)?;
        Ok((locate(state, old_parent_id)?, locate(state, new_parent_id)?))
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

async fn link_entry(request: &Request<'_>) -> Result<EntryOut, i32> {
    let (LinkIn { node: linked }, name) = wire::take(request.body)?;
    let (name, _) = split_name(name)?;
    let mount = current_mount()?;
    let find = |state: &State| {
        ensure_reachable(state, request.node, name)?;
        Ok((locate(state, linked)?, locate(state, request.node)?))
    };
    let link = async |(mut source, mut parent): (Location, Location)| {
        host::link(source.lend(), parent.lend(), name.to_owned()).await
    };
    // overlayfs gives the new name an identity of its own, which is then another node.
    let reservation = reserve_node(&mount).await?;
    let (stat, changes_seen) = on_current(&mount, find, link).await?;
    reservation.commit(|state| insert_entry(state, request.node, name, &stat, changes_seen))
}

async fn create_symlink(request: &Request<'_>) -> Result<EntryOut, i32> {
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

/// Opens the node on the host. `entry_type` is what the request takes it for, as the host opens a
/// file and a directory alike.
async fn open_node(
    mount: &MountIdentity,
    node: u64,
    entry_type: host::EntryType,
    access: host::Access,
    truncate: bool,
) -> Result<host::Opened, i32> {
    let find = |state: &State| {
        let at = locate(state, node)?;
        let is_directory = at.object.kind == host::FileKind::Directory;
        match entry_type {
            host::EntryType::NonDirectory if is_directory => Err(wire::EISDIR),
            host::EntryType::Directory if !is_directory => Err(wire::ENOTDIR),
            host::EntryType::NonDirectory | host::EntryType::Directory => Ok(at),
        }
    };
    let open = async |mut at: Location| host::open(at.lend(), access, truncate).await;
    let (opened, _) = retry_pressure(mount, async || on_current(mount, find, open).await).await?;
    Ok(opened)
}

async fn open_file(request: &Request<'_>) -> Result<OpenOut, i32> {
    let (open, _) = wire::take::<OpenIn>(request.body)?;
    let (access, truncate) = open_flags(open.flags)?;
    let mount = current_mount()?;
    let entry_type = host::EntryType::NonDirectory;
    let opened = open_node(&mount, request.node, entry_type, access, truncate).await?;
    let is_writable = !matches!(access, host::Access::Read);
    let handle = mount.with_state(|state| {
        insert_handle(state, request.node, opened, OpenKind::File { is_writable })
    })?;
    Ok(open_out(handle))
}

async fn open_directory(request: &Request<'_>) -> Result<OpenOut, i32> {
    let mount = current_mount()?;
    let (entry_type, access) = (host::EntryType::Directory, host::Access::Read);
    let opened = open_node(&mount, request.node, entry_type, access, false).await?;
    let handle = mount.with_state(|state| {
        insert_handle(
            state,
            request.node,
            opened,
            OpenKind::Directory(Arc::default()),
        )
    })?;
    Ok(open_out(handle))
}

fn release(
    state: &mut State,
    request: &Request<'_>,
    entry_type: host::EntryType,
) -> Result<Vec<u8>, i32> {
    let (id, _) = wire::take::<u64>(request.body)?;
    if let std::collections::btree_map::Entry::Occupied(entry) =
        state.handles.entry((request.node, id))
        && entry.get().kind.matches_entry_type(entry_type)
    {
        entry.remove();
        release_node(state, request.node);
    }
    Ok(Vec::new())
}

/// Returns the directory entries after the request's offset, an ordinal into the listing. For a
/// READDIRPLUS, each follows what a LOOKUP of its name would return.
async fn read_directory(request: &Request<'_>) -> Result<Vec<u8>, i32> {
    let (read, _) = wire::take::<TransferIn>(request.body)?;
    let parent = request.node;
    let is_plus = request.opcode == Some(Opcode::Readdirplus);
    let mount = current_mount()?;
    let (opened, cached, changes_seen) = mount.with_state(|state| {
        let directory = find_handle(state, request)?;
        let OpenKind::Directory(cached) = &directory.kind else {
            return Err(wire::ENOTDIR);
        };
        let opened = Arc::clone(&directory.opened);
        Ok((opened, Arc::clone(cached), state.namespace_changes))
    })?;
    let mut cached = cached.lock().await;
    let listing = match cached.take().filter(|_| read.offset != 0) {
        Some(listing) => cached.insert(listing),
        None => cached.insert(DirectoryListing::read(&opened).await?),
    };
    let skipped = usize::try_from(read.offset).map_err(|_| wire::EINVAL)?;
    let mut rest = listing.entries.get(skipped..).unwrap_or_default();
    let mut next_offset = read.offset;
    let mut out = Vec::new();
    // A page of hidden names must not look like the end of the directory.
    while out.is_empty() && !rest.is_empty() {
        let (page, after) = rest.split_at(count_fitting_entries(rest, read.size, is_plus)?);
        rest = after;
        let names = page.iter().map(|entry| entry.name.clone()).collect();
        let stats = host::stats_at(&opened, names).await?;
        mount.with_state(|state| {
            for (entry, stat) in page.iter().zip(stats) {
                next_offset += 1;
                let stat = match stat {
                    Ok(stat) => Some(stat),
                    // A name longer than the 255-byte `name_max` the share reports stays hidden.
                    Err(wire::ENOENT | wire::ENAMETOOLONG) => continue,
                    // see names_without_metadata_are_still_listed
                    Err(_) => None,
                };
                if is_plus {
                    let looked_up = stat
                        .as_ref()
                        .and_then(|stat| list_node(state, parent, &entry.name, stat, changes_seen))
                        .unwrap_or_else(|| nodeless_entry_out(0));
                    out.extend_from_slice(looked_up.as_bytes());
                }
                push_dirent(&mut out, entry, stat.as_ref(), next_offset);
            }
            Ok(())
        })?;
    }
    Ok(out)
}

/// Counts the entries of the next page. A buffer too small for one entry is an error, as an empty
/// reply means the end of the directory.
fn count_fitting_entries(
    entries: &[host::DirectoryEntry],
    max_bytes: u32,
    is_plus: bool,
) -> Result<usize, i32> {
    let lookup_bytes = if is_plus { size_of::<EntryOut>() } else { 0 };
    let mut room = max_bytes as usize;
    let mut count = 0;
    for entry in entries.iter().take(MAX_READDIR_ENTRIES) {
        let Some(left) = room.checked_sub(lookup_bytes + dirent_size(&entry.name)) else {
            break;
        };
        room = left;
        count += 1;
    }
    if count == 0 {
        return Err(wire::EINVAL);
    }
    Ok(count)
}

/// Counts a lookup of a listed name, unless it needs a new node and half of the table is used: the
/// guest may never ask for the name, and then keeps its node.
fn list_node(
    state: &mut State,
    parent: u64,
    name: &str,
    stat: &host::FileStat,
    changes_seen: u64,
) -> Option<EntryOut> {
    let is_known = state
        .node_id_by_object
        .contains_key(&node_key(&stat.object));
    if !is_known && state.nodes.len() >= state.max_nodes / 2 {
        return None;
    }
    let node = intern_node(state, parent, name, &stat.object, changes_seen).ok()?;
    Some(entry_out(stat, node, state.entry_ttl_secs()))
}

/// Finds what the request is on. Every request on an open file or directory starts with its handle.
fn find_handle<'a>(state: &'a State, request: &Request<'_>) -> Result<&'a OpenHandle, i32> {
    let (id, _) = wire::take::<u64>(request.body)?;
    state.handles.get(&(request.node, id)).ok_or(wire::EBADF)
}

fn opened_handle(
    state: &State,
    request: &Request<'_>,
    entry_type: host::EntryType,
) -> Result<Arc<host::Opened>, i32> {
    let handle = find_handle(state, request)?;
    if handle.kind.matches_entry_type(entry_type) {
        return Ok(Arc::clone(&handle.opened));
    }
    Err(match entry_type {
        host::EntryType::Directory => wire::ENOTDIR,
        host::EntryType::NonDirectory => wire::EISDIR,
    })
}

async fn sync(request: &Request<'_>, entry_type: host::EntryType) -> Result<Vec<u8>, i32> {
    let opened = with_state(|state| opened_handle(state, request, entry_type))?;
    host::sync(&opened).await?;
    Ok(Vec::new())
}

async fn read_file(request: &Request<'_>, guest_data: GuestBytes<'_>) -> Result<ReplyBody, i32> {
    let opened = with_state(|state| opened_handle(state, request, host::EntryType::NonDirectory))?;
    let TransferIn { offset, size, .. } = transfer(request)?;
    let targets = guest_data.split_at(size.into()).0.ranges();
    let read = DEVICE.copy(host::read_into_guest(&opened, offset, targets));
    let count = read.await.ok_or(wire::EIO)??;
    Ok(ReplyBody::InGuest(
        u32::try_from(count).map_err(|_| wire::EIO)?,
    ))
}

async fn write_file(request: &Request<'_>, guest_data: GuestBytes<'_>) -> Result<WriteOut, i32> {
    let opened = with_state(|state| {
        let file = find_handle(state, request)?;
        file.kind
            .is_writable()
            .then(|| file.opened.clone())
            .ok_or(wire::EBADF)
    })?;
    let TransferIn { offset, size, .. } = write_transfer(request)?;
    let sources = guest_data.split_at(size.into()).0.ranges();
    let write = DEVICE.copy(host::write_from_guest(&opened, offset, sources));
    write.await.ok_or(wire::EIO)??;
    Ok(WriteOut {
        size,
        ..WriteOut::default()
    })
}

/// What a READ or WRITE moves, which must not exceed [`wire::MAX_TRANSFER`].
fn transfer(request: &Request<'_>) -> Result<TransferIn, i32> {
    let (transfer, _) = wire::take::<TransferIn>(request.body)?;
    if transfer.size > wire::MAX_TRANSFER {
        return Err(wire::EINVAL);
    }
    Ok(transfer)
}

/// What a WRITE moves, which must match the bytes the request carries after its [`TransferIn`].
fn write_transfer(request: &Request<'_>) -> Result<TransferIn, i32> {
    let transfer = transfer(request)?;
    if request.body.len() != wire::WRITE_IN
        || usize::try_from(transfer.size) != Ok(request.payload_len)
    {
        return Err(wire::EINVAL);
    }
    Ok(transfer)
}

#[cfg(kani)]
mod proofs;

#[cfg(test)]
mod tests {
    use super::super::nodes::ROOT;
    use super::*;
    use std::mem::ManuallyDrop;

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

    fn mounted() -> State {
        let mut state = State::new(8);
        state.set_root(object(1, host::FileKind::Directory));
        state
    }

    fn intern(state: &mut State, name: &str, id: u64) -> u64 {
        let object = object(id, host::FileKind::RegularFile);
        intern_node(state, ROOT, name, &object, 0).unwrap()
    }

    #[test]
    fn a_mutation_reply_preserves_a_rename_that_finished_during_the_host_call() {
        let mut state = mounted();
        let node = intern(&mut state, "old", 2);
        state.namespace_changes = 1;
        place_node(&mut state, node, ROOT, "renamed");
        note_name_change(&mut state, node);
        let stat = host::FileStat {
            object: object(2, host::FileKind::RegularFile),
            mode: None,
            link_count: 2,
            size: 0,
            accessed: None,
            modified: None,
            changed: None,
        };
        let entry = insert_entry(&mut state, ROOT, "old", &stat, 0).unwrap();
        assert_eq!(entry.node, node);
        assert_eq!(locate(&state, node).unwrap().lend().path, "renamed");
    }

    #[allow(unsafe_code)]
    fn insert_test_handle(
        state: &mut State,
        node: u64,
        kind: OpenKind,
    ) -> (u64, ManuallyDrop<Arc<host::Opened>>) {
        // SAFETY: the dummy handle is only cloned and the last reference is never dropped.
        let opened = unsafe { host::Opened::from_handle(1) };
        let id = insert_handle(state, node, opened, kind).unwrap();
        (
            id,
            ManuallyDrop::new(Arc::clone(&state.handles[&(node, id)].opened)),
        )
    }

    #[test]
    fn handle_selection_and_release_stay_on_the_requested_node() {
        let mut state = mounted();
        let unrelated = intern(&mut state, "unrelated", 2);
        let node = intern(&mut state, "file", 3);
        let (_unrelated, _keep) =
            insert_test_handle(&mut state, unrelated, OpenKind::File { is_writable: true });
        let (_reader_id, reader) =
            insert_test_handle(&mut state, node, OpenKind::File { is_writable: false });
        let (writer_id, writer) =
            insert_test_handle(&mut state, node, OpenKind::File { is_writable: true });

        for (access, expected) in [
            (HandleAccess::Any, &reader),
            (HandleAccess::Writable, &writer),
        ] {
            let mut location = locate_opened(&state, node, access).unwrap();
            assert!(std::ptr::eq(
                location.lend().base.unwrap(),
                expected.as_ref()
            ));
        }

        let wrong_node = Request {
            opcode: Some(Opcode::Release),
            unique: 1,
            node: unrelated,
            body: &writer_id.to_le_bytes(),
            payload_len: 0,
        };
        assert!(matches!(find_handle(&state, &wrong_node), Err(wire::EBADF)));
        release(&mut state, &wrong_node, host::EntryType::NonDirectory).unwrap();
        let correct = Request { node, ..wrong_node };
        assert!(find_handle(&state, &correct).is_ok());
        release(&mut state, &correct, host::EntryType::NonDirectory).unwrap();
        assert!(matches!(find_handle(&state, &correct), Err(wire::EBADF)));
        let mut location = locate_opened(&state, node, HandleAccess::Writable).unwrap();
        let location = location.lend();
        assert!(location.base.is_none());
        assert_eq!(location.path, "file");
    }

    #[test]
    fn a_page_holds_what_fits_and_refuses_room_for_none() {
        let entry = |name: &str| host::DirectoryEntry {
            name: name.to_owned(),
            kind: host::FileKind::RegularFile,
        };
        let entries = ["a", "bb"].map(entry);
        for (is_plus, one) in [(false, 32), (true, 160)] {
            let count = |max_bytes| count_fitting_entries(&entries, max_bytes, is_plus);
            assert_eq!(count(one - 1), Err(wire::EINVAL));
            assert_eq!(count(one), Ok(1));
            assert_eq!(count(2 * one - 1), Ok(1));
            assert_eq!(count(2 * one), Ok(2));
        }
        let many = vec![entry("a"); MAX_READDIR_ENTRIES + 1];
        assert_eq!(
            count_fitting_entries(&many, u32::MAX, false),
            Ok(MAX_READDIR_ENTRIES)
        );
    }

    /// Releasing a directory returns its listing budget even while a sync holds the open handle.
    #[allow(unsafe_code)]
    #[test]
    fn directory_sync_only_keeps_the_open_handle() {
        let mut state = State::new(1);
        // SAFETY: the dummy handle is only cloned and the last reference is never dropped.
        let opened = std::mem::ManuallyDrop::new(Arc::new(unsafe { host::Opened::from_handle(1) }));
        let listing = Arc::new(futures::lock::Mutex::new(Some(DirectoryListing::default())));
        let cached = Arc::downgrade(&listing);
        let handle = 2_u64;
        let directory = OpenHandle {
            opened: Arc::clone(&opened),
            kind: OpenKind::Directory(listing),
        };
        state.handles.insert((ROOT, handle), directory);
        let request = Request {
            opcode: Some(Opcode::Fsyncdir),
            unique: 1,
            node: ROOT,
            body: &handle.to_le_bytes(),
            payload_len: 0,
        };
        let sync = opened_handle(&state, &request, host::EntryType::Directory).unwrap();
        assert!(matches!(
            opened_handle(&state, &request, host::EntryType::NonDirectory),
            Err(wire::EISDIR)
        ));
        release(
            &mut state,
            &Request {
                opcode: Some(Opcode::Releasedir),
                ..request
            },
            host::EntryType::Directory,
        )
        .unwrap();
        assert!(cached.upgrade().is_none());
        assert!(state.handles.is_empty());
        assert!(Arc::ptr_eq(&sync, &opened));
    }
}
