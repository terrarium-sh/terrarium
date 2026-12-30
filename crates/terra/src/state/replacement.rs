//! Recoverable replacement of a box's recipe, approved paths and imported images.

use super::BoxRef;
use crate::vm::image::{ImageGrowth, grow_images};
use anyhow::{Context, Result};
use std::path::Path;

const PARTIAL_REPLACEMENT_DIR: &str = "replacement.partial";
const COMPLETE_REPLACEMENT_DIR: &str = "replacement";

impl BoxRef {
    pub(crate) fn has_pending_replacement(&self) -> bool {
        self.dir.join(COMPLETE_REPLACEMENT_DIR).is_dir()
    }

    /// Once the directory is renamed, the next lock finishes an interrupted replacement.
    pub(crate) fn replace_files(
        &self,
        growth: &[ImageGrowth],
        write_files: impl FnOnce(&BoxRef) -> Result<()>,
    ) -> Result<()> {
        let partial = self.dir.join(PARTIAL_REPLACEMENT_DIR);
        std::fs::create_dir(&partial).with_context(|| format!("creating {}", partial.display()))?;
        let incoming = BoxRef::from_state_dir(partial.clone(), &self.project_dir);
        let written = write_files(&incoming).and_then(|()| {
            grow_images(growth, || {
                std::fs::rename(&partial, self.dir.join(COMPLETE_REPLACEMENT_DIR))
                    .with_context(|| format!("completing {}", partial.display()))
            })
        });
        match (written, self.finish_replacement()) {
            (Ok(()), settled) => settled,
            (Err(error), Ok(())) => Err(error),
            (Err(error), Err(settle_error)) => Err(settle_error).context(format!("{error:#}")),
        }
    }

    pub(crate) fn finish_replacement(&self) -> Result<()> {
        let partial = self.dir.join(PARTIAL_REPLACEMENT_DIR);
        if let Err(error) = std::fs::remove_dir_all(&partial)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(error).with_context(|| format!("removing {}", partial.display()));
        }
        let complete = self.dir.join(COMPLETE_REPLACEMENT_DIR);
        move_files_if_present(&complete, &self.dir).with_context(|| {
            format!(
                "moving the files in {} into {self} - fix the reported path to retry, or use \
                 `terra {} rm --purge` to discard the box",
                complete.display(),
                self.get_name(),
            )
        })
    }
}

fn move_files_if_present(from: &Path, to: &Path) -> Result<()> {
    if !from.try_exists()? {
        return Ok(());
    }
    for file in std::fs::read_dir(from)?.collect::<std::io::Result<Vec<_>>>()? {
        let destination = to.join(file.file_name());
        std::fs::rename(file.path(), &destination)
            .with_context(|| format!("replacing {}", destination.display()))?;
    }
    Ok(std::fs::remove_dir(from)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{RECIPE_FILE, ROOTFS_FILE, resolve_box_ref};
    use crate::sys::TestHome;

    /// Only a complete replacement reaches the box's files. One killed while it was written, such
    /// as an import that was still unpacking, is removed and its images do not stay on the disk.
    #[test]
    fn the_next_lock_finishes_a_complete_replacement_and_removes_a_partial_one() {
        for (replacement_dir, expected_root) in [
            (PARTIAL_REPLACEMENT_DIR, "old root"),
            (COMPLETE_REPLACEMENT_DIR, "new root"),
        ] {
            let _home = TestHome::new();
            let dir = tempfile::tempdir().unwrap();
            let bx = resolve_box_ref(dir.path());
            let replacement = bx.get_dir().join(replacement_dir);
            std::fs::create_dir_all(&replacement).unwrap();
            let root = bx.get_dir().join(ROOTFS_FILE);
            std::fs::write(&root, "old root").unwrap();
            std::fs::write(replacement.join(ROOTFS_FILE), "new root").unwrap();
            let _lock = bx.lock_run().unwrap();
            assert_eq!(std::fs::read_to_string(&root).unwrap(), expected_root);
            assert!(!replacement.exists(), "{replacement_dir}");
        }
    }

    #[test]
    fn taking_the_lock_reports_a_partial_replacement_it_cannot_remove() {
        let _home = TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let bx = resolve_box_ref(dir.path());
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        let partial = bx.get_dir().join(PARTIAL_REPLACEMENT_DIR);
        std::fs::write(&partial, b"blocks staging").unwrap();

        let error = bx.lock_run().unwrap_err();
        assert!(
            error.to_string().contains(PARTIAL_REPLACEMENT_DIR),
            "{error:#}"
        );
        assert!(error.to_string().contains("removing"), "{error:#}");
        assert!(error.downcast_ref::<std::io::Error>().is_some());

        std::fs::remove_file(&partial).unwrap();
        let _lock = bx.lock_run().unwrap();
        bx.replace_files(&[], |_| Ok(())).unwrap();
        assert!(!partial.exists());
    }

    #[test]
    fn a_replacement_reports_both_a_write_error_and_a_cleanup_error() {
        let _home = TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let bx = resolve_box_ref(dir.path());
        let _lock = bx.lock_run().unwrap();

        let error = bx
            .replace_files(&[], |incoming| {
                std::fs::remove_dir(incoming.get_dir()).unwrap();
                std::fs::write(incoming.get_dir(), b"blocks cleanup").unwrap();
                anyhow::bail!("unpacking failed");
            })
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("unpacking failed"), "{message}");
        assert!(message.contains("removing"), "{message}");
        assert!(message.contains(PARTIAL_REPLACEMENT_DIR), "{message}");
    }

    #[tokio::test]
    async fn setup_finds_the_recipe_of_a_fresh_pending_import() {
        let _home = TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let bx = BoxRef::resolve(dir.path(), "fresh").unwrap();
        let import = bx.get_dir().join(COMPLETE_REPLACEMENT_DIR);
        std::fs::create_dir_all(&import).unwrap();
        std::fs::write(import.join(RECIPE_FILE), "{}").unwrap();
        std::fs::write(import.join(ROOTFS_FILE), "imported root").unwrap();
        BoxRef::from_state_dir(import.clone(), dir.path())
            .write_setup_stamp()
            .unwrap();

        let args = crate::cli::SetupArgs {
            dry_run: true,
            trust: crate::cli::TrustRecipeArg {
                trust_recipe: Some(None),
            },
            timeout: None,
        };
        assert_eq!(
            crate::cmd::setup::run(&args, None, dir.path(), dir.path(), false)
                .await
                .unwrap(),
            std::process::ExitCode::SUCCESS
        );
        assert!(!import.exists());
        assert!(bx.is_set_up());
    }
}
