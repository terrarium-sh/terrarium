//! `terra prune` - remove every box whose project directory is gone.

use crate::cmd::ls;
use crate::cmd::rm::{RecipeFate, remove_locked_box};
use crate::render;
use crate::state::{self, BoxRef, BoxState};
use anyhow::Result;
use std::path::Path;
use std::process::ExitCode;

/// `project_dir` limits the prune to that project's boxes; `None` covers the
/// whole machine.
pub fn run(
    args: &crate::cli::PruneArgs,
    project_dir: Option<&Path>,
    is_at_a_terminal: bool,
) -> Result<ExitCode> {
    let listed = match project_dir {
        Some(project_dir) => ls::list_boxes_of_project(project_dir)?,
        None => ls::list_boxes_on_this_machine()?,
    };
    let readable = ls::read_box_states(listed);
    let gone_boxes: Vec<BoxRef> = readable
        .boxes
        .into_iter()
        .filter(|(_, box_state)| *box_state == BoxState::Gone)
        .map(|(bx, _)| bx)
        .collect();
    let exit_code = prune_gone_boxes(&gone_boxes, args, is_at_a_terminal)?;
    Ok(if readable.has_skipped_a_box {
        ExitCode::FAILURE
    } else {
        exit_code
    })
}

fn prune_gone_boxes(
    gone_boxes: &[BoxRef],
    args: &crate::cli::PruneArgs,
    is_at_a_terminal: bool,
) -> Result<ExitCode> {
    if gone_boxes.is_empty() {
        eprintln!("terra: no boxes whose project directory is gone");
        return Ok(ExitCode::SUCCESS);
    }
    for bx in gone_boxes {
        eprintln!("{}", ls::format_machine_wide_entry(bx, BoxState::Gone));
    }
    eprintln!(
        "terra: a project below an unmounted drive's mount point counts as gone - mount it first to keep its boxes"
    );
    if !args.yes {
        anyhow::ensure!(
            is_at_a_terminal,
            "not removed - pass --yes to remove these boxes without a terminal to ask on"
        );
        let question = match gone_boxes.len() {
            1 => "terra: remove this box, its data and its recipe? [y/N] ".to_string(),
            count => {
                format!("terra: remove these {count} boxes, their data and their recipes? [y/N] ")
            }
        };
        anyhow::ensure!(crate::approval::confirm(&question)?, "nothing removed");
    }
    Ok(remove_boxes(gone_boxes))
}

fn remove_boxes(boxes: &[BoxRef]) -> ExitCode {
    let mut exit_code = ExitCode::SUCCESS;
    for bx in boxes {
        if let Err(error) = remove_gone_box(bx) {
            eprintln!("terra: {bx} not removed: {}", render::render_error(&error));
            exit_code = ExitCode::FAILURE;
        }
    }
    exit_code
}

fn remove_gone_box(bx: &BoxRef) -> Result<()> {
    // Another rm can take the box while the question waits; locking would recreate it.
    if !bx.get_dir().is_dir() {
        return Ok(());
    }
    // Lock before the check, so no setup can bring the box back in between.
    let _lock = bx.lock_run()?;
    if !state::is_project_dir_gone(bx.get_project_dir()) {
        eprintln!("terra: {bx} has its project directory back - kept");
        return Ok(());
    }
    remove_locked_box(bx, RecipeFate::Purge)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_box(project: &Path, name: &str) -> BoxRef {
        let bx = BoxRef::resolve(project, name).unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        std::fs::write(bx.get_dir().join(state::RECIPE_FILE), "hw: {}\n").unwrap();
        std::fs::write(bx.get_dir().join(state::ROOTFS_FILE), "root").unwrap();
        bx.write_origin().unwrap();
        bx
    }

    /// Prune takes the box whose project directory was deleted, with its slug
    /// directory, and leaves every file of a box whose project still exists -
    /// its root image too, which `rm` without `--purge` would also have taken.
    #[test]
    fn prune_removes_only_boxes_whose_project_is_gone() {
        let _home = crate::sys::TestHome::new();
        let kept_project = tempfile::tempdir().unwrap();
        let gone_project = tempfile::tempdir().unwrap();
        let kept = make_box(kept_project.path(), "dev");
        let gone = make_box(gone_project.path(), "dev");
        let gone_slug_dir = gone.get_dir().parent().unwrap().to_path_buf();
        std::fs::remove_dir(gone_project.path()).unwrap();

        let args = crate::cli::PruneArgs { yes: true };
        assert_eq!(run(&args, None, false).unwrap(), ExitCode::SUCCESS);

        for file in [state::RECIPE_FILE, state::ROOTFS_FILE] {
            assert!(kept.get_dir().join(file).exists(), "{file}");
        }
        let kept_slug_dir = kept.get_dir().parent().unwrap();
        assert!(kept_slug_dir.join(state::ORIGIN_FILE).exists());
        assert!(!gone_slug_dir.exists(), "{}", gone_slug_dir.display());
    }

    /// `--project` limits prune to the boxes of that one gone project.
    #[test]
    fn a_project_dir_limits_prune_to_its_boxes() {
        let _home = crate::sys::TestHome::new();
        let named_project = tempfile::tempdir().unwrap();
        let other_project = tempfile::tempdir().unwrap();
        let named = make_box(named_project.path(), "dev");
        let other = make_box(other_project.path(), "dev");
        std::fs::remove_dir(named_project.path()).unwrap();
        std::fs::remove_dir(other_project.path()).unwrap();

        let args = crate::cli::PruneArgs { yes: true };
        let exit_code = run(&args, Some(named_project.path()), false).unwrap();
        assert_eq!(exit_code, ExitCode::SUCCESS);
        assert!(!named.get_dir().exists());
        assert!(other.get_dir().join(state::ROOTFS_FILE).exists());
    }

    /// Without a terminal, only `--yes` removes anything.
    #[test]
    fn prune_without_a_terminal_needs_yes() {
        let _home = crate::sys::TestHome::new();
        let project = tempfile::tempdir().unwrap();
        let bx = make_box(project.path(), "dev");
        std::fs::remove_dir(project.path()).unwrap();

        let refused = run(&crate::cli::PruneArgs { yes: false }, None, false).unwrap_err();
        assert!(refused.to_string().contains("--yes"), "{refused:#}");
        assert!(bx.get_dir().join(state::ROOTFS_FILE).exists());
    }

    /// A box whose run lock is held is running, not gone, even with its
    /// project directory deleted - prune leaves it to the VM holding it.
    #[test]
    fn prune_leaves_a_held_box() {
        let _home = crate::sys::TestHome::new();
        let project = tempfile::tempdir().unwrap();
        let bx = make_box(project.path(), "dev");
        std::fs::remove_dir(project.path()).unwrap();
        let _lock = bx.lock_run().unwrap();

        let args = crate::cli::PruneArgs { yes: true };
        assert_eq!(run(&args, None, false).unwrap(), ExitCode::SUCCESS);
        assert!(bx.get_dir().join(state::ROOTFS_FILE).exists());
    }

    /// The project can come back while the question waits; it is checked
    /// again under the box's lock, just before the box would be removed.
    #[test]
    fn a_project_that_came_back_keeps_its_box() {
        let _home = crate::sys::TestHome::new();
        let project = tempfile::tempdir().unwrap();
        let bx = make_box(project.path(), "dev");

        assert_eq!(remove_boxes(std::slice::from_ref(&bx)), ExitCode::SUCCESS);
        assert!(bx.get_dir().join(state::ROOTFS_FILE).exists());
    }

    /// A box another `rm` took while the question waited stays removed, even
    /// once its project is back: locking it would recreate its state directory,
    /// and the project's return would then keep that empty box.
    #[test]
    fn a_box_removed_meanwhile_is_not_recreated() {
        let _home = crate::sys::TestHome::new();
        let project = tempfile::tempdir().unwrap();
        let bx = make_box(project.path(), "dev");
        std::fs::remove_dir_all(bx.get_dir()).unwrap();

        assert_eq!(remove_boxes(std::slice::from_ref(&bx)), ExitCode::SUCCESS);
        assert!(!bx.get_dir().exists());
    }

    /// A box whose state cannot be read is skipped, not fatal: prune is what
    /// you reach for when state is broken, and the gone boxes still go. The
    /// command still fails, so a script can tell a skip from a clean machine.
    #[test]
    fn an_unreadable_box_does_not_block_the_gone_ones() {
        let _home = crate::sys::TestHome::new();
        let corrupt_project = tempfile::tempdir().unwrap();
        let gone_project = tempfile::tempdir().unwrap();
        let corrupt = make_box(corrupt_project.path(), "dev");
        // A link to itself is neither present nor missing.
        let stamp = corrupt.get_dir().join(state::SETUP_STAMP);
        crate::sys::symlink_file(&stamp, &stamp).unwrap();
        assert!(corrupt.get_state().is_err());
        let gone = make_box(gone_project.path(), "dev");
        std::fs::remove_dir(gone_project.path()).unwrap();

        let args = crate::cli::PruneArgs { yes: true };
        assert_eq!(run(&args, None, false).unwrap(), ExitCode::FAILURE);
        assert!(corrupt.get_dir().join(state::ROOTFS_FILE).exists());
        assert!(!gone.get_dir().exists());
    }

    /// A box that cannot be removed - here, one a VM took after the question -
    /// fails the command but does not keep the next box.
    #[test]
    fn one_box_that_fails_does_not_keep_the_rest() {
        let _home = crate::sys::TestHome::new();
        let projects = tempfile::tempdir().unwrap();
        let held_project = projects.path().join("held");
        let gone_project = projects.path().join("gone");
        std::fs::create_dir(&held_project).unwrap();
        std::fs::create_dir(&gone_project).unwrap();
        let held = make_box(&held_project, "dev");
        let gone = make_box(&gone_project, "dev");
        std::fs::remove_dir(&held_project).unwrap();
        std::fs::remove_dir(&gone_project).unwrap();
        let _lock = held.lock_run().unwrap();

        assert_eq!(
            remove_boxes(&[held.clone(), gone.clone()]),
            ExitCode::FAILURE
        );
        assert!(held.get_dir().join(state::ROOTFS_FILE).exists());
        assert!(!gone.get_dir().exists());
    }
}
