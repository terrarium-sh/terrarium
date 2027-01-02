//! Terminal-multiplexer core: broadcast output to attached clients and forward input.

mod repaint;

use crate::AsyncFile;
use repaint::{UnmodeledModes, format_repaint};
use std::num::NonZeroU16;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::{Arc, Weak};
use std::time::Duration;
use terra_protocol::{AgentOutput, DetachOutcome, SessionClient, TermSize};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{Mutex, mpsc};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

pub(crate) const DEFAULT_ROWS: u16 = 24;
pub(crate) const DEFAULT_COLS: u16 = 80;
const MIN_ROWS: u16 = 5;
const MIN_COLS: u16 = 20;
const MAX_ROWS: u16 = 512;
const MAX_COLS: u16 = 1024;

pub(crate) fn clamp_term_size(rows: u16, cols: u16) -> (u16, u16) {
    (
        rows.clamp(MIN_ROWS, MAX_ROWS),
        cols.clamp(MIN_COLS, MAX_COLS),
    )
}

pub(crate) fn set_winsize(fd: BorrowedFd<'_>, rows: u16, cols: u16) {
    let size = rustix::termios::Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let _ = rustix::termios::tcsetwinsize(fd, size);
}

/// A client's resize request as a terminal size; a zero dimension is ignored rather than clamped.
pub(crate) fn requested_term_size(size: TermSize) -> Option<(u16, u16)> {
    (size.rows > 0 && size.cols > 0).then(|| clamp_term_size(size.rows, size.cols))
}

pub(crate) fn drain_ready_output(
    source: &mut (impl AsyncRead + Unpin),
    bytes: &mut [u8],
    mut len: usize,
) -> usize {
    use futures_util::FutureExt as _;

    while len < bytes.len() {
        match source.read(&mut bytes[len..]).now_or_never() {
            Some(Ok(read)) if read > 0 => len += read,
            Some(Ok(_) | Err(_)) | None => break,
        }
    }
    len
}

/// Sizes come from [`clamp_term_size`] or the defaults, so neither is zero.
fn to_screen_size(rows: u16, cols: u16) -> (NonZeroU16, NonZeroU16) {
    let nonzero = |n| NonZeroU16::new(n).unwrap_or(NonZeroU16::MIN);
    (nonzero(rows), nonzero(cols))
}

const INPUT_QUEUE_CAPACITY: usize = 1;
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub(crate) struct ClientConn(Arc<ClientConnInner>);

struct ClientConnInner {
    file: Mutex<AsyncFile>,
    shutdown: OwnedFd,
}

impl ClientConn {
    pub(crate) fn from_async(conn: AsyncFile) -> std::io::Result<Self> {
        let shutdown = conn.get_ref().as_fd().try_clone_to_owned()?;
        Ok(Self(Arc::new(ClientConnInner {
            file: Mutex::new(conn),
            shutdown,
        })))
    }

    async fn write(&self, message: &AgentOutput) -> std::io::Result<()> {
        tokio::time::timeout(CLIENT_WRITE_TIMEOUT, async {
            terra_protocol::write_frame_async(&mut *self.0.file.lock().await, message).await
        })
        .await
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))?
    }

    async fn write_out_chunks(&self, bytes: &[u8]) -> std::io::Result<()> {
        for chunk in bytes.chunks(terra_protocol::MAX_TERMINAL_CHUNK_BYTES) {
            self.write(&AgentOutput::Out(chunk.to_vec())).await?;
        }
        Ok(())
    }

    fn close(&self) {
        let _ = rustix::net::shutdown(&self.0.shutdown, rustix::net::Shutdown::Both);
    }
}

impl Drop for ClientConnInner {
    fn drop(&mut self) {
        let _ = rustix::net::shutdown(&self.shutdown, rustix::net::Shutdown::Both);
    }
}

pub(crate) struct Session {
    inner: Mutex<Inner>,
    delivery: Mutex<()>,
    input: mpsc::Sender<Vec<u8>>,
}

struct Inner {
    /// The terminal that `parser` models; see [`Inner::apply_shared_size`].
    pty: OwnedFd,
    parser: vt100::Parser<UnmodeledModes>,
    clients: Vec<Client>,
    next_id: u64,
    /// Set once the session has ended; a client attaching later gets it straight away.
    exit_code: Option<i32>,
    saw_output: bool,
}

struct Client {
    id: u64,
    conn: ClientConn,
    size: Option<TermSize>,
}

impl Session {
    pub(crate) fn new(
        tasks: &TaskTracker,
        input: AsyncFile,
        cancellation: &CancellationToken,
    ) -> std::io::Result<Arc<Self>> {
        let (sender, mut receiver) = mpsc::channel::<Vec<u8>>(INPUT_QUEUE_CAPACITY);
        let pty = input.get_ref().as_fd().try_clone_to_owned()?;
        let cancellation = cancellation.clone();
        let session = Arc::new(Self {
            inner: Mutex::new(Inner {
                pty,
                parser: {
                    let (rows, cols) = to_screen_size(DEFAULT_ROWS, DEFAULT_COLS);
                    vt100::Parser::new_with_callbacks(rows, cols, 0, UnmodeledModes::default())
                },
                clients: Vec::new(),
                next_id: 0,
                exit_code: None,
                saw_output: false,
            }),
            delivery: Mutex::new(()),
            input: sender,
        });
        tasks.spawn(cancellation.clone().run_until_cancelled_owned(async move {
            let mut writer = input;
            while let Some(bytes) = receiver.recv().await {
                if writer.write_all(&bytes).await.is_err() || writer.flush().await.is_err() {
                    break;
                }
            }
        }));
        let session_weak = Arc::downgrade(&session);
        tasks.spawn(close_on_cancellation(session_weak, cancellation));
        Ok(session)
    }

    pub(crate) async fn feed_output(&self, bytes: &[u8]) {
        let _delivery = self.delivery.lock().await;
        let clients = {
            let mut inner = self.inner.lock().await;
            if inner.exit_code.is_some() {
                return;
            }
            inner.parser.process(bytes);
            inner.saw_output = true;
            inner
                .clients
                .iter()
                .map(|client| (client.id, client.conn.clone()))
                .collect::<Vec<_>>()
        };
        let output = AgentOutput::Out(bytes.to_vec());
        let mut failed = Vec::new();
        for (id, conn) in clients {
            if conn.write(&output).await.is_err() {
                conn.close();
                failed.push(id);
            }
        }
        if !failed.is_empty() {
            self.inner.lock().await.drop_clients(&failed);
        }
    }

    pub(crate) async fn broadcast_exit(&self, code: i32) {
        let _delivery = self.delivery.lock().await;
        let clients = {
            let mut inner = self.inner.lock().await;
            inner.exit_code = Some(code);
            std::mem::take(&mut inner.clients)
        };
        for client in clients {
            let _ = client.conn.write(&AgentOutput::Exit { code }).await;
            client.conn.close();
        }
    }

    pub(crate) async fn attach_client(&self, conn: &ClientConn) -> Option<u64> {
        let _delivery = self.delivery.lock().await;
        let (id, output, exit) = {
            let mut inner = self.inner.lock().await;
            let id = inner.next_id;
            inner.next_id += 1;
            let output = inner.saw_output.then(|| format_repaint(&inner.parser));
            if let Some(code) = inner.exit_code {
                (id, output, Some(code))
            } else {
                inner.clients.push(Client {
                    id,
                    conn: conn.clone(),
                    size: None,
                });
                (id, output, None)
            }
        };
        if let Some(output) = output
            && conn.write_out_chunks(output.as_bytes()).await.is_err()
        {
            let _ = self.inner.lock().await.remove_client(id);
            return None;
        }
        if let Some(code) = exit
            && conn.write(&AgentOutput::Exit { code }).await.is_err()
        {
            return None;
        }
        if exit.is_some() {
            conn.close();
        }
        Some(id)
    }

    pub(crate) async fn detach_client(&self, id: u64) -> DetachOutcome {
        let _delivery = self.delivery.lock().await;
        let removed = self.inner.lock().await.remove_client(id);
        let Some(client) = removed else {
            return DetachOutcome::Missing;
        };
        let _ = client.conn.write(&AgentOutput::Detached).await;
        client.conn.close();
        DetachOutcome::Detached
    }

    /// Returns how many clients were detached.
    pub(crate) async fn detach_all_clients(&self) -> u64 {
        let _delivery = self.delivery.lock().await;
        let clients = self.inner.lock().await.take_all_clients();
        let detached = clients.len() as u64;
        for client in clients {
            let _ = client.conn.write(&AgentOutput::Detached).await;
            client.conn.close();
        }
        detached
    }

    pub(crate) async fn list_clients(&self) -> Vec<SessionClient> {
        self.inner
            .lock()
            .await
            .clients
            .iter()
            .map(|client| SessionClient {
                id: client.id,
                reported_size: client.size,
            })
            .collect()
    }

    pub(crate) async fn set_client_size(&self, id: u64, requested: TermSize) {
        let Some((rows, cols)) = requested_term_size(requested) else {
            return;
        };
        let mut inner = self.inner.lock().await;
        let Some(client) = inner.clients.iter_mut().find(|client| client.id == id) else {
            return;
        };
        client.size = Some(TermSize { rows, cols });
        inner.apply_shared_size();
    }

    pub(crate) async fn send_input(&self, bytes: &[u8]) -> std::io::Result<()> {
        tokio::time::timeout(CLIENT_WRITE_TIMEOUT, self.input.send(bytes.to_vec()))
            .await
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))?
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::BrokenPipe))
    }

    async fn close_clients(&self) {
        let clients = {
            let mut inner = self.inner.lock().await;
            inner.exit_code.get_or_insert(0);
            std::mem::take(&mut inner.clients)
        };
        for client in clients {
            client.conn.close();
        }
    }
}

async fn close_on_cancellation(session: Weak<Session>, cancellation: CancellationToken) {
    cancellation.cancelled().await;
    if let Some(session) = session.upgrade() {
        session.close_clients().await;
    }
}

impl Inner {
    fn remove_client(&mut self, id: u64) -> Option<Client> {
        let index = self.clients.iter().position(|client| client.id == id)?;
        let client = self.clients.remove(index);
        self.apply_shared_size();
        Some(client)
    }

    fn take_all_clients(&mut self) -> Vec<Client> {
        let clients = std::mem::take(&mut self.clients);
        if !clients.is_empty() {
            self.apply_shared_size();
        }
        clients
    }

    fn drop_clients(&mut self, client_ids: &[u64]) {
        let client_count = self.clients.len();
        self.clients
            .retain(|client| !client_ids.contains(&client.id));
        if self.clients.len() != client_count {
            self.apply_shared_size();
        }
    }

    /// Fits the parser and its terminal to the smallest client, under one lock so they agree.
    fn apply_shared_size(&mut self) {
        let TermSize { rows, cols } = self
            .clients
            .iter()
            .filter_map(|client| client.size)
            .reduce(|size, other| TermSize {
                rows: size.rows.min(other.rows),
                cols: size.cols.min(other.cols),
            })
            .unwrap_or(TermSize {
                rows: DEFAULT_ROWS,
                cols: DEFAULT_COLS,
            });
        let size = to_screen_size(rows, cols);
        if self.parser.screen().size() != size {
            self.parser.set_size(size.0, size.1);
            set_winsize(self.pty.as_fd(), rows, cols);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn create_client_conn(conn: impl Into<OwnedFd>) -> ClientConn {
        ClientConn::from_async(crate::into_async_file(conn).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn draining_ready_output_stops_at_pending_input_or_a_full_buffer() {
        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer.write_all(b"one two three").await.unwrap();
        let mut bytes = [0; 7];
        let first = reader.read(&mut bytes[..4]).await.unwrap();
        let len = drain_ready_output(&mut reader, &mut bytes, first);
        assert_eq!(&bytes[..len], b"one two");

        let first = reader.read(&mut bytes[..1]).await.unwrap();
        let len = drain_ready_output(&mut reader, &mut bytes, first);
        assert_eq!(&bytes[..len], b" three");
        assert_eq!(drain_ready_output(&mut reader, &mut bytes, 0), 0);

        writer.write_all(b"later").await.unwrap();
        assert_eq!(drain_ready_output(&mut reader, &mut bytes, 0), 5);
        assert_eq!(&bytes[..5], b"later");
    }

    fn session() -> (Arc<Session>, AsyncFile) {
        let (input, sink) = std::os::unix::net::UnixStream::pair().unwrap();
        let cancellation = CancellationToken::new();
        let tasks = TaskTracker::new();
        (
            Session::new(
                &tasks,
                crate::into_async_file(input).unwrap(),
                &cancellation,
            )
            .unwrap(),
            crate::into_async_file(sink).unwrap(),
        )
    }

    /// A session on a real terminal, and the workload's end of it.
    fn pty_session() -> (Arc<Session>, pty_process::blocking::Pts) {
        let (pty, pts) = pty_process::blocking::open().unwrap();
        pty.resize(pty_process::Size::new(DEFAULT_ROWS, DEFAULT_COLS))
            .unwrap();
        let session = Session::new(
            &TaskTracker::new(),
            crate::into_async_file(OwnedFd::from(pty)).unwrap(),
            &CancellationToken::new(),
        )
        .unwrap();
        (session, pts)
    }

    async fn resize(session: &Session, id: u64, rows: u16, cols: u16) {
        session.set_client_size(id, TermSize { rows, cols }).await;
    }

    /// The size both the parser and the terminal have.
    async fn shared_size(session: &Session, pts: &pty_process::blocking::Pts) -> (u16, u16) {
        let terminal = rustix::termios::tcgetwinsize(pts).unwrap();
        let parsed = screen_size(session).await;
        assert_eq!((terminal.ws_row, terminal.ws_col), parsed);
        parsed
    }

    fn client() -> (ClientConn, AsyncFile) {
        let (client, agent) = std::os::unix::net::UnixStream::pair().unwrap();
        (
            create_client_conn(agent),
            crate::into_async_file(client).unwrap(),
        )
    }

    /// A client whose small socket buffer stalls on one maximum-size output frame.
    fn stalled_client() -> (ClientConn, AsyncFile) {
        let (client, agent) = std::os::unix::net::UnixStream::pair().unwrap();
        rustix::net::sockopt::set_socket_send_buffer_size(&agent, 4096).unwrap();
        (
            create_client_conn(agent),
            crate::into_async_file(client).unwrap(),
        )
    }

    async fn frame(reader: &mut AsyncFile) -> AgentOutput {
        tokio::time::timeout(
            Duration::from_secs(2),
            terra_protocol::read_frame_async(reader),
        )
        .await
        .expect("timed out waiting for a frame")
        .unwrap()
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn output_reaches_clients_before_exit() {
        let (session, _) = session();
        let (first, mut first_reader) = client();
        let (second, mut second_reader) = client();
        session.attach_client(&first).await.unwrap();
        session.attach_client(&second).await.unwrap();

        session.feed_output(b"last line\n").await;
        session.broadcast_exit(42).await;

        for reader in [&mut first_reader, &mut second_reader] {
            assert_eq!(
                frame(reader).await,
                AgentOutput::Out(b"last line\n".to_vec())
            );
            assert_eq!(frame(reader).await, AgentOutput::Exit { code: 42 });
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn input_reaches_the_pty() {
        let (session, mut input) = session();
        session.send_input(b"q").await.unwrap();
        let mut received = [0];
        tokio::time::timeout(Duration::from_secs(1), input.read_exact(&mut received))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&received, b"q");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn smallest_terminal_controls_the_shared_size() {
        let (session, pts) = pty_session();
        let (first, _first_reader) = client();
        let (second, _second_reader) = client();
        let first = session.attach_client(&first).await.unwrap();
        let second = session.attach_client(&second).await.unwrap();

        resize(&session, first, 50, 200).await;
        assert_eq!(shared_size(&session, &pts).await, (50, 200));
        resize(&session, second, 30, 100).await;
        assert_eq!(shared_size(&session, &pts).await, (30, 100));
        resize(&session, second, 0, 120).await;
        assert_eq!(shared_size(&session, &pts).await, (30, 100));
        assert_eq!(session.detach_client(second).await, DetachOutcome::Detached);
        assert_eq!(shared_size(&session, &pts).await, (50, 200));
        assert_eq!(session.detach_all_clients().await, 1);
        assert_eq!(
            shared_size(&session, &pts).await,
            (DEFAULT_ROWS, DEFAULT_COLS)
        );
    }

    /// A client that died no longer holds the terminal at its size.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_client_dropped_by_a_failed_write_gives_up_its_size() {
        let (session, pts) = pty_session();
        let (large, _large_reader) = client();
        let (small, small_reader) = client();
        let large = session.attach_client(&large).await.unwrap();
        let small = session.attach_client(&small).await.unwrap();
        resize(&session, large, 50, 200).await;
        resize(&session, small, 30, 100).await;
        drop(small_reader);

        session.feed_output(b"x").await;
        assert_eq!(shared_size(&session, &pts).await, (50, 200));
    }

    /// The exit already removed every client, so a connection that closes afterwards must not
    /// shrink the final screen a late client gets.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_detach_after_the_exit_keeps_the_final_screen_size() {
        let (session, pts) = pty_session();
        let (conn, _reader) = client();
        let id = session.attach_client(&conn).await.unwrap();
        resize(&session, id, 50, 200).await;
        session.broadcast_exit(0).await;

        assert_eq!(session.detach_client(id).await, DetachOutcome::Missing);
        assert_eq!(session.detach_all_clients().await, 0);
        assert_eq!(shared_size(&session, &pts).await, (50, 200));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_client_dropped_by_a_failed_repaint_gives_up_its_size() {
        let (session, pts) = pty_session();
        // A screen whose repaint overflows the stalled client's socket buffer.
        session
            .inner
            .lock()
            .await
            .parser
            .screen_mut()
            .set_size(NonZeroU16::new(100).unwrap(), NonZeroU16::new(200).unwrap());
        let bytes = "\x1b[38;2;0;0;0mX\x1b[38;2;255;255;255mX".repeat(10_000);
        session.feed_output(bytes.as_bytes()).await;
        let (stalled, reader) = stalled_client();
        let attach = tokio::spawn({
            let session = session.clone();
            async move { session.attach_client(&stalled).await }
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            while rustix::io::ioctl_fionread(reader.get_ref()).unwrap() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("repaint did not start");
        resize(&session, 0, 30, 100).await;
        assert_eq!(shared_size(&session, &pts).await, (30, 100));

        assert_eq!(attach.await.unwrap(), None);
        assert_eq!(
            shared_size(&session, &pts).await,
            (DEFAULT_ROWS, DEFAULT_COLS)
        );
    }

    async fn screen_size(session: &Session) -> (u16, u16) {
        let (rows, cols) = session.inner.lock().await.parser.screen().size();
        (rows.get(), cols.get())
    }

    /// A client that attaches before any output gets no repaint: an empty screen's repaint only
    /// clears the host terminal, wiping what the user ran before attaching.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn early_client_keeps_its_terminal() {
        let (session, _) = session();
        let (client, mut reader) = client();
        session.attach_client(&client).await.unwrap();
        session.feed_output(b"first").await;
        assert_eq!(
            frame(&mut reader).await,
            AgentOutput::Out(b"first".to_vec())
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn late_client_gets_the_screen_then_exit() {
        let (session, _) = session();
        session.feed_output(b"one-shot\n").await;
        session.broadcast_exit(0).await;
        let (client, mut reader) = client();
        session.attach_client(&client).await.unwrap();

        let AgentOutput::Out(output) = frame(&mut reader).await else {
            panic!("late client did not receive a repaint");
        };
        assert!(String::from_utf8_lossy(&output).contains("one-shot"));
        assert_eq!(frame(&mut reader).await, AgentOutput::Exit { code: 0 });
    }

    /// A reconnecting terminal starts with every mode off, but the program switched its modes on
    /// long ago and will not do so again. Without the paste mode, each pasted line arrives as if
    /// it had been typed and confirmed; without the extended keys, Shift+Enter arrives as Enter.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn late_client_gets_the_modes_the_program_left_on() {
        const SWITCHED_ON: [&str; 9] = [
            "\x1b[?1049h",
            "\x1b[?1h",
            "\x1b=",
            "\x1b[?2004h",
            "\x1b[?1002h",
            "\x1b[?1006h",
            "\x1b[?1004h",
            "\x1b[>4;2m",
            "\x1b[>5u",
        ];
        const SWITCHED_OFF: &str =
            "\x1b[<u\x1b[>4m\x1b[?1004l\x1b[?1006l\x1b[?1002l\x1b[?2004l\x1b>\x1b[?1l\x1b[?1049l";
        let (session, _) = session();
        session.feed_output(SWITCHED_ON.concat().as_bytes()).await;
        let repaint = read_repaint_as_a_late_client(&session).await;
        for mode in SWITCHED_ON {
            assert!(repaint.contains(mode), "{mode:?} missing from {repaint:?}");
        }
        session.feed_output(SWITCHED_OFF.as_bytes()).await;
        let repaint = read_repaint_as_a_late_client(&session).await;
        for mode in SWITCHED_ON {
            assert!(!repaint.contains(mode), "{mode:?} left in {repaint:?}");
        }
    }

    async fn read_repaint_as_a_late_client(session: &Session) -> String {
        let (client, mut reader) = client();
        let id = session.attach_client(&client).await.unwrap();
        let AgentOutput::Out(repaint) = frame(&mut reader).await else {
            panic!("late client did not receive a repaint");
        };
        session.detach_client(id).await;
        String::from_utf8(repaint).unwrap()
    }

    /// A supported 512×1024 attributed screen repaints to more than one
    /// frame's limit, so the repaint goes out as consecutive frames no larger
    /// than `MAX_TERMINAL_CHUNK_BYTES` - as one frame the protocol refused it and
    /// the attaching client received nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_repaint_above_the_frame_limit_is_chunked() {
        let (session, _) = session();
        session.inner.lock().await.parser.screen_mut().set_size(
            NonZeroU16::new(MAX_ROWS).unwrap(),
            NonZeroU16::new(MAX_COLS).unwrap(),
        );
        let cells = usize::from(MAX_ROWS) * usize::from(MAX_COLS);
        let bytes = "\x1b[38;2;0;0;0mX\x1b[38;2;255;255;255mX".repeat(cells / 2);
        session.feed_output(bytes.as_bytes()).await;
        let expected = format_repaint(&session.inner.lock().await.parser);
        assert!(
            expected.len() > (8 << 20),
            "the screen must overflow the frame limit: {}",
            expected.len()
        );
        session.broadcast_exit(0).await;

        let (client, mut reader) = client();
        let attach = tokio::spawn({
            let session = session.clone();
            let client = client.clone();
            async move { session.attach_client(&client).await }
        });
        let mut painted = Vec::new();
        loop {
            match frame(&mut reader).await {
                AgentOutput::Out(chunk) => {
                    assert!(
                        chunk.len() <= terra_protocol::MAX_TERMINAL_CHUNK_BYTES,
                        "{}",
                        chunk.len()
                    );
                    painted.extend_from_slice(&chunk);
                }
                AgentOutput::Exit { code: 0 } => break,
                other => panic!("unexpected frame: {other:?}"),
            }
        }
        assert_eq!(attach.await.unwrap().unwrap(), 0);
        assert_eq!(painted, expected.as_bytes());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_output_waits_for_all_repaint_chunks() {
        let (session, _) = session();
        session
            .inner
            .lock()
            .await
            .parser
            .screen_mut()
            .set_size(NonZeroU16::new(100).unwrap(), NonZeroU16::new(200).unwrap());
        let bytes = "\x1b[38;2;0;0;0mX\x1b[38;2;255;255;255mX".repeat(10_000);
        session.feed_output(bytes.as_bytes()).await;
        let expected = format_repaint(&session.inner.lock().await.parser);
        assert!(expected.len() > terra_protocol::MAX_TERMINAL_CHUNK_BYTES);
        let (client, mut reader) = client();
        let attach = tokio::spawn({
            let session = session.clone();
            async move { session.attach_client(&client).await }
        });
        let AgentOutput::Out(mut painted) = frame(&mut reader).await else {
            panic!("expected repaint");
        };
        let output = tokio::spawn({
            let session = session.clone();
            async move {
                session.feed_output(b"live output").await;
                session.broadcast_exit(0).await;
            }
        });
        while painted.len() < expected.len() {
            let AgentOutput::Out(chunk) = frame(&mut reader).await else {
                panic!("repaint interrupted");
            };
            assert!(chunk.len() <= terra_protocol::MAX_TERMINAL_CHUNK_BYTES);
            painted.extend_from_slice(&chunk);
        }
        assert_eq!(painted, expected.as_bytes());
        assert_eq!(
            frame(&mut reader).await,
            AgentOutput::Out(b"live output".to_vec())
        );
        assert_eq!(frame(&mut reader).await, AgentOutput::Exit { code: 0 });
        assert!(attach.await.unwrap().is_some());
        output.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn detached_clients_receive_their_status_then_eof() {
        let (session, _) = session();
        let (client, mut reader) = client();
        let id = session.attach_client(&client).await.unwrap();

        assert_eq!(session.detach_client(id).await, DetachOutcome::Detached);
        assert_eq!(frame(&mut reader).await, AgentOutput::Detached);
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(2),
                terra_protocol::read_frame_async::<AgentOutput>(&mut reader)
            )
            .await
            .expect("timed out waiting for EOF")
            .unwrap(),
            None
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn detaching_all_removes_every_client() {
        let (session, _) = session();
        let (first, _first_reader) = client();
        let (second, _second_reader) = client();
        session.attach_client(&first).await.unwrap();
        session.attach_client(&second).await.unwrap();

        assert_eq!(session.detach_all_clients().await, 2);
        assert_eq!(session.list_clients().await, []);
        assert_eq!(session.detach_client(99).await, DetachOutcome::Missing);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dead_clients_are_removed_on_the_next_broadcast() {
        let (session, _) = session();
        let (client, reader) = client();
        session.attach_client(&client).await.unwrap();
        drop(reader);

        session.feed_output(b"x").await;
        assert_eq!(session.list_clients().await, []);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn output_after_exit_does_not_change_the_late_repaint() {
        let (session, _) = session();
        session.feed_output(b"before exit\n").await;
        session.broadcast_exit(0).await;
        session.feed_output(b"after exit\n").await;
        let (client, mut reader) = client();
        session.attach_client(&client).await.unwrap();

        let AgentOutput::Out(output) = frame(&mut reader).await else {
            panic!("late client did not receive a repaint");
        };
        assert!(String::from_utf8_lossy(&output).contains("before exit"));
        assert!(!String::from_utf8_lossy(&output).contains("after exit"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unknown_clients_cannot_change_the_shared_size() {
        let (session, _) = session();
        session
            .set_client_size(
                42,
                TermSize {
                    rows: 30,
                    cols: 100,
                },
            )
            .await;
        assert_eq!(screen_size(&session).await, (DEFAULT_ROWS, DEFAULT_COLS));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_input_write_keeps_the_pty_open_for_resizes() {
        let (input, sink) = std::os::unix::net::UnixStream::pair().unwrap();
        let cancellation = CancellationToken::new();
        let tasks = TaskTracker::new();
        let session = Session::new(
            &tasks,
            crate::into_async_file(input).unwrap(),
            &cancellation,
        )
        .unwrap();
        drop(sink);
        loop {
            match session.send_input(b"q").await {
                Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => break,
                Ok(()) => {}
                Err(error) => panic!("unexpected input error: {error}"),
            }
        }
        assert!(rustix::fs::fcntl_getfl(&session.inner.lock().await.pty).is_ok());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_full_input_queue_times_out() {
        let (sink, input) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).unwrap();
        let cancellation = CancellationToken::new();
        let tasks = TaskTracker::new();
        let session = Session::new(
            &tasks,
            crate::into_async_file(input).unwrap(),
            &cancellation,
        )
        .unwrap();
        let bytes = vec![0; 64 << 10];
        loop {
            match session.send_input(&bytes).await {
                Err(error) if error.kind() == std::io::ErrorKind::TimedOut => break,
                Ok(()) => {}
                Err(error) => panic!("unexpected input error: {error}"),
            }
        }
        drop(sink);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancellation_stops_input_and_closes_clients() {
        let (_sink, input) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).unwrap();
        let cancellation = CancellationToken::new();
        let tasks = TaskTracker::new();
        let session = Session::new(
            &tasks,
            crate::into_async_file(input).unwrap(),
            &cancellation,
        )
        .unwrap();
        let (client, mut reader) = client();
        session.attach_client(&client).await.unwrap();
        session.send_input(&vec![0; 1 << 20]).await.unwrap();

        cancellation.cancel();
        tasks.close();
        tokio::time::timeout(Duration::from_secs(1), tasks.wait())
            .await
            .expect("cancellation did not stop session workers");
        assert_eq!(
            session.send_input(b"q").await.unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe
        );
        assert_eq!(
            terra_protocol::read_frame_async::<AgentOutput>(&mut reader)
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stalled_output_does_not_hold_the_session_state_lock() {
        let (session, _) = session();
        let (stalled, reader) = stalled_client();
        session.attach_client(&stalled).await.unwrap();
        let output_session = session.clone();
        let output = tokio::spawn(async move {
            output_session
                .feed_output(&vec![b'x'; terra_protocol::MAX_TERMINAL_CHUNK_BYTES])
                .await;
        });
        // Bytes on the socket mean the parse under `inner` is done and the oversized write has stalled.
        tokio::time::timeout(Duration::from_secs(1), async {
            while rustix::io::ioctl_fionread(reader.get_ref()).unwrap() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("broadcast did not start writing");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), session.list_clients())
                .await
                .is_ok()
        );
        output.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stalled_client_does_not_skip_healthy_output() {
        let (session, _) = session();
        let (stalled, _stalled_reader) = stalled_client();
        let (healthy, mut healthy_reader) = client();
        session.attach_client(&stalled).await.unwrap();
        session.attach_client(&healthy).await.unwrap();

        let bytes = vec![b'x'; terra_protocol::MAX_TERMINAL_CHUNK_BYTES];
        let reading = tokio::spawn(async move { frame(&mut healthy_reader).await });
        session.feed_output(&bytes).await;
        assert_eq!(reading.await.unwrap(), AgentOutput::Out(bytes));
    }
}
