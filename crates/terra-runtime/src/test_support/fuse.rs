//! FUSE requests and replies as the share device suites encode and decode them. A reply shorter
//! than its field is the device's failure, so the readers panic on it.

#![allow(clippy::expect_used, clippy::missing_panics_doc)]

use std::time::Duration;

use wasmtime::Engine;
use wasmtime::component::Component;

use super::{read_memory, virtio, write_memory};
use crate::box_runtime::{BoxHost, BoxRuntime, BoxRuntimeHandle};
use crate::component::MmioDevice;
use crate::component::context::DeviceContext;
use crate::component::share::{
    OpenFiles, ShareGrant, ShareHost, ShareLinker, register_device_with_linker,
};
use crate::memory::GuestRam;

/// The node every share starts with.
pub const ROOT: u64 = 1;
/// What LOOKUP replies after its header, and READDIRPLUS in front of each name.
pub const ENTRY_BYTES: usize = 128;

pub const LOOKUP: u32 = 1;
pub const FORGET: u32 = 2;
pub const GETATTR: u32 = 3;
pub const SETATTR: u32 = 4;
pub const READLINK: u32 = 5;
pub const SYMLINK: u32 = 6;
pub const MKDIR: u32 = 9;
pub const UNLINK: u32 = 10;
pub const RMDIR: u32 = 11;
pub const RENAME: u32 = 12;
pub const LINK: u32 = 13;
pub const OPEN: u32 = 14;
pub const READ: u32 = 15;
pub const WRITE: u32 = 16;
pub const STATFS: u32 = 17;
pub const RELEASE: u32 = 18;
pub const FSYNC: u32 = 20;
pub const SETXATTR: u32 = 21;
pub const FLUSH: u32 = 25;
pub const INIT: u32 = 26;
pub const OPENDIR: u32 = 27;
pub const READDIR: u32 = 28;
pub const RELEASEDIR: u32 = 29;
pub const CREATE: u32 = 35;
pub const DESTROY: u32 = 38;
pub const BATCH_FORGET: u32 = 42;
pub const READDIRPLUS: u32 = 44;
pub const RENAME2: u32 = 45;

/// Replies carry an errno negated, so these are the values a reply holds.
pub const EPERM: i32 = -1;
pub const ENOENT: i32 = -2;
pub const EBADF: i32 = -9;
pub const ENODEV: i32 = -19;
pub const ENOTDIR: i32 = -20;
pub const EISDIR: i32 = -21;
pub const EINVAL: i32 = -22;
pub const ENFILE: i32 = -23;
pub const EMFILE: i32 = -24;
pub const EROFS: i32 = -30;
pub const ENAMETOOLONG: i32 = -36;
pub const ENOSYS: i32 = -38;
pub const EOPNOTSUPP: i32 = -95;
pub const ESTALE: i32 = -116;

pub const O_RDONLY: u32 = 0;
pub const O_WRONLY: u32 = 1;
pub const O_RDWR: u32 = 2;
pub const O_TRUNC: u32 = 0o1000;

/// A whole request: the 40-byte FUSE header followed by `body`.
#[must_use]
pub fn request(opcode: u32, unique: u64, node: u64, body: &[u8]) -> Vec<u8> {
    let length = u32::try_from(40 + body.len()).expect("request length");
    let mut request = vec![0; 40];
    request[..4].copy_from_slice(&length.to_le_bytes());
    request[4..8].copy_from_slice(&opcode.to_le_bytes());
    request[8..16].copy_from_slice(&unique.to_le_bytes());
    request[16..24].copy_from_slice(&node.to_le_bytes());
    request.extend_from_slice(body);
    request
}

/// INIT for protocol 7.40 without optional features.
#[must_use]
pub fn init_body() -> Vec<u8> {
    let mut body = vec![0; 16];
    body[..4].copy_from_slice(&7_u32.to_le_bytes());
    body[4..8].copy_from_slice(&40_u32.to_le_bytes());
    body
}

/// `BATCH_FORGET` carries a count and padding, then each node and its lookup count.
#[must_use]
pub fn batch_forget_body(items: &[(u64, u64)]) -> Vec<u8> {
    let mut body = vec![0; 8];
    let count = u32::try_from(items.len()).expect("batch count");
    body[..4].copy_from_slice(&count.to_le_bytes());
    for (node, lookups) in items {
        body.extend_from_slice(&node.to_le_bytes());
        body.extend_from_slice(&lookups.to_le_bytes());
    }
    body
}

/// One NUL-terminated name, as LOOKUP, UNLINK and RMDIR carry it.
#[must_use]
pub fn name_body(name: &str) -> Vec<u8> {
    let mut body = name.as_bytes().to_vec();
    body.push(0);
    body
}

#[must_use]
pub fn open_body(flags: u32) -> Vec<u8> {
    let mut body = vec![0; 8];
    body[..4].copy_from_slice(&flags.to_le_bytes());
    body
}

/// READ and READDIR (`size` bytes at `offset`, which READDIR takes as a cookie) and the head of WRITE.
#[must_use]
pub fn io_body(handle: u64, offset: u64, size: u32) -> Vec<u8> {
    let mut body = vec![0; 40];
    body[..8].copy_from_slice(&handle.to_le_bytes());
    body[8..16].copy_from_slice(&offset.to_le_bytes());
    body[16..20].copy_from_slice(&size.to_le_bytes());
    body
}

#[must_use]
pub fn write_body(handle: u64, offset: u64, data: &[u8]) -> Vec<u8> {
    let mut body = io_body(
        handle,
        offset,
        u32::try_from(data.len()).expect("write size"),
    );
    body.extend_from_slice(data);
    body
}

/// CREATE of `name` for reading and writing with mode 0o600.
#[must_use]
pub fn create_body(name: &str) -> Vec<u8> {
    let mut body = vec![0; 16];
    body[..4].copy_from_slice(&O_RDWR.to_le_bytes());
    body[4..8].copy_from_slice(&0o600_u32.to_le_bytes());
    body.extend_from_slice(&name_body(name));
    body
}

#[must_use]
pub fn mkdir_body(name: &str) -> Vec<u8> {
    let mut body = vec![0; 8];
    body[..4].copy_from_slice(&0o755_u32.to_le_bytes());
    body.extend_from_slice(&name_body(name));
    body
}

fn two_names_body(first: &str, second: &str) -> Vec<u8> {
    let mut body = name_body(first);
    body.extend_from_slice(&name_body(second));
    body
}

#[must_use]
pub fn symlink_body(name: &str, target: &str) -> Vec<u8> {
    two_names_body(name, target)
}

/// RENAME of `old` to `new`, both in the root.
#[must_use]
pub fn rename_body(old: &str, new: &str) -> Vec<u8> {
    let mut body = ROOT.to_le_bytes().to_vec();
    body.extend_from_slice(&two_names_body(old, new));
    body
}

#[must_use]
pub fn link_body(node: u64, name: &str) -> Vec<u8> {
    let mut body = node.to_le_bytes().to_vec();
    body.extend_from_slice(&name_body(name));
    body
}

/// SETATTR of the mode and the size, whichever are given.
#[must_use]
pub fn setattr_body(mode: Option<u32>, size: Option<u64>) -> Vec<u8> {
    let mut body = vec![0; 84];
    let valid = u32::from(mode.is_some()) | (u32::from(size.is_some()) << 3);
    body[..4].copy_from_slice(&valid.to_le_bytes());
    body[16..24].copy_from_slice(&size.unwrap_or(0).to_le_bytes());
    body[68..72].copy_from_slice(&mode.unwrap_or(0).to_le_bytes());
    body
}

#[must_use]
pub fn release_body(handle: u64) -> Vec<u8> {
    let mut body = vec![0; 24];
    body[..8].copy_from_slice(&handle.to_le_bytes());
    body
}

#[must_use]
pub fn fsync_body(handle: u64) -> Vec<u8> {
    let mut body = vec![0; 16];
    body[..8].copy_from_slice(&handle.to_le_bytes());
    body
}

/// The errno a reply carries, negated; 0 for success.
#[must_use]
pub fn reply_error(reply: &[u8]) -> i32 {
    i32::from_le_bytes(reply[4..8].try_into().expect("reply error"))
}

#[must_use]
pub fn reply_u32(reply: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(reply[offset..offset + 4].try_into().expect("reply field"))
}

#[must_use]
pub fn reply_u64(reply: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(reply[offset..offset + 8].try_into().expect("reply field"))
}

/// The `(cookie, name)` of every entry in a READDIR reply, or `None` when an entry is cut short,
/// misaligned or not UTF-8.
#[must_use]
pub fn dirents(reply: &[u8]) -> Option<Vec<(u64, String)>> {
    let entries = described_dirents(reply, 0)?;
    Some(entries.into_iter().map(|(_, entry)| entry).collect())
}

/// What a READDIRPLUS reply tells about one name.
#[derive(Debug, PartialEq)]
pub struct ListedEntry {
    pub name: String,
    /// What LOOKUP replies for the name after its header.
    pub entry: Vec<u8>,
}

impl ListedEntry {
    /// The node the listing counted a lookup of, or 0 if the guest must look the name up.
    #[must_use]
    pub fn node(&self) -> u64 {
        reply_u64(&self.entry, 0)
    }
}

/// The entries of a READDIRPLUS reply, or `None` when one is malformed.
#[must_use]
pub fn listed_entries(reply: &[u8]) -> Option<Vec<ListedEntry>> {
    let listed = |(entry, (_, name))| ListedEntry { name, entry };
    let entries = described_dirents(reply, ENTRY_BYTES)?;
    Some(entries.into_iter().map(listed).collect())
}

/// Every directory entry in a reply, with the `description_bytes` in front of it.
#[allow(clippy::type_complexity)]
fn described_dirents(
    reply: &[u8],
    description_bytes: usize,
) -> Option<Vec<(Vec<u8>, (u64, String))>> {
    let mut entries = Vec::new();
    let mut offset = 16;
    while offset < reply.len() {
        let description = reply.get(offset..offset.checked_add(description_bytes)?)?;
        offset = offset.checked_add(description_bytes)?;
        let cookie = u64::from_le_bytes(
            reply
                .get(offset.checked_add(8)?..offset.checked_add(16)?)?
                .try_into()
                .ok()?,
        );
        let length = reply
            .get(offset.checked_add(16)?..offset.checked_add(20)?)?
            .try_into()
            .ok()?;
        let length = usize::try_from(u32::from_le_bytes(length)).ok()?;
        let name_start = offset.checked_add(24)?;
        let name_end = name_start.checked_add(length)?;
        let name = reply.get(name_start..name_end)?;
        let name = std::str::from_utf8(name).ok()?.to_owned();
        entries.push((description.to_vec(), (cookie, name)));
        offset = offset.checked_add(24_usize.checked_add(length)?.checked_next_multiple_of(8)?)?;
    }
    (offset == reply.len()).then_some(entries)
}

pub const REQUEST_QUEUE: u32 = 1;
pub const DESCRIPTORS: u64 = 0x1000;
pub const AVAILABLE: u64 = 0x2000;
pub const USED: u64 = 0x3000;
const REPLY_WAIT: Duration = Duration::from_secs(5);
/// The slot of requests whose reply is awaited at once. Tests keep others pending beside it.
const REQUEST_SLOT: u16 = 1;

const FORGET_QUEUE: u32 = 0;
const FORGET_RING: virtio::QueueLayout = virtio::QueueLayout {
    size: 2,
    descriptors: 0x3500,
    available: 0x3600,
    used: 0x3700,
};
const FORGET_BUFFER_BYTES: u64 = 4096;

/// Guest-physical layout for one split request queue and its per-slot buffers.
#[derive(Clone, Copy)]
pub struct ShareLayout {
    pub queue_size: u16,
    pub ram_bytes: u64,
    pub output_base: u64,
    pub output_stride: u64,
    pub input_base: u64,
    pub input_stride: u64,
    pub reply_capacity: u32,
}

impl ShareLayout {
    pub const STANDARD: Self = Self {
        queue_size: 8,
        ram_bytes: 2 * 1024 * 1024,
        output_base: 0x1_0000,
        output_stride: 0x1000,
        input_base: 0x2_0000,
        input_stride: 0x5_0000,
        reply_capacity: 4096,
    };

    pub const RING_128: Self = Self {
        queue_size: 128,
        ram_bytes: 1024 * 1024,
        output_base: 0x4_4000,
        output_stride: 0x400,
        input_base: 0x4000,
        input_stride: 0x1000,
        reply_capacity: 1024,
    };

    #[must_use]
    pub fn input(self, slot: u16) -> u64 {
        self.input_base + self.input_stride * u64::from(slot)
    }

    #[must_use]
    pub fn output(self, slot: u16) -> u64 {
        self.output_base + self.output_stride * u64::from(slot)
    }
}

#[derive(Clone, Copy)]
pub struct PendingRequest {
    pub output: u64,
    pub unique: u64,
    pub head: u16,
    used_start: u16,
    ring: virtio::QueueLayout,
    reply_capacity: u32,
}

impl PendingRequest {
    pub fn try_read_reply(self, ram: &GuestRam) -> wasmtime::Result<Option<Vec<u8>>> {
        let used = read_u16(ram, self.ring.used + 2)?;
        for offset in 0..used.wrapping_sub(self.used_start) {
            let index = self.used_start.wrapping_add(offset);
            let at = self.ring.used + 4 + u64::from(index % self.ring.size) * 8;
            let entry = read_memory(ram, at, 8)?;
            if entry[..4] != u32::from(self.head).to_le_bytes() {
                continue;
            }
            let length = reply_u32(&entry, 4);
            if length == 0 {
                return Ok(Some(Vec::new()));
            }
            wasmtime::ensure!(
                (16..=self.reply_capacity).contains(&length),
                "invalid completed FUSE reply length: {length}"
            );
            let reply = read_memory(ram, self.output, usize::try_from(length)?)?;
            wasmtime::ensure!(
                reply_u32(&reply, 0) == length && reply_u64(&reply, 8) == self.unique,
                "filesystem reply mismatch"
            );
            return Ok(Some(reply));
        }
        Ok(None)
    }
}

/// A share, and the budget for open files of the VM it belongs to.
pub type Share = (ShareGrant, OpenFiles);

/// The shares of one VM, over a budget of `capacity` descriptors or the usual one.
#[must_use]
pub fn open_shares(grants: &[ShareGrant], capacity: Option<usize>) -> Vec<Share> {
    let open_files = match capacity {
        Some(capacity) => OpenFiles::with_capacity(grants.len(), capacity),
        None => OpenFiles::for_shares(grants.len()),
    }
    .expect("open files");
    let share = |grant: &ShareGrant| (grant.clone(), open_files.clone());
    grants.iter().map(share).collect()
}

/// Share device wired to a split virtio request queue in guest RAM.
pub struct MountedShare {
    channel: MmioDevice,
    ram: GuestRam,
    runtime: BoxRuntimeHandle,
    layout: ShareLayout,
    published: u16,
    forget_published: u16,
}

impl MountedShare {
    pub async fn mount(
        component: &Component,
        engine: &Engine,
        share: Share,
        tag: &str,
        layout: ShareLayout,
        max_nodes: u32,
    ) -> wasmtime::Result<Self> {
        Self::mount_with_linker(component, engine, share, tag, layout, max_nodes, |_| Ok(())).await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn mount_with_linker(
        component: &Component,
        engine: &Engine,
        share: Share,
        tag: &str,
        layout: ShareLayout,
        max_nodes: u32,
        extend_linker: impl FnOnce(&mut ShareLinker) -> wasmtime::Result<()> + Send + 'static,
    ) -> wasmtime::Result<Self> {
        let ram = GuestRam::new(layout.ram_bytes)
            .ok_or_else(|| wasmtime::Error::msg("share RAM allocation"))?;
        let device = DeviceContext::with_ram(ram.clone());
        let (grant, open_files) = share;
        let host = ShareHost::new(device, &grant, open_files);
        let mut runtime = BoxRuntime::new(engine, BoxHost::new())?;
        runtime.initialize_mmio()?;
        runtime.connect_interrupts(|_| Ok(()))?;
        let channel = register_device_with_linker(
            &mut runtime,
            host,
            component,
            tag,
            max_nodes,
            extend_linker,
        )?;
        let mut share = Self {
            channel,
            ram,
            runtime: runtime.prepare().await?.start(),
            layout,
            published: 0,
            forget_published: 0,
        };
        share.initialize_transport()?;
        Ok(share)
    }

    #[must_use]
    pub fn channel(&self) -> &MmioDevice {
        &self.channel
    }

    #[must_use]
    pub fn ram(&self) -> &GuestRam {
        &self.ram
    }

    #[must_use]
    pub fn next_unique(&self) -> u64 {
        u64::from(self.published) + 1
    }

    pub fn initialize_transport(&mut self) -> wasmtime::Result<()> {
        self.published = 0;
        self.forget_published = 0;
        virtio::negotiate_features(&self.channel, 0)?;
        for (queue, ring) in [
            (FORGET_QUEUE, FORGET_RING),
            (REQUEST_QUEUE, self.request_ring()),
        ] {
            write_memory(&self.ram, ring.available + 2, &[0; 2])?;
            write_memory(&self.ram, ring.used + 2, &[0; 2])?;
            virtio::enable_queue(&self.channel, queue, ring)?;
        }
        virtio::set_driver_ok(&self.channel)
    }

    pub async fn initialize(&mut self) {
        self.request(INIT, ROOT, &init_body(), 0).await;
    }

    fn request_ring(&self) -> virtio::QueueLayout {
        virtio::QueueLayout {
            size: self.layout.queue_size,
            descriptors: DESCRIPTORS,
            available: AVAILABLE,
            used: USED,
        }
    }

    /// Publishes a request without a reply buffer to the hiprio queue. Wait for its completion
    /// before reusing this queue's test buffer.
    pub fn submit_forget(
        &mut self,
        opcode: u32,
        node: u64,
        body: &[u8],
    ) -> wasmtime::Result<PendingRequest> {
        wasmtime::ensure!(
            matches!(opcode, FORGET | BATCH_FORGET),
            "not a forget opcode"
        );
        let unique = self.next_unique();
        let payload = request(opcode, unique, node, body);
        let length = u32::try_from(payload.len())?;
        wasmtime::ensure!(
            u64::from(length) <= FORGET_BUFFER_BYTES,
            "forget request exceeds input buffer"
        );
        let input = self.layout.ram_bytes - FORGET_BUFFER_BYTES;
        write_memory(&self.ram, input, &payload)?;
        let mut descriptor = [0; 16];
        descriptor[..8].copy_from_slice(&input.to_le_bytes());
        descriptor[8..12].copy_from_slice(&length.to_le_bytes());
        write_memory(&self.ram, FORGET_RING.descriptors, &descriptor)?;
        let used_start = read_u16(&self.ram, FORGET_RING.used + 2)?;
        let slot =
            FORGET_RING.available + 4 + u64::from(self.forget_published % FORGET_RING.size) * 2;
        write_memory(&self.ram, slot, &[0; 2])?;
        self.forget_published = self.forget_published.wrapping_add(1);
        write_memory(
            &self.ram,
            FORGET_RING.available + 2,
            &self.forget_published.to_le_bytes(),
        )?;
        self.channel
            .write(virtio::QUEUE_NOTIFY, &FORGET_QUEUE.to_le_bytes())?;
        Ok(PendingRequest {
            output: 0,
            unique,
            head: 0,
            used_start,
            ring: FORGET_RING,
            reply_capacity: 0,
        })
    }

    pub fn stage(
        &self,
        slot: u16,
        opcode: u32,
        unique: u64,
        node: u64,
        body: &[u8],
    ) -> wasmtime::Result<PendingRequest> {
        wasmtime::ensure!(
            slot < self.layout.queue_size / 2,
            "slot {slot} exceeds queue size {}",
            self.layout.queue_size
        );
        let payload = request(opcode, unique, node, body);
        wasmtime::ensure!(
            u64::try_from(payload.len())? <= self.layout.input_stride,
            "filesystem request exceeds input buffer"
        );
        let input = self.layout.input(slot);
        let output = self.layout.output(slot);
        write_memory(&self.ram, input, &payload)?;
        write_memory(&self.ram, output, &[0; 16])?;
        let head = 2 * slot;
        let mut chain = [0; 32];
        chain[..8].copy_from_slice(&input.to_le_bytes());
        chain[8..12].copy_from_slice(&u32::try_from(payload.len())?.to_le_bytes());
        chain[12..14].copy_from_slice(&1_u16.to_le_bytes());
        chain[14..16].copy_from_slice(&(head + 1).to_le_bytes());
        chain[16..24].copy_from_slice(&output.to_le_bytes());
        chain[24..28].copy_from_slice(&self.layout.reply_capacity.to_le_bytes());
        chain[28..30].copy_from_slice(&2_u16.to_le_bytes());
        write_memory(&self.ram, DESCRIPTORS + 16 * u64::from(head), &chain)?;
        let used_start = read_u16(&self.ram, USED + 2)?;
        Ok(PendingRequest {
            output,
            unique,
            head,
            used_start,
            ring: self.request_ring(),
            reply_capacity: self.layout.reply_capacity,
        })
    }

    pub fn publish(&mut self, slots: &[u16]) -> wasmtime::Result<()> {
        for slot in slots {
            let at = AVAILABLE + 4 + u64::from(self.published % self.layout.queue_size) * 2;
            write_memory(&self.ram, at, &(2 * slot).to_le_bytes())?;
            self.published = self.published.wrapping_add(1);
        }
        write_memory(&self.ram, AVAILABLE + 2, &self.published.to_le_bytes())?;
        self.channel
            .write(virtio::QUEUE_NOTIFY, &REQUEST_QUEUE.to_le_bytes())
    }

    pub fn submit(&mut self, slot: u16, opcode: u32, node: u64, body: &[u8]) -> PendingRequest {
        let pending = self
            .stage(slot, opcode, self.next_unique(), node, body)
            .expect("stage request");
        self.publish(&[slot]).expect("publish request");
        pending
    }

    async fn try_receive(&self, pending: PendingRequest) -> wasmtime::Result<Vec<u8>> {
        tokio::time::timeout(REPLY_WAIT, async {
            loop {
                if let Some(reply) = pending.try_read_reply(&self.ram)? {
                    return Ok(reply);
                }
                if let Some(error) = self.channel.failure() {
                    wasmtime::bail!("share device failed: {error}");
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await?
    }

    pub async fn receive(&self, pending: PendingRequest) -> Vec<u8> {
        self.try_receive(pending).await.expect("request completion")
    }

    /// Sends a request and waits for its reply, whatever its error.
    pub async fn try_send(
        &mut self,
        opcode: u32,
        node: u64,
        body: &[u8],
    ) -> wasmtime::Result<Vec<u8>> {
        let pending = if matches!(opcode, FORGET | BATCH_FORGET) {
            self.submit_forget(opcode, node, body)?
        } else {
            let pending = self.stage(REQUEST_SLOT, opcode, self.next_unique(), node, body)?;
            self.publish(&[REQUEST_SLOT])?;
            pending
        };
        self.try_receive(pending).await
    }

    pub async fn send(&mut self, opcode: u32, node: u64, body: &[u8]) -> Vec<u8> {
        let sent = self.try_send(opcode, node, body).await;
        sent.expect("request completion")
    }

    /// Sends a request that must answer `errno`.
    pub async fn request(&mut self, opcode: u32, node: u64, body: &[u8], errno: i32) -> Vec<u8> {
        let reply = self.send(opcode, node, body).await;
        let error = reply_error(&reply);
        assert_eq!(error, errno, "FUSE opcode {opcode} on node {node}");
        reply
    }

    pub async fn lookup(&mut self, parent: u64, name: &str) -> u64 {
        let entry = self.request(LOOKUP, parent, &name_body(name), 0).await;
        reply_u64(&entry, 16)
    }

    /// Looks up a name the share does not have. Linux remembers that for a second only if the
    /// reply is an entry without a node, not an error.
    pub async fn lookup_missing(&mut self, parent: u64, name: &str) {
        let entry = self.request(LOOKUP, parent, &name_body(name), 0).await;
        assert_eq!(reply_u64(&entry, 16), 0, "{name} has a node");
        assert_eq!(reply_u64(&entry, 32), 1, "seconds {name} stays missing");
    }

    pub async fn open(&mut self, node: u64, flags: u32) -> u64 {
        let opened = self.request(OPEN, node, &open_body(flags), 0).await;
        reply_u64(&opened, 16)
    }

    /// Opens the file for reading once the host has closed what an earlier release gave back.
    pub async fn open_after_release(&mut self, node: u64) -> u64 {
        tokio::time::timeout(REPLY_WAIT, async {
            loop {
                let opened = self.send(OPEN, node, &open_body(O_RDONLY)).await;
                match reply_error(&opened) {
                    0 => return reply_u64(&opened, 16),
                    error => assert_eq!(error, ENFILE),
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the released descriptor frees its slot")
    }

    pub async fn read(&mut self, node: u64, handle: u64, size: u32) -> Vec<u8> {
        let read = self.request(READ, node, &io_body(handle, 0, size), 0).await;
        read[16..].to_vec()
    }

    pub async fn release(&mut self, node: u64, handle: u64) {
        self.request(RELEASE, node, &release_body(handle), 0).await;
    }

    pub async fn forget(&mut self, node: u64) {
        let reply = self.send(FORGET, node, &1_u64.to_le_bytes()).await;
        assert_eq!(reply, Vec::<u8>::new());
    }

    pub async fn open_directory(&mut self, node: u64) -> u64 {
        let opened = self.request(OPENDIR, node, &[0; 8], 0).await;
        reply_u64(&opened, 16)
    }

    pub async fn release_directory(&mut self, node: u64, handle: u64) {
        self.request(RELEASEDIR, node, &release_body(handle), 0)
            .await;
    }

    pub fn close(&self) {
        self.channel.close().expect("close");
    }

    pub async fn shutdown(self) -> wasmtime::Result<()> {
        self.channel.close()?;
        self.runtime.join().await
    }

    pub async fn abort_and_join(self) {
        self.runtime.abort_and_join().await;
    }
}

fn read_u16(ram: &GuestRam, offset: u64) -> wasmtime::Result<u16> {
    ram.read_u16(offset)
        .ok_or_else(|| wasmtime::Error::msg("guest index read"))
}
