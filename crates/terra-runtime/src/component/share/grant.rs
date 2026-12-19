use std::{io, path::Path, sync::Arc};

use terra_platform::filesystem::share::ShareHandle;

use crate::component::AccessMode;

#[derive(Clone)]
pub struct ShareGrant {
    pub(crate) root_file: Arc<ShareHandle>,
}

impl ShareGrant {
    #[must_use]
    pub fn access(&self) -> AccessMode {
        self.root_file.access()
    }

    pub fn new(root: &Path, access: AccessMode) -> io::Result<Self> {
        let file = terra_platform::filesystem::share::open_share_root(root)?;
        Ok(Self::from_file(file, access))
    }

    /// Reopens the root the launcher pinned as `expected` and refuses any other directory there.
    pub fn new_host_granted(
        root: &Path,
        access: AccessMode,
        expected: terra_platform::filesystem::share::FileId,
    ) -> io::Result<Self> {
        let file = terra_platform::filesystem::share::open_granted_share_root(root, expected)?;
        Ok(Self::from_file(file, access))
    }

    fn from_file(file: std::fs::File, access: AccessMode) -> Self {
        Self {
            root_file: Arc::new(ShareHandle::share_root(file, access)),
        }
    }
}

/// The root handles the pool serves, in grant order.
#[must_use]
pub fn root_handles(grants: &[ShareGrant]) -> Vec<Arc<ShareHandle>> {
    grants
        .iter()
        .map(|grant| Arc::clone(&grant.root_file))
        .collect()
}

#[must_use]
pub fn share_tag(index: usize) -> String {
    format!("terra-share-{index}")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::symlink as symlink_dir;
    #[cfg(windows)]
    use std::os::windows::fs::symlink_dir;

    #[test]
    fn mount_source_requires_a_directory_without_a_leaf_symlink() {
        let root = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(root.path()).unwrap();
        let directory = base.join("directory");
        std::fs::create_dir(&directory).unwrap();
        let link = base.join("link");
        symlink_dir(&directory, &link).unwrap();
        assert!(ShareGrant::new(&directory, AccessMode::ReadOnly).is_ok());
        assert!(ShareGrant::new(&link, AccessMode::ReadOnly).is_err());
        let file = base.join("file");
        std::fs::write(&file, b"file").unwrap();
        assert!(ShareGrant::new(&file, AccessMode::ReadWrite).is_err());
    }

    #[test]
    fn mount_source_rejects_a_symlinked_ancestor() {
        let root = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(root.path()).unwrap();
        let expected_parent = base.join("expected");
        let private_parent = base.join("private");
        std::fs::create_dir_all(expected_parent.join("share")).unwrap();
        std::fs::create_dir_all(private_parent.join("share")).unwrap();
        let expected = expected_parent.join("share");
        std::fs::rename(&expected_parent, base.join("moved")).unwrap();
        symlink_dir(&private_parent, &expected_parent).unwrap();
        assert!(ShareGrant::new(&expected, AccessMode::ReadWrite).is_err());
    }

    /// A share under a parent the user can only pass through (mode 0711 on a multi-user host)
    /// opens on macOS and Windows, so Linux must not need read permission on its ancestors.
    #[cfg(unix)]
    #[test]
    fn mount_source_needs_only_search_permission_on_ancestors() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().unwrap();
        let parent = std::fs::canonicalize(root.path())
            .unwrap()
            .join("search-only");
        std::fs::create_dir_all(parent.join("share")).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o311)).unwrap();
        let grant = ShareGrant::new(&parent.join("share"), AccessMode::ReadOnly);
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        grant.unwrap();
    }
}
