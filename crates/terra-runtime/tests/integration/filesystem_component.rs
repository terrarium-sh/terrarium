use crate::support;

#[cfg(unix)]
use std::os::unix::fs::symlink as symlink_file;
#[cfg(windows)]
use std::os::windows::fs::symlink_file;
use std::path::Path;

use terra_limits::{MAX_SHARE_NODES, MAX_SHARE_PATH_BYTES};
use terra_platform::filesystem::share::MIN_OPEN_FILES;
use terra_runtime::component::AccessMode;
use terra_runtime::component::share::ShareGrant;
use terra_runtime::engine::device_engine;
use terra_runtime::test_support::fuse::{
    self, BATCH_FORGET, CREATE, DESTROY, EBADF, EINVAL, EISDIR, EMFILE, ENAMETOOLONG, ENFILE,
    ENODEV, ENOENT, ENOSYS, ENOTDIR, EOPNOTSUPP, EPERM, EROFS, ESTALE, FORGET, FSYNC, GETATTR,
    LINK, LOOKUP, MKDIR, MountedShare, O_RDONLY, O_RDWR, O_TRUNC, O_WRONLY, OPEN, OPENDIR, READ,
    READDIR, READDIRPLUS, READLINK, RELEASE, RELEASEDIR, RENAME, RENAME2, RMDIR, ROOT, SETATTR,
    SETXATTR, STATFS, SYMLINK, Share, ShareLayout, UNLINK, USED, WRITE, open_shares,
};
use terra_runtime::test_support::virtio;
use wasmtime::component::Component;

/// Limits a mount lowers below the production defaults.
#[derive(Clone, Copy)]
struct Limits {
    /// Host descriptors the shares of one VM divide among themselves.
    descriptors: Option<usize>,
    /// Nodes the component's node table can hold.
    nodes: Option<u32>,
}

const UNLIMITED: Limits = Limits {
    descriptors: None,
    nodes: None,
};

fn share_grant(path: &Path, access: AccessMode) -> ShareGrant {
    ShareGrant::new(
        &std::fs::canonicalize(path).expect("canonical mount"),
        access,
    )
    .expect("grant")
}

async fn mount(path: &Path, access: AccessMode, limits: Limits) -> MountedShare {
    let share = open_shares(&[share_grant(path, access)], limits.descriptors).remove(0);
    mount_share(share, limits).await
}

async fn mount_share(share: Share, limits: Limits) -> MountedShare {
    let engine = device_engine().expect("engine");
    let component = Component::new(&engine, support::artifacts::wasm::SHARE).expect("component");
    let max_nodes = limits
        .nodes
        .unwrap_or_else(|| u32::try_from(MAX_SHARE_NODES).expect("node limit"));
    MountedShare::mount(
        &component,
        &engine,
        share,
        "test",
        ShareLayout::STANDARD,
        max_nodes,
    )
    .await
    .expect("mounted share")
}

/// RENAME from the request's node into `new_parent`.
fn rename_into_body(new_parent: u64, old: &str, new: &str) -> Vec<u8> {
    let mut body = new_parent.to_le_bytes().to_vec();
    body.extend(fuse::name_body(old));
    body.extend(fuse::name_body(new));
    body
}

/// SETATTR of the access and modification times.
fn set_times_body(seconds: u64) -> Vec<u8> {
    let mut body = vec![0; 84];
    body[..4].copy_from_slice(&(16_u32 | 32).to_le_bytes());
    body[32..40].copy_from_slice(&seconds.to_le_bytes());
    body[40..48].copy_from_slice(&seconds.to_le_bytes());
    body
}

/// Linux sends and expects the seconds of a time before 1970 as a negative number.
#[tokio::test(flavor = "multi_thread")]
async fn times_before_1970_are_set_and_reported() {
    const DAY_SECONDS: u64 = 24 * 60 * 60;
    let root = tempfile::tempdir().expect("tempdir");
    let path = root.path().join("file");
    std::fs::write(&path, b"data").expect("fixture");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let file = mounted.lookup(ROOT, "file").await;
    let seconds = DAY_SECONDS.wrapping_neg();
    let attributes = mounted
        .request(SETATTR, file, &set_times_body(seconds), 0)
        .await;
    assert_eq!(fuse::reply_u64(&attributes, 64), seconds);
    let modified = std::fs::metadata(&path).and_then(|metadata| metadata.modified());
    let day_before = std::time::UNIX_EPOCH - std::time::Duration::from_secs(DAY_SECONDS);
    assert_eq!(modified.expect("modified time"), day_before);
    mounted.close();
}

/// A full-size write fits the host call. A larger one, which only a hostile guest kernel sends,
/// is refused with EINVAL, and another request that takes several copies to read gets its answer.
/// Both leave the device serving.
#[tokio::test(flavor = "multi_thread")]
async fn big_write_crosses_guest_pages_and_survives_fsync() {
    let root = tempfile::tempdir().expect("tempdir");
    let path = root.path().join("large");
    std::fs::write(&path, []).expect("fixture");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let inode = mounted.lookup(ROOT, "large").await;
    let handle = mounted.open(inode, O_RDWR).await;

    let payload: Vec<u8> = (0..256 * 1024)
        .map(|index| u8::try_from((index * 37 + 13) % 251).expect("payload byte"))
        .collect();
    let written = mounted
        .request(WRITE, inode, &fuse::write_body(handle, 123, &payload), 0)
        .await;
    assert_eq!(fuse::reply_u32(&written, 16), 256 * 1024);

    let overwrite = b"across-page-boundary";
    let overwritten = mounted
        .request(WRITE, inode, &fuse::write_body(handle, 4093, overwrite), 0)
        .await;
    assert_eq!(
        usize::try_from(fuse::reply_u32(&overwritten, 16)).expect("overwritten bytes"),
        overwrite.len()
    );

    let fsync = fuse::fsync_body(handle);
    mounted.request(FSYNC, inode, &fsync, 0).await;
    let oversized = fuse::write_body(handle, 123, &vec![0; 256 * 1024 + 1]);
    mounted.request(WRITE, inode, &oversized, EINVAL).await;
    mounted.request(SETXATTR, inode, &oversized, ENOSYS).await;
    mounted.request(FSYNC, inode, &fsync, 0).await;
    let mut expected = vec![0; 123];
    expected.extend_from_slice(&payload);
    expected[4093..4093 + overwrite.len()].copy_from_slice(overwrite);
    assert_eq!(std::fs::read(&path).expect("host readback"), expected);
    let truncated = mounted
        .request(SETATTR, inode, &fuse::setattr_body(None, Some(7)), 0)
        .await;
    assert_eq!(fuse::reply_u64(&truncated, 40), 7);
    assert_eq!(std::fs::read(&path).expect("host truncate"), expected[..7]);
    mounted.close();
}

/// An open file remains readable after rename and unlink on every host platform.
#[tokio::test(flavor = "multi_thread")]
async fn wasm_filesystem_component_serves_files_through_terra_share() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::write(root.path().join("visible"), b"data").expect("fixture");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let visible = mounted.lookup(ROOT, "visible").await;
    assert_ne!(visible, 0);
    let handle = mounted.open(visible, O_RDONLY).await;
    assert_eq!(mounted.read(visible, handle, 4).await, b"data");

    let created = mounted
        .request(CREATE, ROOT, &fuse::create_body("written"), 0)
        .await;
    let inode = fuse::reply_u64(&created, 16);
    let expected_mode = if cfg!(unix) { 0o100_600 } else { 0o100_755 };
    assert_eq!(fuse::reply_u32(&created, 116), expected_mode);
    #[cfg(unix)]
    assert_eq!(
        std::os::unix::fs::MetadataExt::mode(
            &std::fs::metadata(root.path().join("written")).expect("created metadata")
        ),
        expected_mode
    );
    let handle = fuse::reply_u64(&created, 144);
    let written = mounted
        .request(WRITE, inode, &fuse::write_body(handle, 0, b"new"), 0)
        .await;
    assert_eq!(fuse::reply_u32(&written, 16), 3);
    assert_eq!(mounted.read(inode, handle, 3).await, b"new");
    let getattr = mounted.request(GETATTR, inode, &[], 0).await;
    assert_eq!(fuse::reply_u32(&getattr, 92), expected_mode);
    let setattr = mounted
        .request(
            SETATTR,
            inode,
            &fuse::setattr_body(Some(0o100_640), None),
            0,
        )
        .await;
    assert_eq!(
        fuse::reply_u32(&setattr, 92),
        if cfg!(unix) { 0o100_640 } else { 0o100_755 }
    );
    mounted
        .request(RENAME, ROOT, &fuse::rename_body("written", "renamed"), 0)
        .await;
    assert_eq!(
        std::fs::read(root.path().join("renamed")).expect("renamed file"),
        b"new"
    );
    assert!(!root.path().join("written").exists());
    let reopened = mounted.open(inode, O_RDONLY).await;
    assert_eq!(mounted.read(inode, reopened, 3).await, b"new");
    assert_eq!(mounted.lookup(ROOT, "renamed").await, inode);
    mounted
        .request(UNLINK, ROOT, &fuse::name_body("renamed"), 0)
        .await;
    assert_eq!(mounted.read(inode, handle, 3).await, b"new");
    let statfs = mounted.request(STATFS, ROOT, &[], 0).await;
    assert_ne!(fuse::reply_u64(&statfs, 16), 0);
    assert_ne!(fuse::reply_u32(&statfs, 56), 0);
    mounted.close();
    assert!(!root.path().join("renamed").exists());
    assert!(!root.path().join("written").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn wasm_filesystem_component_links_then_unlinks_the_original_path() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::write(root.path().join("old"), b"data").expect("fixture");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let node = mounted.lookup(ROOT, "old").await;
    mounted
        .request(LINK, ROOT, &fuse::link_body(node, "new"), 0)
        .await;
    mounted
        .request(UNLINK, ROOT, &fuse::name_body("old"), 0)
        .await;
    mounted.request(GETATTR, node, &[], 0).await;
    let handle = mounted.open(node, O_RDONLY).await;
    assert_eq!(mounted.read(node, handle, 4).await, b"data");
    mounted.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn wasm_filesystem_component_retains_symlink_targets_after_rename() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::write(root.path().join("visible"), b"data").expect("fixture");
    symlink_file("visible", root.path().join("link")).expect("symlink fixture");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let link = mounted.lookup(ROOT, "link").await;
    let target = mounted.request(READLINK, link, &[], 0).await;
    assert_eq!(&target[16..], b"visible");
    mounted
        .request(RENAME, ROOT, &fuse::rename_body("link", "renamed-link"), 0)
        .await;
    let target = mounted.request(READLINK, link, &[], 0).await;
    assert_eq!(&target[16..], b"visible");
    mounted.close();
}

/// A guest-created symlink reports its target length as its size and reads back its target,
/// while an absolute target is refused with EPERM. Windows stores it WSL-style, so the host never
/// follows it.
#[tokio::test(flavor = "multi_thread")]
async fn wasm_filesystem_component_creates_guest_symlinks() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::write(root.path().join("visible"), b"data").expect("fixture");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let created = mounted
        .request(
            SYMLINK,
            ROOT,
            &fuse::symlink_body("guest-link", "visible"),
            0,
        )
        .await;
    let link = fuse::reply_u64(&created, 16);
    assert_eq!(
        fuse::reply_u64(&created, 64),
        u64::try_from(b"visible".len()).expect("size")
    );
    let target = mounted.request(READLINK, link, &[], 0).await;
    assert_eq!(&target[16..], b"visible");
    mounted
        .request(
            SYMLINK,
            ROOT,
            &fuse::symlink_body("absolute", "/etc/passwd"),
            EPERM,
        )
        .await;
    mounted
        .request(MKDIR, ROOT, &fuse::mkdir_body("directory"), 0)
        .await;
    assert!(root.path().join("directory").is_dir());
    let handle = mounted.open_directory(ROOT).await;
    let page = mounted
        .request(READDIR, ROOT, &fuse::io_body(handle, 0, 4096), 0)
        .await;
    let mut names: Vec<_> = fuse::dirents(&page)
        .expect("directory page")
        .into_iter()
        .map(|(_, name)| name)
        .collect();
    names.sort();
    assert_eq!(names, ["directory", "guest-link", "visible"]);
    mounted.close();
    let host_link = root.path().join("guest-link");
    assert!(
        std::fs::symlink_metadata(&host_link)
            .expect("host link")
            .file_type()
            .is_symlink()
    );
    #[cfg(windows)]
    assert!(std::fs::read(&host_link).is_err());
    #[cfg(not(windows))]
    assert_eq!(std::fs::read(&host_link).expect("followed link"), b"data");
    assert!(!root.path().join("absolute").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn wasm_filesystem_component_retains_linked_nodes_after_forget() {
    let root = tempfile::tempdir().expect("tempdir");
    for name in ["linked", "spare", "replacement"] {
        std::fs::write(root.path().join(name), []).expect("fixture");
    }
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let linked = mounted.lookup(ROOT, "linked").await;
    mounted
        .request(LINK, ROOT, &fuse::link_body(linked, "second-link"), 0)
        .await;
    mounted.forget(linked).await;
    let spare = mounted.lookup(ROOT, "spare").await;
    mounted.forget(spare).await;
    mounted.lookup(ROOT, "replacement").await;
    mounted.request(GETATTR, linked, &[], 0).await;
    mounted.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn wasm_filesystem_component_refreshes_a_relooked_up_node_path() {
    let root = tempfile::tempdir().expect("tempdir");
    symlink_file("first", root.path().join("old")).expect("symlink fixture");
    std::fs::hard_link(root.path().join("old"), root.path().join("new"))
        .expect("hard link fixture");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let node = mounted.lookup(ROOT, "old").await;
    assert_eq!(mounted.lookup(ROOT, "new").await, node);
    mounted
        .request(UNLINK, ROOT, &fuse::name_body("old"), 0)
        .await;
    mounted.lookup(ROOT, "new").await;
    let target = mounted.request(READLINK, node, &[], 0).await;
    assert_eq!(&target[16..], b"first");
    mounted.close();
}

/// A name the guest looks up and does not find answers without a node, so the guest remembers
/// that it is missing. A node whose recorded name now holds something else answers ESTALE: the guest kernel
/// then walks the path again with revalidation, and those LOOKUPs record the current names. That
/// holds even when the name holds a symlink the device would refuse to open, or a file where a
/// directory was.
#[tokio::test(flavor = "multi_thread")]
async fn wasm_filesystem_component_tells_missing_names_from_stale_nodes() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::write(root.path().join("file"), b"data").expect("fixture");
    std::fs::create_dir(root.path().join("directory")).expect("directory fixture");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    mounted.lookup_missing(ROOT, "missing").await;
    let node = mounted.lookup(ROOT, "file").await;
    let directory = mounted.lookup(ROOT, "directory").await;
    std::fs::rename(root.path().join("file"), root.path().join("kept")).expect("rename");
    symlink_file("elsewhere", root.path().join("file")).expect("symlink");
    std::fs::rename(
        root.path().join("directory"),
        root.path().join("kept-directory"),
    )
    .expect("rename directory");
    std::fs::write(root.path().join("directory"), b"file").expect("file over directory");
    mounted
        .request(OPEN, node, &fuse::open_body(O_RDONLY), ESTALE)
        .await;
    mounted
        .request(LOOKUP, directory, &fuse::name_body("child"), ESTALE)
        .await;
    mounted.close();
}

/// A guest that holds a directory open reaches what is below it after the host moved it, as through
/// `openat`. Without the open directory the old path is stale.
#[tokio::test(flavor = "multi_thread")]
async fn nodes_below_an_open_directory_follow_its_move_on_the_host() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(root.path().join("old/sub")).expect("directory fixture");
    std::fs::write(root.path().join("old/file"), b"data").expect("fixture");
    std::fs::write(root.path().join("old/sub/file"), b"deep").expect("fixture");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let directory = mounted.lookup(ROOT, "old").await;
    let sub = mounted.lookup(directory, "sub").await;
    let known = mounted.lookup(directory, "file").await;
    let opened = mounted.open_directory(directory).await;
    std::fs::rename(root.path().join("old"), root.path().join("new")).expect("host rename");
    std::fs::create_dir(root.path().join("old")).expect("impostor directory");

    let found = mounted.lookup(directory, "file").await;
    assert_eq!(found, known);
    let created = mounted
        .request(CREATE, directory, &fuse::create_body("new"), 0)
        .await;
    let (created_node, created_handle) = (
        fuse::reply_u64(&created, 16),
        fuse::reply_u64(&created, 144),
    );
    mounted
        .request(
            WRITE,
            created_node,
            &fuse::write_body(created_handle, 0, b"new"),
            0,
        )
        .await;
    mounted.release(created_node, created_handle).await;
    assert_eq!(
        std::fs::read(root.path().join("new/new")).expect("created file"),
        b"new"
    );
    assert!(!root.path().join("old/new").exists());
    let deep = mounted.lookup(sub, "file").await;
    for (node, contents) in [(found, b"data"), (deep, b"deep")] {
        mounted.request(GETATTR, node, &[], 0).await;
        let handle = mounted.open(node, O_RDONLY).await;
        assert_eq!(mounted.read(node, handle, 4).await, contents);
        mounted.release(node, handle).await;
    }
    mounted
        .request(LINK, sub, &fuse::link_body(found, "linked"), 0)
        .await;
    let body = rename_into_body(directory, "linked", "moved");
    mounted.request(RENAME, sub, &body, 0).await;
    assert!(root.path().join("new/moved").exists());

    let listing = mounted.open_directory(sub).await;
    mounted.release_directory(sub, listing).await;
    mounted.release_directory(directory, opened).await;
    mounted
        .request(OPEN, found, &fuse::open_body(O_RDONLY), ESTALE)
        .await;
    mounted
        .request(LOOKUP, directory, &fuse::name_body("file"), ESTALE)
        .await;
    mounted.close();
}

/// A stale node's truncating open, attribute changes and LINK answer ESTALE without touching the
/// file that replaced its recorded name or the original that was moved aside. A new LOOKUP gives
/// the replacement its own node.
#[tokio::test(flavor = "multi_thread")]
async fn wasm_filesystem_component_refuses_to_change_a_stale_nodes_replacement() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::write(root.path().join("value"), b"original").expect("fixture");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let node = mounted.lookup(ROOT, "value").await;
    std::fs::rename(root.path().join("value"), root.path().join("moved")).expect("host rename");
    std::fs::write(root.path().join("value"), b"replacement").expect("impostor");
    let before = std::fs::metadata(root.path().join("value")).expect("impostor metadata");
    mounted
        .request(OPEN, node, &fuse::open_body(O_WRONLY | O_TRUNC), ESTALE)
        .await;
    for body in [
        fuse::setattr_body(None, Some(0)),
        fuse::setattr_body(Some(0o100_700), None),
        set_times_body(1),
    ] {
        mounted.request(SETATTR, node, &body, ESTALE).await;
    }
    mounted
        .request(LINK, ROOT, &fuse::link_body(node, "linked"), ESTALE)
        .await;
    assert!(!root.path().join("linked").exists());
    let after = std::fs::metadata(root.path().join("value")).expect("impostor metadata");
    assert_eq!(after.permissions(), before.permissions());
    assert_eq!(after.modified().ok(), before.modified().ok());

    let replacement = mounted.lookup(ROOT, "value").await;
    assert_ne!(replacement, node);
    let handle = mounted.open(replacement, O_RDONLY).await;
    assert_eq!(mounted.read(replacement, handle, 11).await, b"replacement");
    mounted.close();
    assert_eq!(
        std::fs::read(root.path().join("value")).expect("impostor"),
        b"replacement"
    );
    assert_eq!(
        std::fs::read(root.path().join("moved")).expect("original"),
        b"original"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn wasm_filesystem_component_rejects_an_unlinked_node_path() {
    let root = tempfile::tempdir().expect("tempdir");
    symlink_file("first", root.path().join("link")).expect("symlink fixture");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let node = mounted.lookup(ROOT, "link").await;
    mounted
        .request(UNLINK, ROOT, &fuse::name_body("link"), 0)
        .await;
    mounted.request(READLINK, node, &[], ESTALE).await;
    mounted.close();
}

/// A file the guest holds open keeps working after its name is unlinked, as `fstat`,
/// `ftruncate`, `write` and `fsync` on an open temporary file expect.
#[tokio::test(flavor = "multi_thread")]
async fn wasm_filesystem_component_serves_an_unlinked_open_file() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::write(root.path().join("temporary"), b"data").expect("fixture");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let node = mounted.lookup(ROOT, "temporary").await;
    let handle = mounted.open(node, O_RDWR).await;
    mounted
        .request(UNLINK, ROOT, &fuse::name_body("temporary"), 0)
        .await;
    let attributes = mounted.request(GETATTR, node, &[], 0).await;
    assert_eq!(fuse::reply_u64(&attributes, 40), 4);
    if cfg!(unix) {
        assert_eq!(fuse::reply_u32(&attributes, 96), 0, "link count");
    }
    let truncated = mounted
        .request(SETATTR, node, &fuse::setattr_body(None, Some(1)), 0)
        .await;
    assert_eq!(fuse::reply_u64(&truncated, 40), 1);
    mounted
        .request(WRITE, node, &fuse::write_body(handle, 1, b"one"), 0)
        .await;
    mounted
        .request(FSYNC, node, &fuse::fsync_body(handle), 0)
        .await;
    assert_eq!(mounted.read(node, handle, 4).await, b"done");
    let attributes = mounted.request(GETATTR, node, &[], 0).await;
    assert_eq!(fuse::reply_u64(&attributes, 40), 4);
    assert!(!root.path().join("temporary").exists());
    mounted.close();
}

/// A truncated release leaves the handle usable. An eight-byte release names and removes it.
#[tokio::test(flavor = "multi_thread")]
async fn release_requires_a_complete_file_or_directory_handle() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::write(root.path().join("file"), b"data").expect("fixture");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let file_node = mounted.lookup(ROOT, "file").await;
    let file = mounted.open(file_node, O_RDONLY).await;
    let directory = mounted.open_directory(ROOT).await;

    for (release, read, node, handle, closed_handle_error) in [
        (RELEASE, READ, file_node, file, EBADF),
        (RELEASEDIR, READDIR, ROOT, directory, ENOENT),
    ] {
        let release_body = handle.to_le_bytes();
        let read_body = fuse::io_body(handle, 0, 4096);
        mounted
            .request(release, node, &release_body[..7], EINVAL)
            .await;
        assert!(mounted.request(read, node, &read_body, 0).await.len() > 16);
        mounted.request(release, node, &release_body, 0).await;
        mounted
            .request(read, node, &read_body, closed_handle_error)
            .await;
    }
    mounted.close();
}

/// A full component node table refuses namespace mutations before the host sees them. A lookup
/// still learns that a name is missing, and refuses only a new node.
#[tokio::test(flavor = "multi_thread")]
async fn wasm_filesystem_component_rejects_namespace_mutations_when_nodes_are_full() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::write(root.path().join("known"), b"").expect("fixture");
    std::fs::write(root.path().join("present"), b"").expect("fixture");
    let limits = Limits {
        nodes: Some(2),
        ..UNLIMITED
    };
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, limits).await;
    mounted.initialize().await;
    let known = mounted.lookup(ROOT, "known").await;
    for (opcode, body) in [
        (CREATE, fuse::create_body("created")),
        (MKDIR, fuse::mkdir_body("directory")),
        (SYMLINK, fuse::symlink_body("link", "target")),
        (LINK, fuse::link_body(known, "hard")),
    ] {
        mounted.request(opcode, ROOT, &body, EMFILE).await;
    }
    mounted.lookup_missing(ROOT, "missing").await;
    mounted
        .request(LOOKUP, ROOT, &fuse::name_body("present"), EMFILE)
        .await;
    for name in ["created", "directory", "link", "hard"] {
        assert!(!root.path().join(name).exists());
    }
    mounted.close();
}

/// A guest kernel never mixes these up, and the host opens a file and a directory the same way.
#[tokio::test(flavor = "multi_thread")]
async fn open_refuses_a_directory_and_opendir_a_file() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::write(root.path().join("file"), b"").expect("fixture");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let file = mounted.lookup(ROOT, "file").await;
    mounted
        .request(OPEN, ROOT, &fuse::open_body(O_RDONLY), EISDIR)
        .await;
    mounted.request(OPENDIR, file, &[0; 8], ENOTDIR).await;
    mounted.close();
}

/// Only held opens take descriptors: with the budget spent, opens answer ENFILE before the host
/// changes anything, every other request keeps working, and a RELEASE makes room again.
#[tokio::test(flavor = "multi_thread")]
async fn held_opens_alone_spend_the_descriptor_budget() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::write(root.path().join("held"), b"held").expect("fixture");
    std::fs::write(root.path().join("value"), b"original").expect("fixture");
    let limits = Limits {
        descriptors: Some(1 + MIN_OPEN_FILES),
        ..UNLIMITED
    };
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, limits).await;
    mounted.initialize().await;
    let node = mounted.lookup(ROOT, "held").await;
    let directory = mounted.open_directory(ROOT).await;
    let mut handles = Vec::new();
    for _ in 1..MIN_OPEN_FILES {
        handles.push(mounted.open(node, O_RDONLY).await);
    }

    let value = mounted.lookup(ROOT, "value").await;
    for (opcode, target, body) in [
        (OPEN, node, fuse::open_body(O_RDONLY)),
        (OPEN, value, fuse::open_body(O_WRONLY | O_TRUNC)),
        (OPENDIR, ROOT, vec![0; 8]),
        (CREATE, ROOT, fuse::create_body("created")),
    ] {
        mounted.request(opcode, target, &body, ENFILE).await;
    }
    assert_eq!(
        std::fs::read(root.path().join("value")).expect("value"),
        b"original"
    );
    assert!(!root.path().join("created").exists());

    mounted.request(GETATTR, value, &[], 0).await;
    mounted
        .request(MKDIR, ROOT, &fuse::mkdir_body("directory"), 0)
        .await;
    mounted
        .request(RENAME, ROOT, &fuse::rename_body("value", "renamed"), 0)
        .await;
    mounted
        .request(UNLINK, ROOT, &fuse::name_body("renamed"), 0)
        .await;
    assert!(root.path().join("directory").is_dir());
    assert!(!root.path().join("value").exists());

    mounted
        .release(node, handles.pop().expect("a handle"))
        .await;
    let reopened = mounted.open_after_release(node).await;
    assert_eq!(mounted.read(node, reopened, 4).await, b"held");
    mounted.release_directory(ROOT, directory).await;
    mounted.close();
}

/// A scan over many times the descriptor budget can visit every file using normal release and
/// forget. The directory stream remains usable throughout the scan.
#[tokio::test(flavor = "multi_thread")]
async fn directory_scan_reuses_descriptors_after_release_and_forget() {
    const FILES: usize = 130;

    let root = tempfile::tempdir().expect("tempdir");
    for index in 0..FILES {
        std::fs::write(root.path().join(format!("file-{index}")), b"x").expect("fixture");
    }
    let limits = Limits {
        descriptors: Some(1 + MIN_OPEN_FILES),
        ..UNLIMITED
    };
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, limits).await;
    mounted.initialize().await;
    let directory = mounted.open_directory(ROOT).await;
    let mut cookie = 0;
    let mut visited = std::collections::BTreeSet::new();
    loop {
        let reply = mounted
            .request(READDIR, ROOT, &fuse::io_body(directory, cookie, 2048), 0)
            .await;
        let entries = fuse::dirents(&reply).expect("directory page");
        if entries.is_empty() {
            break;
        }
        for (next_cookie, name) in entries {
            cookie = next_cookie;
            let node = mounted.lookup(ROOT, &name).await;
            let file = mounted.open_after_release(node).await;
            assert_eq!(mounted.read(node, file, 1).await, b"x");
            mounted.release(node, file).await;
            mounted.forget(node).await;
            assert!(visited.insert(name), "directory cookie repeats an entry");
        }
    }
    assert_eq!(
        visited,
        (0..FILES).map(|index| format!("file-{index}")).collect()
    );
    mounted.release_directory(ROOT, directory).await;
    mounted.close();
}

/// A host rename makes the previous name stale. The replacement under that name must never be
/// used through the old node, whose identity is restored by looking up the directory's new name.
#[tokio::test(flavor = "multi_thread")]
async fn wasm_filesystem_component_reopens_a_renamed_directory_only_after_relookup() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(root.path().join("a")).expect("directory");
    std::fs::write(root.path().join("a/child"), b"contents").expect("child");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let a = mounted.lookup(ROOT, "a").await;
    let child = mounted.lookup(a, "child").await;
    std::fs::rename(root.path().join("a"), root.path().join("moved")).expect("host rename");
    std::fs::create_dir(root.path().join("a")).expect("impostor directory");
    std::fs::write(root.path().join("a/child"), b"impostor").expect("impostor child");

    mounted.request(GETATTR, child, &[], ESTALE).await;
    assert_eq!(mounted.lookup(ROOT, "moved").await, a);
    mounted.request(GETATTR, child, &[], 0).await;
    let handle = mounted.open(child, O_RDONLY).await;
    assert_eq!(mounted.read(child, handle, 8).await, b"contents");
    mounted.close();
}

/// Removing a looked-up directory succeeds and makes its unopened node stale.
#[tokio::test(flavor = "multi_thread")]
async fn wasm_filesystem_component_removes_a_looked_up_directory() {
    let root = tempfile::tempdir().expect("tempdir");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let created = mounted
        .request(MKDIR, ROOT, &fuse::mkdir_body("directory"), 0)
        .await;
    let inode = fuse::reply_u64(&created, 16);
    mounted.lookup(ROOT, "directory").await;
    mounted
        .request(RMDIR, ROOT, &fuse::name_body("directory"), 0)
        .await;
    assert!(!root.path().join("directory").exists());
    mounted.request(GETATTR, inode, &[], ESTALE).await;
    mounted.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn readdir_skips_a_full_batch_of_deleted_entries() {
    let root = tempfile::tempdir().expect("tempdir");
    for index in 0..130 {
        std::fs::write(root.path().join(format!("file-{index}")), []).expect("fixture");
    }
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let opened = mounted.request(OPENDIR, ROOT, &[], 0).await;
    let handle = fuse::reply_u64(&opened, 16);
    let mut entries = Vec::new();
    let mut cookie = 0;
    for _ in 0..3 {
        let page = mounted
            .request(READDIR, ROOT, &fuse::io_body(handle, cookie, 4096), 0)
            .await;
        let page = fuse::dirents(&page).expect("directory page");
        cookie = page.last().expect("page").0;
        entries.extend(page);
    }
    assert_eq!(entries.len(), 130);
    for (_, name) in &entries[1..65] {
        std::fs::remove_file(root.path().join(name)).expect("delete cached entry");
    }
    let page = mounted
        .request(READDIR, ROOT, &fuse::io_body(handle, entries[0].0, 4096), 0)
        .await;
    assert_eq!(fuse::dirents(&page).expect("page"), entries[65..129]);
    mounted.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn wasm_worker_drains_a_single_doorbell_without_native_queue_scheduling() {
    let root = tempfile::tempdir().expect("tempdir");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let pending = [0, 1].map(|slot| {
        let unique = mounted.next_unique() + u64::from(slot);
        let staged = mounted.stage(slot, GETATTR, unique, ROOT, &[]);
        staged.expect("stage request")
    });
    mounted.publish(&[0, 1]).expect("publish requests");
    for pending in pending {
        assert_eq!(fuse::reply_error(&mounted.receive(pending).await), 0);
    }
    // Concurrent requests may complete in either order; virtio only requires each head once.
    let memory = mounted.ram().memory();
    let mut used_heads = [USED + 12, USED + 20].map(|offset| {
        let bytes = memory.read(offset, 4).expect("used head");
        u32::from_le_bytes(bytes.try_into().expect("u32 head"))
    });
    used_heads.sort_unstable();
    assert_eq!(used_heads, [0, 2]);
    mounted
        .channel()
        .write(virtio::STATUS, &[0; 4])
        .expect("reset stays live");
    assert_eq!(
        mounted
            .channel()
            .read(virtio::MAGIC_VALUE, 4)
            .expect("MMIO remains live"),
        virtio::MAGIC.to_le_bytes()
    );
    mounted.close();
}

/// ENOSYS lets Linux cache unsupported xattr opcodes and report EOPNOTSUPP to callers, and stop
/// sending a FLUSH for every close.
#[tokio::test(flavor = "multi_thread")]
async fn wasm_filesystem_component_rejects_unsupported_opcodes_without_parsing() {
    let root = tempfile::tempdir().expect("tempdir");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    for opcode in [21, 22, 23, 24, 25, 31, 32, 33, 43, 46, 50] {
        let error = if (21..=25).contains(&opcode) {
            ENOSYS
        } else {
            EOPNOTSUPP
        };
        mounted.request(opcode, u64::MAX, &[], error).await;
    }
    mounted.close();
}

/// A name is cached for a second while the node table has room, and not at all once it is full,
/// so the guest gives unused nodes back.
#[tokio::test(flavor = "multi_thread")]
async fn entry_ttl_follows_the_node_table_fill() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::write(root.path().join("file"), []).expect("fixture");
    for (nodes, entry_ttl) in [(None, 1), (Some(2), 0)] {
        let limits = Limits { nodes, ..UNLIMITED };
        let mut mounted = mount(root.path(), AccessMode::ReadWrite, limits).await;
        mounted.initialize().await;
        let entry = mounted
            .request(LOOKUP, ROOT, &fuse::name_body("file"), 0)
            .await;
        assert_eq!(fuse::reply_u64(&entry, 32), entry_ttl);
        assert_eq!(fuse::reply_u64(&entry, 40), 1);
        assert_eq!(fuse::reply_u32(&entry, 48), 0);
        mounted.close();
    }
}

/// Lists the root with `READDIRPLUS`, sorted by name.
async fn list_root_with_entries(mounted: &mut MountedShare) -> Vec<fuse::ListedEntry> {
    let handle = mounted.open_directory(ROOT).await;
    let page = mounted
        .request(READDIRPLUS, ROOT, &fuse::io_body(handle, 0, 4096), 0)
        .await;
    mounted.release_directory(ROOT, handle).await;
    let mut listed = fuse::listed_entries(&page).expect("directory page");
    listed.sort_by(|left, right| left.name.cmp(&right.name));
    listed
}

/// A listing with entries says about each name what LOOKUP says, and counts as a lookup of it:
/// the node lives until the guest has forgotten both.
#[tokio::test(flavor = "multi_thread")]
async fn a_listing_with_entries_looks_every_name_up() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(root.path().join("directory")).expect("fixture");
    std::fs::write(root.path().join("file"), b"data").expect("fixture");
    symlink_file("file", root.path().join("link")).expect("fixture");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let listed = list_root_with_entries(&mut mounted).await;
    let names: Vec<_> = listed.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(names, ["directory", "file", "link"]);
    for listed in &listed {
        let looked_up = mounted
            .request(LOOKUP, ROOT, &fuse::name_body(&listed.name), 0)
            .await;
        assert_eq!(listed.entry, &looked_up[16..], "{}", listed.name);
        mounted.request(GETATTR, listed.node(), &[], 0).await;
        mounted.forget(listed.node()).await;
        mounted.request(GETATTR, listed.node(), &[], 0).await;
        mounted.forget(listed.node()).await;
        mounted.request(GETATTR, listed.node(), &[], ENOENT).await;
    }
    mounted.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listing_reports_the_current_kind_after_replacement_between_pages() {
    const ONE_DIRENT_BYTES: u32 = 32;
    const DT_DIR: u32 = 4;
    let root = tempfile::tempdir().expect("tempdir");
    for name in ["a", "b"] {
        std::fs::write(root.path().join(name), []).expect("fixture");
    }
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let handle = mounted.open_directory(ROOT).await;
    let size = ONE_DIRENT_BYTES + u32::try_from(fuse::ENTRY_BYTES).expect("entry size");
    let first = mounted
        .request(READDIRPLUS, ROOT, &fuse::io_body(handle, 0, size), 0)
        .await;
    let listed = fuse::listed_entries(&first).expect("first page");
    let next = if listed[0].name == "a" { "b" } else { "a" };
    let path = root.path().join(next);
    std::fs::remove_file(&path).expect("remove file");
    std::fs::create_dir(&path).expect("replace with directory");

    let second = mounted
        .request(READDIRPLUS, ROOT, &fuse::io_body(handle, 1, size), 0)
        .await;
    let listed = fuse::listed_entries(&second).expect("second page");
    assert_eq!(listed[0].name, next);
    assert_eq!(fuse::reply_u32(&listed[0].entry, 40 + 60) >> 12, DT_DIR);
    assert_eq!(
        fuse::reply_u32(&second, 16 + fuse::ENTRY_BYTES + 20),
        DT_DIR
    );
    mounted.release_directory(ROOT, handle).await;
    mounted.close();
}

/// Names the guest may never ask for take at most half of the node table: past that a listing
/// gives a node only to what already has one, and the guest looks the rest up when it needs them.
#[tokio::test(flavor = "multi_thread")]
async fn a_listing_leaves_half_of_the_node_table_free() {
    const NODES: u32 = 8;
    let root = tempfile::tempdir().expect("tempdir");
    for name in ["a", "b", "c", "d", "e", "f"] {
        std::fs::write(root.path().join(name), []).expect("fixture");
    }
    let limits = Limits {
        nodes: Some(NODES),
        ..UNLIMITED
    };
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, limits).await;
    mounted.initialize().await;
    let known = [
        mounted.lookup(ROOT, "e").await,
        mounted.lookup(ROOT, "f").await,
    ];
    let listed = list_root_with_entries(&mut mounted).await;
    assert_eq!(listed.len(), 6);
    assert_eq!([listed[4].node(), listed[5].node()], known);
    // The root and the two known files leave one new node before half of the table is used.
    let (with_node, without): (Vec<_>, Vec<_>) =
        listed[..4].iter().partition(|entry| entry.node() != 0);
    assert_eq!((with_node.len(), without.len()), (1, 3));
    for entry in without {
        assert!(entry.entry.iter().all(|byte| *byte == 0));
        mounted.lookup(ROOT, &entry.name).await;
    }
    mounted.close();
}

/// Linux leaves truncation to the open, and truncates a file it opens only to read as well.
#[tokio::test(flavor = "multi_thread")]
async fn a_truncating_open_empties_the_file() {
    let root = tempfile::tempdir().expect("tempdir");
    let path = root.path().join("file");
    std::fs::write(&path, b"data").expect("fixture");
    let mut read_only = mount(root.path(), AccessMode::ReadOnly, UNLIMITED).await;
    read_only.initialize().await;
    let node = read_only.lookup(ROOT, "file").await;
    let body = fuse::open_body(O_RDONLY | O_TRUNC);
    read_only.request(OPEN, node, &body, EROFS).await;
    read_only.close();
    assert_eq!(std::fs::read(&path).expect("contents"), b"data");
    for access in [O_RDONLY, O_WRONLY, O_RDWR] {
        std::fs::write(&path, b"data").expect("fixture");
        let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
        mounted.initialize().await;
        let node = mounted.lookup(ROOT, "file").await;
        mounted.open(node, access | O_TRUNC).await;
        assert_eq!(std::fs::read(&path).expect("contents"), b"");
        mounted.close();
    }
}

/// A guest that holds lookup references keeps the corresponding nodes alive. Malformed and excess forgets cannot revoke those references.
#[tokio::test(flavor = "multi_thread")]
async fn batch_forget_releases_only_valid_lookup_references() {
    let root = tempfile::tempdir().expect("tempdir");
    for name in ["a", "b", "c", "d"] {
        std::fs::write(root.path().join(name), []).expect("fixture");
    }
    let limits = Limits {
        nodes: Some(4),
        ..UNLIMITED
    };
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, limits).await;
    mounted.initialize().await;
    let lookup = mounted
        .request(LOOKUP, ROOT, &fuse::name_body("a"), 0)
        .await;
    let a = fuse::reply_u64(&lookup, 16);
    assert_eq!(mounted.lookup(ROOT, "a").await, a);
    let b = mounted.lookup(ROOT, "b").await;
    let c = mounted.lookup(ROOT, "c").await;

    let overflow = fuse::name_body("d");
    mounted.request(LOOKUP, ROOT, &overflow, EMFILE).await;
    let mut truncated = fuse::batch_forget_body(&[(a, 2), (b, 1)]);
    truncated.pop();
    for (opcode, node, body) in [
        (FORGET, c, vec![1; 7]),
        (FORGET, c, u64::MAX.to_le_bytes().to_vec()),
        (BATCH_FORGET, 0, truncated),
        (BATCH_FORGET, 0, fuse::batch_forget_body(&[(b, 2), (c, 0)])),
    ] {
        assert_eq!(mounted.send(opcode, node, &body).await, Vec::<u8>::new());
    }
    for node in [a, b, c] {
        mounted.request(GETATTR, node, &[], 0).await;
    }
    mounted.request(LOOKUP, ROOT, &overflow, EMFILE).await;

    let forget = fuse::batch_forget_body(&[(a, 1), (b, 1), (c, 1), (u64::MAX, 1)]);
    assert_eq!(
        mounted.send(BATCH_FORGET, 0, &forget).await,
        Vec::<u8>::new()
    );
    mounted.request(GETATTR, a, &[], 0).await;
    for node in [b, c] {
        mounted.request(GETATTR, node, &[], ENOENT).await;
    }
    mounted.request(LOOKUP, ROOT, &overflow, 0).await;
    mounted.forget(a).await;
    mounted.request(GETATTR, a, &[], ENOENT).await;
    mounted.close();
}

/// An open file or directory keeps its node alive across FORGET. RELEASE and RELEASEDIR free
/// only the open handle when the guest still holds a lookup reference.
#[tokio::test(flavor = "multi_thread")]
async fn release_and_forget_can_arrive_in_either_order() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::write(root.path().join("file"), b"file").expect("fixture");
    std::fs::create_dir(root.path().join("directory")).expect("directory fixture");
    std::fs::write(root.path().join("directory/entry"), b"entry").expect("entry");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    for forget_first in [true, false] {
        let file = mounted.lookup(ROOT, "file").await;
        let opened = mounted.open(file, O_RDONLY).await;
        let directory = mounted.lookup(ROOT, "directory").await;
        let listing = mounted.open_directory(directory).await;
        if forget_first {
            mounted.forget(file).await;
            mounted.forget(directory).await;
            assert_eq!(mounted.read(file, opened, 4).await, b"file");
            let reply = mounted
                .request(READDIR, directory, &fuse::io_body(listing, 0, 4096), 0)
                .await;
            assert_eq!(fuse::dirents(&reply).expect("listing")[0].1, "entry");
        } else {
            mounted.release(file, opened).await;
            mounted.release_directory(directory, listing).await;
            mounted
                .request(READ, file, &fuse::io_body(opened, 0, 4), EBADF)
                .await;
        }
        mounted.request(GETATTR, file, &[], 0).await;
        mounted.request(GETATTR, directory, &[], 0).await;
        if forget_first {
            mounted.release(file, opened).await;
            mounted.release_directory(directory, listing).await;
        } else {
            mounted.forget(file).await;
            mounted.forget(directory).await;
        }
        mounted.request(GETATTR, file, &[], ENOENT).await;
        mounted.request(GETATTR, directory, &[], ENOENT).await;
    }
    mounted.close();
}

/// Unmount drops every lookup and open handle even if the guest releases neither. A later mount
/// can use the same budget immediately after the outstanding host drops finish.
#[tokio::test(flavor = "multi_thread")]
async fn destroy_returns_descriptors_to_a_later_mount() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::write(root.path().join("file"), b"file").expect("fixture");
    let limits = Limits {
        descriptors: Some(1 + MIN_OPEN_FILES),
        ..UNLIMITED
    };
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, limits).await;
    mounted.initialize().await;
    let file = mounted.lookup(ROOT, "file").await;
    let mut handle = 0;
    for _ in 0..MIN_OPEN_FILES {
        handle = mounted.open(file, O_RDONLY).await;
    }
    let open = fuse::open_body(O_RDONLY);
    mounted.request(OPEN, file, &open, ENFILE).await;
    mounted.request(DESTROY, ROOT, &[], EINVAL).await;
    assert_eq!(mounted.read(file, handle, 4).await, b"file");
    mounted.request(DESTROY, 0, &[], 0).await;
    mounted.request(GETATTR, ROOT, &[], ENODEV).await;

    mounted.initialize().await;
    mounted.request(GETATTR, file, &[], ENOENT).await;
    let file = mounted.lookup(ROOT, "file").await;
    for _ in 0..MIN_OPEN_FILES {
        handle = mounted.open_after_release(file).await;
    }
    assert_eq!(mounted.read(file, handle, 4).await, b"file");
    mounted.close();
}

/// Names the guest links, renames and unlinks do not change which file an open node is.
#[tokio::test(flavor = "multi_thread")]
async fn linked_and_renamed_names_preserve_open_file_identity() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::write(root.path().join("slow"), "slow").expect("fixture");
    std::fs::write(root.path().join("fast"), "fast").expect("fixture");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let node = mounted.lookup(ROOT, "slow").await;
    let handle = mounted.open(node, O_RDONLY).await;
    mounted
        .request(LINK, ROOT, &fuse::link_body(node, "alias"), 0)
        .await;
    mounted.lookup(ROOT, "alias").await;
    mounted
        .request(UNLINK, ROOT, &fuse::name_body("slow"), 0)
        .await;
    assert!(!root.path().join("slow").exists());
    mounted
        .request(LINK, ROOT, &fuse::link_body(node, "survivor"), 0)
        .await;
    assert_eq!(
        std::fs::read(root.path().join("survivor")).expect("survivor"),
        b"slow"
    );
    mounted
        .request(RENAME, ROOT, &fuse::rename_body("fast", "alias"), 0)
        .await;
    mounted
        .request(LINK, ROOT, &fuse::link_body(node, "replacement-link"), 0)
        .await;
    assert_eq!(
        std::fs::read(root.path().join("replacement-link")).expect("replacement link"),
        b"slow"
    );
    assert_eq!(
        std::fs::read(root.path().join("alias")).expect("alias"),
        b"fast"
    );
    assert_eq!(mounted.read(node, handle, 1).await, b"s");
    mounted.close();
}

/// Requests on a file that a rename replaced must not reach the file that took its name.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_replaced_by_a_rename_is_stale() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::write(root.path().join("moved"), "moved").expect("fixture");
    std::fs::write(root.path().join("replaced"), "replaced").expect("fixture");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let moved = mounted.lookup(ROOT, "moved").await;
    let replaced = mounted.lookup(ROOT, "replaced").await;
    mounted
        .request(RENAME, ROOT, &fuse::rename_body("moved", "replaced"), 0)
        .await;
    for (opcode, body) in [
        (GETATTR, Vec::new()),
        (OPEN, fuse::open_body(O_RDONLY)),
        (SETATTR, fuse::setattr_body(None, Some(0))),
    ] {
        mounted.request(opcode, replaced, &body, ESTALE).await;
    }
    assert_eq!(mounted.lookup(ROOT, "replaced").await, moved);
    let handle = mounted.open(moved, O_RDONLY).await;
    assert_eq!(mounted.read(moved, handle, 16).await, b"moved");
    mounted.close();
}

/// RENAME2 carries its flags before the names, and the share supports none of them.
#[tokio::test(flavor = "multi_thread")]
async fn renames_with_flags_are_refused_without_a_change() {
    const RENAME_NOREPLACE: u32 = 1;
    const RENAME_EXCHANGE: u32 = 2;
    const RENAME_WHITEOUT: u32 = 4;
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::write(root.path().join("old"), "contents").expect("fixture");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let body = |flags: u32| {
        let mut body = ROOT.to_le_bytes().to_vec();
        body.extend(u64::from(flags).to_le_bytes());
        body.extend(fuse::name_body("old"));
        body.extend(fuse::name_body("new"));
        body
    };
    for (flags, errno) in [
        (RENAME_NOREPLACE, EOPNOTSUPP),
        (RENAME_EXCHANGE, EOPNOTSUPP),
        (RENAME_WHITEOUT, ENOSYS),
    ] {
        mounted.request(RENAME2, ROOT, &body(flags), errno).await;
        assert!(root.path().join("old").is_file());
        assert!(!root.path().join("new").exists());
    }
    mounted.request(RENAME2, ROOT, &body(0), 0).await;
    assert!(root.path().join("new").is_file());
    mounted.close();
}

/// Two mounts draw from the same descriptor budget. A RELEASE on either gives back capacity
/// without affecting the other mount's nodes.
async fn two_store_tiny_pool_case(same_root: bool, access_a: AccessMode, access_b: AccessMode) {
    let first_root = tempfile::tempdir().expect("tempdir");
    let second_root = (!same_root).then(|| tempfile::tempdir().expect("tempdir"));
    let base_a = first_root.path();
    let base_b = second_root.as_ref().map_or(base_a, |root| root.path());
    for base in [base_a, base_b] {
        std::fs::write(base.join("file"), b"file").expect("fixture");
        std::fs::write(base.join("extra"), b"extra").expect("extra fixture");
    }
    let grants = [share_grant(base_a, access_a), share_grant(base_b, access_b)];
    let mut shares = open_shares(&grants, Some(2 + MIN_OPEN_FILES));
    let mut mounted_b = mount_share(shares.remove(1), UNLIMITED).await;
    let mut mounted_a = mount_share(shares.remove(0), UNLIMITED).await;
    mounted_a.initialize().await;
    mounted_b.initialize().await;

    let file_a = mounted_a.lookup(ROOT, "file").await;
    let file_b = mounted_b.lookup(ROOT, "file").await;
    let mut held_a = 0;
    for _ in 1..MIN_OPEN_FILES {
        held_a = mounted_a.open(file_a, O_RDONLY).await;
    }
    mounted_b.open(file_b, O_RDONLY).await;
    let open = fuse::open_body(O_RDONLY);
    mounted_b.request(OPEN, file_b, &open, ENFILE).await;
    mounted_b.lookup(ROOT, "extra").await;

    mounted_a.release(file_a, held_a).await;
    let handle = mounted_b.open_after_release(file_b).await;
    assert_eq!(mounted_b.read(file_b, handle, 4).await, b"file");
    mounted_a.request(GETATTR, file_a, &[], 0).await;
    for (mounted, access) in [(&mut mounted_a, access_a), (&mut mounted_b, access_b)] {
        if access.is_read_only() {
            mounted
                .request(MKDIR, ROOT, &fuse::mkdir_body("denied"), fuse::EROFS)
                .await;
        }
    }
    mounted_a.close();
    mounted_b.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn resetting_a_share_without_destroy_releases_its_open_files() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::write(root.path().join("file"), b"file").expect("fixture");
    let grants = [AccessMode::ReadOnly, AccessMode::ReadWrite]
        .map(|access| share_grant(root.path(), access));
    let mut shares = open_shares(&grants, Some(2 + MIN_OPEN_FILES));
    let mut second = mount_share(shares.remove(1), UNLIMITED).await;
    let mut first = mount_share(shares.remove(0), UNLIMITED).await;
    first.initialize().await;
    second.initialize().await;
    let node = first.lookup(ROOT, "file").await;
    for _ in 0..MIN_OPEN_FILES {
        first.open(node, O_RDONLY).await;
    }
    let node = second.lookup(ROOT, "file").await;
    second
        .request(OPEN, node, &fuse::open_body(O_RDONLY), ENFILE)
        .await;
    first
        .channel()
        .write(virtio::STATUS, &[0; 4])
        .expect("reset");
    for _ in 0..MIN_OPEN_FILES {
        second.open_after_release(node).await;
    }
    first.close();
    second.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn two_stores_in_one_vm_share_descriptor_exhaustion_and_recovery() {
    two_store_tiny_pool_case(false, AccessMode::ReadWrite, AccessMode::ReadWrite).await;
    two_store_tiny_pool_case(true, AccessMode::ReadWrite, AccessMode::ReadOnly).await;
    two_store_tiny_pool_case(true, AccessMode::ReadOnly, AccessMode::ReadWrite).await;
}

/// Names and link targets longer than the guest kernel ever sends are refused before any host
/// call: a 70 KiB string would push the call past the store's hostcall budget and trap the
/// device. The device keeps serving afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn wasm_filesystem_component_refuses_names_past_the_kernel_limits() {
    let root = tempfile::tempdir().expect("tempdir");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let long = "a".repeat(32 * 1024);
    mounted
        .request(LOOKUP, ROOT, &fuse::name_body(&long), ENAMETOOLONG)
        .await;
    mounted
        .request(
            SYMLINK,
            ROOT,
            &fuse::symlink_body("link", &long),
            ENAMETOOLONG,
        )
        .await;
    mounted.lookup_missing(ROOT, "missing").await;
    mounted.close();
}

/// GETATTR, OPEN, SETATTR, LOOKUP and MKDIR through nodes looked up before their ancestors moved.
async fn assert_still_usable(mounted: &mut MountedShare, directory: u64, file: u64, round: u32) {
    mounted.request(GETATTR, directory, &[], 0).await;
    mounted.request(GETATTR, file, &[], 0).await;
    let handle = mounted.open(file, O_RDONLY).await;
    assert_eq!(mounted.read(file, handle, 4).await, b"data");
    mounted.release(file, handle).await;
    mounted
        .request(SETATTR, file, &set_times_body(u64::from(round)), 0)
        .await;
    mounted.lookup(directory, "other").await;
    mounted
        .request(
            MKDIR,
            directory,
            &fuse::mkdir_body(&format!("made-{round}")),
            0,
        )
        .await;
}

/// The nodes below a directory follow it through renames and moves, with no new LOOKUP.
#[tokio::test(flavor = "multi_thread")]
async fn renamed_directories_keep_looked_up_descendants_usable() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(root.path().join("a/b/c")).expect("directories");
    std::fs::create_dir(root.path().join("z")).expect("target directory");
    std::fs::write(root.path().join("a/b/c/file"), b"data").expect("file");
    std::fs::write(root.path().join("a/b/c/other"), b"other").expect("other");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let a = mounted.lookup(ROOT, "a").await;
    let b = mounted.lookup(a, "b").await;
    let c = mounted.lookup(b, "c").await;
    let file = mounted.lookup(c, "file").await;
    let z = mounted.lookup(ROOT, "z").await;

    for (round, (parent, new_parent, old, new)) in [
        (ROOT, ROOT, "a", "x"),
        (a, a, "b", "y"),
        (a, z, "y", "y"),
        (ROOT, ROOT, "z", "w"),
    ]
    .into_iter()
    .enumerate()
    {
        let body = rename_into_body(new_parent, old, new);
        mounted.request(RENAME, parent, &body, 0).await;
        let round = u32::try_from(round).expect("round");
        assert_still_usable(&mut mounted, c, file, round).await;
    }
    assert!(root.path().join("w/y/c/made-3").is_dir());
    mounted.close();
}

/// The host may give a removed object's inode to the next one created. The old node must never
/// reach the new object. A file system that never reuses inodes only shows that the old node stays
/// stale.
#[tokio::test(flavor = "multi_thread")]
async fn a_reused_inode_never_answers_through_the_old_node() {
    const ATTEMPTS: usize = 256;

    for is_directory in [false, true] {
        let root = tempfile::tempdir().expect("tempdir");
        let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
        mounted.initialize().await;
        let (create, remove) = if is_directory {
            (MKDIR, RMDIR)
        } else {
            (CREATE, UNLINK)
        };
        let body = |name: &str| {
            if is_directory {
                fuse::mkdir_body(name)
            } else {
                fuse::create_body(name)
            }
        };
        let entry = mounted.request(create, ROOT, &body("old"), 0).await;
        let (old, old_inode) = (fuse::reply_u64(&entry, 16), fuse::reply_u64(&entry, 40));
        if !is_directory {
            mounted.release(old, fuse::reply_u64(&entry, 144)).await;
        }
        mounted
            .request(remove, ROOT, &fuse::name_body("old"), 0)
            .await;
        mounted.request(GETATTR, old, &[], ESTALE).await;

        let mut newest = ROOT;
        for attempt in 0..ATTEMPTS {
            let name = format!("new-{attempt}");
            let entry = mounted.request(create, ROOT, &body(&name), 0).await;
            newest = fuse::reply_u64(&entry, 16);
            assert_ne!(newest, old);
            if !is_directory {
                mounted.release(newest, fuse::reply_u64(&entry, 144)).await;
            }
            if fuse::reply_u64(&entry, 40) == old_inode {
                eprintln!("inode reused on attempt {attempt}, directory: {is_directory}");
                break;
            }
        }
        mounted.request(GETATTR, old, &[], ESTALE).await;
        if is_directory {
            mounted
                .request(MKDIR, old, &fuse::mkdir_body("child"), ESTALE)
                .await;
        } else {
            mounted
                .request(OPEN, old, &fuse::open_body(O_RDONLY), ESTALE)
                .await;
        }
        mounted.forget(old).await;
        mounted.request(GETATTR, newest, &[], 0).await;
        mounted.close();
    }
}

/// Removes a chain of directories too deep for a host path, by lifting each level to the top.
fn unwind_chain(root: &Path, name: &str) {
    let top = root.join(name);
    let next = root.join("next");
    while top.exists() {
        if std::fs::rename(top.join(name), &next).is_ok() {
            std::fs::remove_dir_all(&top).expect("unwound level");
            std::fs::rename(&next, &top).expect("next level");
        } else {
            std::fs::remove_dir_all(&top).expect("last level");
        }
    }
}

/// A node keeps its forgotten ancestors, and forgetting it frees the whole chain at once. The
/// chain is the deepest a path can name, so freeing it by recursion would show.
#[tokio::test(flavor = "multi_thread")]
async fn forgetting_the_deepest_node_frees_its_forgotten_ancestors() {
    const DEPTH: usize = MAX_SHARE_PATH_BYTES / 2;

    let root = tempfile::tempdir().expect("tempdir");
    let limits = Limits {
        nodes: Some(u32::try_from(DEPTH + 1).expect("node limit")),
        ..UNLIMITED
    };
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, limits).await;
    mounted.initialize().await;
    let mut parent = ROOT;
    let mut ancestors = Vec::new();
    for _ in 1..DEPTH {
        let entry = mounted
            .request(MKDIR, parent, &fuse::mkdir_body("d"), 0)
            .await;
        parent = fuse::reply_u64(&entry, 16);
        ancestors.push(parent);
    }
    let created = mounted
        .request(CREATE, parent, &fuse::create_body("f"), 0)
        .await;
    let leaf = fuse::reply_u64(&created, 16);
    mounted.release(leaf, fuse::reply_u64(&created, 144)).await;

    // Deepest first for every other one, then the rest from the top.
    let order: Vec<_> = ancestors
        .iter()
        .rev()
        .step_by(2)
        .chain(ancestors.iter().skip(1).step_by(2))
        .map(|&node| (node, 1))
        .collect();
    assert_eq!(order.len(), ancestors.len());
    for batch in order.chunks(200) {
        let reply = mounted
            .send(BATCH_FORGET, 0, &fuse::batch_forget_body(batch))
            .await;
        assert_eq!(reply, Vec::<u8>::new());
    }
    mounted
        .request(MKDIR, ROOT, &fuse::mkdir_body("full"), EMFILE)
        .await;
    mounted.request(GETATTR, leaf, &[], 0).await;
    let handle = mounted.open(leaf, O_RDONLY).await;
    mounted.release(leaf, handle).await;

    mounted.forget(leaf).await;
    for index in 0..DEPTH {
        let body = fuse::mkdir_body(&format!("slot-{index}"));
        mounted.request(MKDIR, ROOT, &body, 0).await;
    }
    mounted
        .request(MKDIR, ROOT, &fuse::mkdir_body("full"), EMFILE)
        .await;
    mounted.close();
    unwind_chain(root.path(), "d");
}

/// No request gives anything a name that no path could reach later, even through an open directory,
/// and the device keeps serving.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_name_past_the_path_limit_is_refused() {
    const NAME_BYTES: usize = 255;

    let root = tempfile::tempdir().expect("tempdir");
    std::fs::write(root.path().join("file"), b"data").expect("fixture");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let file = mounted.lookup(ROOT, "file").await;
    let name = "n".repeat(NAME_BYTES);
    let mut parent = ROOT;
    for _ in 0..(MAX_SHARE_PATH_BYTES + 1) / (NAME_BYTES + 1) {
        let entry = mounted
            .request(MKDIR, parent, &fuse::mkdir_body(&name), 0)
            .await;
        parent = fuse::reply_u64(&entry, 16);
    }
    for _ in ["by its path", "by its open handle"] {
        for (opcode, body) in [
            (MKDIR, fuse::mkdir_body("x")),
            (CREATE, fuse::create_body("x")),
            (SYMLINK, fuse::symlink_body("x", "target")),
            (LINK, fuse::link_body(file, "x")),
        ] {
            mounted.request(opcode, parent, &body, ENAMETOOLONG).await;
        }
        let body = rename_into_body(parent, "file", "x");
        mounted.request(RENAME, ROOT, &body, ENAMETOOLONG).await;
        mounted.lookup_missing(parent, "x").await;
        mounted.open_directory(parent).await;
    }
    let handle = mounted.open(file, O_RDONLY).await;
    assert_eq!(mounted.read(file, handle, 4).await, b"data");
    mounted.close();
}

/// Renaming a directory can put what is below it past the limit, as no one knows how deep it is.
/// That stays reachable through an open directory, so it can be read, moved and removed.
#[tokio::test(flavor = "multi_thread")]
async fn a_path_past_the_limit_is_reached_through_an_open_directory() {
    const LEVELS: usize = MAX_SHARE_PATH_BYTES / 256;

    let root = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(root.path().join("short")).expect("directory fixture");
    std::fs::write(root.path().join("short/file"), b"data").expect("fixture");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let directory = mounted.lookup(ROOT, "short").await;
    let file = mounted.lookup(directory, "file").await;
    let level = "n".repeat(255);
    let mut parent = ROOT;
    for _ in 1..LEVELS {
        let entry = mounted
            .request(MKDIR, parent, &fuse::mkdir_body(&level), 0)
            .await;
        parent = fuse::reply_u64(&entry, 16);
    }
    let body = rename_into_body(parent, "short", &level);
    mounted.request(RENAME, ROOT, &body, 0).await;

    mounted
        .request(OPEN, file, &fuse::open_body(O_RDONLY), ENAMETOOLONG)
        .await;
    mounted.open_directory(directory).await;
    assert_eq!(mounted.lookup(directory, "file").await, file);
    let handle = mounted.open(file, O_RDONLY).await;
    assert_eq!(mounted.read(file, handle, 4).await, b"data");
    let body = rename_into_body(ROOT, "file", "rescued");
    mounted.request(RENAME, directory, &body, 0).await;
    assert!(root.path().join("rescued").exists());
    mounted.close();
}

#[cfg(unix)]
mod unix_hosts {
    use super::*;

    /// A guest kernel that sends OPEN for a FIFO node must not block a host thread awaiting a
    /// writer.
    #[tokio::test(flavor = "multi_thread")]
    async fn wasm_filesystem_component_refuses_to_create_or_open_a_fifo() {
        let root = tempfile::tempdir().expect("tempdir");
        let fifo = root.path().join("fifo");
        terra_runtime::test_support::create_fifo(&fifo).expect("create fifo");
        let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
        mounted.initialize().await;
        mounted
            .request(CREATE, ROOT, &fuse::create_body("fifo"), EOPNOTSUPP)
            .await;
        let node = mounted.lookup(ROOT, "fifo").await;
        mounted
            .request(OPEN, node, &fuse::open_body(O_RDONLY), EOPNOTSUPP)
            .await;
        mounted
            .request(UNLINK, ROOT, &fuse::name_body("fifo"), 0)
            .await;
        assert!(!fifo.exists());
        mounted.close();
    }

    /// No host lets the guest use a name holding `:` or `\`: a host file named so is still listed,
    /// but its lookup reports EINVAL, as creating, making or renaming to such a name does.
    #[tokio::test(flavor = "multi_thread")]
    async fn names_holding_a_colon_or_backslash_are_listed_but_refused() {
        let root = tempfile::tempdir().expect("tempdir");
        for name in ["10:00.log", "a\\b", "plain"] {
            std::fs::write(root.path().join(name), b"x").expect("fixture");
        }
        let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
        mounted.initialize().await;
        let opened = mounted.request(OPENDIR, ROOT, &[], 0).await;
        let handle = fuse::reply_u64(&opened, 16);
        let page = mounted
            .request(READDIR, ROOT, &fuse::io_body(handle, 0, 4096), 0)
            .await;
        let mut names: Vec<_> = fuse::dirents(&page)
            .expect("directory page")
            .into_iter()
            .map(|(_, name)| name)
            .collect();
        names.sort();
        assert_eq!(names, ["10:00.log", "a\\b", "plain"]);
        for name in ["10:00.log", "a\\b"] {
            mounted
                .request(LOOKUP, ROOT, &fuse::name_body(name), EINVAL)
                .await;
        }
        mounted
            .request(CREATE, ROOT, &fuse::create_body("c:d"), EINVAL)
            .await;
        mounted
            .request(MKDIR, ROOT, &fuse::mkdir_body("e\\f"), EINVAL)
            .await;
        mounted
            .request(RENAME, ROOT, &fuse::rename_body("plain", "g:h"), EINVAL)
            .await;
        assert!(root.path().join("plain").is_file());
        mounted.close();
    }

    /// An entry whose metadata the host cannot read, such as a dead network mount, must not hide the
    /// rest of its directory. The guest gets no node for it.
    #[tokio::test(flavor = "multi_thread")]
    async fn names_without_metadata_are_still_listed() {
        use std::os::unix::fs::PermissionsExt;
        const ONE_DIRENT_BYTES: u32 = 32;
        let one_entry_bytes = ONE_DIRENT_BYTES + u32::try_from(fuse::ENTRY_BYTES).expect("size");
        let root = tempfile::tempdir().expect("tempdir");
        let path = root.path().join("directory");
        std::fs::create_dir(&path).expect("directory");
        for name in ["a", "b"] {
            std::fs::write(path.join(name), b"x").expect("fixture");
        }
        let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
        mounted.initialize().await;
        let directory = mounted.lookup(ROOT, "directory").await;
        for (opcode, size) in [(READDIR, ONE_DIRENT_BYTES), (READDIRPLUS, one_entry_bytes)] {
            let handle = mounted.open_directory(directory).await;
            let mut names = Vec::new();
            for (cookie, is_readable) in [(0, true), (1, false)] {
                let mode = if is_readable { 0o700 } else { 0o000 };
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
                    .expect("chmod");
                let page = fuse::io_body(handle, cookie, size);
                let page = mounted.request(opcode, directory, &page, 0).await;
                if opcode == READDIR {
                    let listed = fuse::dirents(&page).expect("directory page");
                    names.extend(listed.into_iter().map(|(_, name)| name));
                } else {
                    for listed in fuse::listed_entries(&page).expect("directory page") {
                        assert_eq!(listed.node() != 0, is_readable, "{listed:?}");
                        names.push(listed.name);
                    }
                }
            }
            names.sort();
            assert_eq!(names, ["a", "b"]);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).expect("chmod");
            mounted.release_directory(directory, handle).await;
        }
        mounted.close();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn metadata_lookup_and_chmod_do_not_require_file_read_access() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        for access in [AccessMode::ReadOnly, AccessMode::ReadWrite] {
            let is_read_only = access.is_read_only();
            let root = tempfile::tempdir().expect("root");
            let path = root.path().join("locked");
            std::fs::write(&path, b"original").expect("write");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).expect("chmod");
            let mut mounted = mount(root.path(), access, UNLIMITED).await;
            mounted.initialize().await;
            let lookup = mounted
                .request(LOOKUP, ROOT, &fuse::name_body("locked"), 0)
                .await;
            let inode = fuse::reply_u64(&lookup, 16);
            assert_eq!(fuse::reply_u32(&lookup, 116), 0o100_000);
            mounted.request(GETATTR, inode, &[], 0).await;
            let chmod = fuse::setattr_body(Some(0o600), None);
            let changed_error = if is_read_only { fuse::EROFS } else { 0 };
            mounted.request(SETATTR, inode, &chmod, changed_error).await;
            if is_read_only {
                assert_eq!(
                    std::fs::metadata(&path).expect("metadata").mode() & 0o777,
                    0
                );
                mounted.close();
                continue;
            }
            assert_eq!(
                std::fs::metadata(&path).expect("metadata").mode() & 0o777,
                0o600
            );
            let handle = mounted.open(inode, O_WRONLY).await;
            mounted
                .request(WRITE, inode, &fuse::write_body(handle, 0, b"new"), 0)
                .await;
            assert_eq!(std::fs::read(&path).expect("read"), b"newginal");
            mounted.close();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn write_only_files_open_for_write_without_read_access() {
        use std::assert_matches;
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().expect("root");
        let path = root.path().join("writeonly");
        std::fs::write(&path, b"original").expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o200)).expect("chmod");
        let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
        mounted.initialize().await;
        let inode = mounted.lookup(ROOT, "writeonly").await;
        mounted.open(inode, O_WRONLY | O_TRUNC).await;
        assert_eq!(std::fs::metadata(&path).expect("metadata").len(), 0);
        std::fs::rename(&path, root.path().join("moved")).expect("rename");
        std::fs::write(&path, b"replacement").expect("replace");
        let reopened = mounted
            .send(OPEN, inode, &fuse::open_body(O_WRONLY | O_TRUNC))
            .await;
        assert_matches!(fuse::reply_error(&reopened), 0 | ESTALE);
        assert_eq!(
            std::fs::read(&path).expect("replacement contents"),
            b"replacement"
        );
        mounted.close();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn inaccessible_directories_allow_metadata_and_permission_repair() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().expect("root");
        let path = root.path().join("locked");
        std::fs::create_dir(&path).expect("directory");
        std::fs::write(path.join("child"), b"contents").expect("child");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
        mounted.initialize().await;
        let lookup = mounted
            .request(LOOKUP, ROOT, &fuse::name_body("locked"), 0)
            .await;
        let inode = fuse::reply_u64(&lookup, 16);
        assert_eq!(fuse::reply_u32(&lookup, 116), 0o040_000);
        mounted
            .request(SETATTR, inode, &fuse::setattr_body(Some(0o700), None), 0)
            .await;
        mounted.lookup(inode, "child").await;
        mounted.close();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn inaccessible_metadata_nodes_never_chmod_replacements() {
        use std::assert_matches;
        use std::os::unix::fs::{PermissionsExt, symlink};
        for replace_with_symlink in [false, true] {
            let root = tempfile::tempdir().expect("root");
            let path = root.path().join("locked");
            std::fs::write(&path, b"original").expect("write");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).expect("chmod");
            let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
            mounted.initialize().await;
            let inode = mounted.lookup(ROOT, "locked").await;
            std::fs::rename(&path, root.path().join("moved")).expect("rename");
            let replacement = root.path().join("replacement");
            std::fs::write(&replacement, b"replacement").expect("replacement");
            std::fs::set_permissions(&replacement, std::fs::Permissions::from_mode(0o640))
                .expect("chmod");
            if replace_with_symlink {
                symlink(&replacement, &path).expect("symlink");
            } else {
                std::fs::hard_link(&replacement, &path).expect("link");
            }
            let reply = mounted
                .send(SETATTR, inode, &fuse::setattr_body(Some(0o777), None))
                .await;
            assert_matches!(fuse::reply_error(&reply), 0 | ESTALE);
            assert_eq!(
                std::fs::metadata(&replacement)
                    .expect("metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o640
            );
            mounted.close();
        }
    }

    /// A node is reached by its last known name. Once that link is gone, another one works after
    /// a LOOKUP has named it, and an open handle needs no name at all.
    #[tokio::test(flavor = "multi_thread")]
    async fn hard_links_keep_one_node_across_unlink_and_rename() {
        let root = tempfile::tempdir().expect("tempdir");
        std::fs::write(root.path().join("a"), b"data").expect("fixture");
        let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
        mounted.initialize().await;
        let node = mounted.lookup(ROOT, "a").await;
        let link = fuse::link_body(node, "b");
        let unlink = fuse::name_body("b");

        mounted.request(LINK, ROOT, &link, 0).await;
        mounted.request(UNLINK, ROOT, &unlink, 0).await;
        mounted.request(GETATTR, node, &[], ESTALE).await;
        assert_eq!(mounted.lookup(ROOT, "a").await, node);
        mounted.request(GETATTR, node, &[], 0).await;

        let handle = mounted.open(node, O_RDONLY).await;
        mounted.request(LINK, ROOT, &link, 0).await;
        mounted.request(UNLINK, ROOT, &unlink, 0).await;
        mounted.request(GETATTR, node, &[], 0).await;
        assert_eq!(mounted.read(node, handle, 4).await, b"data");
        mounted.release(node, handle).await;
        assert_eq!(mounted.lookup(ROOT, "a").await, node);

        // POSIX leaves both names when one link is renamed over another.
        mounted.request(LINK, ROOT, &link, 0).await;
        mounted
            .request(RENAME, ROOT, &fuse::rename_body("a", "b"), 0)
            .await;
        mounted.request(GETATTR, node, &[], 0).await;
        for name in ["a", "b"] {
            assert!(root.path().join(name).is_file());
            assert_eq!(mounted.lookup(ROOT, name).await, node);
            mounted.request(GETATTR, node, &[], 0).await;
        }
        mounted.close();
    }
}

#[cfg(target_os = "linux")]
mod overlay_hosts {
    use super::*;

    const SHARE_ENV: &str = "TERRA_TEST_OVERLAY_SHARE";

    /// Runs `test` again on a share whose files all lie in the lower layer of an overlayfs, which
    /// it may mount in namespaces of its own.
    fn rerun_on_overlay(test: &str) {
        let layers = tempfile::tempdir().expect("tempdir");
        let layer = |name: &str| layers.path().join(name);
        for name in ["lower", "upper", "work", "merged"] {
            std::fs::create_dir(layer(name)).expect("layer");
        }
        for name in ["written", "changed", "linked", "split"] {
            std::fs::write(layer("lower").join(name), b"data").expect("fixture");
        }
        std::fs::hard_link(layer("lower").join("split"), layer("lower").join("other"))
            .expect("fixture link");
        let mount = "cd \"$1\"; shift
            mount -t overlay overlay -o lowerdir=lower,upperdir=upper,workdir=work merged
            cd - > /dev/null; exec \"$@\"";
        let output = std::process::Command::new("unshare")
            .args(["--user", "--map-root-user", "--mount"])
            .args(["sh", "-ec", mount, "sh"])
            .arg(layers.path())
            .arg(std::env::current_exe().expect("test binary"))
            .args(["--exact", test, "--nocapture"])
            .env(SHARE_ENV, layer("merged"))
            .output()
            .expect("unshare");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// overlayfs copies a file up when it first changes. That moves its birth time, and a name
    /// linked to it reports another inode number than the file does. Neither may leave a node
    /// stale. A file that had other hard links is another file from then on, which a LOOKUP finds.
    #[tokio::test(flavor = "multi_thread")]
    async fn nodes_stay_usable_when_overlayfs_copies_their_files_up() {
        let Some(share) = std::env::var_os(SHARE_ENV) else {
            return rerun_on_overlay(
                "filesystem_component::overlay_hosts::nodes_stay_usable_when_overlayfs_copies_their_files_up",
            );
        };
        let mut mounted = mount(Path::new(&share), AccessMode::ReadWrite, UNLIMITED).await;
        mounted.initialize().await;

        let written = mounted.lookup(ROOT, "written").await;
        let handle = mounted.open(written, O_WRONLY).await;
        mounted.release(written, handle).await;
        mounted.request(GETATTR, written, &[], 0).await;

        let changed = mounted.lookup(ROOT, "changed").await;
        let chmod = fuse::setattr_body(Some(0o600), None);
        mounted.request(SETATTR, changed, &chmod, 0).await;
        mounted.request(GETATTR, changed, &[], 0).await;

        let linked = mounted.lookup(ROOT, "linked").await;
        let link = mounted
            .request(LINK, ROOT, &fuse::link_body(linked, "link"), 0)
            .await;
        for node in [linked, fuse::reply_u64(&link, 16)] {
            mounted.request(GETATTR, node, &[], 0).await;
            let handle = mounted.open(node, O_RDONLY).await;
            assert_eq!(mounted.read(node, handle, 4).await, b"data");
            mounted.release(node, handle).await;
        }

        let split = mounted.lookup(ROOT, "split").await;
        mounted
            .request(OPEN, split, &fuse::open_body(O_WRONLY), ESTALE)
            .await;
        let split = mounted.lookup(ROOT, "split").await;
        mounted.open(split, O_WRONLY).await;
        mounted.close();
    }
}
