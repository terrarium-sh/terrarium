//! `terra [BOX]` - the bare form: what one invocation of it decides, and the
//! doing of it.

use crate::cli::BootArgs;
use crate::recipe::resolve;
use crate::session::DETACH_KEY_NAME;
use crate::state::{BoxRef, Holder};
use crate::vm::boot::{self, BootMode};
use anyhow::{Context, Result};
use std::path::Path;
use std::process::ExitCode;

pub const EXIT_VM_ALREADY_RUNNING: u8 = 125;

/// What one invocation does about the box it names, decided by [`build_start_plan`].
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum StartPlan {
    Boot,
    Attach,
    AlreadyRunning,
    NothingToDo,
}

fn build_start_plan(bx: &BoxRef, args: &BootArgs, is_at_a_terminal: bool) -> Result<StartPlan> {
    if bx.ensure_free_or_running()? == Holder::Free {
        return Ok(StartPlan::Boot);
    }
    if args.root {
        anyhow::bail!(
            "{bx} is already running, so it cannot be started as root - \
             `{}` runs a command as root in it, or \
             `{}` first to boot it as root",
            bx.build_box_command("exec --root -- …"),
            bx.build_box_command("stop")
        );
    }
    if args.foreground {
        anyhow::bail!(
            "{bx} is already running, so there is no VM to start in the foreground - \
             `{}` first to start it, or omit --foreground \
             to attach to the one that is up",
            bx.build_box_command("stop")
        );
    }
    if args.detach {
        return Ok(StartPlan::AlreadyRunning);
    }
    if !is_at_a_terminal {
        return Ok(StartPlan::NothingToDo);
    }
    Ok(StartPlan::Attach)
}

fn choose_boot_mode(args: &BootArgs, is_at_a_terminal: bool) -> Result<BootMode> {
    if args.detach {
        return Ok(BootMode::Detached);
    }
    if args.foreground {
        return Ok(BootMode::Foreground);
    }
    if is_at_a_terminal {
        return Ok(BootMode::DetachedWithJoin);
    }
    anyhow::bail!(
        "no terminal to join - say which way to run the box: `-d` boots it in \
         the background, `--foreground` owns the VM in the foreground (for a \
         service manager)"
    )
}

/// Boot a box whose setup finished, or join its running VM.
pub async fn run(
    name: Option<&str>,
    args: &BootArgs,
    project_dir: &Path,
    is_at_a_terminal: bool,
) -> Result<ExitCode> {
    let bx = resolve::resolve_box(name, project_dir, resolve::Existence::MustExist)?;

    match build_start_plan(&bx, args, is_at_a_terminal)? {
        // One line for both: a script tells them apart by the exit code, not
        // the wording.
        outcome @ (StartPlan::AlreadyRunning | StartPlan::NothingToDo) => {
            eprintln!("terra: {bx} is already running");
            return Ok(if outcome == StartPlan::NothingToDo {
                ExitCode::from(EXIT_VM_ALREADY_RUNNING)
            } else {
                ExitCode::SUCCESS
            });
        }
        StartPlan::Attach => {
            eprintln!("terra: {bx} is already running - attaching ({DETACH_KEY_NAME} detaches)");
            return boot::attach(&bx, args.agent.agent_timeout).await;
        }
        StartPlan::Boot => {}
    }

    let mode = choose_boot_mode(args, is_at_a_terminal)?;
    // Locked before the applied recipe is read - a setup finishing in between would
    // otherwise boot the old recipe on the root it set up for the new one.
    let lock = bx.lock_finished()?;
    let recipe = bx.load_applied_recipe()?;
    let project_dir = bx.get_project_dir().to_path_buf();
    let spec = boot::BootSpec::resolve(recipe, args, project_dir, mode);
    crate::vm::encode_boot_plan(&spec, bx.get_name())?;
    BoxRef::mark_running(&lock).context("marking the box as running")?;
    boot::start(&spec, &bx, mode, lock, args.agent.agent_timeout).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::TestHome;
    use clap::Parser;

    /// Start never applies a recipe, so either way it leaves no box behind.
    #[tokio::test]
    async fn a_start_refuses_a_recipe_path_and_a_box_nobody_set_up() {
        let _home = TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("dev.yaml"), "{}").unwrap();
        let args = build_boot_args(&["--foreground"]);
        for (name, fix) in [("./dev.yaml", "is a recipe file"), ("dev", "dev setup`")] {
            let error = run(Some(name), &args, dir.path(), false).await.unwrap_err();
            assert!(format!("{error:#}").contains(fix), "{name}: {error:#}");
        }
        assert!(
            !BoxRef::resolve(dir.path(), "dev")
                .unwrap()
                .get_dir()
                .exists()
        );
    }

    /// The flags of a bare invocation, as clap parses them.
    fn build_boot_args(flags: &[&str]) -> BootArgs {
        let argv: Vec<&str> = std::iter::once("terra")
            .chain(flags.iter().copied())
            .collect();
        crate::cli::Cli::parse_from(argv).boot
    }

    /// A box on disk, held by this process when `running`. The home comes
    /// first: it is what makes the box this test's own rather than one in the
    /// developer's real `~/.terra`, and it has to be in place before the box
    /// is resolved.
    fn create_box_in(dir: &Path, running: bool) -> (BoxRef, Option<std::fs::File>, TestHome) {
        let home = TestHome::new();
        let bx = BoxRef::resolve(dir, "dev").unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        let lock = running.then(|| {
            let lock = bx.lock_run().unwrap();
            BoxRef::mark_running(&lock).unwrap();
            lock
        });
        (bx, lock, home)
    }

    /// Every mode is asked for. The background VM child is not among them: it
    /// never parses a command line (see [`crate::run`]), which is what keeps a
    /// boot from forking forever. (`-d --foreground` together never reaches
    /// this either: clap refuses the pair, which `cli::tests` pins.)
    #[test]
    fn a_boot_detaches_joins_runs_here_or_asks() {
        // `-d` asked for no terminal, so it never joins - even from one.
        for is_at_a_terminal in [false, true] {
            assert_eq!(
                choose_boot_mode(&build_boot_args(&["-d"]), is_at_a_terminal).unwrap(),
                BootMode::Detached
            );
            // `--foreground` runs the VM in this process, terminal or not.
            assert_eq!(
                choose_boot_mode(&build_boot_args(&["--foreground"]), is_at_a_terminal).unwrap(),
                BootMode::Foreground
            );
        }
        // A terminal start spawns the VM and is only its first client.
        assert_eq!(
            choose_boot_mode(&build_boot_args(&[]), true).unwrap(),
            BootMode::DetachedWithJoin
        );
        // No terminal and neither flag: refused, with both spellings named -
        // guessing "foreground service" here turned scripts into hung VMs.
        let err = choose_boot_mode(&build_boot_args(&[]), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("-d"), "{err}");
        assert!(err.contains("--foreground"), "{err}");
    }

    /// A box that is down is [`StartPlan::Boot`] whatever the flags say - which way
    /// it runs is [`boot_mode`]'s, and is asked only once a recipe has been
    /// approved (see [`boot_mode`]'s own note).
    #[test]
    fn a_box_that_is_not_up_is_booted_however_it_was_asked_for() {
        let dir = tempfile::tempdir().unwrap();
        let (bx, _lock, _home) = create_box_in(dir.path(), false);
        for flags in [&[][..], &["-d"], &["--foreground"], &["--root"]] {
            for is_at_a_terminal in [false, true] {
                assert_eq!(
                    build_start_plan(&bx, &build_boot_args(flags), is_at_a_terminal).unwrap(),
                    StartPlan::Boot,
                    "{flags:?} is_at_a_terminal={is_at_a_terminal}"
                );
            }
        }
    }

    /// Only a workload may satisfy a start request that cannot take the box.
    #[tokio::test]
    async fn starting_a_box_held_for_review_reports_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let (bx, _lock, _home) = create_box_in(dir.path(), false);
        bx.write_finished_setup("{}");
        let _held = bx.lock_run().unwrap();

        for (flags, is_at_a_terminal) in [(&["-d"][..], false), (&[][..], true)] {
            let error = run(
                Some("dev"),
                &build_boot_args(flags),
                dir.path(),
                is_at_a_terminal,
            )
            .await
            .unwrap_err();
            assert_eq!(error.to_string(), bx.another_command_holds_it().to_string());
        }
    }

    /// Ordinary clients must not attach to a setup VM as though it were a running workload.
    #[test]
    fn a_box_being_set_up_is_not_offered_as_a_session_to_join() {
        let dir = tempfile::tempdir().unwrap();
        let (bx, lock, _home) = create_box_in(dir.path(), true);

        // An ordinary held box: with no terminal to attach from, this is the
        // 125 a script reads as "already running".
        assert_eq!(bx.get_holder().unwrap(), Holder::Running);
        assert_eq!(
            build_start_plan(&bx, &build_boot_args(&[]), false).unwrap(),
            StartPlan::NothingToDo
        );

        BoxRef::mark_setting_up(lock.as_ref().unwrap()).unwrap();
        assert_eq!(bx.get_holder().unwrap(), Holder::SettingUp);
        let err = build_start_plan(&bx, &build_boot_args(&[]), false)
            .expect_err("a box mid-setup must not be offered as a session to join")
            .to_string();
        assert_eq!(err, bx.setup_holds_it().to_string());
        // …and `-d`, which used to answer plain success about a box that is
        // not up: a script cannot tell that from a box it can now use.
        assert!(build_start_plan(&bx, &build_boot_args(&["-d"]), false).is_err());
    }

    /// `--root` and `--foreground` each shape a boot, and a box that is already
    /// up booted without them: attaching anyway used to hand back a session
    /// running the workload as `terri`, the flag dropped without a word.
    ///
    /// `--foreground` is the same drop by a different route - it asks for the
    /// VM in *this* process, and attaching joins one running elsewhere.
    #[test]
    fn boot_flags_are_refused_rather_than_dropped_on_a_running_box() {
        let dir = tempfile::tempdir().unwrap();
        let (bx, _lock, _home) = create_box_in(dir.path(), true);
        let refused = |flags: &[&str], is_at_a_terminal| {
            build_start_plan(&bx, &build_boot_args(flags), is_at_a_terminal)
                .expect_err("a boot flag was dropped on a running box")
                .to_string()
        };

        // A session that silently is not the root one that was asked for.
        let err = refused(&["--root"], false);
        assert!(err.contains("as root"), "{err}");
        assert!(err.contains(&bx.build_box_command("exec --root")), "{err}");

        // `--foreground` is refused from either side of the terminal question:
        // off one it used to be the 125 an already-running box answers, and at
        // one it was dropped and the session attached instead.
        for is_at_a_terminal in [false, true] {
            let err = refused(&["--foreground"], is_at_a_terminal);
            assert!(err.contains("no VM to start in the foreground"), "{err}");
            let stop = bx.build_box_command("stop");
            assert!(err.contains(&stop), "the way to do it: {err}");
        }

        // …and `-d`, which shapes nothing about the workload, is not refused:
        // it asked for a box running in the background, and there is one. Its
        // plain success is what tells it apart from the 125 off a terminal.
        assert_eq!(
            build_start_plan(&bx, &build_boot_args(&["-d"]), false).unwrap(),
            StartPlan::AlreadyRunning
        );
        // A terminal with no flags is the one case that joins.
        assert_eq!(
            build_start_plan(&bx, &build_boot_args(&[]), true).unwrap(),
            StartPlan::Attach
        );
    }
}
