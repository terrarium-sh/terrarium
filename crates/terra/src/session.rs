//! The host end of the agent's ports: how terra reaches one, and how it pumps
//! bytes between that port and the user's terminal.

use crate::state::{BoxRef, Holder};
use crate::sys::{POLL, RawTerminal, input_is_ready, read_input, wait_for_input};
use anyhow::{Context, Result};
use std::io::Write;
use std::time::{Duration, Instant};
use terra_platform::local_socket::AsyncLocalStream;
use terra_protocol::{
    self as protocol, AgentOutput, AgentService, ClientInput, SessionClient, SessionControlReply,
    TermSize,
};

const AGENT_HELLO_WAIT_TIMEOUT: Duration = Duration::from_millis(500);
const CONTROL_READ_TIMEOUT: Duration = Duration::from_secs(1);
const SILENT_BOOT_GRACE: Duration = Duration::from_secs(15);

pub fn read_terminal_size() -> Option<TermSize> {
    let (cols, rows) = crossterm::terminal::size().ok()?;
    (rows > 0 && cols > 0).then_some(TermSize { rows, cols })
}

pub const DEFAULT_TERMINAL_SIZE: TermSize = TermSize { rows: 24, cols: 80 };

/// A control byte, not a bare letter the workload wants.
/// NOTE: Not ESC - every arrow key sends that
pub const DETACH_KEY: u8 = 0x1C;

#[cfg(unix)]
const SHELL_SIGPIPE_STATUS: i32 = 128 + rustix::process::Signal::PIPE.as_raw();
#[cfg(windows)]
const SHELL_SIGPIPE_STATUS: i32 = 1;

pub const DETACH_KEY_NAME: &str = "Ctrl-\\";

#[derive(Debug, PartialEq, Eq)]
pub enum SessionOutcome {
    Detached,
    Exited(i32),
    Closed,
}

/// Connect to the agent and select `service`, returning the stream once the
/// agent's hello has been consumed and the service frame written. Retried until
/// then: the VMM binds the socket before guest PID 1 runs, and a stale socket
/// outlives the stopped VM.
pub async fn connect_to_agent(
    bx: &BoxRef,
    service: AgentService,
    what: &str,
    mut still_waiting: impl FnMut() -> Result<()>,
) -> Result<AsyncLocalStream> {
    let sock = bx.get_dir().join(crate::state::AGENT_SOCKET);
    let mut hint_at = Some(Instant::now() + SILENT_BOOT_GRACE);
    let mut last_connect_error = None;
    loop {
        if hint_at.is_some_and(|at| Instant::now() > at) {
            hint_at = None;
            eprintln!(
                "terra: still waiting for {bx}'s {what} - `{}` shows the guest boot",
                bx.build_box_command("logs --diagnostics --follow")
            );
        }
        if let Err(error) = still_waiting() {
            if let Some(last_connect_error) = last_connect_error {
                return Err(error)
                    .context(format!("last connection attempt: {last_connect_error}"));
            }
            return Err(error);
        }
        match tokio::time::timeout(AGENT_HELLO_WAIT_TIMEOUT, AsyncLocalStream::connect(&sock)).await
        {
            Err(_) => last_connect_error = Some("connection attempt timed out".to_owned()),
            Ok(Err(error)) => last_connect_error = Some(error.to_string()),
            Ok(Ok(mut stream)) => {
                let mut hello = [0; protocol::AGENT_HELLO.len()];
                if tokio::time::timeout(
                    AGENT_HELLO_WAIT_TIMEOUT,
                    tokio::io::AsyncReadExt::read_exact(&mut stream, &mut hello),
                )
                .await
                .is_ok_and(|result| result.is_ok())
                {
                    anyhow::ensure!(
                        hello == protocol::AGENT_HELLO,
                        "the agent in {bx} does not speak this terra's protocol - \
                     `{}` and start it again on this build",
                        bx.build_box_command("stop")
                    );
                    if protocol::write_frame_async(&mut stream, &service)
                        .await
                        .is_ok()
                    {
                        return Ok(stream);
                    }
                }
            }
        }
        tokio::time::sleep(POLL).await;
    }
}

pub async fn connect_to_running_agent(
    bx: &BoxRef,
    verb: &str,
    service: AgentService,
    what: &str,
    timeout: Option<Duration>,
) -> Result<AsyncLocalStream> {
    ensure_running(bx, verb)?;
    wait_for_agent(bx, service, what, timeout, || Ok(())).await
}

pub fn still_serving(bx: &BoxRef, stopped: &str) -> Result<()> {
    anyhow::ensure!(
        bx.ensure_free_or_running()? == Holder::Running,
        "{bx} {stopped}"
    );
    Ok(())
}

fn ensure_running(bx: &BoxRef, verb: &str) -> Result<()> {
    still_serving(
        bx,
        &format!(
            "is not running - `{verb}` needs a running box (`{}` first)",
            bx.build_box_command("-d")
        ),
    )
}

fn ensure_still_running(bx: &BoxRef) -> Result<()> {
    still_serving(bx, "stopped before its agent answered")
}

pub(crate) async fn wait_for_agent(
    bx: &BoxRef,
    service: AgentService,
    what: &str,
    timeout: Option<Duration>,
    mut check_vm: impl FnMut() -> Result<()>,
) -> Result<AsyncLocalStream> {
    let connect = connect_to_agent(bx, service, what, || {
        ensure_still_running(bx)?;
        check_vm()
    });
    let Some(limit) = timeout else {
        return connect.await;
    };
    if !limit.is_zero()
        && let Ok(result) = tokio::time::timeout(limit, connect).await
    {
        return result;
    }
    anyhow::bail!(
        "{bx}'s agent did not answer within --agent-timeout {} (still booting?)",
        humantime::format_duration(limit)
    )
}

/// Sends one session-control request and reads its one reply, named by `reply` in errors.
async fn request_control(
    bx: &BoxRef,
    verb: &str,
    request: &protocol::SessionControlRequest,
    agent_timeout: Option<Duration>,
    reply: &str,
) -> Result<SessionControlReply> {
    let mut stream = connect_to_running_agent(
        bx,
        verb,
        protocol::AgentService::SessionControl,
        "session control service",
        agent_timeout,
    )
    .await?;
    protocol::write_frame_async(&mut stream, request)
        .await
        .with_context(|| format!("asking for {reply}"))?;
    tokio::time::timeout(
        CONTROL_READ_TIMEOUT,
        protocol::read_frame_async::<SessionControlReply>(&mut stream),
    )
    .await
    .map_err(|_| anyhow::anyhow!("reading {reply} timed out"))?
    .with_context(|| format!("reading {reply}"))?
    .with_context(|| format!("{bx} stopped before its agent sent {reply}"))
}

fn answered_another_request(reply: &str) -> anyhow::Error {
    anyhow::anyhow!("the agent answered another request instead of sending {reply}")
}

pub async fn list_clients(
    bx: &BoxRef,
    agent_timeout: Option<Duration>,
) -> Result<Vec<SessionClient>> {
    const REPLY: &str = "the session listing";
    match request_control(
        bx,
        "sessions",
        &protocol::SessionControlRequest::List,
        agent_timeout,
        REPLY,
    )
    .await?
    {
        SessionControlReply::Clients(clients) => Ok(clients),
        SessionControlReply::Detach(_) | SessionControlReply::DetachedAll(_) => {
            Err(answered_another_request(REPLY))
        }
    }
}

pub async fn detach_client(
    bx: &BoxRef,
    client_id: u64,
    agent_timeout: Option<Duration>,
) -> Result<()> {
    const REPLY: &str = "the detach reply";
    match request_control(
        bx,
        "detach",
        &protocol::SessionControlRequest::Detach { id: client_id },
        agent_timeout,
        REPLY,
    )
    .await?
    {
        SessionControlReply::Detach(protocol::DetachOutcome::Detached) => Ok(()),
        SessionControlReply::Detach(protocol::DetachOutcome::Missing) => {
            anyhow::bail!("no client {client_id} is attached to {bx}")
        }
        SessionControlReply::Clients(_) | SessionControlReply::DetachedAll(_) => {
            Err(answered_another_request(REPLY))
        }
    }
}

pub async fn detach_all(bx: &BoxRef, agent_timeout: Option<Duration>) -> Result<u64> {
    const REPLY: &str = "the detach replies";
    match request_control(
        bx,
        "detach",
        &protocol::SessionControlRequest::DetachAll,
        agent_timeout,
        REPLY,
    )
    .await?
    {
        SessionControlReply::DetachedAll(detached) => Ok(detached),
        SessionControlReply::Clients(_) | SessionControlReply::Detach(_) => {
            Err(answered_another_request(REPLY))
        }
    }
}

const CSI: &[u8] = b"\x1b[";
const MAX_EXTENDED_KEY_BYTES: usize = 64;
/// How long a lone Escape waits for the rest of a key sequence that a read may have split.
const ESCAPE_HOLD: Duration = Duration::from_millis(10);

enum ControlKey {
    Press(usize),
    Partial(usize),
}

fn find_control_key(keys: &[u8], key: u8) -> Option<ControlKey> {
    for (at, &byte) in keys.iter().enumerate() {
        if byte == key {
            return Some(ControlKey::Press(at));
        }
        if byte != CSI[0] {
            continue;
        }
        let suffix = &keys[at..];
        if suffix.len() == 1 {
            return Some(ControlKey::Partial(at));
        }
        let Some(sequence) = suffix.strip_prefix(CSI) else {
            continue;
        };
        let max_parameter_bytes = MAX_EXTENDED_KEY_BYTES - CSI.len();
        let length = sequence
            .iter()
            .take(max_parameter_bytes)
            .take_while(|byte| matches!(byte, b'0'..=b'9' | b':' | b';'))
            .count();
        if length == max_parameter_bytes {
            continue;
        }
        let (parameters, rest) = sequence.split_at(length);
        let Some(&end) = rest.first() else {
            return Some(ControlKey::Partial(at));
        };
        if is_extended_control_key(parameters, end, key) {
            return Some(ControlKey::Press(at));
        }
    }
    None
}

/// Kitty sends `CHARACTER;MODIFIERS:EVENT u`, and `modifyOtherKeys` sends `27;MODIFIERS;CHARACTER ~`.
fn is_extended_control_key(parameters: &[u8], end: u8, key: u8) -> bool {
    const CTRL: u32 = 4;
    const CAPS_AND_NUM_LOCK: u32 = 64 | 128;

    let Ok(parameters) = std::str::from_utf8(parameters) else {
        return false;
    };
    let mut fields = parameters.split(';');
    let (character, modifiers, event) = match (end, fields.next(), fields.next(), fields.next()) {
        (b'u', Some(character), Some(modifiers), _) if fields.next().is_none() => {
            let character = character.split(':').next().unwrap_or_default();
            let (modifiers, event) = modifiers.split_once(':').unwrap_or((modifiers, "1"));
            (character, modifiers, event)
        }
        (b'~', Some("27"), Some(modifiers), Some(character)) if fields.next().is_none() => {
            (character, modifiers, "1")
        }
        _ => return false,
    };
    let is_ctrl_alone = modifiers
        .parse::<u32>()
        .ok()
        .and_then(|modifiers| modifiers.checked_sub(1))
        .is_some_and(|modifiers| modifiers & !CAPS_AND_NUM_LOCK == CTRL);
    is_ctrl_alone && character.parse() == Ok(key | 0x40) && matches!(event.parse::<u8>(), Ok(1 | 2))
}

struct StdinKeys {
    detach_key: Option<u8>,
    pending: Vec<u8>,
}

#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
struct ReceivedKeys {
    bytes: Vec<u8>,
    detaches: bool,
}

impl StdinKeys {
    fn new(detach_key: Option<u8>) -> Self {
        Self {
            detach_key,
            pending: Vec::new(),
        }
    }

    fn receive(&mut self, mut bytes: Vec<u8>) -> ReceivedKeys {
        let Some(key) = self.detach_key else {
            return ReceivedKeys {
                bytes,
                detaches: false,
            };
        };
        if self.has_pending() {
            self.pending.append(&mut bytes);
            bytes = std::mem::take(&mut self.pending);
        }
        match find_control_key(&bytes, key) {
            Some(ControlKey::Press(at)) => {
                bytes.truncate(at);
                return ReceivedKeys {
                    bytes,
                    detaches: true,
                };
            }
            Some(ControlKey::Partial(at)) => self.pending = bytes.split_off(at),
            None => {}
        }
        ReceivedKeys {
            bytes,
            detaches: false,
        }
    }

    fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    fn flush(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
    }
}

enum Input {
    Frame(ClientInput),
    Detach,
}

fn send_keys(sender: &tokio::sync::mpsc::Sender<Input>, keys: Vec<u8>) -> bool {
    keys.is_empty()
        || sender
            .blocking_send(Input::Frame(ClientInput::Keys(keys)))
            .is_ok()
}

fn spawn_stdin_reader(escape: Option<u8>, sender: tokio::sync::mpsc::Sender<Input>) {
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut stdin_keys = StdinKeys::new(escape);
        while !sender.is_closed() {
            // Nobody waits for this thread, so input that arrives after the session stays unread.
            let is_ready = if stdin_keys.has_pending() {
                std::thread::sleep(ESCAPE_HOLD);
                input_is_ready(&stdin)
            } else {
                wait_for_input(&stdin)
            };
            if sender.is_closed() {
                return;
            }
            let ReceivedKeys { bytes, detaches } = if is_ready {
                match read_input(&mut stdin) {
                    Ok(input) if input.is_empty() => break,
                    Ok(input) => stdin_keys.receive(input),
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            } else {
                ReceivedKeys {
                    bytes: stdin_keys.flush(),
                    detaches: false,
                }
            };
            if !send_keys(&sender, bytes) {
                return;
            }
            if detaches {
                let _ = sender.blocking_send(Input::Detach);
                return;
            }
        }
        if send_keys(&sender, stdin_keys.flush()) {
            let _ = sender.blocking_send(Input::Frame(ClientInput::Eof));
        }
    });
}

enum PumpResult {
    Exit(i32),
    Detached,
    Closed,
    Sigpipe,
}

impl PumpResult {
    fn into_exec_status(self) -> Result<i32> {
        match self {
            Self::Exit(code) => Ok(code),
            Self::Sigpipe => Ok(SHELL_SIGPIPE_STATUS),
            Self::Detached => anyhow::bail!("the box answered an exec with a detach"),
            Self::Closed => anyhow::bail!("the box stopped before the command finished"),
        }
    }

    fn into_session_outcome(self) -> SessionOutcome {
        match self {
            Self::Exit(code) => SessionOutcome::Exited(code),
            Self::Detached | Self::Sigpipe => SessionOutcome::Detached,
            Self::Closed => SessionOutcome::Closed,
        }
    }
}

async fn output_loop(
    reader: &mut (impl tokio::io::AsyncRead + Unpin),
    out: &mut dyn Write,
    mut err: Option<&mut dyn Write>,
    ctx: &'static str,
) -> Result<PumpResult> {
    loop {
        let (bytes, is_stderr) = match protocol::read_frame_async::<AgentOutput>(reader).await {
            Ok(Some(AgentOutput::Out(bytes))) => (bytes, false),
            Ok(Some(AgentOutput::Err(bytes))) => (bytes, true),
            Ok(Some(AgentOutput::Exit { code })) => return Ok(PumpResult::Exit(code)),
            Ok(Some(AgentOutput::Detached)) => return Ok(PumpResult::Detached),
            Ok(None) => return Ok(PumpResult::Closed),
            Err(error) => return Err(error).context(ctx),
        };
        let sink: &mut dyn Write = match &mut err {
            Some(err) if is_stderr => *err,
            _ => out,
        };
        match sink.write_all(&bytes).and_then(|()| sink.flush()) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {
                return Ok(PumpResult::Sigpipe);
            }
            Err(error) => return Err(error).context("writing the box's output"),
        }
    }
}

async fn input_loop(
    mut writer: impl tokio::io::AsyncWrite + Unpin,
    mut input: tokio::sync::mpsc::Receiver<Input>,
    report_resizes: bool,
) -> Result<PumpResult> {
    let mut input_open = true;
    let mut last_size = None;
    let mut resize = tokio::time::interval(POLL);
    resize.tick().await;
    loop {
        tokio::select! {
            message = input.recv(), if input_open => match message {
                Some(Input::Frame(input)) => protocol::write_frame_async(&mut writer, &input)
                    .await
                    .context("sending terminal input")?,
                Some(Input::Detach) => {
                    let _ = tokio::io::AsyncWriteExt::shutdown(&mut writer).await;
                    return Ok(PumpResult::Detached);
                }
                None => input_open = false,
            },
            _ = resize.tick(), if report_resizes => {
                if let Some(size) = read_terminal_size().filter(|size| Some(*size) != last_size) {
                    last_size = Some(size);
                    protocol::write_frame_async(&mut writer, &ClientInput::Resize(size))
                        .await
                        .context("sending terminal size")?;
                }
            },
            else => std::future::pending::<()>().await,
        }
    }
}

async fn pump_stream(
    mut reader: impl tokio::io::AsyncRead + Unpin,
    writer: impl tokio::io::AsyncWrite + Send + Unpin + 'static,
    input: tokio::sync::mpsc::Receiver<Input>,
    report_resizes: bool,
    out: &mut dyn Write,
    err: Option<&mut dyn Write>,
    ctx: &'static str,
) -> Result<PumpResult> {
    let mut input_loops = tokio::task::JoinSet::new();
    input_loops.spawn(input_loop(writer, input, report_resizes));
    let result = tokio::select! {
        biased;
        result = output_loop(&mut reader, out, err, ctx) => result,
        result = input_loops.join_next() => match result {
            Some(Ok(result)) => result,
            Some(Err(error)) => Err(error).context("joining terminal input worker"),
            None => Err(anyhow::anyhow!("terminal input worker ended unexpectedly")),
        },
    };
    input_loops.shutdown().await;
    result
}

async fn pump_with_input(
    stream: AsyncLocalStream,
    escape: Option<u8>,
    report_resizes: bool,
    err: Option<&mut dyn Write>,
    ctx: &'static str,
) -> Result<PumpResult> {
    let (reader, writer) = tokio::io::split(stream);
    let (input_sender, input) = tokio::sync::mpsc::channel(16);
    spawn_stdin_reader(escape, input_sender);
    pump_stream(
        reader,
        writer,
        input,
        report_resizes,
        &mut std::io::stdout(),
        err,
        ctx,
    )
    .await
}

/// Run one exec to completion and hand back the command's exit status.
///
/// `tty` says the command got a PTY, which is when this end needs raw mode
/// too: without it the local terminal would hold keystrokes until a newline
/// and turn Ctrl-C into a signal for terra itself. A piped exec keeps stderr
/// in its own frame, so redirecting it away still works.
pub async fn pump_exec(stream: AsyncLocalStream, tty: bool) -> Result<i32> {
    let _terminal = if tty {
        HostTerminal::raw()
    } else {
        HostTerminal::stdio()
    };
    pump_with_input(
        stream,
        None,
        tty,
        Some(&mut std::io::stderr()),
        "reading the command's output",
    )
    .await?
    .into_exec_status()
}

pub async fn pump_session(bx: &BoxRef, stream: AsyncLocalStream) -> Result<SessionOutcome> {
    let _terminal = HostTerminal::raw();
    let result = pump_with_input(
        stream,
        Some(DETACH_KEY),
        true,
        None,
        "reading the box's terminal",
    )
    .await
    .with_context(|| {
        format!(
            "lost the session with {bx}; if it still runs, `{}` rejoins it",
            bx.build_box_command("")
        )
    })?;
    Ok(result.into_session_outcome())
}

pub(crate) async fn pump_setup_output(mut stream: AsyncLocalStream) -> Result<()> {
    let runtime = tokio::runtime::Handle::current();
    let (mut sender, result) = tokio::sync::oneshot::channel();
    // A blocked write or terminal reset must not delay the setup deadline or runtime shutdown.
    std::thread::Builder::new()
        .name("setup-output".into())
        .spawn(move || {
            let terminal = HostTerminal::stdio();
            let output = runtime.block_on(async {
                let mut stdout = std::io::stdout().lock();
                tokio::select! {
                    biased;
                    () = sender.closed() => Ok(()),
                    result = output_loop(&mut stream, &mut stdout, None, "reading the setup console") => result.map(drop),
                }
            });
            drop(terminal);
            let _ = sender.send(output);
        })
        .context("starting the setup console writer")?;
    result
        .await
        .context("waiting for the setup console writer")?
}

/// Fixed because a mode query (DECRQM) needs a round trip that not every terminal answers. The
/// reset may undo a user's own setting and pulls an enclosing full-screen program (`vim :!`) off
/// its alternate screen; that is accepted so the shell is usable after a crashed TUI.
const TERMINAL_RESET: &[u8] = concat!(
    "\x1b[?2026l",
    // Entering first gives the leave the current cursor to restore; on the main screen tmux would
    // otherwise restore the cursor its last `?1049h` saved. Each screen has its own keyboard flags.
    "\x1b[?1049h\x1b[=0u\x1b[?1049l",
    "\x1b[?9l\x1b[?1000l\x1b[?1001l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[?1016l",
    "\x1b[?1004l\x1b[?2031l\x1b[?2048l",
    "\x1b[?25h",
    "\x1b[?2004l",
    "\x1b[?1l\x1b>",
    "\x1b[>4m\x1b[=0u",
    "\x1b[?69l\x1b7\x1b[r\x1b8\x1b[?5l\x1b[?7h\x1b[4l\x1b(B\x0f\x1b[0m\x1b[0 q",
)
.as_bytes();

/// The host terminal while it shows a box: reset when dropped.
struct HostTerminal {
    raw_mode: Option<RawTerminal>,
    can_reset_stdout: bool,
}

impl HostTerminal {
    #[must_use]
    fn raw() -> Self {
        let mut terminal = Self::stdio();
        terminal.raw_mode = RawTerminal::enable().ok();
        terminal
    }

    /// Resets only a terminal stdout: a captured exec (`$(terra … exec …)`) would otherwise
    /// reset a terminal stderr on every call.
    #[must_use]
    fn stdio() -> Self {
        Self {
            raw_mode: None,
            can_reset_stdout: interprets_escape_sequences(&std::io::stdout()),
        }
    }
}

impl Drop for HostTerminal {
    fn drop(&mut self) {
        // Left to itself, the field would drop only after the reset below.
        drop(self.raw_mode.take());
        if self.can_reset_stdout {
            let mut stdout = std::io::stdout();
            let _ = stdout
                .write_all(TERMINAL_RESET)
                .and_then(|()| stdout.flush());
        }
    }
}

/// A `TERM=dumb` terminal (Emacs shell-mode) and a legacy Windows console print escape
/// sequences as text. On Windows `supports_ansi` also enables VT processing, though its `TERM`
/// fallback still passes a legacy console with `TERM` set.
fn interprets_escape_sequences(stream: &impl std::io::IsTerminal) -> bool {
    #[cfg(windows)]
    let terminal_supports_ansi = crossterm::ansi_support::supports_ansi();
    #[cfg(not(windows))]
    let terminal_supports_ansi = true;
    stream.is_terminal()
        && std::env::var_os("TERM").is_none_or(|term| term != "dumb")
        && terminal_supports_ansi
}

#[cfg(test)]
mod tests {
    use super::*;
    use terra_platform::local_socket::LocalListener;

    async fn pump_exec_output(
        mut reader: impl tokio::io::AsyncRead + Unpin,
        out: &mut impl Write,
        err: &mut impl Write,
    ) -> Result<i32> {
        output_loop(&mut reader, out, Some(err), "reading the command's output")
            .await?
            .into_exec_status()
    }

    async fn pump_session_output(
        mut reader: impl tokio::io::AsyncRead + Unpin,
        out: &mut impl Write,
    ) -> Result<SessionOutcome> {
        let result = output_loop(&mut reader, out, None, "reading the box's terminal").await?;
        Ok(result.into_session_outcome())
    }

    async fn frame_reader(bytes: Vec<u8>) -> tokio::io::DuplexStream {
        use tokio::io::AsyncWriteExt as _;

        let (mut writer, reader) = tokio::io::duplex(bytes.len().max(1));
        writer.write_all(&bytes).await.unwrap();
        writer.shutdown().await.unwrap();
        reader
    }

    async fn session_output(frames: &[AgentOutput]) -> (SessionOutcome, Vec<u8>) {
        let wire = frames
            .iter()
            .flat_map(|frame| protocol::encode_frame(frame).unwrap())
            .collect();
        let mut shown = Vec::new();
        let outcome = pump_session_output(frame_reader(wire).await, &mut shown)
            .await
            .unwrap();
        (outcome, shown)
    }

    /// A box on disk, held as a running one, with a fake agent bound to its
    /// socket. The fake speaks just enough of the wire for the host's side to
    /// be driven: hello, the `SessionControl` frame, the request the host
    /// actually sends, and the canned reply - so the retry loop, the hello
    /// check, and the frame parsing all run for real.
    fn spawn_fake_agent(
        project_dir: &std::path::Path,
        expected: protocol::SessionControlRequest,
        reply: &SessionControlReply,
    ) -> (
        BoxRef,
        std::fs::File,
        crate::sys::TestHome,
        std::thread::JoinHandle<()>,
    ) {
        let home = crate::sys::TestHome::new();
        let bx = BoxRef::resolve(project_dir, "dev").unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        let lock = bx.lock_run().unwrap();
        BoxRef::mark_running(&lock).unwrap();
        let listener = LocalListener::bind(bx.get_dir().join(crate::state::AGENT_SOCKET)).unwrap();
        let reply = protocol::encode_frame(reply).unwrap();
        let agent = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            conn.write_all(&protocol::AGENT_HELLO).unwrap();
            assert_eq!(
                protocol::read_frame::<protocol::AgentService>(&mut conn).unwrap(),
                Some(protocol::AgentService::SessionControl),
                "the host dialed a different service"
            );
            assert_eq!(
                protocol::read_frame::<protocol::SessionControlRequest>(&mut conn).unwrap(),
                Some(expected),
                "the host sent a different request"
            );
            conn.write_all(&reply).unwrap();
            conn.flush().unwrap();
        });
        (bx, lock, home, agent)
    }

    #[tokio::test]
    async fn an_agent_on_a_different_protocol_is_refused() {
        let current = protocol::AGENT_PROTOCOL_VERSION;
        for version in [current.wrapping_sub(1), current.wrapping_add(1)] {
            let home = crate::sys::TestHome::new();
            let bx = BoxRef::resolve(home.get_path(), "dev").unwrap();
            std::fs::create_dir_all(bx.get_dir()).unwrap();
            let _lock = bx.lock_run().unwrap();
            let listener =
                LocalListener::bind(bx.get_dir().join(crate::state::AGENT_SOCKET)).unwrap();
            let agent = std::thread::spawn(move || {
                let (mut conn, _) = listener.accept().unwrap();
                conn.write_all(&[protocol::AGENT_HELLO[0], version])
                    .unwrap();
            });

            let Err(error) =
                connect_to_agent(&bx, protocol::AgentService::Session, "session", || Ok(())).await
            else {
                panic!("accepted incompatible agent version {version}");
            };
            assert!(
                error
                    .to_string()
                    .contains("does not speak this terra's protocol"),
                "{error}"
            );
            agent.join().unwrap();
        }
    }

    #[tokio::test]
    async fn the_agent_timeout_bounds_a_silent_handshake() {
        let home = crate::sys::TestHome::new();
        let bx = BoxRef::resolve(home.get_path(), "dev").unwrap();
        let lock = bx.lock_run().unwrap();
        BoxRef::mark_running(&lock).unwrap();
        let _listener = LocalListener::bind(bx.get_dir().join(crate::state::AGENT_SOCKET)).unwrap();
        for (limit, printed) in [(Duration::ZERO, "0s"), (Duration::from_millis(25), "25ms")] {
            let error =
                tokio::time::timeout(AGENT_HELLO_WAIT_TIMEOUT, list_clients(&bx, Some(limit)))
                    .await
                    .expect("client waited out the full handshake timeout")
                    .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(&format!("--agent-timeout {printed}")),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn an_agent_that_closes_during_hello_is_retried() {
        let home = crate::sys::TestHome::new();
        let bx = BoxRef::resolve(home.get_path(), "dev").unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        let listener = LocalListener::bind(bx.get_dir().join(crate::state::AGENT_SOCKET)).unwrap();
        let agent = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            conn.write_all(&protocol::AGENT_HELLO[..1]).unwrap();
        });
        let mut attempts = 0;
        let Err(error) = connect_to_agent(&bx, protocol::AgentService::Session, "session", || {
            attempts += 1;
            anyhow::ensure!(attempts < 2, "connection retried");
            Ok(())
        })
        .await
        else {
            panic!("partial hello must be retried");
        };
        assert_eq!(error.to_string(), "connection retried");
        agent.join().unwrap();
    }

    /// `terra <box> sessions` reads the roster the agent sends, including
    /// clients that reported no terminal size.
    #[tokio::test]
    async fn list_clients_parses_the_roster_and_keeps_nosize_clients() {
        let dir = tempfile::tempdir().unwrap();
        let clients = vec![
            SessionClient {
                id: 0,
                reported_size: Some(TermSize {
                    rows: 30,
                    cols: 100,
                }),
            },
            SessionClient {
                id: 1,
                reported_size: None,
            },
        ];
        let (bx, _lock, _home, agent) = spawn_fake_agent(
            dir.path(),
            protocol::SessionControlRequest::List,
            &SessionControlReply::Clients(clients.clone()),
        );
        assert_eq!(list_clients(&bx, None).await.unwrap(), clients);
        agent.join().unwrap();
    }

    /// A detach answered with another request's reply is a protocol fault, not a detach - even
    /// an empty listing, the reply closest in shape to a successful detach.
    #[tokio::test]
    async fn detach_refuses_another_requests_reply() {
        let dir = tempfile::tempdir().unwrap();
        let (bx, _lock, _home, agent) = spawn_fake_agent(
            dir.path(),
            protocol::SessionControlRequest::Detach { id: 9 },
            &SessionControlReply::Clients(Vec::new()),
        );
        let error = detach_client(&bx, 9, None).await.unwrap_err();
        assert!(
            error.to_string().contains("answered another request"),
            "{error:#}"
        );
        agent.join().unwrap();
    }

    /// The guest answers a detach of a client that was never there with
    /// `Missing`, and the host says so rather than pretending the cleanup
    /// happened.
    #[tokio::test]
    async fn detach_client_reports_missing() {
        let dir = tempfile::tempdir().unwrap();
        let (bx, _lock, _home, agent) = spawn_fake_agent(
            dir.path(),
            protocol::SessionControlRequest::Detach { id: 9 },
            &SessionControlReply::Detach(protocol::DetachOutcome::Missing),
        );
        let err = detach_client(&bx, 9, None).await.unwrap_err().to_string();
        assert!(err.contains("no client 9"), "{err}");
        assert!(err.contains("dev"), "{err}");
        agent.join().unwrap();
    }

    /// `detach --all` counts what the guest dropped - the number `terra`
    /// prints.
    #[tokio::test]
    async fn detach_all_counts_the_detached() {
        let dir = tempfile::tempdir().unwrap();
        let (bx, _lock, _home, agent) = spawn_fake_agent(
            dir.path(),
            protocol::SessionControlRequest::DetachAll,
            &SessionControlReply::DetachedAll(2),
        );
        assert_eq!(detach_all(&bx, None).await.unwrap(), 2);
        agent.join().unwrap();
    }

    /// An empty session is answered with a count of zero - nothing dropped is
    /// still an honest answer, not an error.
    #[tokio::test]
    async fn detach_all_on_an_empty_session_counts_zero() {
        let dir = tempfile::tempdir().unwrap();
        let (bx, _lock, _home, agent) = spawn_fake_agent(
            dir.path(),
            protocol::SessionControlRequest::DetachAll,
            &SessionControlReply::DetachedAll(0),
        );
        assert_eq!(detach_all(&bx, None).await.unwrap(), 0);
        agent.join().unwrap();
    }

    /// The one answer a stopped box has: the verb names the live agent as the
    /// thing the box has to be booted for, the same message every agent-bound
    /// verb gives, so a script sees one spelling of "not running".
    #[tokio::test]
    async fn a_stopped_box_refuses_sessions_and_detach() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::sys::TestHome::new();
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();

        let err = list_clients(&bx, None).await.unwrap_err().to_string();
        assert!(err.contains("is not running"), "{err}");
        assert!(err.contains(&bx.build_box_command("-d")), "{err}");
        assert!(detach_client(&bx, 1, None).await.is_err());
        assert!(detach_all(&bx, None).await.is_err());
    }

    /// A sink whose every write fails.
    struct FailingSink(std::io::ErrorKind);
    const CLOSED_PIPE: FailingSink = FailingSink(std::io::ErrorKind::BrokenPipe);
    impl Write for FailingSink {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from(self.0))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Ordinary clients must not attach to a setup VM as though it were a running workload.
    #[test]
    fn a_box_mid_setup_is_refused_rather_than_waited_on() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::sys::TestHome::new();
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        let lock = bx.lock_run().unwrap();
        assert_eq!(
            ensure_running(&bx, "exec").unwrap_err().to_string(),
            bx.another_command_holds_it().to_string()
        );

        BoxRef::mark_running(&lock).unwrap();
        assert!(ensure_running(&bx, "exec").is_ok());
        assert!(
            ensure_still_running(&bx).is_ok(),
            "a served box is waited on"
        );

        BoxRef::mark_setting_up(&lock).unwrap();
        for verb in ["exec", "put", "get"] {
            let err = ensure_running(&bx, verb).unwrap_err().to_string();
            assert_eq!(err, bx.setup_holds_it().to_string(), "{verb}");
        }
        let err = ensure_still_running(&bx)
            .expect_err("a setup that took the box mid-wait was waited out")
            .to_string();
        assert_eq!(err, bx.setup_holds_it().to_string());

        drop(lock);
        // The lock's release is deferred while a concurrently forked test
        // child holds the pid-file fd between its fork and its exec; wait the
        // microseconds out so the box reads as stopped.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        assert!(bx.wait_until_free(deadline).unwrap());
        let err = ensure_still_running(&bx).unwrap_err().to_string();
        assert!(err.contains("stopped before its agent answered"), "{err}");
    }

    /// `terra exec … | head -1` closes this end's stdout while the guest
    /// command keeps writing. Rust ignores SIGPIPE, so the write just fails -
    /// and the failure used to be discarded, which left the pump copying a
    /// stream nobody reads until the command happened to finish: `tail -f`
    /// through a pipe hung forever. The status is the one a shell reports for
    /// a command SIGPIPE took.
    #[tokio::test]
    async fn an_exec_whose_reader_left_ends_rather_than_pumping_into_a_closed_pipe() {
        // More output than any reader took, and no exit frame within it: only
        // noticing the closed sink can end this.
        let flood = |make_output: fn(Vec<u8>) -> AgentOutput| -> Vec<u8> {
            std::iter::repeat_with(|| {
                protocol::encode_frame(&make_output(b"tick\n".to_vec())).unwrap()
            })
            .take(64)
            .flatten()
            .collect()
        };

        let status = pump_exec_output(
            frame_reader(flood(AgentOutput::Out)).await,
            &mut { CLOSED_PIPE },
            &mut Vec::new(),
        )
        .await
        .unwrap();
        assert_eq!(status, SHELL_SIGPIPE_STATUS);
        // stderr is the same pipe under `2>&1 | head`, so it ends the same way.
        let status = pump_exec_output(
            frame_reader(flood(AgentOutput::Err)).await,
            &mut Vec::new(),
            &mut { CLOSED_PIPE },
        )
        .await
        .unwrap();
        assert_eq!(status, SHELL_SIGPIPE_STATUS);

        // A reader that is still there gets everything, and the command's own
        // status - which is what must not be replaced by the one above.
        let mut out = Vec::new();
        let mut err = Vec::new();
        let wire: Vec<u8> = [
            AgentOutput::Out(b"built\n".to_vec()),
            AgentOutput::Err(b"warned\n".to_vec()),
            AgentOutput::Exit { code: 3 },
        ]
        .iter()
        .flat_map(|f| protocol::encode_frame(f).unwrap())
        .collect();
        let status = pump_exec_output(frame_reader(wire).await, &mut out, &mut err)
            .await
            .unwrap();
        assert_eq!(
            (status, out.as_slice(), err.as_slice()),
            (3, &b"built\n"[..], &b"warned\n"[..])
        );
    }

    /// A session's reader can leave too (`terra dev | tee log`, and tee died),
    /// and the pump used to swallow the failed write and keep copying a
    /// stream nobody reads until the workload ended: the same hang the exec
    /// pump refuses, fixed there and not here. The reader leaving is this
    /// client leaving, so the session detaches and the box keeps running.
    #[tokio::test]
    async fn a_session_whose_reader_left_detaches_rather_than_pumping_forever() {
        // No exit frame within it: only noticing the closed sink can end this.
        let flood: Vec<u8> = std::iter::repeat_with(|| {
            protocol::encode_frame(&AgentOutput::Out(b"tick\n".to_vec())).unwrap()
        })
        .take(64)
        .flatten()
        .collect();
        let outcome = pump_session_output(frame_reader(flood).await, &mut { CLOSED_PIPE })
            .await
            .unwrap();
        assert_eq!(outcome, SessionOutcome::Detached);
    }

    /// Only a departed reader is a SIGPIPE; a full disk behind a redirect fails the command.
    #[tokio::test]
    async fn an_output_error_other_than_a_broken_pipe_is_returned() {
        let full = std::io::ErrorKind::StorageFull;
        for frame in [AgentOutput::Out, AgentOutput::Err] {
            let wire = protocol::encode_frame(&frame(b"tick\n".to_vec())).unwrap();
            let error = pump_exec_output(
                frame_reader(wire).await,
                &mut FailingSink(full),
                &mut FailingSink(full),
            )
            .await
            .unwrap_err();
            let kind = error
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind);
            assert_eq!(kind, Some(full), "{error:#}");
        }
    }

    /// A program that asked for extended keys must not take the detach key away. Only a press or
    /// repeat of Ctrl and that key counts, with Caps Lock or Num Lock on or off.
    #[test]
    fn the_detach_key_is_found_even_when_split_between_reads() {
        for press in [
            "\x1c",
            "\x1b[92;5u",
            "\x1b[92;5:1u",
            "\x1b[92;5:01u",
            "\x1b[92;5:2u",
            "\x1b[92;69u",
            "\x1b[92;133u",
            "\x1b[92:124:92;5;28u",
            "\x1b[27;5;92~",
        ] {
            for split in 0..=press.len() {
                let mut stdin_keys = StdinKeys::new(Some(DETACH_KEY));
                let (first, rest) = press.split_at(split);
                let input = if rest.is_empty() {
                    format!("a\x1b[A{first}b")
                } else {
                    format!("a\x1b[A{first}")
                };
                let ReceivedKeys { bytes, detaches } = stdin_keys.receive(input.into_bytes());
                assert_eq!(bytes, b"a\x1b[A", "{press:?} split at {split}");
                assert_eq!(detaches, rest.is_empty(), "{press:?} split at {split}");
                if !rest.is_empty() {
                    let input = format!("{rest}b");
                    assert_eq!(
                        stdin_keys.receive(input.into_bytes()),
                        ReceivedKeys {
                            bytes: Vec::new(),
                            detaches: true,
                        }
                    );
                }
            }
        }
    }

    /// Escape, malformed sequences, and other keys pass through byte for byte, across any split.
    #[test]
    fn other_terminal_input_passes_through() {
        for other in [
            "",
            "\\",
            "\x1b",
            "\x1b[",
            "\x1b[92;5",
            "\x1b[92u",
            "\x1b[92;0u",
            "\x1b[92;5:u",
            "\x1b[92;5:0u",
            "\x1b[92;5:3u",
            "\x1b[92;5:03u",
            "\x1b[92;5:4u",
            "\x1b[92;5:1:3u",
            "\x1b[92;1u",
            "\x1b[92;6u",
            "\x1b[92;7u",
            "\x1b[93;5u",
            "\x1b[348;5u",
            "\x1b[13;2u",
            "\x1b[92;5~",
            "\x1b[27;5:1;92~",
            "\x1b[27;5;93~",
            "\x1b[92;99999999999u",
            "\x1b[92;5;28;28u",
            "[92;5u",
        ] {
            for split in 0..=other.len() {
                let mut stdin_keys = StdinKeys::new(Some(DETACH_KEY));
                let (first, rest) = other.as_bytes().split_at(split);
                let ReceivedKeys {
                    bytes: mut output,
                    detaches: detached_first,
                } = stdin_keys.receive(first.to_vec());
                let rest = stdin_keys.receive(rest.to_vec());
                output.extend(rest.bytes);
                output.extend(stdin_keys.flush());
                assert!(
                    !detached_first && !rest.detaches,
                    "{other:?} split at {split}"
                );
                assert_eq!(output, other.as_bytes(), "{other:?} split at {split}");
            }
        }
    }

    /// A poll timeout or EOF sends the pending prefix, and ordinary input never waits for it.
    #[test]
    fn a_partial_escape_is_flushed_once() {
        for suffix in ["\x1b", "\x1b[", "\x1b[92;5"] {
            let mut stdin_keys = StdinKeys::new(Some(DETACH_KEY));
            assert_eq!(
                stdin_keys.receive(format!("input{suffix}").into_bytes()),
                ReceivedKeys {
                    bytes: b"input".to_vec(),
                    detaches: false,
                }
            );
            assert_eq!(stdin_keys.flush(), suffix.as_bytes());
            assert_eq!(
                stdin_keys.receive(b"u".to_vec()),
                ReceivedKeys {
                    bytes: b"u".to_vec(),
                    detaches: false,
                }
            );
            assert_eq!(stdin_keys.flush(), b"");
        }
    }

    #[test]
    fn an_overlong_sequence_passes_through_without_remaining_pending() {
        let mut stdin_keys = StdinKeys::new(Some(DETACH_KEY));
        let mut sequence = b"\x1b[92;5;".to_vec();
        sequence.resize(MAX_EXTENDED_KEY_BYTES - 1, b'1');
        assert_eq!(
            stdin_keys.receive(sequence.clone()),
            ReceivedKeys {
                bytes: Vec::new(),
                detaches: false,
            }
        );
        sequence.push(b'1');
        assert_eq!(
            stdin_keys.receive(b"1".to_vec()),
            ReceivedKeys {
                bytes: sequence,
                detaches: false,
            }
        );
        assert_eq!(stdin_keys.flush(), b"");
    }

    #[test]
    fn input_without_a_detach_key_passes_through_immediately() {
        let mut stdin_keys = StdinKeys::new(None);
        let input = b"\x1c\x1b[92;5u\x1b".to_vec();
        assert_eq!(
            stdin_keys.receive(input.clone()),
            ReceivedKeys {
                bytes: input,
                detaches: false,
            }
        );
        assert_eq!(stdin_keys.flush(), b"");
    }

    #[test]
    fn the_escape_key_is_named_the_way_a_terminal_spells_it() {
        assert_eq!(DETACH_KEY_NAME, "Ctrl-\\");
        assert_ne!(DETACH_KEY, 0x1B);
    }

    /// A session ends on the workload's status, and the difference between
    /// hearing one and not hearing one is what a joiner exits with: a box that
    /// finished is not the same event as a VM that was killed under it, and a
    /// bare EOF used to be the only spelling of both.
    #[tokio::test]
    async fn a_session_ends_on_the_status_it_was_given_or_says_it_never_got_one() {
        let (outcome, shown) = session_output(&[
            AgentOutput::Out(b"building\n".to_vec()),
            AgentOutput::Exit { code: 3 },
        ])
        .await;
        assert_eq!(outcome, SessionOutcome::Exited(3));
        assert_eq!(shown, b"building\n", "the terminal output must still land");

        assert_eq!(
            session_output(&[AgentOutput::Exit { code: 0 }]).await.0,
            SessionOutcome::Exited(0)
        );

        assert_eq!(session_output(&[]).await.0, SessionOutcome::Closed);
        assert_eq!(
            session_output(&[AgentOutput::Out(b"half a boot\n".to_vec())])
                .await
                .0,
            SessionOutcome::Closed
        );

        let mut truncated =
            protocol::encode_frame(&AgentOutput::Out(b"0123456789".to_vec())).unwrap();
        truncated.truncate(7);
        assert!(
            pump_session_output(frame_reader(truncated).await, &mut Vec::new())
                .await
                .is_err(),
            "a truncated frame must not read as a clean end"
        );
    }

    /// `terra <box> detach` drops the client from the agent's side: the frame
    /// it sends turns the EOF that follows into a detach, so the kicked
    /// terminal reads "detached, box keeps running" rather than "box died" -
    /// the same outcome as the detach key, and what lets a script tell the two
    /// apart. An exec is never detached, so there the frame is a protocol
    /// error.
    #[tokio::test]
    async fn a_detach_frame_ends_the_session_as_a_detach() {
        let wire: Vec<u8> = [AgentOutput::Out(b"bye\n".to_vec()), AgentOutput::Detached]
            .iter()
            .flat_map(|f| protocol::encode_frame(f).unwrap())
            .collect();
        let mut shown = Vec::new();
        let outcome = pump_session_output(frame_reader(wire).await, &mut shown)
            .await
            .unwrap();
        assert_eq!(outcome, SessionOutcome::Detached);
        assert_eq!(
            shown, b"bye\n",
            "the output before the detach must still land"
        );

        let err = pump_exec_output(
            frame_reader(protocol::encode_frame(&AgentOutput::Detached).unwrap()).await,
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("detach"), "{err}");
    }

    #[tokio::test]
    async fn input_keeps_a_fragmented_output_frame_intact() {
        use tokio::io::AsyncWriteExt as _;

        let (host, mut peer) = tokio::io::duplex(1024);
        let (reader, writer) = tokio::io::split(host);
        let (input_sender, input) = tokio::sync::mpsc::channel(1);
        let (fragment_sent, fragment_seen) = tokio::sync::oneshot::channel();
        let peer_task = tokio::spawn(async move {
            let output = protocol::encode_frame(&AgentOutput::Out(b"hello\n".to_vec())).unwrap();
            peer.write_all(&output[..2]).await.unwrap();
            fragment_sent.send(()).unwrap();
            assert_eq!(
                protocol::read_frame_async(&mut peer).await.unwrap(),
                Some(ClientInput::Keys(b"input".to_vec()))
            );
            peer.write_all(&output[2..]).await.unwrap();
            protocol::write_frame_async(&mut peer, &AgentOutput::Exit { code: 7 })
                .await
                .unwrap();
        });
        fragment_seen.await.unwrap();
        input_sender
            .send(Input::Frame(ClientInput::Keys(b"input".to_vec())))
            .await
            .unwrap();

        let mut shown = Vec::new();
        assert!(matches!(
            pump_stream(
                reader,
                writer,
                input,
                false,
                &mut shown,
                None,
                "reading output"
            )
            .await,
            Ok(PumpResult::Exit(7))
        ));
        assert_eq!(shown, b"hello\n");
        peer_task.await.unwrap();
    }

    #[tokio::test]
    async fn exit_stops_a_writer_blocked_by_full_input() {
        let (host, mut peer) = tokio::io::duplex(1);
        let (reader, writer) = tokio::io::split(host);
        let (input_sender, input) = tokio::sync::mpsc::channel(1);
        input_sender
            .send(Input::Frame(ClientInput::Keys(vec![0; 1024])))
            .await
            .unwrap();
        let (can_exit, wait_for_input) = tokio::sync::oneshot::channel();
        let producer = async move {
            tokio::task::yield_now().await;
            input_sender
                .send(Input::Frame(ClientInput::Keys(vec![1; 1024])))
                .await
                .unwrap();
            can_exit.send(()).unwrap();
            input_sender
                .send(Input::Frame(ClientInput::Keys(vec![2; 1024])))
                .await
        };
        let peer_task = async move {
            wait_for_input.await.unwrap();
            protocol::write_frame_async(&mut peer, &AgentOutput::Exit { code: 0 })
                .await
                .unwrap();
        };
        let mut shown = Vec::new();
        let complete = tokio::time::timeout(Duration::from_secs(1), async {
            let (result, producer, peer) = tokio::join!(
                pump_stream(
                    reader,
                    writer,
                    input,
                    false,
                    &mut shown,
                    None,
                    "reading output"
                ),
                producer,
                peer_task,
            );
            (result, producer, peer)
        })
        .await
        .expect("exit did not stop the blocked input writer");

        assert!(matches!(complete.0, Ok(PumpResult::Exit(0))));
        assert!(complete.1.is_err());
    }
}
