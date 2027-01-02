//! Files written beside their destination and renamed over it once complete.

use anyhow::{Context, Result};
use std::fs::File;
use std::path::{Path, PathBuf};
use tempfile::{NamedTempFile, TempPath};

const STAGING_FILE_PREFIX: &str = ".terra-stage.";
const STAGING_FILE_SUFFIX: &str = ".tmp";

fn is_staging_temp(name: &str) -> bool {
    name.starts_with(STAGING_FILE_PREFIX) && name.ends_with(STAGING_FILE_SUFFIX)
}

/// Remove abandoned staging files while holding the box lock.
pub(crate) fn sweep_staging_temps(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        if entry.file_name().to_str().is_some_and(is_staging_temp) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn get_parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn sync_parent_dir(path: &Path) -> Result<()> {
    // Windows cannot sync a directory.
    if cfg!(unix) {
        File::open(get_parent_dir(path))
            .and_then(|parent| parent.sync_all())
            .context("syncing the parent directory")?;
    }
    Ok(())
}

pub(crate) fn remove_durably(path: &Path) -> Result<()> {
    crate::sys::remove_file_if_present(path)
        .with_context(|| format!("removing {}", path.display()))?;
    sync_parent_dir(path)
}

/// An empty file beside `destination`, private to its owner, for [`StagedFile::finish`].
pub(crate) fn create_staging_file(destination: &Path) -> Result<NamedTempFile> {
    let dir = get_parent_dir(destination);
    // TempPath::persist passes long paths straight to Win32. Use an ordinary file so
    // std::fs::rename can install it without leaving FILE_ATTRIBUTE_TEMPORARY set.
    let mut options = File::options();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    tempfile::Builder::new()
        .prefix(STAGING_FILE_PREFIX)
        .suffix(STAGING_FILE_SUFFIX)
        .make_in(dir, |path| options.open(path))
        .with_context(|| format!("creating a staging file in {}", dir.display()))
}

/// A complete file on disk, waiting to replace its destination.
pub(crate) struct StagedFile {
    temporary: TempPath,
    destination: PathBuf,
}

impl StagedFile {
    pub(crate) fn finish(file: NamedTempFile, destination: &Path) -> Result<Self> {
        file.as_file()
            .sync_all()
            .context("syncing the staged file")?;
        Ok(Self {
            temporary: file.into_temp_path(),
            destination: destination.to_owned(),
        })
    }

    pub(crate) fn commit(mut self) -> Result<()> {
        std::fs::rename(&self.temporary, &self.destination)
            .with_context(|| format!("installing {}", self.destination.display()))?;
        self.temporary.disable_cleanup(true);
        sync_parent_dir(&self.destination)
    }
}

pub(crate) fn stage_file(
    path: &Path,
    write: impl FnOnce(&mut File) -> Result<()>,
) -> Result<StagedFile> {
    let mut file = create_staging_file(path)?;
    write(file.as_file_mut())?;
    StagedFile::finish(file, path)
}

pub(crate) fn staged_write(path: &Path, write: impl FnOnce(&mut File) -> Result<()>) -> Result<()> {
    stage_file(path, write)?.commit()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn list_names(dir: &Path) -> Vec<OsString> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect()
    }

    /// A staged write replaces its target only through the final rename: a
    /// failure anywhere in filling the temporary leaves what was installed
    /// byte-identical and takes the temporary with it.
    #[test]
    fn a_failed_staged_write_leaves_the_installed_file_alone() {
        use std::io::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join(crate::state::ROOTFS_FILE);
        std::fs::write(&target, b"old bytes").unwrap();

        let err = staged_write(&target, |out| {
            out.write_all(b"half of something")?;
            anyhow::bail!("the write failed")
        })
        .expect_err("the closure failed on purpose");
        assert!(err.to_string().contains("the write failed"), "{err}");
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"old bytes",
            "a failed write replaced the live file"
        );
        assert_eq!(list_names(dir.path()), [crate::state::ROOTFS_FILE]);

        staged_write(&target, |out| {
            out.write_all(b"fresh bytes")?;
            Ok(())
        })
        .expect("an uneventful write installs");
        assert_eq!(std::fs::read(&target).unwrap(), b"fresh bytes");
        let metadata = std::fs::metadata(&target).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_TEMPORARY;
            assert_eq!(metadata.file_attributes() & FILE_ATTRIBUTE_TEMPORARY, 0);
        }

        let targets = tempfile::tempdir().unwrap();
        let target_dir = targets.path().join("target-dir");
        std::fs::create_dir(&target_dir).unwrap();
        assert!(staged_write(&target_dir, |_| Ok(())).is_err());
        assert_eq!(list_names(targets.path()), ["target-dir"]);
    }

    /// The longest file name a filesystem takes leaves no room for an added suffix.
    #[test]
    fn a_staging_name_does_not_grow_with_its_destination() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("x".repeat(255));
        let staged =
            stage_file(&target, |out| Ok(std::io::Write::write_all(out, b"new")?)).unwrap();
        assert!(!target.exists());
        let [name] = list_names(dir.path()).try_into().unwrap();
        assert!(is_staging_temp(name.to_str().unwrap()), "{name:?}");
        staged.commit().unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert_eq!(list_names(dir.path()).len(), 1);
    }

    #[test]
    fn a_staged_write_replaces_a_symlink_destination() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("image.img");
        let redirected = dir.path().join("redirected");
        std::fs::write(&redirected, b"original").unwrap();
        crate::sys::symlink_file(&redirected, &target).unwrap();

        staged_write(&target, |_| Ok(())).unwrap();
        assert!(std::fs::symlink_metadata(&target).unwrap().is_file());
        assert_eq!(std::fs::read(&redirected).unwrap(), b"original");
    }

    #[test]
    fn a_staged_write_follows_a_parent_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real_parent = dir.path().join("real");
        std::fs::create_dir(&real_parent).unwrap();
        let linked_parent = dir.path().join("linked");
        crate::sys::symlink_dir(&real_parent, &linked_parent).unwrap();

        staged_write(&linked_parent.join("image.img"), |_| Ok(())).unwrap();
        assert!(real_parent.join("image.img").is_file());
    }

    #[test]
    fn a_sweep_takes_only_files_with_staging_names() {
        let dir = tempfile::tempdir().unwrap();
        let (_, staged) = create_staging_file(&dir.path().join("rootfs.img"))
            .unwrap()
            .keep()
            .unwrap();
        let kept_names = ["vol-data.img", ".notes.4242.tmp", ".terra-stage.0.42.bak"];
        for name in kept_names {
            std::fs::write(dir.path().join(name), b"keep me").unwrap();
        }

        sweep_staging_temps(dir.path());

        assert!(!staged.exists());
        for name in kept_names {
            assert!(dir.path().join(name).exists(), "swept {name}");
        }
    }
}
