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
    use super::super::fuse::{
        self, CREATE, EBADF, EROFS, LINK, LOOKUP, MKDIR, O_RDONLY, O_RDWR, OPEN, READ, RENAME,
        RMDIR, ROOT, SETATTR, SYMLINK, UNLINK, WRITE,
    };
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn share_component_refuses_every_change_to_a_read_only_grant() {
        let engine = crate::engine::device_engine().unwrap();
        let root = tempfile::tempdir().unwrap();
        let directory = root.path();
        std::fs::create_dir(directory.join("directory")).unwrap();
        std::fs::write(directory.join("file"), b"readonly fixture").unwrap();
        let component = crate::test_fixtures::trusted_artifacts()
            .share
            .deserialize(&engine)
            .unwrap();
        let mut share = mount_share(&component, &engine, directory, AccessMode::ReadOnly)
            .await
            .unwrap();
        let looked_up = share
            .try_request(LOOKUP, ROOT, &fuse::name_body("file"), 0)
            .await
            .unwrap();
        let node = fuse::reply_u64(&looked_up, 16);
        let opened = share
            .try_request(OPEN, node, &fuse::open_body(O_RDONLY), 0)
            .await
            .unwrap();
        let handle = fuse::reply_u64(&opened, 16);
        let read = share
            .try_request(READ, node, &fuse::io_body(handle, 0, 4096), 0)
            .await
            .unwrap();
        assert!(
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
            share
                .try_request(opcode, target, &body, EROFS)
                .await
                .unwrap();
        }
        share
            .try_request(UNLINK, ROOT, &fuse::name_body("file"), EROFS)
            .await
            .unwrap();
        share
            .try_request(RMDIR, ROOT, &fuse::name_body("directory"), EROFS)
            .await
            .unwrap();
        share
            .try_request(WRITE, node, &fuse::write_body(handle, 0, b"x"), EBADF)
            .await
            .unwrap();
        assert!(
            std::fs::read(directory.join("file")).unwrap() == b"readonly fixture",
            "readonly filesystem preserves host contents"
        );
        let mut names: Vec<_> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        assert!(
            names == ["directory", "file"] && directory.join("directory").is_dir(),
            "readonly filesystem refusals leave the directory as it was"
        );
        share.shutdown().await.unwrap();
    }
}
