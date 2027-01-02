//! Stopping a box: ask the guest to shut down, wait out the grace, kill what is
//! still there.

use crate::state::{BoxRef, Holder, ProcessIdentity};
use crate::sys::{self, KILL_REAP_WAIT};
use anyhow::{Context, Result};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};
use terra_sandbox::Role;

enum StopAttempt {
    AlreadyStopped,
    StoppedGracefully,
    NeedsForce(StopTarget),
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct StopTarget {
    process: ProcessIdentity,
    role: Role,
}

fn locate_stop_target(bx: &BoxRef) -> Option<StopTarget> {
    if let Some(process) = bx.read_supervisor_process() {
        Some(StopTarget {
            process,
            role: Role::Supervisor,
        })
    } else {
        bx.read_vm_process().map(|process| StopTarget {
            process,
            role: Role::Vm,
        })
    }
}

fn ensure_same_owner(bx: &BoxRef, owner: StopTarget) -> Result<()> {
    anyhow::ensure!(
        locate_stop_target(bx) == Some(owner),
        "another terra command took over {bx} while this one waited for it to stop - \
         run this again to stop that one too"
    );
    Ok(())
}

fn request_stop(bx: &BoxRef, deadline: Instant, setup_action: SetupAction) -> Result<StopAttempt> {
    // Read before asking: afterwards the box may already belong to another command.
    let mut owner = None;
    loop {
        let holder = bx.get_holder()?;
        match (holder, setup_action) {
            (Holder::Free, _) => return Ok(StopAttempt::AlreadyStopped),
            (Holder::Busy, _) => return Err(bx.another_command_holds_it()),
            (Holder::SettingUp, SetupAction::Refuse) => return Err(bx.setup_holds_it()),
            (Holder::SettingUp, SetupAction::Stop) | (Holder::Running, _) => {}
        }
        match owner {
            Some(owner) => ensure_same_owner(bx, owner)?,
            None => owner = locate_stop_target(bx),
        }
        if holder == Holder::SettingUp {
            return owner
                .map(StopAttempt::NeedsForce)
                .ok_or_else(|| bx.setup_holds_it());
        }
        match bx.request_stop() {
            Ok(()) => {
                eprintln!("terra: stopping {bx}");
                break;
            }
            Err(error) if can_retry_stop(&error) => {}
            Err(error) => return Err(error),
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(sys::POLL.min(remaining));
    }
    if bx.wait_until_free(deadline)? {
        return Ok(StopAttempt::StoppedGracefully);
    }
    let owner = owner.with_context(|| {
        format!("{bx} is running but its owner published no pid to signal before the wait ran out")
    })?;
    ensure_same_owner(bx, owner)?;
    Ok(StopAttempt::NeedsForce(owner))
}

fn can_retry_stop(error: &anyhow::Error) -> bool {
    use std::io::ErrorKind;

    error.downcast_ref::<std::io::Error>().is_some_and(|error| {
        matches!(
            error.kind(),
            ErrorKind::NotFound
                | ErrorKind::ConnectionRefused
                | ErrorKind::ConnectionReset
                | ErrorKind::BrokenPipe
        )
    })
}

#[derive(Debug)]
pub(crate) enum StopOutcome {
    AlreadyStopped,
    StoppedGracefully,
    Killed,
}

#[derive(Clone, Copy)]
pub(crate) enum SetupAction {
    Refuse,
    Stop,
}

/// `Ok` means the box was free when this returned; a process that cannot be identified or killed is
/// an error.
pub(crate) fn stop_and_wait(
    bx: &BoxRef,
    grace: Duration,
    setup_action: SetupAction,
) -> Result<StopOutcome> {
    let deadline = sys::deadline_after(grace);
    let target = match request_stop(bx, deadline, setup_action)? {
        StopAttempt::AlreadyStopped => return Ok(StopOutcome::AlreadyStopped),
        StopAttempt::StoppedGracefully => return Ok(StopOutcome::StoppedGracefully),
        StopAttempt::NeedsForce(target) => target,
    };
    let owner = target.process;
    eprintln!(
        "terra: forcing {bx} to stop ({} pid {})",
        target.role.name(),
        owner.pid
    );
    let signal_result =
        sys::terminate_process(owner.pid, owner.process_identity).with_context(|| {
            format!(
                "killing the {} process (pid {}) of {bx}",
                target.role.name(),
                owner.pid
            )
        })?;
    let is_free = bx.wait_until_free(Instant::now() + KILL_REAP_WAIT)?;
    anyhow::ensure!(
        is_free || signal_result != sys::SignalResult::IdentityUnknown,
        "{bx} is still held but its owner process identity is unknown"
    );
    anyhow::ensure!(
        is_free,
        "{bx} is still running after SIGKILL - its owner process is wedged in the kernel"
    );
    Ok(StopOutcome::Killed)
}

pub fn run(
    args: &crate::cli::StopArgs,
    name: Option<&str>,
    project_dir: &Path,
) -> Result<ExitCode> {
    let bx = &crate::recipe::resolve::resolve_box(
        name,
        project_dir,
        crate::recipe::resolve::Existence::MustExist,
    )?;
    match stop_and_wait(bx, args.timeout, SetupAction::Refuse)? {
        StopOutcome::AlreadyStopped => eprintln!("terra: {bx} is already stopped"),
        StopOutcome::StoppedGracefully | StopOutcome::Killed => eprintln!("terra: {bx} stopped"),
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::tests::publish_host_pid;
    use std::assert_matches;
    #[cfg(unix)]
    use std::io::Read as _;
    #[cfg(unix)]
    use std::process::{Child, Command, Stdio};

    /// A box on disk under a home of this test's own - which has to be in
    /// place before the box is resolved, since that is when its directory is
    /// settled.
    fn create_box_in(dir: &Path) -> (BoxRef, crate::sys::TestHome) {
        let home = crate::sys::TestHome::new();
        let bx = BoxRef::resolve(dir, "dev").unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        (bx, home)
    }

    /// A child holding the box exactly as a VM process does - on the inherited
    /// lock descriptor - with its pid published. `shell` decides what it does
    /// about SIGTERM, and must echo a byte once it has: a signal that arrives
    /// while the shell is still starting is taken at the default disposition,
    /// so without the handshake a child meant to ignore SIGTERM dies of it.
    #[cfg(unix)]
    fn spawn_vm_child(bx: &BoxRef, shell: &str) -> Child {
        let lock = bx.lock_run().unwrap();
        BoxRef::mark_running(&lock).unwrap();
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(shell).stdout(Stdio::piped());
        let inheritance = sys::pass_lock(&mut cmd, &lock).unwrap();
        let mut child = cmd.spawn().unwrap();
        drop(inheritance);
        publish_host_pid(bx, child.id());
        // From here the child alone holds the box, as it does after a boot.
        drop(lock);
        let mut up = [0u8; 1];
        child
            .stdout
            .as_mut()
            .expect("the child's stdout is piped")
            .read_exact(&mut up)
            .expect("the child never reported that it was up");
        child
    }

    #[cfg(unix)]
    #[test]
    fn lock_probe_errors_fail_stop_and_its_completion_poll() {
        let dir = tempfile::tempdir().unwrap();
        let invalid_parent = dir.path().join("file");
        std::fs::write(&invalid_parent, b"not a directory").unwrap();
        let bx = BoxRef::from_state_dir(invalid_parent, dir.path());
        assert!(stop_and_wait(&bx, Duration::ZERO, SetupAction::Refuse).is_err());
        assert!(bx.wait_until_free(Instant::now()).is_err());
    }

    /// Nothing to stop is not a failure: `terra stop` is what a script runs
    /// before it removes a box, and a box that is already down has met that ask.
    #[test]
    fn a_box_nobody_holds_is_already_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let (bx, _home) = create_box_in(dir.path());
        assert_matches!(
            stop_and_wait(&bx, Duration::from_secs(0), SetupAction::Refuse).unwrap(),
            StopOutcome::AlreadyStopped
        );
    }

    #[test]
    fn a_box_held_by_another_command_has_no_workload_to_stop() {
        let dir = tempfile::tempdir().unwrap();
        let (bx, _home) = create_box_in(dir.path());
        let _held = bx.lock_run().unwrap();
        let err = stop_and_wait(&bx, Duration::ZERO, SetupAction::Refuse)
            .expect_err("a maintenance holder must report what holds the box")
            .to_string();
        assert_eq!(err, bx.another_command_holds_it().to_string());
    }

    /// A box held by a VM that never published a pid has nothing to signal, and
    /// that is not the same as a box that is stopped - `terra rm --force` reads
    /// the two apart to decide whether it is taking a box away from a live VM.
    /// The gap is waited out first: a boot holds the lock before it publishes.
    #[test]
    fn a_holder_that_published_no_pid_is_waited_out_and_then_named() {
        let dir = tempfile::tempdir().unwrap();
        let (bx, _home) = create_box_in(dir.path());
        let held = bx.lock_run().unwrap();
        BoxRef::mark_running(&held).unwrap();
        assert_eq!(bx.read_vm_process(), None);

        let err = stop_and_wait(&bx, Duration::from_millis(200), SetupAction::Refuse)
            .expect_err("a box held with no pid to signal must not read as stopped")
            .to_string();
        assert!(err.contains("published no pid"), "{err}");
    }

    /// A setup marks its box and serves nothing to talk to, so waiting it out
    /// reads as a hang for exactly as long as the setup takes. A mark with no
    /// published pid refuses immediately, saying what actually holds the box.
    #[test]
    fn a_setup_mark_with_no_pid_refuses_without_waiting_out_the_grace() {
        let dir = tempfile::tempdir().unwrap();
        let (bx, _home) = create_box_in(dir.path());
        let lock = bx.lock_run().unwrap();
        BoxRef::mark_setting_up(&lock).unwrap();
        assert_eq!(bx.read_vm_process(), None, "the mark precedes any child");

        // Long enough that a regression to wait-it-out would fail the test run
        // long before this grace expires.
        let err = format!(
            "{:#}",
            stop_and_wait(&bx, Duration::from_mins(1), SetupAction::Refuse)
                .expect_err("a setup is refused")
        );
        assert!(err.contains("being set up"), "{err}");
    }

    /// The lock here is this test's own, so the box stays held once the setup process is gone, as
    /// it does for a process that outlives `SIGKILL`.
    #[test]
    fn a_setup_is_killed_only_for_a_removal_which_fails_while_the_box_stays_held() {
        let dir = tempfile::tempdir().unwrap();
        let (bx, _home) = create_box_in(dir.path());
        let lock = bx.lock_run().unwrap();
        BoxRef::mark_setting_up(&lock).unwrap();
        let mut child = sys::tests::build_test_child_command().spawn().unwrap();
        publish_host_pid(&bx, child.id());
        assert_matches!(bx.get_holder().unwrap(), Holder::SettingUp);
        let error = stop_and_wait(&bx, Duration::ZERO, SetupAction::Refuse)
            .expect_err("stop must leave setup running");
        assert!(error.to_string().contains("being set up"));
        assert!(child.try_wait().unwrap().is_none());
        let error = stop_and_wait(&bx, Duration::ZERO, SetupAction::Stop)
            .expect_err("a box still held after the kill is not stopped");
        assert!(error.to_string().contains("after SIGKILL"), "{error}");
        assert!(!child.wait().unwrap().success());
    }

    /// The socket identifies the box even without a usable published process identity.
    /// A stop during startup waits for the listener rather than signalling a numeric PID.
    #[test]
    fn graceful_stop_waits_for_the_control_socket_and_releases_the_box() {
        use std::io::Read as _;
        use terra_platform::local_socket::LocalListener;

        for (pid_line, delay) in [
            (std::process::id().to_string(), Duration::ZERO),
            (String::new(), Duration::ZERO),
            ("malformed".to_owned(), Duration::ZERO),
            (String::new(), Duration::from_millis(200)),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (bx, _home) = create_box_in(dir.path());
            let lock = bx.lock_run().unwrap();
            BoxRef::mark_running(&lock).unwrap();
            std::fs::write(bx.get_dir().join(crate::state::HOST_PID_FILE), &pid_line).unwrap();
            let path = bx.get_dir().join(crate::state::CONTROL_SOCKET);
            let server = std::thread::spawn(move || {
                std::thread::sleep(delay);
                let listener = LocalListener::bind(path).unwrap();
                let (mut stream, _) = listener.accept().unwrap();
                let mut byte = [0];
                stream.read_exact(&mut byte).unwrap();
                assert_eq!(byte, [terra_protocol::STOP_SIGNAL]);
                drop(lock);
            });
            assert_matches!(
                stop_and_wait(&bx, Duration::from_secs(5), SetupAction::Refuse).unwrap(),
                StopOutcome::StoppedGracefully
            );
            server.join().unwrap();
            assert!(!bx.get_holder().unwrap().holds());
        }
    }

    /// Another command can take the box while this one waits. Nobody asked for its process to stop,
    /// so it must survive, whether the old owner took the request or had no socket left to ask on.
    #[test]
    fn a_box_taken_over_during_the_wait_is_not_forced() {
        use std::io::Read as _;
        use terra_platform::local_socket::LocalListener;

        for has_control_socket in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let (bx, _home) = create_box_in(dir.path());
            let lock = bx.lock_run().unwrap();
            BoxRef::mark_running(&lock).unwrap();
            let supervisor_pid = bx.get_dir().join(crate::state::SUPERVISOR_PID_FILE);
            std::fs::write(&supervisor_pid, "100 1").unwrap();
            let listener = has_control_socket.then(|| {
                LocalListener::bind(bx.get_dir().join(crate::state::CONTROL_SOCKET)).unwrap()
            });
            let takeover = std::thread::spawn(move || {
                if let Some(listener) = listener {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut byte = [0];
                    stream.read_exact(&mut byte).unwrap();
                    assert_eq!(byte, [terra_protocol::STOP_SIGNAL]);
                } else {
                    std::thread::sleep(Duration::from_millis(300));
                }
                std::fs::write(&supervisor_pid, "200 1").unwrap();
                BoxRef::mark_setting_up(&lock).unwrap();
                lock
            });
            let attempt = request_stop(
                &bx,
                sys::deadline_after(Duration::from_secs(1)),
                SetupAction::Stop,
            );
            let _lock = takeover.join().unwrap();
            let error = attempt.err().expect("the new owner must not be a target");
            assert!(error.to_string().contains("took over"), "{error:#}");
        }
    }

    /// An unavailable control socket still permits identity-bound forced termination.
    #[test]
    #[cfg(unix)]
    fn a_vm_without_a_control_socket_is_killed_once_the_grace_runs_out() {
        let dir = tempfile::tempdir().unwrap();
        let (bx, _home) = create_box_in(dir.path());
        let mut child = spawn_vm_child(&bx, "trap '' TERM; echo up; exec sleep 30");

        assert_matches!(
            stop_and_wait(&bx, Duration::from_millis(300), SetupAction::Refuse).unwrap(),
            StopOutcome::Killed
        );
        assert!(!bx.get_holder().unwrap().holds(), "the box is still held");
        child.wait().unwrap();
    }
}
