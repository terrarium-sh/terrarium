use crate::support;

#[cfg(unix)]
use std::os::unix::fs::symlink as symlink_file;
#[cfg(windows)]
use std::os::windows::fs::symlink_file;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use terra_runtime::component::AccessMode;
use terra_runtime::component::share::{ShareGrant, SharePool, root_handles};
use terra_runtime::engine::device_engine;
use terra_runtime::test_support::fuse::{
    self, CANCEL_PRUNE, CREATE, EBADF, EINVAL, EMFILE, ENAMETOOLONG, ENFILE, ENODEV, ENOENT,
    ENOSYS, EOPNOTSUPP, EPERM, ESTALE, FORGET, FSYNC, GETATTR, LINK, LOOKUP, MKDIR, MountedShare,
    O_RDONLY, O_RDWR, O_TRUNC, O_WRONLY, OPEN, OPENDIR, PendingRequest, READ, READDIR, READLINK,
    RECEIVE_PRUNE, RELEASE, RELEASEDIR, RENAME, RMDIR, ROOT, SETATTR, SETXATTR, STATFS, SYMLINK,
    ShareLayout, ShareLimits, UNLINK, USED, WRITE,
};
use terra_runtime::test_support::virtio;
use wasmtime::component::Component;

const REPLY_WAIT: Duration = Duration::from_secs(5);

/// Limits a mount lowers below the production defaults.
#[derive(Clone, Copy)]
struct Limits {
    /// Host descriptors the pool shares between its shares.
    pool_descriptors: Option<usize>,
    /// Host resources the share's store can hold.
    resources: Option<usize>,
    /// Nodes the component's node table can hold.
    nodes: Option<u32>,
}

const UNLIMITED: Limits = Limits {
    pool_descriptors: None,
    resources: None,
    nodes: None,
};

/// One share device and the guest side of its request queue.
struct Mounted {
    share: MountedShare,
    pending: [Option<PendingRequest>; 4],
}

fn share_grant(path: &Path, access: AccessMode) -> ShareGrant {
    ShareGrant::new(
        &std::fs::canonicalize(path).expect("canonical mount"),
        access,
    )
    .expect("grant")
}

async fn mount(path: &Path, access: AccessMode, limits: Limits) -> Mounted {
    let grants = vec![share_grant(path, access)];
    let pool = match limits.pool_descriptors {
        Some(capacity) => SharePool::with_capacity(root_handles(&grants), capacity),
        None => SharePool::new(root_handles(&grants)),
    };
    mount_share(&pool.expect("pool"), 0, limits).await
}

async fn mount_share(pool: &Arc<SharePool>, share_index: usize, limits: Limits) -> Mounted {
    let engine = device_engine().expect("engine");
    let component = Component::new(&engine, support::artifacts::wasm::SHARE).expect("component");
    let share = MountedShare::mount(
        &component,
        &engine,
        Arc::clone(pool),
        share_index,
        "test",
        ShareLayout::STANDARD,
        ShareLimits {
            resources: limits.resources,
            nodes: limits.nodes,
        },
    )
    .await
    .expect("mounted share");
    Mounted {
        share,
        pending: [None; 4],
    }
}

impl Mounted {
    fn close(&self) {
        self.share.close().expect("close");
    }

    async fn initialize(&mut self) {
        self.share.initialize().await.expect("initialize");
    }

    async fn initialize_prune(&mut self) {
        self.share
            .initialize_prune()
            .await
            .expect("initialize prune");
    }

    /// Makes the request ready in `slot` without publishing it.
    fn stage(&mut self, slot: u16, opcode: u32, unique: u64, node: u64, body: &[u8]) {
        let pending = self
            .share
            .stage(slot, opcode, unique, node, body)
            .expect("stage request");
        self.pending[usize::from(slot)] = Some(pending);
    }

    /// Makes the staged chains available together behind one doorbell.
    fn publish(&mut self, slots: &[u16]) {
        self.share.publish(slots).expect("publish requests");
    }

    fn next_unique(&self) -> u64 {
        self.share.next_unique()
    }

    /// Posts a request in `slot` without waiting for its reply.
    fn post(&mut self, slot: u16, opcode: u32, node: u64, body: &[u8]) {
        self.stage(slot, opcode, self.next_unique(), node, body);
        self.publish(&[slot]);
    }

    /// The reply to the request posted in `slot`, which is empty for a FORGET.
    async fn reply(&mut self, slot: u16) -> Vec<u8> {
        let pending = self.pending[usize::from(slot)]
            .take()
            .expect("pending request");
        self.share
            .try_receive(pending, REPLY_WAIT)
            .await
            .expect("filesystem request completion")
    }

    /// Sends a request and waits for its reply, whatever its error.
    async fn send(&mut self, opcode: u32, node: u64, body: &[u8]) -> Vec<u8> {
        self.share
            .try_send(opcode, node, body)
            .await
            .expect("filesystem request completion")
    }

    /// Sends a request that must answer `errno`.
    async fn request(&mut self, opcode: u32, node: u64, body: &[u8], errno: i32) -> Vec<u8> {
        self.share
            .try_request(opcode, node, body, errno)
            .await
            .expect("filesystem request")
    }

    /// Sends two requests to the root under one doorbell.
    async fn send_pair(&mut self, first: u32, second: u32) -> (Vec<u8>, Vec<u8>) {
        let unique = self.next_unique();
        self.stage(0, first, unique, ROOT, &[]);
        self.stage(1, second, unique + 1, ROOT, &[]);
        self.publish(&[0, 1]);
        (self.reply(0).await, self.reply(1).await)
    }

    /// Repeats a request while `is_refused` holds for its errno, until the host has freed what
    /// an earlier release gave back.
    async fn retry_while(
        &mut self,
        is_refused: fn(i32) -> bool,
        opcode: u32,
        node: u64,
        body: &[u8],
    ) -> Vec<u8> {
        tokio::time::timeout(REPLY_WAIT, async {
            loop {
                let reply = self.send(opcode, node, body).await;
                if !is_refused(fuse::reply_error(&reply)) {
                    return reply;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the released descriptor frees its slot")
    }

    async fn lookup(&mut self, parent: u64, name: &str) -> u64 {
        let entry = self
            .request(LOOKUP, parent, &fuse::name_body(name), 0)
            .await;
        fuse::reply_u64(&entry, 16)
    }

    async fn open(&mut self, node: u64, flags: u32) -> u64 {
        let opened = self.request(OPEN, node, &fuse::open_body(flags), 0).await;
        fuse::reply_u64(&opened, 16)
    }

    async fn read(&mut self, node: u64, handle: u64, size: u32) -> Vec<u8> {
        let read = self
            .request(READ, node, &fuse::io_body(handle, 0, size), 0)
            .await;
        read[16..].to_vec()
    }

    async fn release(&mut self, node: u64, handle: u64) {
        self.request(RELEASE, node, &fuse::release_body(handle), 0)
            .await;
    }

    async fn forget(&mut self, node: u64) {
        let reply = self.send(FORGET, node, &1_u64.to_le_bytes()).await;
        assert_eq!(reply.len(), 0);
    }

    /// Looks `name` up in the root, then opens and releases it as a directory so the host
    /// keeps it cached.
    async fn cache_directory(&mut self, name: &str) -> u64 {
        let node = self.lookup(ROOT, name).await;
        let handle = self.open_directory(node).await;
        self.release_directory(handle).await;
        node
    }

    async fn open_directory(&mut self, node: u64) -> u64 {
        let opened = self.request(OPENDIR, node, &[0; 8], 0).await;
        fuse::reply_u64(&opened, 16)
    }

    /// Opens `node` as a directory, retrying `ENFILE` while an earlier release's blocking drop
    /// finishes freeing its pool slot.
    async fn open_directory_after_release(&mut self, node: u64) -> u64 {
        let opened = self.retry_while(is_enfile, OPENDIR, node, &[0; 8]).await;
        assert_eq!(fuse::reply_error(&opened), 0);
        fuse::reply_u64(&opened, 16)
    }

    async fn release_directory(&mut self, handle: u64) {
        self.request(RELEASEDIR, ROOT, &handle.to_le_bytes(), 0)
            .await;
    }
}

fn is_any_error(error: i32) -> bool {
    error != 0
}

fn is_enfile(error: i32) -> bool {
    error == ENFILE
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
    let limits = Limits {
        resources: Some(22),
        ..UNLIMITED
    };
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, limits).await;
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

/// A name the guest looks up and does not find answers ENOENT, so the guest caches a negative
/// entry. A node whose recorded name now holds something else answers ESTALE: the guest kernel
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
    mounted
        .request(LOOKUP, ROOT, &fuse::name_body("missing"), ENOENT)
        .await;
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

/// A stale node's truncating open and size update answer ESTALE without touching the impostor
/// that replaced its recorded name or the original file that was moved aside.
#[tokio::test(flavor = "multi_thread")]
async fn wasm_filesystem_component_refuses_to_truncate_a_stale_nodes_replacement() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::write(root.path().join("value"), b"original").expect("fixture");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let node = mounted.lookup(ROOT, "value").await;
    std::fs::rename(root.path().join("value"), root.path().join("moved")).expect("host rename");
    std::fs::write(root.path().join("value"), b"replacement").expect("impostor");
    mounted
        .request(OPEN, node, &fuse::open_body(O_WRONLY | O_TRUNC), ESTALE)
        .await;
    mounted
        .request(SETATTR, node, &fuse::setattr_body(None, Some(0)), ESTALE)
        .await;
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

/// A file the guest holds open keeps answering GETATTR and SETATTR after its name is unlinked,
/// as `fstat` and `ftruncate` on an open temporary file expect; the guest kernel also asks for
/// attributes on a read past the cached size.
#[tokio::test(flavor = "multi_thread")]
async fn wasm_filesystem_component_serves_an_unlinked_open_file() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::write(root.path().join("temporary"), b"data").expect("fixture");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    let node = mounted.lookup(ROOT, "temporary").await;
    mounted.open(node, O_RDWR).await;
    mounted
        .request(UNLINK, ROOT, &fuse::name_body("temporary"), 0)
        .await;
    let attributes = mounted.request(GETATTR, node, &[], 0).await;
    assert_eq!(fuse::reply_u64(&attributes, 40), 4);
    let truncated = mounted
        .request(SETATTR, node, &fuse::setattr_body(None, Some(1)), 0)
        .await;
    assert_eq!(fuse::reply_u64(&truncated, 40), 1);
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

/// A share whose store resource table is full answers EMFILE, a local limit rather than the
/// host pool's ENFILE. Releasing one held file frees its resource so the same node opens again.
#[tokio::test(flavor = "multi_thread")]
async fn wasm_filesystem_component_recovers_after_resource_table_exhaustion() {
    let root = tempfile::tempdir().expect("tempdir");
    for index in 0..128 {
        std::fs::write(root.path().join(format!("file-{index}")), []).expect("fixture");
    }
    let limits = Limits {
        resources: Some(64),
        ..UNLIMITED
    };
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, limits).await;
    mounted.initialize().await;

    let mut held = Vec::new();
    let mut exhausted = None;
    for index in 0..128 {
        let node = mounted.lookup(ROOT, &format!("file-{index}")).await;
        let opened = mounted.send(OPEN, node, &fuse::open_body(O_RDONLY)).await;
        if fuse::reply_error(&opened) == 0 {
            held.push((node, fuse::reply_u64(&opened, 16)));
        } else {
            exhausted = Some((node, fuse::reply_error(&opened)));
            break;
        }
    }
    let (node, error) = exhausted.expect("descriptor table fills");
    assert_eq!(error, EMFILE);
    let (released_node, handle) = held.pop().expect("a held file");
    mounted.release(released_node, handle).await;
    let reopened = mounted
        .retry_while(is_any_error, OPEN, node, &fuse::open_body(O_RDONLY))
        .await;
    assert_eq!(fuse::reply_error(&reopened), 0);
    mounted.close();
}

/// A full component node table refuses namespace mutations before the host sees them. A lookup
/// still learns that a name is missing, and refuses only a new node.
#[tokio::test(flavor = "multi_thread")]
async fn wasm_filesystem_component_rejects_namespace_mutations_when_nodes_are_full() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::write(root.path().join("present"), b"").expect("fixture");
    let limits = Limits {
        nodes: Some(1),
        ..UNLIMITED
    };
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, limits).await;
    mounted.initialize().await;
    for (opcode, body) in [
        (CREATE, fuse::create_body("created")),
        (MKDIR, fuse::mkdir_body("directory")),
        (SYMLINK, fuse::symlink_body("link", "target")),
    ] {
        mounted.request(opcode, ROOT, &body, EMFILE).await;
    }
    mounted
        .request(LOOKUP, ROOT, &fuse::name_body("missing"), ENOENT)
        .await;
    mounted
        .request(LOOKUP, ROOT, &fuse::name_body("present"), EMFILE)
        .await;
    assert!(!root.path().join("created").exists());
    assert!(!root.path().join("directory").exists());
    assert!(!root.path().join("link").exists());
    mounted.close();
}

/// A full host resource table refuses a truncating open before the host truncates the file, and
/// a lookup of a second name.
#[tokio::test(flavor = "multi_thread")]
async fn wasm_filesystem_component_refuses_truncate_when_host_resources_are_full() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::write(root.path().join("value"), b"original").expect("fixture");
    std::fs::write(root.path().join("other"), b"").expect("fixture");
    let limits = Limits {
        resources: Some(2),
        ..UNLIMITED
    };
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, limits).await;
    mounted.initialize().await;
    let node = mounted.lookup(ROOT, "value").await;
    mounted
        .request(OPEN, node, &fuse::open_body(O_WRONLY | O_TRUNC), EMFILE)
        .await;
    mounted
        .request(LOOKUP, ROOT, &fuse::name_body("other"), EMFILE)
        .await;
    assert_eq!(
        std::fs::read(root.path().join("value")).expect("original file"),
        b"original"
    );
    mounted.close();
}

/// With a 32-slot pool, the pinned root and two cached directories leave room for only 29 held
/// files unless pressure evicts both unshared directories.
#[tokio::test(flavor = "multi_thread")]
async fn descriptor_exhaustion_evicts_unshared_cached_directories() {
    let root = tempfile::tempdir().expect("tempdir");
    for name in ["a", "b"] {
        std::fs::create_dir(root.path().join(name)).expect("directory");
    }
    for index in 0..40 {
        std::fs::write(root.path().join(format!("file-{index}")), []).expect("fixture");
    }
    let limits = Limits {
        pool_descriptors: Some(32),
        ..UNLIMITED
    };
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, limits).await;
    mounted.initialize().await;
    for name in ["a", "b"] {
        mounted.cache_directory(name).await;
    }
    let mut opened_handles = 0;
    for file in 0..40 {
        let node = mounted.lookup(ROOT, &format!("file-{file}")).await;
        let opened = mounted.send(OPEN, node, &fuse::open_body(O_RDONLY)).await;
        if fuse::reply_error(&opened) != 0 {
            assert_eq!(fuse::reply_error(&opened), ENFILE);
            break;
        }
        opened_handles += 1;
    }
    assert!(
        opened_handles >= 30,
        "only {opened_handles} handles fit after cached directories could be evicted"
    );
    mounted.close();
}

/// A walk that spends the share's last free descriptor on an ancestor and then runs out answers
/// ENFILE. Retrying the whole walk would evict that same ancestor, reopen it with the freed slot
/// and run out again, forever.
#[tokio::test(flavor = "multi_thread")]
async fn a_walk_that_exhausts_the_descriptor_budget_answers_enfile() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(root.path().join("a/b/c")).expect("directories");
    std::fs::write(root.path().join("a/b/c/file"), b"data").expect("file");
    let limits = Limits {
        pool_descriptors: Some(9),
        ..UNLIMITED
    };
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, limits).await;
    mounted.initialize().await;
    let mut nodes = vec![ROOT];
    for name in ["a", "b", "c", "file"] {
        let parent = nodes[nodes.len() - 1];
        nodes.push(mounted.lookup(parent, name).await);
    }
    let (a, file) = (nodes[1], nodes[4]);
    let mut held = Vec::new();
    for index in 0..32 {
        let created = mounted
            .send(CREATE, ROOT, &fuse::create_body(&format!("held-{index}")))
            .await;
        if fuse::reply_error(&created) == ENFILE {
            break;
        }
        assert_eq!(fuse::reply_error(&created), 0);
        held.push((
            fuse::reply_u64(&created, 16),
            fuse::reply_u64(&created, 144),
        ));
    }
    let (held_node, handle) = held.pop().expect("a held file");
    mounted.release(held_node, handle).await;
    // The host frees a released slot on a blocking thread; a lookup in `a` waits for it and parks
    // it on `a`, which becomes the only cached descriptor.
    let lookup = mounted
        .retry_while(is_enfile, LOOKUP, a, &fuse::name_body("b"))
        .await;
    assert_eq!(fuse::reply_error(&lookup), 0);
    mounted
        .request(OPEN, file, &fuse::open_body(O_RDONLY), ENFILE)
        .await;
    mounted.close();
}

/// Opening a file whose cached ancestors were evicted under pool pressure walks four directories
/// down from the share root again.
#[tokio::test(flavor = "multi_thread")]
async fn wasm_filesystem_component_resolves_a_chain_deeper_than_the_descriptor_cache() {
    let root = tempfile::tempdir().expect("tempdir");
    for name in ["x", "y"] {
        std::fs::create_dir(root.path().join(name)).expect("sibling directory");
    }
    let mut path = root.path().to_path_buf();
    for name in ["d0", "d1", "d2", "d3"] {
        path.push(name);
        std::fs::create_dir(&path).expect("directory");
    }
    std::fs::write(path.join("value"), b"hello").expect("file");
    for index in 0..8 {
        std::fs::write(root.path().join(format!("held-{index}")), []).expect("filler");
    }
    let limits = Limits {
        pool_descriptors: Some(9),
        ..UNLIMITED
    };
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, limits).await;
    mounted.initialize().await;
    let mut value = ROOT;
    for name in ["d0", "d1", "d2", "d3", "value"] {
        value = mounted.lookup(value, name).await;
    }
    for name in ["x", "y"] {
        mounted.cache_directory(name).await;
    }
    let mut held = Vec::new();
    for filler in 0..8 {
        let node = mounted.lookup(ROOT, &format!("held-{filler}")).await;
        held.push((node, mounted.open(node, O_RDONLY).await));
    }
    for (node, handle) in held {
        mounted.release(node, handle).await;
    }
    let opened = mounted
        .retry_while(is_enfile, OPEN, value, &fuse::open_body(O_RDONLY))
        .await;
    assert_eq!(fuse::reply_error(&opened), 0);
    let handle = fuse::reply_u64(&opened, 16);
    assert_eq!(mounted.read(value, handle, 5).await, b"hello");
    mounted.close();
}

/// A host rename leaves an evicted directory's children answering ESTALE until the guest looks
/// the directory up again. A new directory under the old name fails the identity check and is
/// never cached for the old node: the child resolves through the real directory after the
/// re-lookup.
#[tokio::test(flavor = "multi_thread")]
async fn wasm_filesystem_component_reopens_a_renamed_directory_only_after_relookup() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(root.path().join("a")).expect("directory");
    std::fs::write(root.path().join("a/child"), b"contents").expect("child");
    std::fs::create_dir(root.path().join("b")).expect("directory");
    std::fs::write(root.path().join("b/other"), b"other").expect("other");
    for index in 0..11 {
        std::fs::write(root.path().join(format!("held-{index}")), []).expect("filler");
    }
    let limits = Limits {
        pool_descriptors: Some(12),
        ..UNLIMITED
    };
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, limits).await;
    mounted.initialize().await;
    let a = mounted.lookup(ROOT, "a").await;
    let child = mounted.lookup(a, "child").await;
    let b = mounted.lookup(ROOT, "b").await;
    mounted.lookup(b, "other").await;
    let mut held = Vec::new();
    for filler in 0..11 {
        let node = mounted.lookup(ROOT, &format!("held-{filler}")).await;
        held.push((node, mounted.open(node, O_RDONLY).await));
    }
    std::fs::rename(root.path().join("a"), root.path().join("moved")).expect("host rename");
    std::fs::create_dir(root.path().join("a")).expect("impostor directory");
    std::fs::write(root.path().join("a/child"), b"impostor").expect("impostor child");
    for (node, handle) in held {
        mounted.release(node, handle).await;
    }
    let missing = mounted.retry_while(is_enfile, GETATTR, child, &[]).await;
    assert_eq!(fuse::reply_error(&missing), ESTALE);
    assert_eq!(mounted.lookup(ROOT, "moved").await, a);
    mounted.request(GETATTR, child, &[], 0).await;
    mounted.close();
}

/// Cached directories remain removable, and on every host the removed directory's node is then
/// stale: the pool evicts its handle, so a later request walks to a name that is gone. A
/// directory made again under that name is not asserted, since it can reuse the inode number.
#[tokio::test(flavor = "multi_thread")]
async fn wasm_filesystem_component_removes_a_cached_directory() {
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
    let (first, second) = mounted.send_pair(GETATTR, GETATTR).await;
    assert_eq!(fuse::reply_error(&first), 0);
    assert_eq!(fuse::reply_error(&second), 0);
    // Concurrent requests may complete in either order; virtio only requires each head once.
    let memory = mounted.share.ram().memory();
    let mut used_heads = [USED + 12, USED + 20].map(|offset| {
        let bytes = memory.read(offset, 4).expect("used head");
        u32::from_le_bytes(bytes.try_into().expect("u32 head"))
    });
    used_heads.sort_unstable();
    assert_eq!(used_heads, [0, 2]);
    mounted
        .share
        .channel()
        .write(virtio::STATUS, &[0; 4])
        .expect("reset stays live");
    assert_eq!(
        mounted
            .share
            .channel()
            .read(virtio::MAGIC_VALUE, 4)
            .expect("MMIO remains live"),
        virtio::MAGIC.to_le_bytes()
    );
    mounted.close();
}

/// ENOSYS lets Linux cache unsupported xattr opcodes and report EOPNOTSUPP to callers.
#[tokio::test(flavor = "multi_thread")]
async fn wasm_filesystem_component_rejects_unsupported_opcodes_without_parsing() {
    let root = tempfile::tempdir().expect("tempdir");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize().await;
    for opcode in [21, 22, 23, 24, 31, 32, 33, 43, 46, 50] {
        let error = if (21..=24).contains(&opcode) {
            ENOSYS
        } else {
            EOPNOTSUPP
        };
        mounted.request(opcode, u64::MAX, &[], error).await;
    }
    mounted.close();
}

/// INIT completes the old prune receiver and leaves the new mount free to park its own receiver.
#[tokio::test(flavor = "multi_thread")]
async fn init_cancels_the_previous_mounts_prune_receiver() {
    const EBUSY: i32 = -16;

    let root = tempfile::tempdir().expect("tempdir");
    let mut mounted = mount(root.path(), AccessMode::ReadWrite, UNLIMITED).await;
    mounted.initialize_prune().await;
    mounted.post(2, RECEIVE_PRUNE, ROOT, &[]);
    mounted.request(RECEIVE_PRUNE, ROOT, &[], EBUSY).await;

    mounted.initialize_prune().await;
    assert_eq!(fuse::reply_error(&mounted.reply(2).await), ENODEV);

    mounted.post(2, RECEIVE_PRUNE, ROOT, &[]);
    mounted.request(RECEIVE_PRUNE, ROOT, &[], EBUSY).await;
    mounted.request(CANCEL_PRUNE, ROOT, &[], 0).await;
    assert_eq!(fuse::reply_error(&mounted.reply(2).await), ENODEV);
    mounted.close();
}

/// With the node table full of cached nodes, a LOOKUP of a new name makes the component send the
/// parked prune request the cached nodes' IDs; once the guest forgets them, the LOOKUP succeeds.
/// The prune request arrives either before the pressure or after it.
#[tokio::test(flavor = "multi_thread")]
async fn node_table_pressure_is_answered_by_the_parked_prune_request() {
    for receive_first in [true, false] {
        let root = tempfile::tempdir().expect("tempdir");
        for name in ["a", "b", "c", "d"] {
            std::fs::write(root.path().join(name), b"").expect("fixture");
        }
        let limits = Limits {
            nodes: Some(4),
            ..UNLIMITED
        };
        let mut mounted = mount(root.path(), AccessMode::ReadWrite, limits).await;
        mounted.initialize_prune().await;
        if receive_first {
            mounted.post(0, RECEIVE_PRUNE, ROOT, &[]);
        }
        let mut cached = Vec::new();
        for name in ["a", "b", "c"] {
            mounted.post(1, LOOKUP, ROOT, &fuse::name_body(name));
            let lookup = mounted.reply(1).await;
            assert_eq!(fuse::reply_error(&lookup), 0);
            cached.push(fuse::reply_u64(&lookup, 16));
        }
        mounted.post(1, LOOKUP, ROOT, &fuse::name_body("d"));
        if !receive_first {
            tokio::time::sleep(Duration::from_millis(50)).await;
            mounted.post(0, RECEIVE_PRUNE, ROOT, &[]);
        }
        let prune = mounted.reply(0).await;
        assert_eq!(fuse::reply_error(&prune), 0);
        assert_eq!(prune.len(), 16 + 264);
        let count = usize::try_from(fuse::reply_u32(&prune, 16)).expect("count");
        let mut pruned = (0..count)
            .map(|slot| fuse::reply_u64(&prune, 24 + 8 * slot))
            .collect::<Vec<_>>();
        pruned.sort_unstable();
        cached.sort_unstable();
        assert_eq!(pruned, cached, "receive_first: {receive_first}");
        for node in &pruned {
            mounted.post(2, FORGET, *node, &1_u64.to_le_bytes());
            assert_eq!(mounted.reply(2).await.len(), 0);
        }
        let lookup = mounted.reply(1).await;
        assert_eq!(
            fuse::reply_error(&lookup),
            0,
            "receive_first: {receive_first}"
        );
        mounted.close();
    }
}

/// Names the guest links, renames and unlinks do not change which file an open node is.
#[tokio::test(flavor = "multi_thread")]
async fn cached_inode_paths_preserve_open_file_identity() {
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

const TWO_SHARE_POOL_DESCRIPTORS: usize =
    2 + terra_platform::filesystem::share_pool::MIN_OPERATION_DESCRIPTORS;

/// Two mounts share a pool: one mount's directory open evicts the other's idle directory, pinned
/// ones are not evicted, and releasing a pin recovers.
async fn two_store_tiny_pool_case(same_root: bool, access_a: AccessMode, access_b: AccessMode) {
    let first_root = tempfile::tempdir().expect("tempdir");
    let second_root = (!same_root).then(|| tempfile::tempdir().expect("tempdir"));
    let base_a = first_root.path();
    let base_b = second_root.as_ref().map_or(base_a, |root| root.path());
    let prepare = |base: &Path| {
        for name in ["d0", "d1", "d2", "e0", "overflow_b"] {
            std::fs::create_dir(base.join(name)).expect("directory");
        }
        std::fs::write(base.join("file"), b"file").expect("fixture");
    };
    prepare(base_a);
    if !same_root {
        prepare(base_b);
    }
    let grants = vec![share_grant(base_a, access_a), share_grant(base_b, access_b)];
    let pool =
        SharePool::with_capacity(root_handles(&grants), TWO_SHARE_POOL_DESCRIPTORS).expect("pool");
    let mut mounted_a = mount_share(&pool, 0, UNLIMITED).await;
    let mut mounted_b = mount_share(&pool, 1, UNLIMITED).await;
    mounted_a.initialize().await;
    mounted_b.initialize().await;

    let mut nodes_a = Vec::new();
    for name in ["d0", "d1", "d2"] {
        nodes_a.push(mounted_a.cache_directory(name).await);
    }
    let e0 = mounted_b.lookup(ROOT, "e0").await;
    let e0_handle = mounted_b.open_directory_after_release(e0).await;
    let mut pinned_a = Vec::new();
    for &node in &nodes_a[1..] {
        pinned_a.push(mounted_a.open_directory_after_release(node).await);
    }

    let overflow_b = mounted_b.lookup(ROOT, "overflow_b").await;
    mounted_b
        .request(OPENDIR, overflow_b, &[0; 8], ENFILE)
        .await;
    let file_a = mounted_a.lookup(ROOT, "file").await;
    mounted_a
        .request(OPEN, file_a, &fuse::open_body(O_RDONLY), ENFILE)
        .await;
    for (mounted, access) in [(&mut mounted_a, access_a), (&mut mounted_b, access_b)] {
        if access.is_read_only() {
            mounted
                .request(MKDIR, ROOT, &fuse::mkdir_body("denied"), ENFILE)
                .await;
        }
    }

    mounted_a.release_directory(pinned_a.remove(0)).await;
    let overflow_b_handle = mounted_b.open_directory_after_release(overflow_b).await;
    mounted_b.release_directory(overflow_b_handle).await;
    mounted_b.release_directory(e0_handle).await;
    for handle in pinned_a {
        mounted_a.release_directory(handle).await;
    }
    mounted_a.close();
    mounted_b.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn two_stores_in_one_vm_share_tiny_pool_eviction_pinning_and_recovery() {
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
    mounted
        .request(LOOKUP, ROOT, &fuse::name_body("missing"), ENOENT)
        .await;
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
}
