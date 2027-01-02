//! Booting a prepared box into its VM process.

use crate::cli::BootArgs;
use crate::recipe::{Mount, Network, Recipe};
use crate::session::{self, DETACH_KEY_NAME, SessionOutcome, pump_session};
use crate::state::BoxRef;
use crate::sys::{self, KILL_REAP_WAIT};
use anyhow::{Context, Result};
use std::fs::File;
use std::future::Future;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, ExitCode, ExitStatus};
use std::time::{Duration, Instant};

/// The background VM process's own first argv: `terra __vm <dir>` skips the
/// command line and takes its boot off stdin.
pub const VM_PROCESS_FLAG_ARG: &str = "__vm";

pub(super) const VM_STARTUP_TIMEOUT: Duration =
    Duration::from_secs(terra_runtime::orchestration::GUEST_BOOT_TIMEOUT.as_secs() + 30);
const CONSOLE_DRAIN_WAIT: Duration = Duration::from_secs(2);
const MAX_BOOT_SPEC_BYTES: u64 = 64 << 20;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct BootSpec {
    pub recipe: Recipe,
    pub project_dir: PathBuf,
    pub root: bool,
    pub mode: terra_protocol::PlanMode,
    pub foreground: bool,
    /// Set by the supervisor once it started the network broker.
    pub broker_listeners: Option<Vec<terra_network::config::PublishedListener>>,
}

impl BootSpec {
    pub(super) fn active_mounts(&self) -> &[Mount] {
        match self.mode {
            terra_protocol::PlanMode::Setup => &self.recipe.setup.mounts,
            terra_protocol::PlanMode::Run => &self.recipe.workload.mounts,
        }
    }

    pub(crate) fn active_network(&self) -> &Network {
        match self.mode {
            terra_protocol::PlanMode::Setup => &self.recipe.setup.network,
            terra_protocol::PlanMode::Run => &self.recipe.workload.network,
        }
    }

    pub(crate) fn new(
        recipe: Recipe,
        project_dir: PathBuf,
        mode: terra_protocol::PlanMode,
    ) -> Self {
        Self {
            recipe,
            project_dir,
            root: false,
            mode,
            foreground: false,
            broker_listeners: None,
        }
    }

    pub fn resolve(recipe: Recipe, args: &BootArgs, project_dir: PathBuf, boot: BootMode) -> Self {
        Self {
            root: args.root,
            foreground: boot == BootMode::Foreground,
            ..Self::new(recipe, project_dir, terra_protocol::PlanMode::Run)
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum BootMode {
    Foreground,
    Detached,
    DetachedWithJoin,
}

pub async fn start(
    spec: &BootSpec,
    bx: &BoxRef,
    boot: BootMode,
    run_lock: File,
    agent_timeout: Option<Duration>,
) -> Result<ExitCode> {
    match boot {
        BootMode::Detached => spawn_detached(bx, spec, run_lock).await,
        BootMode::Foreground => {
            eprintln!(
                "terra: starting {bx} in the foreground; `{}` stops it",
                bx.build_box_command("stop")
            );
            print_mount_summary(spec.active_mounts());
            spawn_foreground(bx, spec, run_lock, agent_timeout).await
        }
        BootMode::DetachedWithJoin => spawn_and_attach(bx, spec, run_lock, agent_timeout).await,
    }
}

/// Join a running box's multiplexed terminal; the detach key detaches without
/// stopping the workload.
pub async fn attach(bx: &BoxRef, agent_timeout: Option<Duration>) -> Result<ExitCode> {
    finish_session(bx, &pump_box_console(bx, agent_timeout).await?, None)
}

/// Boots the isolated VM that prepares the root image.
/// The caller keeps its lock while the isolated setup VM uses a duplicate.
pub async fn run_setup_vm(
    recipe: &Recipe,
    bx: &BoxRef,
    lock: &File,
    timeout: Option<Duration>,
) -> Result<()> {
    let setup_spec = BootSpec::new(
        recipe.clone(),
        bx.get_project_dir().to_path_buf(),
        terra_protocol::PlanMode::Setup,
    );
    eprintln!("terra: preparing {bx} in an isolated VM");
    let vm = spawn_vm_process(bx, &setup_spec, lock)?;
    wait_for_setup_vm(bx, vm, timeout).await
}

async fn wait_for_setup_vm(
    bx: &BoxRef,
    LaunchedVm { mut child, _guard }: LaunchedVm,
    timeout: Option<Duration>,
) -> Result<()> {
    let deadline = Instant::now() + VM_STARTUP_TIMEOUT;
    let mut opened_console = false;
    let output = async {
        let stream =
            session::connect_to_agent(bx, terra_protocol::AgentService::Session, "setup", || {
                anyhow::ensure!(
                    child.try_wait()?.is_none(),
                    "the setup VM stopped before opening its console"
                );
                anyhow::ensure!(
                    Instant::now() < deadline,
                    "timed out opening the setup VM console"
                );
                Ok(())
            })
            .await?;
        opened_console = true;
        session::pump_setup_output(stream).await?;
        crate::process::exited(&child)?.await;
        anyhow::Ok(())
    };
    let output = if let Some(timeout) = timeout {
        let Ok(output) = tokio::time::timeout(timeout, output).await else {
            kill_and_reap_vm(child).context("stopping the setup VM after its --timeout")?;
            anyhow::bail!(
                "setup did not finish within --timeout {} - retry `{}` \
                 with a longer timeout or omit --timeout",
                humantime::format_duration(timeout),
                bx.build_box_command("setup"),
            );
        };
        output
    } else {
        output.await
    };
    let exit = if output.is_err() {
        kill_and_reap_vm(child).context("stopping the setup VM after a console error")?
    } else {
        VmExit::Exited(child.wait().context("waiting for the setup VM")?)
    };
    if exit.status().success() && output.is_ok() {
        return Ok(());
    }
    let advice = if opened_console && output.is_err() {
        format!(
            "lost the setup VM console - retry `{}`",
            bx.build_box_command("setup")
        )
    } else if let Some(signal) = exit.external_signal() {
        format!(
            "the setup VM was killed (signal {signal}) - retry `{}`",
            bx.build_box_command("setup")
        )
    } else if !opened_console {
        format!(
            "could not open the setup VM console - retry `{}`",
            bx.build_box_command("setup"),
        )
    } else {
        format!(
            "setup failed - fix the recipe, then run `{}` again",
            bx.build_box_command("setup"),
        )
    };
    let message = format!("{advice}; {}", describe_boot_logs(bx));
    match output {
        Err(error) => Err(error.context(message)),
        Ok(()) => Err(anyhow::Error::msg(message)),
    }
}

pub async fn run_vm_process(dir: PathBuf, is_at_a_terminal: bool) -> Result<ExitCode> {
    sys::validate_host_root()?;
    // A real child's stdin is the parent's pipe; a person who typed `terra
    // __vm` at a shell would otherwise sit in a silent read of their terminal.
    anyhow::ensure!(
        !is_at_a_terminal,
        "`terra {VM_PROCESS_FLAG_ARG}` is terra's own spelling of the background VM process - \
         it is spawned by a boot, not typed (`terra <box> -d` starts one)"
    );
    let spec = read_boot_spec(std::io::stdin().lock())?;
    let bx = BoxRef::from_state_dir(dir, &spec.project_dir);
    // The box arrives already locked, on a descriptor the boot dup'd into
    // place: nothing is taken here, so there is no race to lose and no window
    // in which a second terra could boot over this box.
    let _lock = sys::claim_inherited_lock(&bx.get_dir().join(crate::state::PID_FILE)).context(
        "no run lock was handed to this process - a VM process is spawned by a boot, \
         not started by hand",
    )?;
    crate::vm::run(&spec, &bx, write_agent_ready).await
}

async fn pump_box_console(bx: &BoxRef, agent_timeout: Option<Duration>) -> Result<SessionOutcome> {
    let stream = session::wait_for_agent(
        bx,
        terra_protocol::AgentService::Session,
        "session",
        agent_timeout,
        || Ok(()),
    )
    .await?;
    pump_session(bx, stream).await
}

async fn supervise_foreground(
    bx: &BoxRef,
    vm: impl std::future::Future<Output = Result<ExitCode>>,
    console: impl std::future::Future<Output = Result<SessionOutcome>>,
) -> Result<ExitCode> {
    tokio::pin!(vm, console);
    tokio::select! {
        result = &mut vm => {
            let status = result?;
            let _ = tokio::time::timeout(CONSOLE_DRAIN_WAIT, &mut console).await;
            Ok(status)
        }
        result = &mut console => {
            match result {
                Ok(SessionOutcome::Detached) => eprintln!("terra: console detached; {bx} still runs under this foreground command"),
                Ok(SessionOutcome::Exited(_) | SessionOutcome::Closed) => {}
                Err(error) => eprintln!("terra: console failed: {}; {bx} still runs under this foreground command", crate::render::render_error(&error)),
            }
            vm.await
        }
    }
}

fn print_mount_summary(mounts: &[Mount]) {
    if mounts.is_empty() {
        eprintln!("terra: mounts: none (no host filesystem in the sandbox)");
    } else {
        for mount in mounts {
            eprintln!("terra: mount: {}", crate::render::format_mount_line(mount));
        }
    }
}

/// Spawn the VM and attach to its console. This process is only the
/// session's first client - but it is still the child's parent, so the
/// workload's exit code comes through unless you detach.
async fn spawn_and_attach(
    bx: &BoxRef,
    spec: &BootSpec,
    run_lock: File,
    agent_timeout: Option<Duration>,
) -> Result<ExitCode> {
    eprintln!(
        "terra: starting {bx} - {DETACH_KEY_NAME} detaches, `{}` stops it",
        bx.build_box_command("stop")
    );
    print_mount_summary(spec.active_mounts());
    let LaunchedVm { mut child, _guard } = spawn_vm_process(bx, spec, &run_lock)?;
    // The child owns the lock from here on; a copy held by this client would
    // keep the box reading as running, VM or no VM.
    drop(run_lock);

    let deadline = Instant::now() + VM_STARTUP_TIMEOUT;
    let joined = session::wait_for_agent(
        bx,
        terra_protocol::AgentService::Session,
        "session",
        agent_timeout,
        || {
            anyhow::ensure!(
                Instant::now() < deadline,
                "timed out opening the VM console"
            );
            anyhow::ensure!(
                child.try_wait().context("checking on the VM")?.is_none(),
                "{bx} stopped before it had a session to join"
            );
            Ok(())
        },
    )
    .await;
    let stream = match joined {
        Ok(stream) => stream,
        Err(e) => {
            // A VM that ends before any session was a fast workload or a
            // failed boot - either way its exit code is the answer.
            let Some(status) = child.try_wait().context("checking on the VM")? else {
                let _ = kill_and_reap_vm(child);
                return Err(e.context(format!("{bx}'s VM failed; {}", describe_boot_logs(bx))));
            };
            report_boot_failure(bx, status);
            return Ok(ExitCode::from(compute_vm_child_exit_byte(bx, status)));
        }
    };

    let outcome = pump_session(bx, stream).await?;
    finish_session(bx, &outcome, Some(&mut child))
}

async fn spawn_detached(bx: &BoxRef, spec: &BootSpec, run_lock: File) -> Result<ExitCode> {
    let LaunchedVm { child, _guard } = spawn_vm_process(bx, spec, &run_lock)?;
    drop(run_lock);
    wait_for_detached_agent(bx, child, VM_STARTUP_TIMEOUT).await
}

async fn wait_for_detached_agent(
    bx: &BoxRef,
    mut child: Child,
    timeout: Duration,
) -> Result<ExitCode> {
    let notification = async {
        let startup = watch_vm_startup(child.stdout.take())?;
        tokio::time::timeout(timeout, startup)
            .await
            .context("waiting for VM startup notification")?
    }
    .await;
    let (startup_pipe_closed, failure) = match notification {
        Ok(VmStartup::AgentReady) => {
            let vm = bx
                .read_vm_process()
                .context("box reported readiness without publishing its VM identity")?;
            eprintln!(
                "terra: started {bx} detached (pid {}); agent ready; logs: {}",
                vm.pid,
                bx.build_box_command("logs")
            );
            return Ok(ExitCode::SUCCESS);
        }
        Ok(VmStartup::PipeClosed) => (
            true,
            "closed its startup pipe before reporting guest agent readiness".to_owned(),
        ),
        Err(error) => (
            false,
            format!(
                "never reported guest agent readiness (startup deadline {} seconds): {error:#}",
                timeout.as_secs()
            ),
        ),
    };
    let status = if startup_pipe_closed {
        wait_for_child_exit(&mut child, KILL_REAP_WAIT)?
    } else {
        None
    };
    let status = match status {
        Some(status) => Ok(status),
        None => kill_and_reap_vm(child).map(VmExit::status),
    };
    eprintln!("terra: {bx} {failure}; {}", describe_boot_logs(bx));
    let status = status?;
    Ok(ExitCode::from(
        compute_vm_child_exit_byte(bx, status).max(1),
    ))
}

pub(super) struct LaunchedVm {
    pub(super) child: Child,
    pub(super) _guard: Option<sys::VmChildGuard>,
}

fn spawn_vm_process(bx: &BoxRef, spec: &BootSpec, lock: &File) -> Result<LaunchedVm> {
    let exe = std::env::current_exe().context("locating the terra binary")?;
    super::supervisor::spawn(bx, spec, lock, &exe)
}

pub(super) fn send_startup_input(child: &mut Child, json: Vec<u8>) -> Result<()> {
    let mut stdin = child.stdin.take().context("opening process startup pipe")?;
    std::thread::Builder::new()
        .name("process-startup-input".into())
        .spawn(move || {
            use std::io::Write;
            // A child that exits or ignores stdin must not block the startup deadline.
            let _ = stdin.write_all(&json);
        })
        .context("starting process startup writer")?;
    Ok(())
}

/// How a VM's startup pipe ended.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum VmStartup {
    AgentReady,
    PipeClosed,
}

/// Reads the VM's startup pipe on a detached thread: Windows anonymous pipes are not async, and
/// the read must not hold up process exit.
pub(super) fn watch_vm_startup(
    pipe: Option<impl Read + Send + 'static>,
) -> Result<impl Future<Output = Result<VmStartup>>> {
    let pipe = pipe.context("opening VM startup pipe")?;
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("vm-startup".into())
        .spawn(move || {
            let _ = sender.send(read_vm_startup(pipe));
        })
        .context("starting VM startup reader")?;
    Ok(async move { receiver.await.context("VM startup reader disconnected")? })
}

async fn spawn_foreground(
    bx: &BoxRef,
    spec: &BootSpec,
    run_lock: File,
    agent_timeout: Option<Duration>,
) -> Result<ExitCode> {
    let LaunchedVm { mut child, _guard } = spawn_vm_process(bx, spec, &run_lock)?;
    drop(run_lock);
    let started = relay_foreground_stop(bx).and_then(|()| {
        let startup = watch_vm_startup(child.stdout.take())?;
        Ok((startup, crate::process::exited(&child)?))
    });
    let (startup, exited) = match started {
        Ok(started) => started,
        Err(error) => {
            let _ = kill_and_reap_vm(child);
            return Err(error);
        }
    };
    let deadline = tokio::time::Instant::now() + VM_STARTUP_TIMEOUT;
    let vm = async {
        tokio::pin!(exited);
        tokio::select! {
            biased;
            () = &mut exited => {}
            notification = tokio::time::timeout_at(deadline, startup) => {
                match notification
                    .map_err(|_| anyhow::anyhow!("timed out waiting for VM startup notification"))??
                {
                    VmStartup::AgentReady => exited.as_mut().await,
                    // The pipe closes as the VM exits; its exit status explains a failure best.
                    VmStartup::PipeClosed => anyhow::ensure!(
                        tokio::time::timeout(KILL_REAP_WAIT, exited.as_mut()).await.is_ok(),
                        "VM closed its startup pipe before readiness"
                    ),
                }
            }
        }
        let status = child.wait().context("waiting for foreground VM")?;
        report_boot_failure(bx, status);
        Ok(ExitCode::from(compute_vm_child_exit_byte(bx, status)))
    };
    let result = supervise_foreground(bx, vm, pump_box_console(bx, agent_timeout)).await;
    if result.is_err() {
        let _ = kill_and_reap_vm(child);
    }
    result.with_context(|| format!("{bx}'s VM failed; {}", describe_boot_logs(bx)))
}

fn relay_foreground_stop(bx: &BoxRef) -> Result<()> {
    let (host, mut receiver) = terra_platform::local_socket::create_local_pair()
        .context("creating foreground stop channel")?;
    let bx = bx.clone();
    std::thread::Builder::new()
        .name("foreground-stop".into())
        .spawn(move || {
            let mut byte = [0];
            if receiver.read_exact(&mut byte).is_ok() && byte == [terra_protocol::STOP_SIGNAL] {
                let _ = crate::cmd::stop::stop_and_wait(
                    &bx,
                    crate::cli::DEFAULT_STOP_TIMEOUT,
                    crate::cmd::stop::SetupAction::Stop,
                );
            }
        })
        .context("starting foreground stop relay")?;
    sys::register_stop_channel(host);
    sys::install_stop_signal_handlers();
    Ok(())
}

fn finish_session(
    bx: &BoxRef,
    outcome: &SessionOutcome,
    owner: Option<&mut Child>,
) -> Result<ExitCode> {
    let exit_code = match outcome {
        SessionOutcome::Detached => {
            eprintln!(
                "\nterra: detached - {bx} keeps running (`{}` rejoins)",
                bx.build_box_command("")
            );
            return Ok(ExitCode::SUCCESS);
        }
        SessionOutcome::Exited(code) => Ok(ExitCode::from(crate::exit_status_byte(*code))),
        // Closed with no status: the VM was killed (`terra rm --force`) or
        // died. Reported as a failure, because a script cannot tell that from
        // a clean success.
        SessionOutcome::Closed => Err(anyhow::anyhow!(
            "{bx} stopped without reporting a status - its VM was killed or died"
        )),
    };
    if let Some(vm) = owner {
        let _ = vm.wait();
    }
    exit_code
}

pub(super) fn encode_boot_spec(spec: &BootSpec) -> Result<Vec<u8>> {
    let json = serde_json::to_vec(spec).context("encoding the boot for the VM process")?;
    ensure_boot_spec_fits(&json)?;
    Ok(json)
}

pub(super) fn read_boot_spec(reader: impl Read) -> Result<BootSpec> {
    let mut json = Vec::new();
    reader
        .take(MAX_BOOT_SPEC_BYTES + 1)
        .read_to_end(&mut json)
        .context("reading the boot to run")?;
    ensure_boot_spec_fits(&json)?;
    serde_json::from_slice(&json).context("decoding the boot to run")
}

fn ensure_boot_spec_fits(json: &[u8]) -> Result<()> {
    anyhow::ensure!(
        json.len() as u64 <= MAX_BOOT_SPEC_BYTES,
        "boot specification exceeds {MAX_BOOT_SPEC_BYTES} bytes; reduce the recipe or environment"
    );
    Ok(())
}

/// The byte the VM process writes to its startup pipe once the guest agent is ready.
pub(super) const AGENT_READY_NOTIFICATION: u8 = b'R';

pub(super) fn write_agent_ready() {
    use std::io::Write as _;
    let mut startup = std::io::stdout().lock();
    let _ = startup
        .write_all(&[AGENT_READY_NOTIFICATION])
        .and_then(|()| startup.flush());
}

fn read_vm_startup(mut reader: impl Read) -> Result<VmStartup> {
    let mut ready = [0];
    match reader.read_exact(&mut ready) {
        Ok(()) if ready == [AGENT_READY_NOTIFICATION] => Ok(VmStartup::AgentReady),
        Ok(()) => anyhow::bail!("invalid VM startup notification"),
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
            Ok(VmStartup::PipeClosed)
        }
        Err(error) => Err(error).context("reading VM startup notification"),
    }
}

#[derive(Clone, Copy)]
enum VmExit {
    Exited(ExitStatus),
    KillRequested(ExitStatus),
}

impl VmExit {
    fn status(self) -> ExitStatus {
        match self {
            Self::Exited(status) | Self::KillRequested(status) => status,
        }
    }

    fn external_signal(self) -> Option<i32> {
        #[cfg(unix)]
        if let Self::KillRequested(status) = self {
            return sys::find_terminating_signal(status).filter(|&signal| signal != libc::SIGKILL);
        }
        sys::find_terminating_signal(self.status())
    }
}

fn kill_and_reap_vm(mut child: Child) -> Result<VmExit> {
    if let Some(status) = sys::kill_vm_child(&mut child).context("killing the VM")? {
        return Ok(VmExit::Exited(status));
    }
    if let Some(status) = wait_for_child_exit(&mut child, KILL_REAP_WAIT)? {
        return Ok(VmExit::KillRequested(status));
    }
    let pid = child.id();
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    anyhow::bail!(
        "VM process {pid} did not exit within {} seconds after being killed",
        KILL_REAP_WAIT.as_secs()
    )
}

fn wait_for_child_exit(child: &mut Child, timeout: Duration) -> Result<Option<ExitStatus>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().context("reaping the VM")? {
            return Ok(Some(status));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(
            crate::sys::POLL.min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

fn compute_vm_child_exit_byte(bx: &BoxRef, status: std::process::ExitStatus) -> u8 {
    if let Some(signal) = sys::find_terminating_signal(status) {
        eprintln!("terra: {bx}'s VM was killed (signal {signal})");
        return crate::exit_status_byte(128 + signal);
    }
    crate::exit_status_byte(status.code().unwrap_or(1))
}

fn report_boot_failure(bx: &BoxRef, status: std::process::ExitStatus) {
    if !status.success() {
        eprintln!(
            "terra: {bx} ended with a failure; {}",
            describe_boot_logs(bx)
        );
    }
}

/// Names the logs that explain a failed boot.
fn describe_boot_logs(bx: &BoxRef) -> String {
    format!(
        "see the host log (`{}`), the guest diagnostics (`{}`) and the launcher diagnostics ({})",
        bx.build_box_command("logs"),
        bx.build_box_command("logs --diagnostics"),
        crate::render::escape_printable_path(&bx.get_dir().join(crate::state::LAUNCHER_LOG)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const SETUP_PIPE_TEST_ROLE: &str = "TERRA_TEST_SETUP_PIPE_ROLE";
    const SETUP_PIPE_TEST_MARKER: &[u8] = b"setup console connected\n";

    fn setup_pipe_test_command(role: &str, directory: &Path) -> std::process::Command {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "vm::boot::tests::setup_timeout_reaps_the_vm_behind_an_undrained_pipe",
                "--nocapture",
            ])
            .env(SETUP_PIPE_TEST_ROLE, role)
            .current_dir(directory);
        command
    }

    fn flood_setup_console(directory: &Path) {
        use terra_platform::local_socket::{AsyncLocalListener, AsyncLocalStream, LocalListener};
        use terra_protocol::{AGENT_HELLO, AgentOutput, AgentService, MAX_TERMINAL_CHUNK_BYTES};
        use tokio::io::AsyncWriteExt as _;

        crate::run_with_runtime(async {
            let listener = AsyncLocalListener::from_std(LocalListener::bind(
                directory.join(crate::state::AGENT_SOCKET),
            )?)?;
            tokio::time::timeout(Duration::from_secs(10), async {
                let accepted = listener.accept().await?;
                accepted.set_nonblocking(true)?;
                let mut stream = AsyncLocalStream::from_std(accepted)?;
                stream.write_all(&AGENT_HELLO).await?;
                assert_eq!(
                    terra_protocol::read_frame_async::<AgentService>(&mut stream).await?,
                    Some(AgentService::Session)
                );
                let marker = AgentOutput::Out(SETUP_PIPE_TEST_MARKER.to_vec());
                terra_protocol::write_frame_async(&mut stream, &marker).await?;
                let frame = terra_protocol::encode_frame(&AgentOutput::Out(vec![
                    b'X';
                    MAX_TERMINAL_CHUNK_BYTES
                ]))?;
                while stream.write_all(&frame).await.is_ok() {}
                anyhow::Ok(())
            })
            .await?
        })
        .unwrap();
    }

    /// Full stdout can block a write while the guest is still running. Setup must kill and reap
    /// the guest, and Rust's process shutdown must also finish before the reader drains the pipe.
    #[test]
    fn setup_timeout_reaps_the_vm_behind_an_undrained_pipe() {
        use std::process::Stdio;

        let cwd = std::env::current_dir().unwrap();
        match std::env::var(SETUP_PIPE_TEST_ROLE).as_deref() {
            Ok("guest") => return flood_setup_console(&cwd),
            Ok("host") => {
                let bx = BoxRef::from_state_dir(cwd.clone(), &cwd);
                let child = setup_pipe_test_command("guest", &cwd)
                    .stdout(Stdio::null())
                    .spawn()
                    .unwrap();
                crate::run_with_runtime(async {
                    let exited = crate::process::exited(&child).unwrap();
                    let error = wait_for_setup_vm(
                        &bx,
                        LaunchedVm {
                            child,
                            _guard: None,
                        },
                        Some(Duration::from_secs(2)),
                    )
                    .await
                    .unwrap_err();
                    assert!(
                        error
                            .to_string()
                            .contains("setup did not finish within --timeout")
                    );
                    let setup = bx.build_box_command("setup");
                    assert!(error.to_string().contains(&format!("`{setup}`")));
                    tokio::time::timeout(KILL_REAP_WAIT, exited).await.unwrap();
                    Ok(())
                })
                .unwrap();
                // The test harness prints its own summary to the already full stdout.
                std::process::exit(0);
            }
            _ => {}
        }

        let dir = tempfile::tempdir().unwrap();
        let mut host = setup_pipe_test_command("host", dir.path())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let Some(status) = wait_for_child_exit(&mut host, Duration::from_secs(10)).unwrap() else {
            host.kill().unwrap();
            host.wait().unwrap();
            panic!("setup could not exit with a full stdout pipe");
        };
        assert!(status.success(), "{status}");
        let mut output = Vec::new();
        host.stdout
            .take()
            .unwrap()
            .read_to_end(&mut output)
            .unwrap();
        assert!(
            output
                .windows(SETUP_PIPE_TEST_MARKER.len())
                .any(|bytes| bytes == SETUP_PIPE_TEST_MARKER),
            "setup never wrote guest output"
        );
    }

    #[tokio::test]
    async fn foreground_console_completion_never_replaces_the_vm_result() {
        let dir = tempfile::tempdir().unwrap();
        let bx = BoxRef::from_state_dir(dir.path().to_path_buf(), dir.path());
        for outcome in [
            Ok(SessionOutcome::Detached),
            Ok(SessionOutcome::Exited(0)),
            Ok(SessionOutcome::Closed),
            Err(anyhow::anyhow!("console failed")),
        ] {
            let vm = async {
                tokio::task::yield_now().await;
                Ok(ExitCode::from(7))
            };
            let status = supervise_foreground(&bx, vm, std::future::ready(outcome))
                .await
                .unwrap();
            assert_eq!(status, ExitCode::from(7));
        }
    }

    #[tokio::test]
    async fn foreground_vm_completion_drains_the_console_but_never_waits_forever() {
        let dir = tempfile::tempdir().unwrap();
        let bx = BoxRef::from_state_dir(dir.path().to_path_buf(), dir.path());
        let drained = std::cell::Cell::new(false);
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let vm = async {
            sender.send(()).unwrap();
            Ok(ExitCode::from(7))
        };
        let console = async {
            receiver.await.unwrap();
            tokio::task::yield_now().await;
            drained.set(true);
            Ok(SessionOutcome::Exited(7))
        };
        assert_eq!(
            supervise_foreground(&bx, vm, console).await.unwrap(),
            ExitCode::from(7)
        );
        assert!(drained.get());

        let status = tokio::time::timeout(
            CONSOLE_DRAIN_WAIT + Duration::from_secs(1),
            supervise_foreground(
                &bx,
                std::future::ready(Ok(ExitCode::SUCCESS)),
                std::future::pending(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(status, ExitCode::SUCCESS);

        let error = tokio::time::timeout(
            Duration::from_secs(1),
            supervise_foreground(
                &bx,
                std::future::ready(Err(anyhow::anyhow!("VM failed"))),
                std::future::pending(),
            ),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(error.to_string(), "VM failed");
    }

    /// A failed boot points at all three logs and prints none of what they hold.
    #[tokio::test]
    async fn a_failed_boot_names_the_logs_without_printing_them() {
        let dir = tempfile::tempdir().unwrap();
        let bx = BoxRef::from_state_dir(dir.path().to_path_buf(), dir.path());
        std::fs::create_dir(dir.path().join(crate::state::RUNTIME_LOG_DIR)).unwrap();
        for log in [
            crate::state::LOG_FILE,
            crate::state::DIAGNOSTICS_LOG,
            crate::state::LAUNCHER_LOG,
        ] {
            std::fs::write(dir.path().join(log), "LOG_CONTENT_SENTINEL\n").unwrap();
        }
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let vm = LaunchedVm {
            child,
            _guard: None,
        };

        let error = wait_for_setup_vm(&bx, vm, None).await.unwrap_err();
        let error = format!("{error:#}");

        for named in [
            format!("`{}`", bx.build_box_command("logs")),
            format!("`{}`", bx.build_box_command("logs --diagnostics")),
            crate::render::escape_printable_path(&dir.path().join(crate::state::LAUNCHER_LOG)),
        ] {
            assert!(error.contains(&named), "{named}: {error}");
        }
        assert!(!error.contains("LOG_CONTENT_SENTINEL"), "{error}");
    }

    #[cfg(unix)]
    mod setup_signals {
        use super::*;
        use std::os::unix::process::ExitStatusExt as _;
        use tokio::io::AsyncWriteExt as _;

        #[test]
        fn cleanup_only_suppresses_the_signal_terra_requested() {
            let killed = ExitStatus::from_raw(libc::SIGKILL);
            let terminated = ExitStatus::from_raw(libc::SIGTERM);
            assert_eq!(
                VmExit::Exited(killed).external_signal(),
                Some(libc::SIGKILL)
            );
            assert_eq!(VmExit::KillRequested(killed).external_signal(), None);
            assert_eq!(
                VmExit::KillRequested(terminated).external_signal(),
                Some(libc::SIGTERM)
            );
        }

        #[tokio::test]
        async fn setup_reports_a_console_open_failure_when_terra_kills_the_vm() {
            let dir = tempfile::tempdir().unwrap();
            let bx = BoxRef::from_state_dir(dir.path().to_path_buf(), dir.path());
            let listener =
                tokio::net::UnixListener::bind(dir.path().join(crate::state::AGENT_SOCKET))
                    .unwrap();
            let console = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                stream
                    .write_all(&[0; terra_protocol::AGENT_HELLO.len()])
                    .await
                    .unwrap();
            });
            let child = std::process::Command::new("sleep")
                .arg("600")
                .spawn()
                .unwrap();
            let vm = LaunchedVm {
                child,
                _guard: None,
            };

            let error = wait_for_setup_vm(&bx, vm, Some(Duration::from_secs(5)))
                .await
                .unwrap_err();
            tokio::time::timeout(Duration::from_secs(5), console)
                .await
                .unwrap()
                .unwrap();
            assert!(
                error
                    .to_string()
                    .contains("could not open the setup VM console"),
                "{error:#}"
            );
        }

        #[tokio::test]
        async fn setup_reports_a_signal_that_killed_the_vm_before_console_open() {
            let dir = tempfile::tempdir().unwrap();
            let bx = BoxRef::from_state_dir(dir.path().to_path_buf(), dir.path());
            let child = std::process::Command::new("sh")
                .args(["-c", "kill -KILL $$"])
                .spawn()
                .unwrap();
            let vm = LaunchedVm {
                child,
                _guard: None,
            };

            let error = wait_for_setup_vm(&bx, vm, Some(Duration::from_secs(5)))
                .await
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("the setup VM was killed (signal 9)"),
                "{error:#}"
            );
        }
    }

    struct FailingReader;

    impl Read for FailingReader {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::PermissionDenied.into())
        }
    }

    #[tokio::test]
    async fn detached_start_requires_an_explicit_agent_ready_notification() {
        for (pipe, expected) in [
            (b"R".as_slice(), VmStartup::AgentReady),
            (b"".as_slice(), VmStartup::PipeClosed),
        ] {
            let startup = watch_vm_startup(Some(pipe)).unwrap().await;
            assert_eq!(startup.unwrap(), expected);
        }
        let invalid = watch_vm_startup(Some(b"X".as_slice())).unwrap().await;
        assert!(invalid.is_err());
        let unreadable = watch_vm_startup(Some(FailingReader)).unwrap().await;
        assert!(unreadable.is_err());
    }

    #[test]
    fn detached_deadline_in_developer_docs_matches_supervision() {
        let docs = include_str!("../../../../README.dev.md");
        assert!(docs.contains(&format!(
            "bounded to {} seconds",
            VM_STARTUP_TIMEOUT.as_secs()
        )));
        assert!(docs.contains(&format!("{} seconds for reaping", KILL_REAP_WAIT.as_secs())));
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn detached_start_bounds_a_stopped_child_and_preserves_exit_status() {
        use std::process::{Command, Stdio};

        let directory = tempfile::tempdir().unwrap();
        let bx = BoxRef::from_state_dir(directory.path().to_path_buf(), directory.path());
        for (script, timeout, expected) in [
            ("kill -STOP $$", Duration::from_millis(50), 137),
            ("exit 23", Duration::from_secs(5), 23),
            ("kill -TERM $$", Duration::from_secs(5), 143),
            ("exit 0", Duration::from_secs(5), 1),
            ("exec 1>&-; kill -STOP $$", Duration::from_secs(5), 137),
        ] {
            let child = Command::new("/bin/sh")
                .args(["-c", script])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let started = Instant::now();
            let code = wait_for_detached_agent(&bx, child, timeout).await.unwrap();
            assert_eq!(code, ExitCode::from(expected), "{script}");
            assert!(started.elapsed() < Duration::from_secs(5), "{script}");
        }
    }

    #[test]
    fn oversized_boot_input_stops_reading_at_the_limit() {
        let mut input = std::io::repeat(b' ').take(MAX_BOOT_SPEC_BYTES + 2);
        let error = read_boot_spec(&mut input).err().unwrap().to_string();
        assert!(error.contains("boot specification exceeds"), "{error}");
        assert_eq!(input.limit(), 1);
    }

    /// The child is handed a boot and resolves nothing of its own, so what
    /// crosses that pipe has to be the whole of one - env included, and the
    /// recipe as the parent resolved it rather than a path to re-read.
    #[test]
    fn a_boot_survives_the_trip_to_the_background_process() {
        use clap::Parser;
        let recipe: Recipe = yaml_serde::from_str(
            "hw:\n  cpus: 4\n  mem_mib: 2048\nenv:\n  API_KEY: sk-secret\n\
             workload:\n  run: make\n",
        )
        .unwrap();
        let boot = crate::cli::Cli::parse_from(["terra"]).boot;

        let spec = BootSpec::resolve(recipe, &boot, PathBuf::from("/proj"), BootMode::Detached);
        let back = read_boot_spec(serde_json::to_vec(&spec).unwrap().as_slice()).unwrap();

        assert_eq!(
            back.project_dir,
            PathBuf::from("/proj"),
            "the child re-resolves nothing, its own cwd included"
        );
        assert_eq!(
            back.recipe.hw.cpus, 4,
            "the recipe's hardware crosses whole"
        );
        assert_eq!(back.recipe.hw.mem_mib, 2048);
        assert_eq!(back.recipe.env["API_KEY"], "sk-secret");
        assert_eq!(back.recipe.workload.run.as_deref(), Some("make"));
    }

    /// Foreground supervision and the workload's terminal use the same flag,
    /// derived from the resolved boot mode.
    #[test]
    fn the_spec_takes_foreground_supervision_from_the_boot_mode() {
        use clap::Parser;
        let foreground_of = |flags: &[&str], boot| {
            let argv: Vec<&str> = std::iter::once("terra")
                .chain(flags.iter().copied())
                .collect();
            BootSpec::resolve(
                yaml_serde::from_str("{}").unwrap(),
                &crate::cli::Cli::parse_from(argv).boot,
                PathBuf::from("/proj"),
                boot,
            )
            .foreground
        };

        assert!(foreground_of(&["--foreground"], BootMode::Foreground));
        for spawned in [BootMode::Detached, BootMode::DetachedWithJoin] {
            assert!(!foreground_of(&[], spawned), "{spawned:?}");
            assert!(!foreground_of(&["--foreground"], spawned), "{spawned:?}");
        }
    }
}
