use std::collections::VecDeque;
use std::sync::atomic::AtomicU8;
use std::sync::{Arc, Mutex, MutexGuard};

use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use terra_platform::guest_runs::total_len;
use tokio::sync::watch;
use wasmtime::AsContextMut;
use wasmtime::component::{Accessor, Linker, StreamReader};

use crate::component::relay::{DirectBuffer, DirectSink, DirectSource, TryRead, TryWrite};
use crate::memory::{append_runs, write_runs};

mod role_bindings {
    wasmtime::component::bindgen!({
        world: "stream-hosts",
        path: "../../components/wit/vsock",
        imports: {
            default: trappable,
        },
    });
}

pub use role_bindings::terra::vsock::role_stream;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamError {
    /// This direction ended.
    Closed,
    /// The connection is not the current one.
    Stale,
    /// The peer's buffer has no room for the bytes.
    Full,
}

/// The guest may send this much before the agent component takes any of it.
pub const STREAM_BUFFER_BYTES: usize = terra_protocol::vsock::AGENT_UPSTREAM_BYTES as usize;

/// Bytes of the `offered` ones that a queue already holding `queued` may take.
fn admitted_bytes(queued: usize, offered: usize) -> usize {
    offered.min(STREAM_BUFFER_BYTES.saturating_sub(queued))
}

struct Pipe {
    connection_number: Option<u64>,
    retired_connection_number: u64,
    is_retired: bool,
    write_open: [bool; 2],
    queues: [VecDeque<u8>; 2],
    /// Bytes that left each side's queue since that side last asked.
    taken: [usize; 2],
    changes: watch::Sender<()>,
}

impl Pipe {
    fn notify(&self) {
        self.changes.send_replace(());
    }

    fn is_current(&self, connection_number: u64) -> bool {
        self.connection_number == Some(connection_number)
    }

    /// Bytes of the `offered` ones that `side` may queue; `Err(Closed)` once it closed.
    fn admit(&self, side: usize, offered: usize) -> Result<usize, StreamError> {
        if !self.write_open[side] {
            return Err(StreamError::Closed);
        }
        Ok(admitted_bytes(self.queues[side].len(), offered))
    }

    /// Bytes `side` queued that its peer has not read; `Err(Closed)` once none can follow.
    fn unread(&self, side: usize) -> Result<usize, StreamError> {
        let count = self.queues[side].len();
        if count == 0 && !self.write_open[side] {
            return Err(StreamError::Closed);
        }
        Ok(count)
    }

    /// Removes the `count` bytes of `side`'s queue that its peer has copied.
    fn discard_copied(&mut self, side: usize, count: usize) {
        self.queues[side].drain(..count);
        if self.queues[side].is_empty() {
            self.queues[side] = VecDeque::new();
        }
        self.record_taken(side, count);
    }

    fn record_taken(&mut self, side: usize, count: usize) {
        self.taken[side] += count;
        if count != 0 {
            self.notify();
        }
    }

    fn end_connection(&mut self) {
        self.connection_number = None;
        self.write_open = [false; 2];
        self.queues = Default::default();
        self.taken = [0; 2];
    }
}

#[derive(Clone)]
pub struct StreamEndpoint {
    pipe: Arc<Mutex<Pipe>>,
    changes: watch::Receiver<()>,
    side: usize,
}

impl StreamEndpoint {
    #[must_use]
    pub fn new() -> Self {
        Self::pair().1
    }

    #[must_use]
    pub fn pair() -> (Self, Self) {
        let (changes, observed) = watch::channel(());
        let pipe = Arc::new(Mutex::new(Pipe {
            connection_number: None,
            retired_connection_number: 0,
            is_retired: false,
            write_open: [false; 2],
            queues: Default::default(),
            taken: [0; 2],
            changes,
        }));
        let frontend = Self {
            pipe,
            changes: observed,
            side: 0,
        };
        let mut role = frontend.clone();
        role.side = 1;
        (frontend, role)
    }

    fn lock(&self) -> MutexGuard<'_, Pipe> {
        self.pipe
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_current(&self, connection_number: u64) -> Result<MutexGuard<'_, Pipe>, StreamError> {
        let pipe = self.lock();
        if pipe.is_current(connection_number) {
            Ok(pipe)
        } else {
            Err(StreamError::Stale)
        }
    }

    pub fn connect(&mut self, connection_number: u64) -> Result<(), StreamError> {
        let mut pipe = self.lock();
        if pipe.is_retired {
            return Err(StreamError::Closed);
        }
        if connection_number == 0
            || connection_number <= pipe.retired_connection_number
            || pipe.connection_number.is_some()
        {
            return Err(StreamError::Stale);
        }
        pipe.connection_number = Some(connection_number);
        pipe.retired_connection_number = connection_number;
        pipe.write_open = [true; 2];
        pipe.notify();
        Ok(())
    }

    #[must_use]
    pub fn current(&self) -> Option<u64> {
        self.lock().connection_number
    }

    /// Copies bytes the peer wrote into `buffer` and returns how many; 0 when none are queued yet.
    pub fn read_into(
        &mut self,
        connection_number: u64,
        buffer: &mut [u8],
    ) -> Result<usize, StreamError> {
        let mut pipe = self.lock_current(connection_number)?;
        let peer = 1 - self.side;
        let count = buffer.len().min(pipe.unread(peer)?);
        let (front, back) = pipe.queues[peer].as_slices();
        let from_front = count.min(front.len());
        buffer[..from_front].copy_from_slice(&front[..from_front]);
        buffer[from_front..count].copy_from_slice(&back[..count - from_front]);
        pipe.discard_copied(peer, count);
        Ok(count)
    }

    /// Takes up to `max` bytes the peer wrote; empty when none are queued yet.
    pub fn try_read(&mut self, connection_number: u64, max: usize) -> Result<Vec<u8>, StreamError> {
        let mut pipe = self.lock_current(connection_number)?;
        let peer = 1 - self.side;
        let count = max.min(pipe.unread(peer)?);
        let rest = pipe.queues[peer].split_off(count);
        let bytes = std::mem::replace(&mut pipe.queues[peer], rest);
        pipe.record_taken(peer, count);
        Ok(bytes.into())
    }

    /// Queues what fits in the peer's buffer and returns how many bytes that was.
    pub fn try_write(
        &mut self,
        connection_number: u64,
        bytes: &[u8],
    ) -> Result<usize, StreamError> {
        let mut pipe = self.lock_current(connection_number)?;
        let count = pipe.admit(self.side, bytes.len())?;
        pipe.queues[self.side].extend(&bytes[..count]);
        if count != 0 {
            pipe.notify();
        }
        Ok(count)
    }

    pub fn close(&self, connection_number: u64) {
        let mut pipe = self.lock();
        if pipe.is_current(connection_number) {
            pipe.write_open[self.side] = false;
            pipe.notify();
        }
    }

    pub fn disconnect(&self, connection_number: u64) {
        let mut pipe = self.lock();
        if pipe.is_current(connection_number) {
            pipe.end_connection();
            pipe.notify();
        }
    }

    fn is_retired(&self) -> bool {
        self.lock().is_retired
    }

    pub(crate) fn retire(&mut self) {
        let mut pipe = self.lock();
        pipe.is_retired = true;
        pipe.end_connection();
        pipe.notify();
    }

    /// Discards what the peer wrote and refuses more.
    pub(crate) fn stop_input(&self, connection_number: u64) {
        let mut pipe = self.lock();
        if pipe.is_current(connection_number) {
            let peer = 1 - self.side;
            pipe.write_open[peer] = false;
            pipe.queues[peer].clear();
            pipe.notify();
        }
    }

    /// Returns once the pipe changed since this endpoint last waited, so a check-then-wait loop misses no change.
    pub async fn wait(&mut self) {
        let _ = self.changes.changed().await;
    }

    /// Resolves after the pipe's next change, counted from now.
    fn changed(&self) -> BoxFuture<'static, ()> {
        let mut changes = self.changes.clone();
        changes.borrow_and_update();
        async move {
            let _ = changes.changed().await;
        }
        .boxed()
    }

    /// Waits for at least one byte; `Err(Closed)` once the peer closed and every byte was read.
    pub async fn read(
        &mut self,
        connection_number: u64,
        max: usize,
    ) -> Result<Vec<u8>, StreamError> {
        loop {
            let bytes = self.try_read(connection_number, max)?;
            if !bytes.is_empty() || max == 0 {
                return Ok(bytes);
            }
            self.wait().await;
        }
    }

    pub async fn write_all(
        &mut self,
        connection_number: u64,
        mut bytes: &[u8],
    ) -> Result<(), StreamError> {
        while !bytes.is_empty() {
            let count = self.try_write(connection_number, bytes)?;
            if count == 0 {
                self.wait().await;
            }
            bytes = &bytes[count..];
        }
        Ok(())
    }

    /// Queues all of the guest bytes for the peer; refused when they would not fit.
    pub(crate) fn write_from_guest(
        &self,
        connection_number: u64,
        sources: &[&[AtomicU8]],
    ) -> Result<(), StreamError> {
        let mut pipe = self.lock_current(connection_number)?;
        let offered = total_len(sources);
        if pipe.admit(self.side, offered)? < offered {
            return Err(StreamError::Full);
        }
        let mut bytes = Vec::from(std::mem::take(&mut pipe.queues[self.side]));
        append_runs(sources, &mut bytes);
        pipe.queues[self.side] = bytes.into();
        pipe.notify();
        Ok(())
    }

    /// Copies bytes the peer wrote into the guest and returns how many; 0 when none are queued.
    pub(crate) fn read_into_guest(
        &self,
        connection_number: u64,
        targets: &[&[AtomicU8]],
    ) -> Result<usize, StreamError> {
        let mut pipe = self.lock_current(connection_number)?;
        let peer = 1 - self.side;
        let (front, back) = pipe.queues[peer].as_slices();
        let mut count = write_runs(targets, 0, front);
        count += write_runs(targets, count, back);
        pipe.discard_copied(peer, count);
        Ok(count)
    }

    pub(crate) async fn wait_disconnected(&self, connection_number: u64) {
        let mut changes = self.changes.clone();
        while self.current() == Some(connection_number) {
            let _ = changes.changed().await;
        }
    }

    /// Resolves with true once the peer wrote bytes, or with false at the end of its output.
    pub(crate) async fn wait_readable(&self, connection_number: u64) -> Result<bool, StreamError> {
        let peer = 1 - self.side;
        let mut changes = self.changes.clone();
        loop {
            match self.lock_current(connection_number)?.unread(peer) {
                Ok(0) => {}
                unread => return Ok(unread.is_ok()),
            }
            let _ = changes.changed().await;
        }
    }

    /// Resolves with how many bytes the peer read since the last call, once it read any. A peer
    /// that stopped reading may still write, so the wait goes on until the connection ends.
    pub(crate) async fn wait_written(&self, connection_number: u64) -> Result<u64, StreamError> {
        let mut changes = self.changes.clone();
        loop {
            let taken = std::mem::take(&mut self.lock_current(connection_number)?.taken[self.side]);
            if taken != 0 {
                return Ok(taken as u64);
            }
            let _ = changes.changed().await;
        }
    }
}

impl Default for StreamEndpoint {
    fn default() -> Self {
        Self::new()
    }
}

impl role_stream::Host for StreamEndpoint {}

impl<T: Send + 'static> role_stream::HostWithStore<T>
    for wasmtime::component::HasSelf<StreamEndpoint>
{
    async fn accept(
        host: &Accessor<T, Self>,
        mut output: StreamReader<u8>,
    ) -> wasmtime::Result<Option<StreamReader<u8>>> {
        let mut endpoint = host.with(|mut access| access.get().clone());
        let connection_number = loop {
            if endpoint.is_retired() {
                host.with(|mut access| output.close(&mut access))?;
                return Ok(None);
            }
            if let Some(connection_number) = endpoint.current() {
                break connection_number;
            }
            endpoint.wait().await;
        };
        host.with(|mut access| attach(&mut access, endpoint, connection_number, output).map(Some))
    }
}

/// Stops the peer's writes when the component drops its input.
struct InputEnd {
    endpoint: StreamEndpoint,
    connection_number: u64,
}

impl Drop for InputEnd {
    fn drop(&mut self) {
        self.endpoint.stop_input(self.connection_number);
    }
}

/// Half-closes the component's direction once its output ends.
struct OutputEnd {
    endpoint: StreamEndpoint,
    connection_number: u64,
}

impl Drop for OutputEnd {
    fn drop(&mut self) {
        self.endpoint.close(self.connection_number);
    }
}

/// Wires one connection to a component: its `output` fills the pipe, and the returned stream drains the peer.
fn attach<A: AsContextMut>(
    mut store: A,
    endpoint: StreamEndpoint,
    connection_number: u64,
    output: StreamReader<u8>,
) -> wasmtime::Result<StreamReader<u8>> {
    let output_end = OutputEnd {
        endpoint: endpoint.clone(),
        connection_number,
    };
    output.pipe(&mut store, DirectSink::new(output_end))?;
    let input_end = InputEnd {
        endpoint,
        connection_number,
    };
    StreamReader::new(store, DirectSource::new(input_end, STREAM_BUFFER_BYTES))
}

impl DirectBuffer for InputEnd {
    fn changed(&mut self) -> BoxFuture<'static, ()> {
        self.endpoint.changed()
    }
}

impl TryRead for InputEnd {
    fn try_read(&mut self, buffer: &mut [u8]) -> Option<usize> {
        self.endpoint.read_into(self.connection_number, buffer).ok()
    }
}

impl DirectBuffer for OutputEnd {
    fn changed(&mut self) -> BoxFuture<'static, ()> {
        self.endpoint.changed()
    }
}

impl TryWrite for OutputEnd {
    fn try_write(&mut self, bytes: &[u8]) -> Option<usize> {
        self.endpoint.try_write(self.connection_number, bytes).ok()
    }
}

pub fn add_role_stream_to_linker<T: Send + 'static>(
    linker: &mut Linker<T>,
    get: fn(&mut T) -> &mut StreamEndpoint,
) -> wasmtime::Result<()> {
    role_stream::add_to_linker::<T, wasmtime::component::HasSelf<StreamEndpoint>>(linker, get)
}

#[cfg(kani)]
mod proofs;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::bindings::memory::GuestRange;
    use crate::memory::GuestRam;
    use std::assert_matches;

    #[test]
    fn bounded_streams_preserve_partial_io_half_close_and_connection_numbers() {
        let (mut frontend, mut role) = StreamEndpoint::pair();
        frontend.connect(1).unwrap();
        assert!(frontend.connect(2).is_err());
        assert_eq!(
            role.try_write(1, &vec![9; STREAM_BUFFER_BYTES]).unwrap(),
            65536
        );
        assert_eq!(role.try_write(1, &[1]).unwrap(), 0);
        role.close(1);
        assert_eq!(frontend.try_read(1, 17).unwrap(), vec![9; 17]);
        assert_eq!(
            frontend.try_read(1, 65536).unwrap().len(),
            STREAM_BUFFER_BYTES - 17
        );
        assert_matches!(frontend.try_read(1, 1), Err(StreamError::Closed));
        frontend.try_write(1, &[4]).unwrap();
        assert_eq!(role.try_read(1, 1).unwrap(), [4]);
        frontend.disconnect(1);
        frontend.connect(2).unwrap();
        assert_matches!(role.try_write(1, &[5]), Err(StreamError::Stale));
        role.close(1);
        assert_eq!(role.try_write(2, &[6]).unwrap(), 1);
    }

    fn range(offset: u64, len: u64) -> GuestRange {
        GuestRange { offset, len }
    }

    /// Guest bytes cross the pipe in both directions, are refused past its buffer size, and drain
    /// before the end of the stream.
    #[test]
    fn guest_transfers_preserve_backpressure_and_drain_before_eof() {
        const HALF: u64 = STREAM_BUFFER_BYTES as u64 / 2;
        let ram = GuestRam::new(4 * HALF).unwrap();
        let memory = ram.memory();
        memory.write(0, b"head").unwrap();
        memory.write(2 * HALF - 4, b"tail").unwrap();
        let (mut frontend, mut role) = StreamEndpoint::pair();
        frontend.connect(1).unwrap();
        let write = |offset, len| {
            let sources = ram.resolve_runs(&[range(offset, len)]).unwrap();
            frontend.write_from_guest(1, &sources)
        };
        assert_eq!(write(0, HALF), Ok(()));
        assert_eq!(role.try_read(1, 4).unwrap(), b"head");
        assert_eq!(write(0, HALF + 5), Err(StreamError::Full));
        assert_eq!(write(0, HALF + 4), Ok(()));
        assert_eq!(write(0, 1), Err(StreamError::Full));
        frontend.close(1);
        assert_eq!(write(0, 1), Err(StreamError::Closed));
        let received = role.try_read(1, STREAM_BUFFER_BYTES).unwrap();
        assert_eq!(received.len(), STREAM_BUFFER_BYTES);
        assert_eq!(received[STREAM_BUFFER_BYTES / 2 - 4..][..4], *b"head");
        assert_matches!(role.try_read(1, 1), Err(StreamError::Closed));

        role.try_write(1, b"reply").unwrap();
        role.close(1);
        let read = || {
            let targets = [range(3 * HALF, 2), range(3 * HALF + 8, 2)];
            frontend.read_into_guest(1, &ram.resolve_runs(&targets).unwrap())
        };
        assert_eq!(read(), Ok(4));
        assert_eq!(memory.read(3 * HALF, 2).unwrap(), b"re");
        assert_eq!(memory.read(3 * HALF + 8, 2).unwrap(), b"pl");
        assert_eq!(read(), Ok(1));
        assert_eq!(read(), Ok(0));
    }

    /// The host polls a wait while the peer's side changes the pipe, so a change that lands
    /// between two polls must resolve the wait.
    #[tokio::test]
    async fn waits_resolve_on_data_progress_and_close() {
        let (mut frontend, mut role) = StreamEndpoint::pair();
        frontend.connect(1).unwrap();
        role.try_write(1, &vec![7; STREAM_BUFFER_BYTES]).unwrap();
        let waiting = role.clone();
        let mut written = std::pin::pin!(waiting.wait_written(1));
        assert!(futures_util::poll!(&mut written).is_pending());
        frontend.try_read(1, 3).unwrap();
        frontend.try_read(1, 2).unwrap();
        assert_eq!(written.await, Ok(5));

        let waiting = role.clone();
        let mut readable = std::pin::pin!(waiting.wait_readable(1));
        assert!(futures_util::poll!(&mut readable).is_pending());
        frontend.try_write(1, &[8]).unwrap();
        assert_eq!(readable.await, Ok(true));
        role.try_read(1, 1).unwrap();

        let waiting = role.clone();
        let mut readable = std::pin::pin!(waiting.wait_readable(1));
        assert!(futures_util::poll!(&mut readable).is_pending());
        frontend.close(1);
        assert_eq!(readable.await, Ok(false));

        frontend.stop_input(1);
        let waiting = role.clone();
        let mut written = std::pin::pin!(waiting.wait_written(1));
        assert!(futures_util::poll!(&mut written).is_pending());
        frontend.disconnect(1);
        assert_eq!(written.await, Err(StreamError::Stale));
        assert_eq!(role.wait_readable(1).await, Err(StreamError::Stale));
    }

    /// Dropping a role reader closes only that direction.
    #[test]
    fn dropping_role_input_stops_frontend_input_but_preserves_output() {
        let (mut frontend, mut role) = StreamEndpoint::pair();
        frontend.connect(1).unwrap();
        frontend.try_write(1, &[7]).unwrap();
        drop(InputEnd {
            endpoint: role.clone(),
            connection_number: 1,
        });
        assert_matches!(frontend.try_write(1, &[8]), Err(StreamError::Closed));
        assert_eq!(role.try_write(1, &[9]).unwrap(), 1);
        assert_eq!(frontend.try_read(1, 1).unwrap(), [9]);
        assert_eq!(frontend.current(), Some(1));
    }

    #[tokio::test]
    async fn notification_between_blocked_io_and_wait_is_retained() {
        let (mut frontend, mut role) = StreamEndpoint::pair();
        frontend.connect(1).unwrap();
        role.wait().await;
        assert_eq!(role.try_read(1, 1).unwrap(), [] as [u8; 0]);
        frontend.try_write(1, &[8]).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), role.wait())
            .await
            .unwrap();
        assert_eq!(role.try_read(1, 1).unwrap(), [8]);
    }

    #[test]
    fn retiring_the_agent_rejects_reconnection() {
        let (mut frontend, mut agent) = StreamEndpoint::pair();
        frontend.connect(1).unwrap();
        frontend.retire();
        assert_matches!(agent.try_read(1, 1), Err(StreamError::Stale));
        assert_matches!(frontend.connect(2), Err(StreamError::Closed));
    }
}
