//! Pool and descriptor behavior against real directories.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::{
    Descriptor, MAX_LIVE_DESCRIPTORS, MIN_OPERATION_DESCRIPTORS, Opened, SharePool,
    capacity_for_limit, lock,
};
use crate::filesystem::AccessMode;
use crate::filesystem::positional::tests::{guest_bytes, host_bytes};
use crate::filesystem::share::{
    Access, DirectoryEntry, Disposition, FileError as Error, FileId, Kind, ShareHandle, Time,
    open_share_root,
};

impl SharePool {
    fn resident_count(&self) -> usize {
        lock(&self.residents).len()
    }

    fn free_count(&self) -> usize {
        self.free_descriptors.available_permits()
    }
}

fn read(opened: &Opened, length: usize) -> Vec<u8> {
    let guest = guest_bytes(&vec![0; length]);
    let read = opened.read_at(0, &[&guest]).unwrap();
    host_bytes(&guest[..read])
}

fn root_handle(base: &Path, access: AccessMode) -> Arc<ShareHandle> {
    Arc::new(ShareHandle::share_root(
        open_share_root(base).unwrap(),
        access,
    ))
}

/// Descriptors a one-share pool of capacity `1 + FREE` leaves for directories and files.
const FREE: usize = MIN_OPERATION_DESCRIPTORS;

struct Mounted {
    _directory: tempfile::TempDir,
    base: PathBuf,
    pool: Arc<SharePool>,
    free_at_start: usize,
    root: Arc<Descriptor>,
}

impl Mounted {
    fn with_capacity(access: AccessMode, capacity: usize) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().canonicalize().unwrap();
        let pool = SharePool::with_capacity(vec![root_handle(&base, access)], capacity).unwrap();
        let root = Arc::clone(&pool).root(0);
        Self {
            _directory: directory,
            base,
            free_at_start: pool.free_count(),
            pool,
            root,
        }
    }

    fn new(access: AccessMode) -> Self {
        Self::with_capacity(access, 64)
    }

    fn tiny() -> Self {
        Self::with_capacity(AccessMode::ReadWrite, 1 + FREE)
    }

    fn host_dir(&self, name: &str) -> PathBuf {
        let path = self.base.join(name);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn dir(&self, name: &str) -> Arc<Descriptor> {
        self.host_dir(name);
        self.root.lookup(name).unwrap().0
    }

    /// Fails when a charge outlived its descriptor: only resident directories may hold one.
    fn assert_no_leaked_charges(&self) {
        assert_eq!(
            self.pool.free_count() + self.pool.resident_count(),
            self.free_at_start
        );
    }

    /// Pins `FREE` fresh directories, which closes every idle resident, then releases them.
    fn close_idle_residents(&self) {
        let spares: Vec<_> = (0..FREE).map(|n| self.dir(&format!("spare{n}"))).collect();
        let pins: Vec<_> = spares.iter().map(|d| d.open_directory().unwrap()).collect();
        drop(pins);
    }
}

#[allow(clippy::needless_pass_by_value)]
fn err<T>(result: Result<T, Error>) -> Error {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(error) => error,
    }
}

fn create_file(parent: &Arc<Descriptor>, name: &str) -> Arc<Descriptor> {
    let (file, _, _) = parent
        .create(name, Access::ReadWrite, Disposition::Create, false, 0o644)
        .unwrap();
    file
}

#[test]
fn capacity_formula_and_floor() {
    assert_eq!(capacity_for_limit(0), 0);
    assert_eq!(capacity_for_limit(4096), 2976);
    assert_eq!(capacity_for_limit(10_240), 7584);
    assert_eq!(capacity_for_limit(1_000_000), 7584);

    let directory = tempfile::tempdir().unwrap();
    let base = directory.path().canonicalize().unwrap();
    let share = root_handle(&base, AccessMode::ReadWrite);
    let shares = |count: usize| vec![share.clone(); count];
    assert!(SharePool::with_capacity(shares(1), FREE).is_err());
    assert!(SharePool::with_capacity(shares(1), FREE + 1).is_ok());
    assert!(SharePool::with_capacity(shares(2), FREE + 1).is_err());
    assert!(SharePool::with_capacity(shares(2), FREE + 2).is_ok());
    assert!(SharePool::with_capacity(shares(0), FREE).is_ok());
}

#[test]
fn idle_directories_make_room_and_pinned_ones_do_not() {
    let mounted = Mounted::tiny();
    let dirs: Vec<_> = (0..=FREE).map(|n| mounted.dir(&format!("d{n}"))).collect();
    for dir in &dirs {
        drop(dir.open_directory().unwrap());
    }
    assert_eq!(mounted.pool.resident_count(), FREE);

    let mut pins: Vec<_> = dirs[..FREE]
        .iter()
        .map(|dir| dir.open_directory().unwrap())
        .collect();
    assert_eq!(err(dirs[FREE].open_directory()), Error::DescriptorBudget);
    assert_eq!(err(dirs[FREE].lookup("any")), Error::DescriptorBudget);
    pins.pop();
    dirs[FREE].open_directory().unwrap();
    drop(pins);
    mounted.assert_no_leaked_charges();
}

#[test]
fn open_files_hold_a_descriptor_until_dropped() {
    let mounted = Mounted::tiny();
    let files: Vec<_> = (0..=FREE)
        .map(|n| create_file(&mounted.root, &format!("f{n}")))
        .collect();
    let mut opens: Vec<_> = files[..FREE]
        .iter()
        .map(|file| file.open(Access::Read, false).unwrap())
        .collect();
    assert_eq!(
        err(files[FREE].open(Access::Read, false)),
        Error::DescriptorBudget
    );
    opens.pop();
    files[FREE].open(Access::Read, false).unwrap();
    drop(opens);
    mounted.assert_no_leaked_charges();
}

#[test]
fn identical_roots_keep_separate_authority() {
    let directory = tempfile::tempdir().unwrap();
    let base = directory.path().canonicalize().unwrap();
    std::fs::write(base.join("file"), b"data").unwrap();
    let roots = vec![
        root_handle(&base, AccessMode::ReadWrite),
        root_handle(&base, AccessMode::ReadOnly),
    ];
    let pool = SharePool::with_capacity(roots, 64).unwrap();
    let (writable, read_only) = (Arc::clone(&pool).root(0), Arc::clone(&pool).root(1));
    assert_eq!(
        writable.stat().unwrap().identity,
        read_only.stat().unwrap().identity
    );

    assert_eq!(err(read_only.mkdir("denied", 0o755)), Error::ReadOnly);
    assert_eq!(err(read_only.unlink("file")), Error::ReadOnly);
    let (file, _) = read_only.lookup("file").unwrap();
    assert_eq!(err(file.open(Access::Write, false)), Error::ReadOnly);
    writable.mkdir("allowed", 0o755).unwrap();
    writable
        .lookup("file")
        .unwrap()
        .0
        .open(Access::Write, false)
        .unwrap();
}

/// Lets the sweeper start its sleep, then moves paused time forward one second at a time, since
/// the sweeper counts sweeps and a longer jump wakes it once.
async fn pass(time: Duration) {
    tokio::task::yield_now().await;
    for _ in 0..time.as_secs() {
        tokio::time::advance(Duration::from_secs(1)).await;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn idle_directories_close_after_three_seconds_and_pinned_ones_wait() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    pass(Duration::from_secs(10)).await;
    assert_eq!(mounted.pool.resident_count(), 0);

    let idle = mounted.dir("idle");
    let pinned = mounted.dir("pinned");
    drop(idle.open_directory().unwrap());
    let pin = pinned.open_directory().unwrap();
    assert_eq!(mounted.pool.resident_count(), 2);

    pass(Duration::from_secs(2)).await;
    assert_eq!(mounted.pool.resident_count(), 2);
    pass(Duration::from_secs(2)).await;
    assert_eq!(mounted.pool.resident_count(), 1);
    pass(Duration::from_secs(10)).await;
    assert_eq!(mounted.pool.resident_count(), 1);

    drop(pin);
    pass(Duration::from_secs(2)).await;
    assert_eq!(mounted.pool.resident_count(), 0);

    drop(idle.open_directory().unwrap());
    assert_eq!(mounted.pool.resident_count(), 1);
    pass(Duration::from_secs(4)).await;
    assert_eq!(mounted.pool.resident_count(), 0);
}

#[test]
fn a_walk_outside_a_runtime_leaves_starting_the_sweeper_to_a_later_one() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let [outside, inside] = ["outside", "inside"].map(|name| mounted.dir(name));
    drop(outside.open_directory().unwrap());
    assert_eq!(mounted.pool.resident_count(), 1);

    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(async {
            pass(Duration::from_secs(4)).await;
            assert_eq!(mounted.pool.resident_count(), 1);
            drop(inside.open_directory().unwrap());
            pass(Duration::from_secs(4)).await;
            assert_eq!(mounted.pool.resident_count(), 0);
        });
}

#[test]
fn replaced_or_removed_objects_are_stale_and_new_names_are_missing() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let base = &mounted.base;
    let file = create_file(&mounted.root, "file");
    let link = mounted.root.symlink("link", "old").unwrap().0;
    std::fs::write(base.join("other"), b"x").unwrap();
    mounted.root.symlink("other-link", "new").unwrap();
    std::fs::rename(base.join("other"), base.join("file")).unwrap();
    std::fs::rename(base.join("other-link"), base.join("link")).unwrap();

    assert_eq!(err(file.stat()), Error::Stale);
    assert_eq!(err(file.open(Access::Read, false)), Error::Stale);
    assert_eq!(err(link.readlink()), Error::Stale);
    let replacement = mounted.root.lookup("file").unwrap().0;
    assert!(!Arc::ptr_eq(&replacement, &file));
    assert_eq!(replacement.stat().unwrap().size, 1);
    assert_eq!(
        mounted.root.lookup("link").unwrap().0.readlink().unwrap(),
        "new"
    );

    std::fs::remove_file(base.join("file")).unwrap();
    assert_eq!(err(replacement.stat()), Error::Stale);
    assert_eq!(err(mounted.root.lookup("file")), Error::Missing);
    mounted.assert_no_leaked_charges();
}

#[test]
fn open_file_survives_unlink_and_recreation_of_its_name() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let (file, _, opened) = mounted
        .root
        .create("file", Access::ReadWrite, Disposition::Create, false, 0o644)
        .unwrap();
    opened.write_at(0, &[&guest_bytes(b"hello")]).unwrap();
    mounted.root.unlink("file").unwrap();
    std::fs::write(mounted.base.join("file"), b"new contents").unwrap();

    assert_eq!(file.stat().unwrap().size, 5);
    assert_eq!(
        file.set_attributes(None, Some(2), None, None).unwrap().size,
        2
    );
    assert_eq!(read(&opened, 10), b"he");
    let (fresh, stat) = mounted.root.lookup("file").unwrap();
    assert!(!Arc::ptr_eq(&fresh, &file));
    assert_eq!(stat.size, 12);
}

/// Each operation validates its names: without the check, both hosts would resolve or create
/// `a\b` instead of answering `Invalid`. The validators' proofs pin which names are refused.
#[test]
fn hostile_names_and_targets_are_refused_by_every_operation() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let root = &mounted.root;
    let file = create_file(root, "file");
    let opened = root.open_directory().unwrap();
    let name = "a\\b";
    let refused = [
        ("lookup", err(root.lookup(name))),
        ("identity_at", err(opened.identity_at(name))),
        (
            "create",
            err(root.create(name, Access::Read, Disposition::Create, false, 0o644)),
        ),
        ("mkdir", err(root.mkdir(name, 0o755))),
        ("symlink", err(root.symlink(name, "target"))),
        ("link", err(file.link(root, name))),
        ("rename old", err(root.rename(name, root, "moved"))),
        ("rename new", err(root.rename("file", root, name))),
        ("unlink", err(root.unlink(name))),
        ("rmdir", err(root.rmdir(name))),
    ];
    for (operation, error) in refused {
        assert_eq!(error, Error::Invalid, "{operation} {name:?}");
    }

    let long_target = "a".repeat(terra_limits::MAX_LINK_TARGET_BYTES + 1);
    for (target, expected) in [
        (long_target.as_str(), Error::Invalid),
        ("/absolute", Error::NotPermitted),
        ("\\absolute", Error::NotPermitted),
        ("C:\\host", Error::NotPermitted),
    ] {
        assert_eq!(err(root.symlink("link", target)), expected, "{target:?}");
    }
    for target in ["relative", "../up", "nested/target"] {
        let link = root.symlink("link", target).unwrap().0;
        assert_eq!(link.readlink().unwrap(), target);
        root.unlink("link").unwrap();
    }
}

/// A host file whose name holds `\` or `:` is still listed, so the guest sees it, but every
/// lookup of it is refused as invalid, as on a Windows host.
#[cfg(unix)]
#[test]
fn host_names_holding_a_colon_or_backslash_are_listed_but_refused() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let opened = mounted.root.open_directory().unwrap();
    for name in ["10:00.log", "a\\b"] {
        std::fs::write(mounted.base.join(name), b"x").unwrap();
        assert_eq!(err(mounted.root.lookup(name)), Error::Invalid, "{name}");
        assert_eq!(err(opened.identity_at(name)), Error::Invalid, "{name}");
    }
    let mut names: Vec<_> = opened
        .read_directory()
        .unwrap()
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    names.sort();
    assert_eq!(names, ["10:00.log", "a\\b"]);
}

#[cfg(windows)]
#[test]
fn dos_device_names_are_refused() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    for name in [
        "CON", "con", "PRN", "AUX", "NUL", "COM1", "LPT1", "CON.txt", "nul ",
    ] {
        assert_eq!(err(mounted.root.lookup(name)), Error::Invalid, "{name}");
        assert_eq!(
            err(mounted.root.mkdir(name, 0o755)),
            Error::Invalid,
            "{name}"
        );
        assert_eq!(
            err(mounted.root.symlink(name, "t")),
            Error::Invalid,
            "{name}"
        );
    }
    for name in ["console", "COM0", "LPT10"] {
        assert_eq!(err(mounted.root.lookup(name)), Error::Missing, "{name}");
    }
}

/// Opening to read never truncates, whatever the grant.
#[test]
fn a_truncating_open_without_write_access_is_refused() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let file = create_file(&mounted.root, "file");
    assert_eq!(err(file.open(Access::Read, true)), Error::NotPermitted);
}

/// An operation without room for its descriptor is refused before it changes the host, and dead
/// descriptors make room again.
#[test]
fn operations_past_the_live_descriptor_limit_change_nothing() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let root = &mounted.root;
    std::fs::write(mounted.base.join("kept"), "contents").unwrap();
    let filler = mounted.dir("filler");
    let mut descriptors = lock(&root.share.descriptors);
    for low in 0.. {
        if descriptors.0.len() == MAX_LIVE_DESCRIPTORS - 1 {
            break;
        }
        let identity = FileId {
            volume: u64::MAX,
            high: u64::MAX,
            low,
        };
        descriptors.0.insert(identity, Arc::downgrade(&filler));
    }
    drop(descriptors);
    let _last = root.mkdir("last", 0o755).unwrap();

    let create = |name, truncate| {
        root.create(
            name,
            Access::ReadWrite,
            Disposition::Create,
            truncate,
            0o644,
        )
    };
    assert_eq!(err(root.mkdir("directory", 0o755)), Error::LogicalCapacity);
    assert_eq!(err(root.symlink("link", "kept")), Error::LogicalCapacity);
    assert_eq!(err(create("file", false)), Error::LogicalCapacity);
    assert_eq!(err(create("kept", true)), Error::LogicalCapacity);
    assert_eq!(err(root.lookup("kept")), Error::LogicalCapacity);
    let mut names: Vec<_> = std::fs::read_dir(&mounted.base)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names, ["filler", "kept", "last"]);
    let kept = std::fs::read(mounted.base.join("kept")).unwrap();
    assert_eq!(kept, b"contents");

    drop(filler);
    root.mkdir("directory", 0o755).unwrap();
}

#[test]
fn mutations_work_end_to_end() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let root = &mounted.root;
    let (file, _, opened) = root
        .create(
            "file",
            Access::ReadWrite,
            Disposition::Exclusive,
            false,
            0o600,
        )
        .unwrap();
    assert_eq!(
        err(root.create("file", Access::Write, Disposition::Exclusive, false, 0o600)),
        Error::Exists
    );
    opened.write_at(0, &[&guest_bytes(b"hello")]).unwrap();
    opened.sync_data().unwrap();
    assert_eq!(err(opened.sync_directory()), Error::NotDirectory);
    assert_eq!(err(opened.identity_at("inside")), Error::NotDirectory);

    let times = Time {
        seconds: 1_600_000_000,
        nanoseconds: 0,
    };
    let stat = file
        .set_attributes(Some(0o640), Some(3), None, Some(times))
        .unwrap();
    assert_eq!(stat.size, 3);
    assert_eq!(stat.modified.map(|time| time.seconds), Some(times.seconds));
    assert_eq!(read(&opened, 10), b"hel");

    let (dir, _) = root.mkdir("dir", 0o755).unwrap();
    let child = create_file(&dir, "inside");
    let listing = dir.open_directory().unwrap();
    let names: Vec<_> = listing
        .read_directory()
        .unwrap()
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert_eq!(names, ["inside"]);
    assert_eq!(
        listing.identity_at("inside").unwrap(),
        child.stat().unwrap().identity
    );
    assert_eq!(err(listing.identity_at("missing")), Error::Missing);
    listing.sync_directory().unwrap();
    assert_eq!(err(listing.sync_data()), Error::IsDirectory);
    assert_eq!(err(dir.open(Access::Read, false)), Error::IsDirectory);
    assert_eq!(err(file.open_directory()), Error::NotDirectory);

    let (symlink, _) = root.symlink("sym", "file").unwrap();
    assert_eq!(symlink.readlink().unwrap(), "file");
    assert_eq!(err(symlink.open(Access::Read, false)), Error::Unsupported);
    assert_eq!(err(file.readlink()), Error::Invalid);

    assert_eq!(file.link(root, "hard").unwrap().link_count, 2);
    root.rename("hard", root, "moved").unwrap();
    assert_eq!(err(root.lookup("hard")), Error::Missing);
    assert!(Arc::ptr_eq(&root.lookup("moved").unwrap().0, &file));
    root.unlink("file").unwrap();
    assert_eq!(file.stat().unwrap().link_count, 1);
    root.unlink("moved").unwrap();
    root.unlink("sym").unwrap();
    assert_eq!(err(root.rmdir("file")), Error::Missing);
    assert_eq!(err(root.rmdir("dir")), Error::NotEmpty);
    dir.unlink("inside").unwrap();
    root.rmdir("dir").unwrap();
    assert_eq!(err(root.lookup("dir")), Error::Missing);
    assert_ne!(root.statfs().unwrap().blocks, 0);
    drop((opened, listing));
    mounted.assert_no_leaked_charges();
}

/// A relookup after a rename the pool did not see moves the live descriptor, so descriptors below
/// it follow instead of reopening the old path.
#[test]
fn relookup_after_a_rename_keeps_children_resolvable() {
    let mounted = Mounted::tiny();
    mounted.host_dir("a/b");
    std::fs::write(mounted.base.join("a/b/file"), b"x").unwrap();
    let a = mounted.root.lookup("a").unwrap().0;
    let b = a.lookup("b").unwrap().0;
    let (file, _) = b.lookup("file").unwrap();
    mounted.close_idle_residents();

    std::fs::rename(mounted.base.join("a"), mounted.base.join("z")).unwrap();
    assert_eq!(err(file.stat()), Error::Stale);
    assert!(Arc::ptr_eq(&mounted.root.lookup("z").unwrap().0, &a));
    assert_eq!(file.stat().unwrap().size, 1);
}

/// A removed directory leaves no resident handle behind: its name is free to reuse, the old
/// descriptor is stale, and the pool serves only the new directory.
#[test]
fn rmdir_forgets_the_directory_so_its_name_can_be_reused() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let old = mounted.dir("d");
    mounted.host_dir("d/inner");
    let inner = old.lookup("inner").unwrap().0;
    inner.stat().unwrap();
    std::fs::remove_dir(mounted.base.join("d/inner")).unwrap();
    let resident_before = mounted.pool.resident_count();

    mounted.root.rmdir("d").unwrap();
    assert!(mounted.pool.resident_count() < resident_before);
    assert_eq!(err(old.stat()), Error::Stale);
    assert_eq!(err(old.lookup("inner")), Error::Stale);
    let (fresh, _) = mounted.root.mkdir("d", 0o755).unwrap();
    assert!(!Arc::ptr_eq(&fresh, &old));
    fresh.stat().unwrap();
    mounted.assert_no_leaked_charges();
}

/// An open directory handle keeps answering for itself, and a sync of it succeeds on every host as
/// on Linux, but the pool stops serving the removed directory to walks, and the handle's
/// descriptor is released when the open drops.
#[test]
fn eviction_while_a_directory_is_still_open_stops_walks_and_leaks_nothing() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let old = mounted.dir("d");
    let pin = old.open_directory().unwrap();
    let resident_before = mounted.pool.resident_count();

    mounted.root.rmdir("d").unwrap();
    assert!(mounted.pool.resident_count() < resident_before);
    assert_eq!(err(old.lookup("inner")), Error::Stale);
    pin.sync_directory().unwrap();
    drop(pin);
    mounted.assert_no_leaked_charges();

    let source = mounted.dir("source");
    let target = mounted.dir("target");
    let pin = target.open_directory().unwrap();
    let resident_before = mounted.pool.resident_count();
    mounted
        .root
        .rename("source", &mounted.root, "target")
        .unwrap();
    assert!(mounted.pool.resident_count() < resident_before);
    assert_eq!(err(target.lookup("inner")), Error::Stale);
    drop(pin);
    assert!(Arc::ptr_eq(
        &mounted.root.lookup("target").unwrap().0,
        &source
    ));
    mounted.assert_no_leaked_charges();
}

/// A rename over a directory evicts the overwritten directory, whose identity is gone.
#[test]
fn renaming_over_a_directory_forgets_the_overwritten_one() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let source = mounted.dir("source");
    let target = mounted.dir("target");
    source.stat().unwrap();
    target.open_directory().unwrap();

    mounted
        .root
        .rename("source", &mounted.root, "target")
        .unwrap();
    assert_eq!(err(target.stat()), Error::Stale);
    assert!(Arc::ptr_eq(
        &mounted.root.lookup("target").unwrap().0,
        &source
    ));
    assert_eq!(err(mounted.root.lookup("source")), Error::Missing);
    mounted.assert_no_leaked_charges();
}

/// Descriptors cached below a renamed directory keep resolving through its new name.
#[test]
fn renaming_a_directory_with_cached_children_keeps_them_resolvable() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    mounted.host_dir("a/b");
    std::fs::write(mounted.base.join("a/b/file"), b"x").unwrap();
    let a = mounted.root.lookup("a").unwrap().0;
    let b = a.lookup("b").unwrap().0;
    let (file, _) = b.lookup("file").unwrap();

    mounted.root.rename("a", &mounted.root, "z").unwrap();
    assert_eq!(file.stat().unwrap().size, 1);
    assert!(Arc::ptr_eq(&mounted.root.lookup("z").unwrap().0, &a));
    assert!(Arc::ptr_eq(&a.lookup("b").unwrap().0, &b));
    mounted.assert_no_leaked_charges();
}

/// Calling `statfs` on a removed directory or file with no open handle returns `Stale` instead of
/// falling back to the parent's filesystem stats.
#[test]
fn statfs_on_a_removed_directory_or_file_is_stale() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let dir = mounted.dir("removed_dir");
    let file = create_file(&mounted.root, "removed_file");
    // Before the removals: a directory made after them could reuse the removed one's inode.
    mounted.close_idle_residents();

    std::fs::remove_dir(mounted.base.join("removed_dir")).unwrap();
    std::fs::remove_file(mounted.base.join("removed_file")).unwrap();

    assert_eq!(err(dir.statfs()), Error::Stale);
    assert_eq!(err(file.statfs()), Error::Stale);
    mounted.assert_no_leaked_charges();
}

/// Opening a directory or a link through `create` reports its own error, not `Unsupported`.
#[test]
fn creating_over_a_directory_or_a_link_reports_its_own_error() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    mounted.host_dir("dir");
    mounted.root.symlink("link", "dir").unwrap();
    for disposition in [Disposition::Open, Disposition::Create] {
        let open = |name| {
            err(mounted
                .root
                .create(name, Access::Read, disposition, false, 0o644))
        };
        assert_eq!(open("dir"), Error::IsDirectory);
        assert_eq!(open("link"), Error::Loop);
    }
}

/// Moving `a/b` out and `a` into it makes the tree's old parent its child; relocating `a` below
/// `b` would make `a` its own ancestor and every later resolution would never end.
#[test]
fn a_move_that_would_make_a_descriptor_its_own_ancestor_is_refused() {
    let mounted = Mounted::tiny();
    mounted.host_dir("a/b");
    let a = mounted.root.lookup("a").unwrap().0;
    let b = a.lookup("b").unwrap().0;
    let pin = b.open_directory().unwrap();
    std::fs::rename(mounted.base.join("a/b"), mounted.base.join("b")).unwrap();
    std::fs::rename(mounted.base.join("a"), mounted.base.join("b/a")).unwrap();

    let (looked_up, stat) = b.lookup("a").unwrap();
    assert!(Arc::ptr_eq(&looked_up, &a));
    assert_eq!(stat.kind, Kind::Directory);

    drop(pin);
    mounted.close_idle_residents();
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || done.send(err(b.stat())));
    let error = finished.recv_timeout(Duration::from_secs(10));
    assert_eq!(error, Ok(Error::Stale), "resolution must end");
}

/// Two walks through one uncached directory both operate inside it; stopping at the parent ran
/// the second lookup in the parent instead.
#[test]
fn concurrent_walks_through_one_uncached_directory_stay_inside_it() {
    let mounted = Mounted::with_capacity(AccessMode::ReadWrite, 1 + FREE);
    for leaf in ["a", "b"] {
        mounted.host_dir(leaf);
    }
    for round in 0..20 {
        let name = format!("d{round}");
        let inside = mounted.host_dir(&name);
        for leaf in ["a", "b"] {
            std::fs::write(inside.join(leaf), b"inside").unwrap();
        }
        let d = mounted.root.lookup(&name).unwrap().0;
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for leaf in ["a", "b"] {
                let (d, barrier) = (&d, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    assert_eq!(d.lookup(leaf).unwrap().1.kind, Kind::RegularFile);
                });
            }
        });
        mounted.close_idle_residents();
    }
}

#[test]
fn dropping_a_directory_descriptor_closes_its_resident_handle() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let dir = mounted.dir("forgotten");
    dir.stat().unwrap();
    drop(dir.open_directory().unwrap());
    assert_eq!(mounted.pool.resident_count(), 1);

    drop(dir);
    assert_eq!(mounted.pool.resident_count(), 0);
    mounted.assert_no_leaked_charges();
    mounted.root.rmdir("forgotten").unwrap();
    mounted.assert_no_leaked_charges();
}

#[test]
fn a_deep_chain_of_descriptors_drops_without_recursion() {
    let mounted = Mounted::with_capacity(AccessMode::ReadWrite, 8);
    let mut leaf = Arc::clone(&mounted.root);
    for _ in 0..5_000 {
        leaf = leaf.mkdir("d", 0o755).unwrap().0;
    }
    std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || drop(leaf))
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn transfers_are_checked_against_rights_and_kind() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let file = create_file(&mounted.root, "file");
    let readable = file.open(Access::Read, false).unwrap();
    let writable = file.open(Access::Write, false).unwrap();
    let directory = mounted.root.open_directory().unwrap();

    let byte = guest_bytes(&[0]);
    readable.read_at(0, &[&byte]).unwrap();
    writable.write_at(0, &[&byte]).unwrap();
    assert_eq!(err(writable.read_at(0, &[&byte])), Error::BadDescriptor);
    assert_eq!(err(readable.write_at(0, &[&byte])), Error::BadDescriptor);
    assert_eq!(err(directory.read_at(0, &[&byte])), Error::IsDirectory);
    assert_eq!(err(directory.write_at(0, &[&byte])), Error::BadDescriptor);
}

/// A link's size is its target's length in every reply that carries one, not only in the reply
/// that created it.
#[test]
fn every_stat_of_a_link_reports_its_target_length() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let target = "a/longer/target";
    let (link, created) = mounted.root.symlink("link", target).unwrap();
    let hard_linked = link.link(&mounted.root, "same-link").unwrap();
    let looked_up = mounted.root.lookup("link").unwrap().1;
    for stat in [created, hard_linked, looked_up, link.stat().unwrap()] {
        assert_eq!(stat.kind, Kind::SymbolicLink);
        assert_eq!(stat.size, target.len() as u64);
    }
}

#[test]
fn a_listing_past_the_byte_limit_is_refused() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let root = &mounted.root;
    create_file(root, "a");
    create_file(root, "bravo");
    let opened = root.open_directory().unwrap();
    let max_bytes = 2 * size_of::<DirectoryEntry>() + "a".len() + "bravo".len();
    assert_eq!(opened.read_directory_up_to(max_bytes).unwrap().len(), 2);

    root.rename("a", root, "ab").unwrap();
    assert_eq!(
        err(opened.read_directory_up_to(max_bytes)),
        Error::LogicalCapacity
    );
}
