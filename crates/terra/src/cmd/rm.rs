//! Remove box state, preserving the recipe unless the caller requests a purge.

use crate::cmd::stop::{SetupAction, stop_and_wait};
use crate::recipe::resolve;
use crate::state;
use crate::state::{BoxRef, Holder};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

pub fn run(args: &crate::cli::RmArgs, name: Option<&str>, project_dir: &Path) -> Result<ExitCode> {
    let bx = &resolve::resolve_box(name, project_dir, resolve::Existence::MayBeMissing)?;
    anyhow::ensure!(
        bx.get_dir().exists(),
        "no box '{}' in {} to remove - `terra ls` shows what is there",
        bx.get_name(),
        bx.get_project_dir().display()
    );
    if args.force
        && let Holder::Running | Holder::SettingUp = bx.get_holder()?
    {
        eprintln!("terra: stopping {bx} before removing it");
        stop_and_wait(bx, args.timeout, SetupAction::Stop).context("nothing removed")?;
    }
    let _lock = bx.lock_run()?;
    let recipe_fate = if args.purge {
        RecipeFate::Purge
    } else {
        RecipeFate::Keep
    };
    remove_locked_box(bx, recipe_fate)?;
    Ok(ExitCode::SUCCESS)
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum RecipeFate {
    Keep,
    Purge,
}

pub(crate) fn remove_locked_box(bx: &BoxRef, recipe_fate: RecipeFate) -> Result<()> {
    let state_dir = bx.get_dir();
    let kept_recipe =
        recipe_fate == RecipeFate::Keep && state_dir.join(state::RECIPE_FILE).exists();
    let paths = list_removable_paths(state_dir, kept_recipe)?;
    let removed_dir = reserve_staging_directory(state_dir)?;
    stage_removal(&paths, &removed_dir)?;
    std::fs::remove_dir_all(&removed_dir).with_context(|| {
        format!(
            "box contents removed; cleaning up {}",
            removed_dir.display()
        )
    })?;
    if kept_recipe {
        eprintln!("terra: removed {bx} (kept {})", state::RECIPE_FILE);
        return Ok(());
    }
    std::fs::remove_file(state_dir.join(state::PID_FILE))?;
    std::fs::remove_dir(state_dir)?;
    eprintln!("terra: removed {}", state_dir.display());
    if let Some(project_state_dir) = state_dir.parent() {
        sweep_project_state_dir(project_state_dir);
    }
    Ok(())
}

fn reserve_staging_directory(parent: &Path) -> Result<PathBuf> {
    let mut attempt = 0_u64;
    loop {
        let path = parent.join(format!(".removing.{}.{attempt}", std::process::id()));
        match std::fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                attempt = attempt
                    .checked_add(1)
                    .context("too many staging directories")?;
            }
            Err(error) => return Err(error).context("creating staging directory"),
        }
    }
}

/// The setup stamp comes first, so a box whose removal is killed midway needs setup.
fn list_removable_paths(state_dir: &Path, has_kept_recipe: bool) -> Result<Vec<PathBuf>> {
    let mut paths = std::fs::read_dir(state_dir)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    paths.retain(|path| {
        path != &state_dir.join(state::PID_FILE)
            && !(has_kept_recipe
                && (path == &state_dir.join(state::RECIPE_FILE)
                    || path == &state_dir.join(state::PINNED_PATHS_FILE)))
    });
    paths.sort_by_key(|path| path != &state_dir.join(state::SETUP_STAMP));
    Ok(paths)
}

fn stage_removal(paths: &[PathBuf], removed_dir: &Path) -> Result<()> {
    let mut staged: Vec<(&Path, PathBuf)> = Vec::new();
    for path in paths {
        let removed = removed_dir.join(path.file_name().context("entry has no file name")?);
        if let Err(error) = std::fs::rename(path, &removed) {
            for (path, removed) in staged.into_iter().rev() {
                std::fs::rename(&removed, path).with_context(|| {
                    format!(
                        "removal failed: {error}; rollback failed: restore {} from {}",
                        path.display(),
                        removed.display()
                    )
                })?;
            }
            let _ = std::fs::remove_dir(removed_dir);
            return Err(error).with_context(|| format!("staging removal of {}", path.display()));
        }
        staged.push((path, removed));
    }
    Ok(())
}

fn sweep_project_state_dir(project_state_dir: &Path) {
    let Ok(mut entries) = std::fs::read_dir(project_state_dir) else {
        return;
    };
    let only_label_left =
        entries.all(|entry| entry.is_ok_and(|entry| entry.file_name() == state::ORIGIN_FILE));
    if only_label_left {
        let _ = std::fs::remove_file(project_state_dir.join(state::ORIGIN_FILE));
        let _ = std::fs::remove_dir(project_state_dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::BoxRef;
    use crate::state::tests::publish_host_pid;
    use std::time::Duration;

    /// Without the origin label, `ls --all` and a bare `prune` would lose track of this directory.
    #[test]
    fn sweep_keeps_the_label_of_a_slug_with_leftovers() {
        let slug = tempfile::tempdir().unwrap();
        std::fs::write(slug.path().join(state::ORIGIN_FILE), "/p").unwrap();
        std::fs::create_dir(slug.path().join("Dev")).unwrap();
        sweep_project_state_dir(slug.path());
        assert!(slug.path().join(state::ORIGIN_FILE).exists());

        std::fs::remove_dir(slug.path().join("Dev")).unwrap();
        sweep_project_state_dir(slug.path());
        assert!(!slug.path().exists());
    }

    #[test]
    fn removal_retries_a_stale_staging_directory() {
        let _home = crate::sys::TestHome::new();
        let project = tempfile::tempdir().unwrap();
        let bx = BoxRef::resolve(project.path(), "dev").unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        std::fs::write(bx.get_dir().join(state::RECIPE_FILE), "hw: {}\n").unwrap();
        let stale = bx
            .get_dir()
            .join(format!(".removing.{}.0", std::process::id()));
        std::fs::create_dir(&stale).unwrap();
        std::fs::write(stale.join("old"), "leftover").unwrap();
        assert_eq!(
            run(
                &crate::cli::RmArgs {
                    purge: false,
                    force: false,
                    timeout: Duration::ZERO,
                },
                Some("dev"),
                project.path(),
            )
            .unwrap(),
            ExitCode::SUCCESS
        );
        assert!(!stale.exists());
        assert!(bx.get_dir().join(state::RECIPE_FILE).exists());
    }

    #[test]
    fn removal_takes_the_setup_stamp_first_and_leaves_what_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let kept = [
            state::PID_FILE,
            state::RECIPE_FILE,
            state::PINNED_PATHS_FILE,
        ];
        let volumes = (0..32).map(|index| format!("vol-{index}.img"));
        for name in volumes.chain(kept.map(String::from)) {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        let stamp = dir.path().join(state::SETUP_STAMP);
        std::fs::write(&stamp, "").unwrap();

        let paths = list_removable_paths(dir.path(), true).unwrap();
        assert_eq!(paths.first(), Some(&stamp));
        assert_eq!(paths.len(), 33);
        assert!(
            kept.iter()
                .all(|name| !paths.contains(&dir.path().join(name)))
        );
    }

    #[test]
    fn a_late_staging_failure_restores_every_removed_entry() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("rootfs.img");
        let removed = dir.path().join("removed");
        std::fs::write(&image, b"image").unwrap();
        std::fs::create_dir(&removed).unwrap();
        assert!(stage_removal(&[image.clone(), dir.path().join("missing")], &removed).is_err());
        assert_eq!(std::fs::read(image).unwrap(), b"image");
        assert!(!removed.exists());
    }

    /// The lock here is this test's own, so killing the published process leaves the box held, as a
    /// VM that survives `SIGKILL` does. Removing it would delete images a VM still writes.
    #[test]
    fn force_keeps_a_box_that_is_still_held_after_the_kill() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::sys::TestHome::new();
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        std::fs::write(bx.get_dir().join(state::ROOTFS_FILE), b"image").unwrap();
        let lock = bx.lock_run().unwrap();
        BoxRef::mark_running(&lock).unwrap();
        let mut child = crate::sys::tests::build_test_child_command()
            .spawn()
            .unwrap();
        publish_host_pid(&bx, child.id());

        let args = crate::cli::RmArgs {
            purge: true,
            force: true,
            timeout: Duration::ZERO,
        };
        let error = format!("{:#}", run(&args, Some("dev"), dir.path()).unwrap_err());
        assert!(error.contains("after SIGKILL"), "{error}");
        assert!(bx.get_dir().join(state::ROOTFS_FILE).exists());
        child.wait().unwrap();
    }

    /// `rm --force` against a held box whose holder never published a pid
    /// refuses outright: there is no VM process to take the box away from, and
    /// deleting whatever is on disk would be guessing at whose data it is.
    #[test]
    fn force_against_a_holder_that_published_no_pid_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::sys::TestHome::new();
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        std::fs::write(bx.get_dir().join(state::ROOTFS_FILE), b"image").unwrap();
        let held = bx.lock_run().unwrap();

        let args = crate::cli::RmArgs {
            purge: true,
            force: true,
            timeout: Duration::ZERO,
        };
        let error = run(&args, Some("dev"), dir.path()).unwrap_err().to_string();
        assert_eq!(error, bx.another_command_holds_it().to_string());

        BoxRef::mark_running(&held).unwrap();
        assert_eq!(bx.read_vm_process(), None);
        let error = run(&args, Some("dev"), dir.path())
            .expect_err("nothing was signalled, so nothing may be removed");
        assert!(
            format!("{error:#}").contains("published no pid"),
            "{error:#}"
        );
        assert!(
            bx.get_dir().join(state::ROOTFS_FILE).exists(),
            "the image was deleted anyway"
        );
    }

    #[test]
    fn force_does_not_remove_a_box_with_an_unverified_pid() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::sys::TestHome::new();
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        std::fs::write(bx.get_dir().join(state::ROOTFS_FILE), b"image").unwrap();
        let lock = bx.lock_run().unwrap();
        BoxRef::mark_running(&lock).unwrap();
        let mut command = crate::sys::tests::build_test_child_command();
        let inheritance = crate::sys::pass_lock(&mut command, &lock).unwrap();
        let mut child = command.spawn().unwrap();
        drop(inheritance);
        std::fs::write(
            bx.get_dir().join(state::HOST_PID_FILE),
            format!("{} 1", child.id()),
        )
        .unwrap();
        drop(lock);

        let error = run(
            &crate::cli::RmArgs {
                purge: true,
                force: true,
                timeout: Duration::ZERO,
            },
            Some("dev"),
            dir.path(),
        )
        .expect_err("an unverified pid must not allow removal");
        assert!(
            format!("{error:#}").contains("identity is unknown"),
            "{error:#}"
        );
        assert!(bx.get_dir().join(state::ROOTFS_FILE).exists());
        assert!(child.try_wait().unwrap().is_none());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn force_preserves_setup_without_a_published_pid() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::sys::TestHome::new();
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        std::fs::write(bx.get_dir().join(state::ROOTFS_FILE), b"image").unwrap();
        let lock = bx.lock_run().unwrap();
        BoxRef::mark_setting_up(&lock).unwrap();

        let args = crate::cli::RmArgs {
            purge: true,
            force: true,
            timeout: Duration::ZERO,
        };
        let error =
            run(&args, Some("dev"), dir.path()).expect_err("a box mid-setup must not be removed");
        assert!(format!("{error:#}").contains("being set up"), "{error:#}");
        assert!(
            bx.get_dir().join(state::ROOTFS_FILE).exists(),
            "the image was deleted mid-setup"
        );
    }

    /// `rm` runs under the box lock, and that lock lives on `terra.pid`'s
    /// *inode* - so unlinking it mid-removal would end the exclusion while the
    /// images are still being deleted, letting a racing `terra <box>` lock a
    /// fresh file and boot onto a box this call is halfway through taking away.
    ///
    /// The two branches differ in what is left to protect: a removal that keeps
    /// the recipe keeps the lock file with it, and one that leaves nothing
    /// behind may unlink it - last, once there is nothing left to race for.
    #[test]
    fn rm_never_unlinks_the_lock_out_from_under_itself() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::sys::TestHome::new();
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        let build = || {
            let log = bx.get_dir().join(state::LOG_FILE);
            std::fs::create_dir_all(log.parent().unwrap()).unwrap();
            std::fs::write(bx.get_dir().join(state::RECIPE_FILE), "hw:\n  cpus: 1\n").unwrap();
            std::fs::write(bx.get_dir().join(state::ROOTFS_FILE), b"image").unwrap();
            std::fs::write(log, b"output").unwrap();
        };

        let rm = |purge| crate::cli::RmArgs {
            purge,
            force: false,
            timeout: Duration::from_secs(30),
        };
        build();
        assert_eq!(
            run(&rm(false), Some("dev"), dir.path()).unwrap(),
            ExitCode::SUCCESS
        );
        assert!(
            bx.get_dir().join(state::RECIPE_FILE).exists(),
            "the recipe should have been kept"
        );
        assert!(
            !bx.get_dir().join(state::ROOTFS_FILE).exists(),
            "the image should be gone"
        );
        assert!(
            !bx.get_dir().join(state::LOG_FILE).exists(),
            "the log should be gone"
        );
        assert!(
            bx.get_dir().join(state::PID_FILE).exists(),
            "the lock file was unlinked while the box still had a recipe to protect"
        );

        build();
        assert_eq!(
            run(&rm(true), Some("dev"), dir.path()).unwrap(),
            ExitCode::SUCCESS
        );
        assert!(
            !bx.get_dir().exists(),
            "--purge should leave nothing at all"
        );
    }

    /// The name is more likely a typo than a second `rm`, and success would let a CI cleanup step
    /// pass while the intended box stays.
    #[test]
    fn removing_a_box_that_was_never_there_fails_rather_than_reporting_success() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::sys::TestHome::new();
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        let rm = crate::cli::RmArgs {
            purge: true,
            force: false,
            timeout: Duration::from_secs(30),
        };

        let err = run(&rm, Some("dve"), dir.path())
            .expect_err("a box that was never set up must not report a successful removal")
            .to_string();
        assert!(err.contains("no box 'dve'"), "{err}");
        assert!(err.contains("terra ls"), "the way to look: {err}");

        // A failed setup can leave images without an applied recipe.
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        std::fs::write(bx.get_dir().join(state::ROOTFS_FILE), b"image").unwrap();
        assert_eq!(
            run(&rm, Some("dev"), dir.path()).unwrap(),
            ExitCode::SUCCESS
        );
        assert!(!bx.get_dir().exists());
    }
}
