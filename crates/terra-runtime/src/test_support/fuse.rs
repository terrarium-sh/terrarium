//! FUSE requests and replies as the share device suites encode and decode them. A reply shorter
//! than its field is the device's failure, so the readers panic on it.

#![allow(clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use wasmtime::Engine;
use wasmtime::component::Component;

use super::virtio;
use crate::box_runtime::{BoxHost, BoxRuntime, BoxRuntimeHandle};
use crate::component::MmioDevice;
use crate::component::context::DeviceContext;
use crate::component::share::{ShareHost, ShareLinker, SharePool, register_device_with_linker};
use crate::memory::{BoundedMemory, GuestRam};

/// The node every share starts with.
pub const ROOT: u64 = 1;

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
pub const INIT: u32 = 26;
pub const OPENDIR: u32 = 27;
pub const READDIR: u32 = 28;
pub const RELEASEDIR: u32 = 29;
pub const CREATE: u32 = 35;
pub const RECEIVE_PRUNE: u32 = 4096;
pub const CANCEL_PRUNE: u32 = 4097;

/// Replies carry an errno negated, so these are the values a reply holds.
pub const EPERM: i32 = -1;
pub const ENOENT: i32 = -2;
pub const EBADF: i32 = -9;
pub const ENODEV: i32 = -19;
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

/// The INIT flag that carries extended flags, and the extended flag that asks for pruning.
const INIT_EXT: u32 = 1 << 30;
pub const INIT_PRUNE: u32 = 1 << 31;

/// A whole request: the 40-byte FUSE header followed by `body`.
///
/// # Panics
///
/// Panics when the request is longer than a header's `u32` length can state.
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

/// INIT that also asks for pruning, answered with [`INIT_PRUNE`] at reply offset 48.
#[must_use]
pub fn init_prune_body() -> Vec<u8> {
    let mut body = init_body();
    body[12..16].copy_from_slice(&INIT_EXT.to_le_bytes());
    body.extend_from_slice(&INIT_PRUNE.to_le_bytes());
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

/// # Panics
///
/// Panics when `data` is longer than a `u32` size can state.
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
///
/// # Panics
///
/// Panics when `reply` is shorter than its header.
#[must_use]
pub fn reply_error(reply: &[u8]) -> i32 {
    i32::from_le_bytes(reply[4..8].try_into().expect("reply error"))
}

/// # Panics
///
/// Panics when `reply` has no field at `offset`.
#[must_use]
pub fn reply_u32(reply: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(reply[offset..offset + 4].try_into().expect("reply field"))
}

/// # Panics
///
/// Panics when `reply` has no field at `offset`.
#[must_use]
pub fn reply_u64(reply: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(reply[offset..offset + 8].try_into().expect("reply field"))
}

/// The `(cookie, name)` of every entry in a READDIR reply, or `None` when an entry is cut short,
/// misaligned or not UTF-8.
#[must_use]
pub fn dirents(reply: &[u8]) -> Option<Vec<(u64, String)>> {
    let mut entries = Vec::new();
    let mut offset = 16;
    while offset < reply.len() {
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
        entries.push((cookie, std::str::from_utf8(name).ok()?.to_owned()));
        offset = offset.checked_add(24_usize.checked_add(length)?.checked_next_multiple_of(8)?)?;
    }
    (offset == reply.len()).then_some(entries)
}

pub const REQUEST_QUEUE: u32 = 1;
pub const DESCRIPTORS: u64 = 0x1000;
pub const AVAILABLE: u64 = 0x2000;
pub const USED: u64 = 0x3000;
pub const REPLY_WAIT: Duration = Duration::from_secs(5);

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
        ram_bytes: 1024 * 1024,
        output_base: 0x1_0000,
        output_stride: 0x1000,
        input_base: 0x2_0000,
        input_stride: 0x2_0000,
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

/// Limits a mounted share lowers below production defaults.
#[derive(Clone, Copy)]
pub struct ShareLimits {
    pub resources: Option<usize>,
    pub nodes: Option<u32>,
}

impl ShareLimits {
    pub const UNLIMITED: Self = Self {
        resources: None,
        nodes: None,
    };
}

#[derive(Clone, Copy)]
pub struct PendingRequest {
    pub output: u64,
    pub unique: u64,
    pub head: u16,
    used_start: u16,
    queue_size: u16,
    reply_capacity: u32,
}

impl PendingRequest {
    pub fn try_read_reply(self, memory: &BoundedMemory<'_>) -> wasmtime::Result<Option<Vec<u8>>> {
        let used = read_u16(memory, USED + 2)?;
        for offset in 0..used.wrapping_sub(self.used_start) {
            let index = self.used_start.wrapping_add(offset);
            let at = USED + 4 + u64::from(index % self.queue_size) * 8;
            let entry = memory
                .read(at, 8)
                .map_err(|error| wasmtime::Error::msg(format!("used entry read: {error:?}")))?;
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
            let reply = memory
                .read(self.output, u64::from(length))
                .map_err(|error| wasmtime::Error::msg(format!("reply read: {error:?}")))?;
            wasmtime::ensure!(
                reply_u32(&reply, 0) == length && reply_u64(&reply, 8) == self.unique,
                "filesystem reply mismatch"
            );
            return Ok(Some(reply));
        }
        Ok(None)
    }
}

/// Share device wired to a split virtio request queue in guest RAM.
pub struct MountedShare {
    channel: MmioDevice,
    ram: GuestRam,
    runtime: BoxRuntimeHandle,
    layout: ShareLayout,
    published: u16,
}

impl MountedShare {
    pub async fn mount(
        component: &Component,
        engine: &Engine,
        pool: Arc<SharePool>,
        share_index: usize,
        tag: &str,
        layout: ShareLayout,
        limits: ShareLimits,
    ) -> wasmtime::Result<Self> {
        Self::mount_with_linker(
            component,
            engine,
            pool,
            share_index,
            tag,
            layout,
            limits,
            |_| Ok(()),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn mount_with_linker(
        component: &Component,
        engine: &Engine,
        pool: Arc<SharePool>,
        share_index: usize,
        tag: &str,
        layout: ShareLayout,
        limits: ShareLimits,
        extend_linker: impl FnOnce(&mut ShareLinker) -> wasmtime::Result<()> + Send + 'static,
    ) -> wasmtime::Result<Self> {
        let ram = GuestRam::new(layout.ram_bytes)
            .ok_or_else(|| wasmtime::Error::msg("share RAM allocation"))?;
        let host_ram = ram.clone();
        let create_host = move || {
            let device = DeviceContext::with_ram(host_ram);
            Ok(match limits.resources {
                Some(capacity) => {
                    ShareHost::with_resource_capacity(device, pool, share_index, capacity)
                }
                None => ShareHost::new(device, pool, share_index),
            })
        };
        let max_nodes = match limits.nodes {
            Some(max_nodes) => max_nodes,
            None => u32::try_from(terra_limits::MAX_SHARE_NODES)?,
        };
        let mut runtime = BoxRuntime::new(engine, BoxHost::new())?;
        runtime.initialize_mmio()?;
        let channel = register_device_with_linker(
            &mut runtime,
            create_host,
            component,
            tag,
            max_nodes,
            Arc::new(|_| Ok(())),
            extend_linker,
        )?;
        let mut share = Self {
            channel,
            ram,
            runtime: runtime.prepare().await?.start(),
            layout,
            published: 0,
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
        let memory = BoundedMemory::new(&self.ram);
        write_chunked(&memory, AVAILABLE + 2, &[0; 2])?;
        write_chunked(&memory, USED + 2, &[0; 2])?;
        virtio::start_single_queue(
            &self.channel,
            0,
            REQUEST_QUEUE,
            virtio::QueueLayout {
                size: self.layout.queue_size,
                descriptors: DESCRIPTORS,
                available: AVAILABLE,
                used: USED,
            },
        )
    }

    pub async fn initialize(&mut self) -> wasmtime::Result<()> {
        self.try_request(INIT, ROOT, &init_body(), 0).await?;
        Ok(())
    }

    pub async fn initialize_prune(&mut self) -> wasmtime::Result<()> {
        let reply = self.try_request(INIT, ROOT, &init_prune_body(), 0).await?;
        wasmtime::ensure!(reply_u32(&reply, 48) == INIT_PRUNE, "prune negotiation");
        Ok(())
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
        let memory = BoundedMemory::new(&self.ram);
        let input = self.layout.input(slot);
        let output = self.layout.output(slot);
        write_chunked(&memory, input, &payload)?;
        write_chunked(&memory, output, &[0; 16])?;
        let head = 2 * slot;
        let mut chain = [0; 32];
        chain[..8].copy_from_slice(&input.to_le_bytes());
        chain[8..12].copy_from_slice(&u32::try_from(payload.len())?.to_le_bytes());
        chain[12..14].copy_from_slice(&1_u16.to_le_bytes());
        chain[14..16].copy_from_slice(&(head + 1).to_le_bytes());
        chain[16..24].copy_from_slice(&output.to_le_bytes());
        chain[24..28].copy_from_slice(&self.layout.reply_capacity.to_le_bytes());
        chain[28..30].copy_from_slice(&2_u16.to_le_bytes());
        write_chunked(&memory, DESCRIPTORS + 16 * u64::from(head), &chain)?;
        let used_start = read_u16(&memory, USED + 2)?;
        Ok(PendingRequest {
            output,
            unique,
            head,
            used_start,
            queue_size: self.layout.queue_size,
            reply_capacity: self.layout.reply_capacity,
        })
    }

    pub fn publish(&mut self, slots: &[u16]) -> wasmtime::Result<()> {
        let memory = BoundedMemory::new(&self.ram);
        for slot in slots {
            let at = AVAILABLE + 4 + u64::from(self.published % self.layout.queue_size) * 2;
            write_chunked(&memory, at, &(2 * slot).to_le_bytes())?;
            self.published = self.published.wrapping_add(1);
        }
        write_chunked(&memory, AVAILABLE + 2, &self.published.to_le_bytes())?;
        self.channel
            .write(virtio::QUEUE_NOTIFY, &REQUEST_QUEUE.to_le_bytes())
    }

    pub fn submit(
        &mut self,
        slot: u16,
        opcode: u32,
        node: u64,
        body: &[u8],
    ) -> wasmtime::Result<PendingRequest> {
        let pending = self.stage(slot, opcode, self.next_unique(), node, body)?;
        self.publish(&[slot])?;
        Ok(pending)
    }

    pub async fn try_receive(
        &self,
        pending: PendingRequest,
        timeout: Duration,
    ) -> wasmtime::Result<Vec<u8>> {
        tokio::time::timeout(timeout, async {
            let memory = BoundedMemory::new(&self.ram);
            loop {
                if let Some(reply) = pending.try_read_reply(&memory)? {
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

    pub async fn try_send(
        &mut self,
        opcode: u32,
        node: u64,
        body: &[u8],
    ) -> wasmtime::Result<Vec<u8>> {
        let pending = self.submit(0, opcode, node, body)?;
        self.try_receive(pending, REPLY_WAIT).await
    }

    pub async fn try_request(
        &mut self,
        opcode: u32,
        node: u64,
        body: &[u8],
        expected_error: i32,
    ) -> wasmtime::Result<Vec<u8>> {
        let unique = self.next_unique();
        let reply = self.try_send(opcode, node, body).await?;
        wasmtime::ensure!(
            reply_u64(&reply, 8) == unique,
            "filesystem opcode {opcode} reply identity"
        );
        let error = reply_error(&reply);
        wasmtime::ensure!(
            error == expected_error,
            "filesystem opcode {opcode} on node {node}: expected {expected_error}, got {error}"
        );
        Ok(reply)
    }

    pub fn close(&self) -> wasmtime::Result<()> {
        self.channel.close()
    }

    pub async fn shutdown(self) -> wasmtime::Result<()> {
        self.channel.close()?;
        self.runtime.join().await
    }

    pub async fn abort_and_join(self) {
        self.runtime.abort_and_join().await;
    }
}

fn read_u16(memory: &BoundedMemory<'_>, offset: u64) -> wasmtime::Result<u16> {
    let bytes = memory
        .read(offset, 2)
        .map_err(|error| wasmtime::Error::msg(format!("guest memory read: {error:?}")))?;
    bytes
        .try_into()
        .map(u16::from_le_bytes)
        .map_err(|_| wasmtime::Error::msg("u16 read length"))
}

fn write_chunked(memory: &BoundedMemory<'_>, offset: u64, bytes: &[u8]) -> wasmtime::Result<()> {
    let chunk_size = usize::try_from(terra_limits::MAX_SINGLE_GUEST_COPY_BYTES)?;
    for (index, chunk) in bytes.chunks(chunk_size).enumerate() {
        memory
            .write(offset + u64::try_from(index * chunk_size)?, chunk)
            .map_err(|error| wasmtime::Error::msg(format!("guest memory write: {error:?}")))?;
    }
    Ok(())
}
