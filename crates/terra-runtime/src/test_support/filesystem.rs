use std::path::Path;

use wasmtime::{Engine, Result};

use crate::component::AccessMode;
use crate::component::share::{ShareGrant, SharePool, root_handles};

use super::fuse::{MountedShare, ShareLayout, ShareLimits};

async fn mount_share(
    component: &wasmtime::component::Component,
    engine: &Engine,
    directory: &Path,
    access: AccessMode,
) -> Result<MountedShare> {
    let grant = ShareGrant::new(&directory.canonicalize()?, access).map_err(|error| {
        wasmtime::Error::from(error).context(format!(
            "opening filesystem device suite share {}",
            directory.display()
        ))
    })?;
    let pool = SharePool::new(root_handles(&[grant])).map_err(wasmtime::Error::msg)?;
    let mut share = MountedShare::mount(
        component,
        engine,
        pool,
        0,
        "device_suite",
        ShareLayout::STANDARD,
        ShareLimits {
            nodes: Some(128),
            ..ShareLimits::UNLIMITED
        },
    )
    .await?;
    share.initialize_prune().await?;
    Ok(share)
}

#[cfg(unix)]
pub fn create_fifo(path: &Path) -> Result<()> {
    let status = std::process::Command::new("mkfifo").arg(path).status()?;
    wasmtime::ensure!(status.success(), "creating the FIFO fixture");
    Ok(())
}

/// A writable share mounted through the share component, for fuzzing guest request sequences.
pub struct FuzzShare {
    share: MountedShare,
    runtime: tokio::runtime::Runtime,
}

impl FuzzShare {
    /// Mounts `directory` through `component`, which the caller compiled for `engine`.
    pub fn mount(
        engine: &Engine,
        component: &wasmtime::component::Component,
        directory: &Path,
    ) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let share = runtime.block_on(mount_share(
            component,
            engine,
            directory,
            AccessMode::ReadWrite,
        ))?;
        Ok(Self { share, runtime })
    }

    /// The device's reply to one FUSE request, whatever its error.
    pub fn request(&mut self, opcode: u32, node: u64, body: &[u8]) -> Result<Vec<u8>> {
        self.runtime
            .block_on(self.share.try_send(opcode, node, body))
    }

    pub fn close(self) -> Result<()> {
        self.runtime.block_on(self.share.shutdown())
    }
}

#[cfg(test)]
mod tests {
    use wasmtime::ensure;
    use wasmtime::error::Context as _;

    use super::super::fuse::{
        self, CREATE, EBADF, ENOENT, EROFS, FSYNC, GETATTR, LINK, LOOKUP, MKDIR, O_RDONLY, O_RDWR,
        OPEN, OPENDIR, READ, READDIR, READLINK, RELEASE, RELEASEDIR, RENAME, RMDIR, ROOT, SETATTR,
        STATFS, SYMLINK, UNLINK, WRITE,
    };
    use super::*;
    use crate::TrustedArtifacts;

    #[tokio::test(flavor = "multi_thread")]
    async fn share_component_serves_writable_and_read_only_grants() {
        let artifacts = crate::test_fixtures::trusted_artifacts();
        let engine = crate::engine::device_engine().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let writable = directory.path().join("writable");
        let readonly = directory.path().join("readonly");
        std::fs::create_dir_all(&writable).unwrap();
        std::fs::create_dir_all(readonly.join("directory")).unwrap();
        std::fs::write(readonly.join("file"), b"readonly fixture").unwrap();
        run_writable(&artifacts, &engine, &writable)
            .await
            .context("writable filesystem fixture")
            .unwrap();
        run_readonly(&artifacts, &engine, &readonly)
            .await
            .context("read-only filesystem fixture")
            .unwrap();
    }

    async fn run_writable(
        artifacts: &TrustedArtifacts,
        engine: &Engine,
        directory: &Path,
    ) -> Result<()> {
        let component = artifacts.share.deserialize(engine)?;
        let mut share = mount_share(&component, engine, directory, AccessMode::ReadWrite)
            .await
            .context("mounting writable filesystem share")?;
        let (node, handle) = exercise_file_io(&mut share, directory).await?;
        share
            .try_request(RENAME, ROOT, &fuse::rename_body("file", "renamed"), 0)
            .await?;
        ensure!(
            !directory.join("file").exists(),
            "filesystem rename removes source"
        );
        let looked_up = share
            .try_request(LOOKUP, ROOT, &fuse::name_body("renamed"), 0)
            .await?;
        ensure!(
            fuse::reply_u64(&looked_up, 16) == node,
            "filesystem rename preserves node"
        );
        share
            .try_request(LINK, ROOT, &fuse::link_body(node, "linked"), 0)
            .await?;
        ensure!(
            std::fs::read(directory.join("linked"))? == b"filesys",
            "filesystem hardlink readback"
        );
        exercise_symlink(&mut share, directory).await?;
        share
            .try_request(MKDIR, ROOT, &fuse::mkdir_body("directory"), 0)
            .await?;
        ensure!(
            directory.join("directory").is_dir(),
            "filesystem mkdir host readback"
        );
        let directory_handle = exercise_readdir_and_statfs(&mut share).await?;
        let opened = share
            .try_request(OPEN, node, &fuse::open_body(O_RDONLY), 0)
            .await?;
        let read_handle = fuse::reply_u64(&opened, 16);
        let read = share
            .try_request(READ, node, &fuse::io_body(read_handle, 0, 4096), 0)
            .await?;
        ensure!(&read[16..] == b"filesys", "filesystem reopened readback");
        // A guest kernel that sends OPEN for a FIFO node must not block a host thread awaiting a writer.
        #[cfg(unix)]
        {
            create_fifo(&directory.join("pipe"))?;
            let pipe = share
                .try_request(LOOKUP, ROOT, &fuse::name_body("pipe"), 0)
                .await?;
            share
                .try_request(
                    OPEN,
                    fuse::reply_u64(&pipe, 16),
                    &fuse::open_body(O_RDONLY),
                    fuse::EOPNOTSUPP,
                )
                .await
                .context("filesystem open of a FIFO")?;
            share
                .try_request(UNLINK, ROOT, &fuse::name_body("pipe"), 0)
                .await?;
        }
        for released_handle in [handle, read_handle] {
            share
                .try_request(RELEASE, node, &fuse::release_body(released_handle), 0)
                .await?;
        }
        share
            .try_request(RELEASEDIR, ROOT, &directory_handle.to_le_bytes(), 0)
            .await?;
        for name in ["symlink", "linked", "renamed"] {
            share
                .try_request(UNLINK, ROOT, &fuse::name_body(name), 0)
                .await?;
        }
        share
            .try_request(RMDIR, ROOT, &fuse::name_body("directory"), 0)
            .await?;
        share
            .try_request(LOOKUP, ROOT, &fuse::name_body("renamed"), ENOENT)
            .await?;
        ensure!(
            std::fs::read_dir(directory)?.next().is_none(),
            "filesystem unlink/rmdir host readback"
        );
        share.shutdown().await
    }

    async fn exercise_readdir_and_statfs(share: &mut MountedShare) -> Result<u64> {
        let opened = share.try_request(OPENDIR, ROOT, &[], 0).await?;
        let directory_handle = fuse::reply_u64(&opened, 16);
        let entries = share
            .try_request(READDIR, ROOT, &fuse::io_body(directory_handle, 0, 4096), 0)
            .await?;
        let names: Vec<_> = fuse::dirents(&entries)
            .ok_or_else(|| wasmtime::Error::msg("filesystem directory entries"))?
            .into_iter()
            .map(|(_, name)| name)
            .collect();
        for name in ["renamed", "linked", "symlink", "directory"] {
            ensure!(
                names.iter().any(|listed| listed == name),
                "filesystem readdir misses {name}"
            );
        }
        let filesystem = share.try_request(STATFS, ROOT, &[], 0).await?;
        ensure!(
            fuse::reply_u64(&filesystem, 16) > 0 && fuse::reply_u32(&filesystem, 56) > 0,
            "filesystem statfs capacity"
        );
        Ok(directory_handle)
    }

    async fn exercise_symlink(share: &mut MountedShare, directory: &Path) -> Result<()> {
        let symlink = share
            .try_request(SYMLINK, ROOT, &fuse::symlink_body("symlink", "renamed"), 0)
            .await?;
        let symlink_node = fuse::reply_u64(&symlink, 16);
        let target = share.try_request(READLINK, symlink_node, &[], 0).await?;
        ensure!(&target[16..] == b"renamed", "filesystem symlink target");
        // Windows stores guest links the way WSL does, which std classifies but cannot read.
        #[cfg(windows)]
        let is_host_symlink = std::fs::symlink_metadata(directory.join("symlink"))?.is_symlink();
        #[cfg(not(windows))]
        let is_host_symlink =
            std::fs::read_link(directory.join("symlink"))? == Path::new("renamed");
        ensure!(is_host_symlink, "filesystem host symlink readback");
        Ok(())
    }

    async fn exercise_file_io(share: &mut MountedShare, directory: &Path) -> Result<(u64, u64)> {
        let created = share
            .try_request(CREATE, ROOT, &fuse::create_body("file"), 0)
            .await?;
        let node = fuse::reply_u64(&created, 16);
        let handle = fuse::reply_u64(&created, 144);
        let payload = b"filesystem device suite writes through terra:share";
        let written = share
            .try_request(WRITE, node, &fuse::write_body(handle, 0, payload), 0)
            .await?;
        ensure!(
            usize::try_from(fuse::reply_u32(&written, 16))? == payload.len(),
            "filesystem write count"
        );
        share
            .try_request(FSYNC, node, &fuse::fsync_body(handle), 0)
            .await?;
        ensure!(
            std::fs::read(directory.join("file"))? == payload,
            "filesystem host write readback"
        );
        let read = share
            .try_request(READ, node, &fuse::io_body(handle, 0, 4096), 0)
            .await?;
        ensure!(&read[16..] == payload, "share component readback");
        let stat = share.try_request(GETATTR, node, &[], 0).await?;
        ensure!(
            fuse::reply_u64(&stat, 40) == u64::try_from(payload.len())?,
            "filesystem stat size"
        );
        let changed = share
            .try_request(SETATTR, node, &fuse::setattr_body(Some(0o640), Some(7)), 0)
            .await?;
        ensure!(
            fuse::reply_u64(&changed, 40) == 7,
            "filesystem truncate stat"
        );
        #[cfg(unix)]
        ensure!(
            fuse::reply_u32(&changed, 92) & 0o777 == 0o640,
            "filesystem mode change"
        );
        ensure!(
            std::fs::read(directory.join("file"))? == b"filesys",
            "filesystem host truncate readback"
        );
        Ok((node, handle))
    }

    async fn run_readonly(
        artifacts: &TrustedArtifacts,
        engine: &Engine,
        directory: &Path,
    ) -> Result<()> {
        let component = artifacts.share.deserialize(engine)?;
        let mut share = mount_share(&component, engine, directory, AccessMode::ReadOnly).await?;
        let looked_up = share
            .try_request(LOOKUP, ROOT, &fuse::name_body("file"), 0)
            .await?;
        let node = fuse::reply_u64(&looked_up, 16);
        let opened = share
            .try_request(OPEN, node, &fuse::open_body(O_RDONLY), 0)
            .await?;
        let handle = fuse::reply_u64(&opened, 16);
        let read = share
            .try_request(READ, node, &fuse::io_body(handle, 0, 4096), 0)
            .await?;
        ensure!(
            &read[16..] == b"readonly fixture",
            "readonly filesystem read"
        );
        for (opcode, target, body) in [
            (OPEN, node, fuse::open_body(O_RDWR)),
            (SETATTR, node, fuse::setattr_body(Some(0o640), Some(7))),
            (CREATE, ROOT, fuse::create_body("new")),
            (MKDIR, ROOT, fuse::mkdir_body("directory")),
            (RENAME, ROOT, fuse::rename_body("file", "renamed")),
            (LINK, ROOT, fuse::link_body(node, "linked")),
            (SYMLINK, ROOT, fuse::symlink_body("symlink", "file")),
        ] {
            share.try_request(opcode, target, &body, EROFS).await?;
        }
        share
            .try_request(UNLINK, ROOT, &fuse::name_body("file"), EROFS)
            .await?;
        share
            .try_request(RMDIR, ROOT, &fuse::name_body("directory"), EROFS)
            .await?;
        share
            .try_request(WRITE, node, &fuse::write_body(handle, 0, b"x"), EBADF)
            .await?;
        ensure!(
            std::fs::read(directory.join("file"))? == b"readonly fixture",
            "readonly filesystem preserves host contents"
        );
        let mut names = std::fs::read_dir(directory)?
            .map(|entry| Ok(entry?.file_name()))
            .collect::<Result<Vec<_>>>()?;
        names.sort();
        ensure!(
            names == ["directory", "file"] && directory.join("directory").is_dir(),
            "readonly filesystem refusals leave the directory as it was"
        );
        share.shutdown().await
    }
}
