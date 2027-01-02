//! Share operations against real directories.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use terra_limits::MAX_SHARE_PATH_BYTES;
use terra_limits::errno::{
    EACCES, EBADF, EEXIST, EINVAL, EISDIR, ELOOP, ENAMETOOLONG, ENOENT, ENOTEMPTY, EPERM, ESTALE,
};

use super::{Location, RenameOutcome};
use crate::filesystem::AccessMode;
use crate::filesystem::positional::tests::{guest_bytes, host_bytes};
use crate::filesystem::share::{
    Access, Disposition, EntryType, FileError as Error, Kind, MetadataChanges, ObjectId,
    ShareHandle, Time, open_share_root,
};

const OLD_TIME: Time = Time {
    seconds: 1_600_000_000,
    nanoseconds: 0,
};

fn root_handle(base: &Path, access: AccessMode) -> Arc<ShareHandle> {
    Arc::new(ShareHandle::share_root(
        open_share_root(base).unwrap(),
        access,
    ))
}

/// A [`Location`] that owns what it names.
#[derive(Clone)]
struct Place {
    start: Arc<ShareHandle>,
    path: String,
    object: ObjectId,
}

impl Place {
    fn at(&self) -> Location<'_> {
        Location {
            start: &self.start,
            path: &self.path,
            object: self.object,
        }
    }
}

/// The object itself, as the handle the guest has open on it.
fn kept(start: Arc<ShareHandle>) -> Place {
    Place {
        object: start.stat().unwrap().object(),
        start,
        path: String::new(),
    }
}

struct Mounted {
    _directory: tempfile::TempDir,
    base: PathBuf,
    root: Place,
}

impl Mounted {
    fn new(access: AccessMode) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().canonicalize().unwrap();
        let root = kept(root_handle(&base, access));
        Self {
            _directory: directory,
            base,
            root,
        }
    }

    fn write(&self, path: &str, contents: &str) {
        let path = self.base.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    fn mkdir(&self, path: &str) {
        std::fs::create_dir_all(self.base.join(path)).unwrap();
    }

    fn location(&self, path: &str) -> Place {
        let mut location = self.root.clone();
        for name in path.split('/') {
            location.object = location.at().lookup(name).unwrap().object();
            if !location.path.is_empty() {
                location.path.push('/');
            }
            location.path.push_str(name);
        }
        location
    }

    fn open(&self, path: &str, access: Access) -> Arc<ShareHandle> {
        Arc::new(self.location(path).at().open(access, false).unwrap())
    }

    fn open_dir(&self, path: &str) -> Arc<ShareHandle> {
        self.open(path, Access::Read)
    }

    fn open_dir_of_root(&self) -> Arc<ShareHandle> {
        Arc::new(self.root.at().open(Access::Read, false).unwrap())
    }
}

#[allow(clippy::needless_pass_by_value)]
fn err<T>(result: Result<T, Error>) -> Error {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(error) => error,
    }
}

fn read(opened: &ShareHandle) -> Vec<u8> {
    let guest = guest_bytes(&[0; 64]);
    let read = opened.read_at(0, &[&guest]).unwrap();
    host_bytes(&guest[..read])
}

/// Every name below `base` with what a mutation could change about it.
fn snapshot(base: &Path) -> BTreeMap<PathBuf, String> {
    let mut seen = BTreeMap::new();
    let mut directories = vec![base.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            let metadata = path.symlink_metadata().unwrap();
            let contents = if metadata.is_dir() {
                directories.push(path.clone());
                String::new()
            } else if metadata.is_symlink() {
                format!("{:?}", std::fs::read_link(&path).ok())
            } else {
                format!("{:?}", std::fs::read(&path).ok())
            };
            let state = format!(
                "{:?} {} {:?} {contents}",
                metadata.permissions(),
                metadata.len(),
                metadata.modified().unwrap(),
            );
            seen.insert(path, state);
        }
    }
    seen
}

const fn changes() -> MetadataChanges {
    MetadataChanges {
        mode: Some(0o600),
        accessed: Some(OLD_TIME),
        modified: Some(OLD_TIME),
    }
}

type Outcomes = Vec<(&'static str, Option<Error>)>;

/// Every operation that takes the location of a file, as the object it acts on.
fn file_operations(root: &Place, file: &Place) -> Outcomes {
    let none = MetadataChanges::default();
    vec![
        ("stat", file.at().stat().err()),
        ("statfs", file.at().statfs().err()),
        ("open", file.at().open(Access::Read, false).err()),
        ("truncate", file.at().open(Access::Write, true).err()),
        ("size", file.at().set_attributes(Some(0), &none).err()),
        (
            "mode and times",
            file.at().set_attributes(None, &changes()).err(),
        ),
        (
            "size, mode and times",
            file.at().set_attributes(Some(0), &changes()).err(),
        ),
        ("link", file.at().link(&root.at(), "linked").err()),
    ]
}

/// Every operation that takes the location of a directory, as the object or as a parent. A parent
/// that is reached would let each succeed, given a `child` file and an empty `sub` directory in it
/// and a `source` file in the root.
fn directory_operations(root: &Place, directory: &Place, source: &Place) -> Outcomes {
    let create = |name, truncate| {
        directory
            .at()
            .create(
                name,
                Access::ReadWrite,
                Disposition::Create,
                truncate,
                0o644,
            )
            .err()
    };
    vec![
        ("stat", directory.at().stat().err()),
        ("statfs", directory.at().statfs().err()),
        (
            "open_directory",
            directory.at().open(Access::Read, false).err(),
        ),
        (
            "set_attributes",
            directory.at().set_attributes(None, &changes()).err(),
        ),
        ("lookup", directory.at().lookup("child").err()),
        ("create", create("made", false)),
        ("create truncating", create("child", true)),
        ("mkdir", directory.at().mkdir("made", 0o755).err()),
        ("symlink", directory.at().symlink("made", "child").err()),
        ("link into", source.at().link(&directory.at(), "made").err()),
        (
            "unlink",
            directory
                .at()
                .remove("child", EntryType::NonDirectory)
                .err(),
        ),
        (
            "rmdir",
            directory.at().remove("sub", EntryType::Directory).err(),
        ),
        (
            "rename out",
            directory.at().rename("child", &root.at(), "made").err(),
        ),
        (
            "rename into",
            root.at().rename("source", &directory.at(), "made").err(),
        ),
    ]
}

#[track_caller]
fn assert_all(outcomes: Outcomes, expected: Error, case: &str) {
    for (operation, error) in outcomes {
        assert_eq!(error, Some(expected), "{case}: {operation}");
    }
}

/// A different object at a file's path, or none, is never acted on.
#[test]
fn a_replaced_moved_or_removed_file_is_stale_to_every_operation() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let base = &mounted.base;
    for case in ["another file", "a directory", "a link", "nothing", "moved"] {
        mounted.write("d/file", "original");
        mounted.write("d/other", "replacement");
        let file = mounted.location("d/file");
        let path = base.join("d/file");
        match case {
            "another file" => std::fs::rename(base.join("d/other"), &path).unwrap(),
            "a directory" => {
                std::fs::remove_file(&path).unwrap();
                std::fs::create_dir(&path).unwrap();
            }
            "a link" => {
                std::fs::remove_file(&path).unwrap();
                mounted.location("d").at().symlink("file", "other").unwrap();
            }
            "nothing" => std::fs::remove_file(&path).unwrap(),
            _ => std::fs::rename(&path, base.join("moved")).unwrap(),
        }
        let before = snapshot(base);
        assert_all(file_operations(&mounted.root, &file), Error(ESTALE), case);
        assert_eq!(snapshot(base), before, "{case}");
        std::fs::remove_dir_all(base.join("d")).unwrap();
    }
}

#[test]
fn nothing_acts_inside_a_replaced_directory() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let base = &mounted.base;
    let fill = |directory: &str| {
        mounted.write(&format!("{directory}/child"), "child");
        mounted.mkdir(&format!("{directory}/sub"));
    };
    mounted.write("source", "source");
    let source = mounted.location("source");
    for case in ["another directory", "a file", "a link", "nothing"] {
        fill("outer/d");
        fill("elsewhere");
        let directory = mounted.location("outer/d");
        let path = base.join("outer/d");
        std::fs::rename(&path, base.join("moved")).unwrap();
        match case {
            "another directory" => fill("outer/d"),
            "a file" => mounted.write("outer/d", "file"),
            "a link" => {
                mounted
                    .location("outer")
                    .at()
                    .symlink("d", "../elsewhere")
                    .unwrap();
            }
            _ => {}
        }
        let before = snapshot(base);
        assert_all(
            directory_operations(&mounted.root, &directory, &source),
            Error(ESTALE),
            case,
        );
        assert_eq!(snapshot(base), before, "{case}");
        for name in ["outer", "moved", "elsewhere"] {
            std::fs::remove_dir_all(base.join(name)).unwrap();
        }
    }
}

#[test]
fn a_replaced_link_is_stale() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let root = &mounted.root;
    root.at().symlink("link", "old").unwrap();
    let link = mounted.location("link");
    root.at().symlink("other", "new").unwrap();
    std::fs::rename(mounted.base.join("other"), mounted.base.join("link")).unwrap();

    assert_eq!(err(link.at().readlink()), Error(ESTALE));
    assert_eq!(err(link.at().stat()), Error(ESTALE));
    assert_eq!(
        err(link.at().set_attributes(
            None,
            &MetadataChanges {
                modified: Some(OLD_TIME),
                ..MetadataChanges::default()
            }
        )),
        Error(ESTALE)
    );
    assert_eq!(err(link.at().link(&root.at(), "linked")), Error(ESTALE));
    assert_eq!(mounted.location("link").at().readlink().unwrap(), "new");
}

/// Names are validated wherever a path or leaf is taken, and refused paths change nothing.
#[test]
fn hostile_paths_are_refused_by_every_operation() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    mounted.write("dir/child", "child");
    mounted.mkdir("dir/sub");
    mounted.write("source", "source");
    let source = mounted.location("source");
    let file = mounted.location("dir/child");
    let directory = mounted.location("dir");
    let before = snapshot(&mounted.base);

    let long_name = format!("dir/{}", "x".repeat(256));
    let long_path = format!("{}child", "dir/".repeat(MAX_SHARE_PATH_BYTES / 4 + 1));
    let invalid = [
        "dir//child",
        "dir/",
        "dir/.",
        "dir/..",
        "./dir/child",
        "../child",
        "dir/../dir/child",
        "/dir/child",
        "/source",
        "dir/chi\0ld",
        "dir\\child",
        "dir/a:b",
    ];
    let cases = invalid
        .into_iter()
        .map(|path| (path, Error(EINVAL)))
        .chain([
            (long_name.as_str(), Error(ENAMETOOLONG)),
            (long_path.as_str(), Error(ENAMETOOLONG)),
        ]);
    for (path, expected) in cases {
        let hostile = |object| Place {
            start: Arc::clone(&mounted.root.start),
            path: path.to_owned(),
            object,
        };
        assert_all(
            file_operations(&mounted.root, &hostile(file.object)),
            expected,
            path,
        );
        assert_all(
            directory_operations(&mounted.root, &hostile(directory.object), &source),
            expected,
            path,
        );
        let link = ObjectId {
            kind: Kind::SymbolicLink,
            ..file.object
        };
        assert_eq!(err(hostile(link).at().readlink()), expected, "{path}");
    }

    let directory = mounted.open_dir("dir");
    let parent = kept(Arc::clone(&directory));
    let root = &mounted.root;
    for name in ["", ".", "..", "sub/child", "/child", "a\\b", "a:b", "a\0b"] {
        let refused = [
            ("lookup", err(parent.at().lookup(name))),
            ("stat_at", err(directory.stat_at(name))),
            (
                "create",
                err(parent
                    .at()
                    .create(name, Access::Read, Disposition::Create, false, 0o644)),
            ),
            ("mkdir", err(parent.at().mkdir(name, 0o755))),
            ("symlink", err(parent.at().symlink(name, "target"))),
            ("link", err(source.at().link(&parent.at(), name))),
            (
                "rename old",
                err(parent.at().rename(name, &root.at(), "moved")),
            ),
            (
                "rename new",
                err(root.at().rename("source", &parent.at(), name)),
            ),
            (
                "unlink",
                err(parent.at().remove(name, EntryType::NonDirectory)),
            ),
            ("rmdir", err(parent.at().remove(name, EntryType::Directory))),
        ];
        for (operation, error) in refused {
            assert_eq!(error, Error(EINVAL), "{operation} {name:?}");
        }
    }
    assert_eq!(snapshot(&mounted.base), before);
}

#[test]
fn symlink_targets_are_validated() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let root = &mounted.root;
    let long_target = "a".repeat(terra_limits::MAX_LINK_TARGET_BYTES + 1);
    for (target, expected) in [
        (long_target.as_str(), Error(EINVAL)),
        ("/absolute", Error(EPERM)),
        ("\\absolute", Error(EPERM)),
        ("C:\\host", Error(EPERM)),
    ] {
        assert_eq!(
            err(root.at().symlink("link", target)),
            expected,
            "{target:?}"
        );
    }
    for target in ["relative", "../up", "nested/target"] {
        root.at().symlink("link", target).unwrap();
        assert_eq!(mounted.location("link").at().readlink().unwrap(), target);
        root.at().remove("link", EntryType::NonDirectory).unwrap();
    }
}

/// A tree of `depth` directories with names of 255 bytes, so that four of them fill one native
/// open exactly. Returns each directory as an open handle and by its path, the root first.
fn deep_tree(mounted: &Mounted, depth: usize) -> Vec<(Place, Place)> {
    let name = "d".repeat(255);
    let mut tree = vec![(mounted.root.clone(), mounted.root.clone())];
    for _ in 0..depth {
        let (parent, by_path) = tree.last().unwrap();
        let object = parent.at().mkdir(&name, 0o755).unwrap().object();
        let child = Place {
            path: name.clone(),
            object,
            ..parent.clone()
        };
        let opened = child.at().open(Access::Read, false).unwrap();
        let path = if by_path.path.is_empty() {
            name.clone()
        } else {
            format!("{}/{name}", by_path.path)
        };
        let by_path = Place {
            path,
            object,
            ..by_path.clone()
        };
        tree.push((kept(Arc::new(opened)), by_path));
    }
    tree
}

fn remove_deep_tree(mut tree: Vec<(Place, Place)>) {
    let name = "d".repeat(255);
    tree.pop();
    while let Some((parent, _)) = tree.pop() {
        parent.at().remove(&name, EntryType::Directory).unwrap();
    }
}

#[test]
fn paths_longer_than_one_native_open_reach_the_right_directory() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let tree = deep_tree(&mounted, 31);
    let name = "d".repeat(255);
    for pair in tree.windows(2) {
        let found = pair[0].1.at().lookup(&name).unwrap();
        assert_eq!(found.object(), pair[1].1.object, "{}", pair[0].1.path.len());
    }

    let deepest = &tree.last().unwrap().1;
    assert!(deepest.path.len() > MAX_SHARE_PATH_BYTES - 512);
    let parent = deepest.clone();
    let (stat, opened) = parent
        .at()
        .create("file", Access::Write, Disposition::Exclusive, false, 0o644)
        .unwrap();
    opened.write_at(0, &[&guest_bytes(b"deep")]).unwrap();
    let path = format!("{}/file", deepest.path);
    let object = stat.object();
    assert_eq!(
        Place {
            start: Arc::clone(&mounted.root.start),
            path,
            object
        }
        .at()
        .stat()
        .unwrap()
        .size,
        4
    );
    parent.at().rename("file", &parent.at(), "moved").unwrap();
    assert_eq!(
        parent
            .at()
            .remove("moved", EntryType::NonDirectory)
            .unwrap()
            .object(),
        object
    );
    assert_eq!(err(parent.at().lookup("moved")), Error(ENOENT));
    remove_deep_tree(tree);
}

#[test]
fn open_file_survives_unlink_and_recreation_of_its_name() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let root = &mounted.root;
    mounted.write("file", "hello");
    let opened = mounted.open("file", Access::ReadWrite);
    root.at().remove("file", EntryType::NonDirectory).unwrap();
    mounted.write("file", "new contents");
    let target = kept(Arc::clone(&opened));

    assert_eq!(target.at().stat().unwrap().size, 5);
    let stat = target.at().set_attributes(Some(2), &changes()).unwrap();
    assert_eq!((stat.size, stat.modified), (2, Some(OLD_TIME)));
    assert_eq!(read(&opened), b"he");
    let fresh = root.at().lookup("file").unwrap();
    assert_eq!(fresh.size, 12);
    assert_ne!(fresh.modified, Some(OLD_TIME));
    assert_ne!(target.at().statfs().unwrap().blocks, 0);
}

#[test]
fn an_open_directory_follows_a_host_move_and_fails_once_removed() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    mounted.write("old/child", "x");
    mounted.write("old/sub/file", "y");
    let opened = mounted.open_dir("old");
    let directory = kept(Arc::clone(&opened));
    let below = |path: &str| Place {
        start: Arc::clone(&opened),
        path: path.to_owned(),
        object: mounted.location(&format!("old/{path}")).object,
    };
    let (child, sub, file) = (below("child"), below("sub"), below("sub/file"));
    let by_path = mounted.location("old/child");
    std::fs::rename(mounted.base.join("old"), mounted.base.join("new")).unwrap();
    mounted.mkdir("old");
    let create = |name| {
        directory
            .at()
            .create(name, Access::Write, Disposition::Create, false, 0o644)
    };

    assert_eq!(err(by_path.at().stat()), Error(ESTALE));
    for (location, contents) in [(&child, b"x"), (&file, b"y")] {
        let file = location.at().open(Access::Read, false).unwrap();
        assert_eq!(read(&file), contents);
    }
    let listing = sub.at().open(Access::Read, false).unwrap().read_directory();
    assert_eq!(listing.unwrap().len(), 1);
    directory.at().open(Access::Read, false).unwrap();
    sub.at().remove("file", EntryType::NonDirectory).unwrap();
    assert_eq!(err(file.at().stat()), Error(ESTALE));
    directory.at().remove("sub", EntryType::Directory).unwrap();

    directory.at().lookup("child").unwrap();
    create("made").unwrap();
    assert!(mounted.base.join("new/made").exists());
    directory
        .at()
        .remove("child", EntryType::NonDirectory)
        .unwrap();
    directory
        .at()
        .remove("made", EntryType::NonDirectory)
        .unwrap();

    std::fs::remove_dir(mounted.base.join("new")).unwrap();
    assert_eq!(err(directory.at().lookup("child")), Error(ENOENT));
    assert_eq!(err(create("made")), Error(ENOENT));
    assert_eq!(err(directory.at().mkdir("made", 0o755)), Error(ENOENT));
    assert_eq!(
        err(directory.at().remove("child", EntryType::NonDirectory)),
        Error(ENOENT)
    );
    opened.sync().unwrap();
}

#[test]
fn transfers_need_the_rights_the_handle_was_opened_with() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    mounted.write("dir/file", "x");
    let readable = mounted.open("dir/file", Access::Read);
    let writable = mounted.open("dir/file", Access::Write);
    let directory = mounted.open_dir("dir");

    let byte = guest_bytes(b"y");
    writable.write_at(0, &[&byte]).unwrap();
    writable.sync().unwrap();
    assert_eq!(read(&readable), b"y");
    // The system refuses what the handle was not opened for.
    let refused = Error(if cfg!(windows) { EACCES } else { EBADF });
    assert_eq!(err(writable.read_at(0, &[&byte])), refused);
    assert_eq!(err(readable.write_at(0, &[&byte])), refused);
    assert_eq!(
        directory.stat_at("file").unwrap().object(),
        mounted.location("dir/file").object
    );
    assert_eq!(err(directory.stat_at("missing")), Error(ENOENT));
    directory.sync().unwrap();
}

#[test]
fn truncation_needs_write_access() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let root = &mounted.root;
    mounted.write("file", "data");
    let file = mounted.location("file");
    let reader = kept(mounted.open("file", Access::Read));
    assert!(
        reader
            .at()
            .set_attributes(Some(0), &MetadataChanges::default())
            .is_err()
    );
    assert_eq!(std::fs::read(mounted.base.join("file")).unwrap(), b"data");

    let (stat, _) = root
        .at()
        .create("file", Access::Write, Disposition::Create, true, 0)
        .unwrap();
    assert_eq!(stat.size, 0);
    mounted.write("file", "data");
    file.at().open(Access::Write, true).unwrap();
    assert_eq!(root.at().lookup("file").unwrap().size, 0);
}

#[test]
fn malformed_timestamps_leave_modes_and_file_contents_unchanged() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    mounted.write("file", "data");
    let named = mounted.location("file");
    let opened = kept(mounted.open("file", Access::ReadWrite));
    let before = snapshot(&mounted.base);
    let invalid = Time {
        nanoseconds: 1_000_000_000,
        ..OLD_TIME
    };
    for location in [&named, &opened] {
        for size in [None, Some(0)] {
            for (accessed, modified) in [(Some(invalid), None), (None, Some(invalid))] {
                let changes = MetadataChanges {
                    mode: Some(0o400),
                    accessed,
                    modified,
                };
                assert_eq!(
                    location.at().set_attributes(size, &changes),
                    Err(Error(EINVAL))
                );
            }
        }
    }
    assert_eq!(snapshot(&mounted.base), before);
}

#[test]
fn rename_unlink_and_rmdir_report_what_the_names_held() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let root = &mounted.root;
    mounted.write("file", "data");
    mounted.write("other", "other data");
    mounted.mkdir("dir/inside");
    let file = mounted.location("file");
    let other = root.at().lookup("other").unwrap();

    assert_eq!(
        root.at().rename("file", &root.at(), "moved").unwrap(),
        RenameOutcome {
            moved: file.object,
            replaced: None
        }
    );
    assert_eq!(
        root.at().rename("moved", &root.at(), "other").unwrap(),
        RenameOutcome {
            moved: file.object,
            replaced: Some(other)
        }
    );
    let linked = mounted
        .location("other")
        .at()
        .link(&root.at(), "hard")
        .unwrap();
    assert_eq!((linked.object(), linked.link_count), (file.object, 2));
    let onto_itself = root.at().rename("hard", &root.at(), "other").unwrap();
    assert_eq!(onto_itself.moved, file.object);
    assert_eq!(
        onto_itself.replaced.map(|stat| stat.object()),
        Some(file.object)
    );

    let removed = root.at().remove("hard", EntryType::NonDirectory).unwrap();
    assert_eq!((removed.object(), removed.link_count), (file.object, 2));
    assert_eq!(
        root.at()
            .remove("other", EntryType::NonDirectory)
            .unwrap()
            .link_count,
        1
    );
    assert_eq!(
        err(root.at().remove("other", EntryType::NonDirectory)),
        Error(ENOENT)
    );
    assert_eq!(
        err(root.at().rename("other", &root.at(), "x")),
        Error(ENOENT)
    );
    assert_eq!(
        err(root.at().remove("dir", EntryType::Directory)),
        Error(ENOTEMPTY)
    );
    let inside = mounted.location("dir/inside");
    assert_eq!(
        mounted
            .location("dir")
            .at()
            .remove("inside", EntryType::Directory)
            .unwrap()
            .object(),
        inside.object
    );
    assert_eq!(
        err(mounted.location("dir").at().link(&root.at(), "dirlink")),
        Error(EPERM)
    );
}

/// A rename over another link of the same file changes nothing. Where names ignore case, one that
/// only changes the case of a linked name finds that file too, but must still happen.
#[test]
fn a_linked_file_can_change_the_case_of_its_name() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let root = &mounted.root;
    mounted.write("name", "data");
    let file = mounted.location("name");
    file.at().link(&root.at(), "other").unwrap();
    let outcome = root.at().rename("name", &root.at(), "NAME").unwrap();
    assert_eq!(outcome.moved, file.object);
    let listing = mounted.open_dir_of_root().read_directory().unwrap();
    let mut names: Vec<_> = listing.into_iter().map(|entry| entry.name).collect();
    names.sort();
    assert_eq!(names, ["NAME", "other"]);
}

#[test]
fn every_stat_of_a_link_reports_its_target_length() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let root = &mounted.root;
    let target = "a/longer/target";
    let created = root.at().symlink("link", target).unwrap();
    let link = mounted.location("link");
    let linked = link.at().link(&root.at(), "same").unwrap();
    let looked_up = root.at().lookup("link").unwrap();
    let stat = link.at().stat().unwrap();
    for stat in [created, linked, looked_up, stat] {
        assert_eq!(stat.kind, Kind::SymbolicLink);
        assert_eq!(stat.size, target.len() as u64);
    }
}

#[test]
fn creating_over_a_directory_or_a_link_reports_its_own_error() {
    let mounted = Mounted::new(AccessMode::ReadWrite);
    let root = &mounted.root;
    mounted.mkdir("dir");
    root.at().symlink("link", "dir").unwrap();
    for (disposition, directory_error, link_error) in [
        (Disposition::Open, Error(EISDIR), Error(ELOOP)),
        (Disposition::Create, Error(EISDIR), Error(ELOOP)),
        (Disposition::Exclusive, Error(EEXIST), Error(EEXIST)),
    ] {
        let create = |name| {
            err(root
                .at()
                .create(name, Access::Read, disposition, false, 0o644))
        };
        assert_eq!(create("dir"), directory_error, "{disposition:?}");
        assert_eq!(create("link"), link_error, "{disposition:?}");
    }
    assert_eq!(err(root.at().mkdir("dir", 0o755)), Error(EEXIST));
}

#[cfg(unix)]
mod unix {
    use std::fs::{Permissions, set_permissions};
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};

    use super::*;

    /// A host may mount another filesystem inside a share, as Linux does for `/proc` in `/`.
    #[cfg(target_os = "linux")]
    #[test]
    fn statfs_of_a_mount_point_describes_what_is_mounted_there() {
        let root = kept(root_handle(Path::new("/"), AccessMode::ReadOnly));
        let proc = Place {
            path: "proc".to_owned(),
            object: root.at().lookup("proc").unwrap().object(),
            ..root.clone()
        };
        assert_ne!(root.at().statfs().unwrap().blocks, 0);
        assert_eq!(proc.at().statfs().unwrap().blocks, 0);
    }

    /// A host link is refused at the start of a path, in its middle and at its end, even where it
    /// leads to the expected object.
    #[test]
    fn host_links_never_lead_outside_or_to_another_object() {
        let mounted = Mounted::new(AccessMode::ReadWrite);
        let base = &mounted.base;
        let outside = tempfile::tempdir().unwrap();
        let outside = outside.path().canonicalize().unwrap();
        std::fs::write(outside.join("child"), "outside").unwrap();
        std::fs::create_dir(outside.join("sub")).unwrap();
        std::fs::create_dir(outside.join("nested")).unwrap();
        std::fs::write(outside.join("nested/deep"), "outside").unwrap();
        mounted.write("inside/child", "inside");
        mounted.write("inside/nested/deep", "inside");
        mounted.mkdir("inside/sub");
        mounted.write("other/child", "other");
        mounted.write("source", "source");
        symlink(&outside, base.join("absolute")).unwrap();
        let up = format!("../{}", outside.file_name().unwrap().display());
        symlink(up, base.join("up")).unwrap();
        symlink("inside", base.join("within")).unwrap();
        symlink("inside/child", base.join("last")).unwrap();
        let source = mounted.location("source");
        let before = (snapshot(base), snapshot(&outside));

        let object_of = |path: &Path| {
            let parent = kept(root_handle(path.parent().unwrap(), AccessMode::ReadOnly));
            let name = path.file_name().unwrap().to_str().unwrap();
            parent.at().lookup(name).unwrap().object()
        };
        for link in ["absolute", "up"] {
            for path in ["child", "nested/deep"] {
                let file = Place {
                    start: Arc::clone(&mounted.root.start),
                    path: format!("{link}/{path}"),
                    object: object_of(&outside.join(path)),
                };
                assert_all(file_operations(&mounted.root, &file), Error(ESTALE), link);
            }
            let directory = Place {
                start: Arc::clone(&mounted.root.start),
                path: link.to_owned(),
                object: object_of(&outside),
            };
            assert_all(
                directory_operations(&mounted.root, &directory, &source),
                Error(ESTALE),
                link,
            );
        }
        for (path, leads_to) in [
            ("within/child", "other/child"),
            ("within/child", "inside/child"),
            ("within/nested/deep", "inside/nested/deep"),
        ] {
            let through_link = Place {
                start: Arc::clone(&mounted.root.start),
                path: path.to_owned(),
                object: object_of(&base.join(leads_to)),
            };
            assert_all(
                file_operations(&mounted.root, &through_link),
                Error(ESTALE),
                path,
            );
        }
        let last = Place {
            start: Arc::clone(&mounted.root.start),
            path: "last".to_owned(),
            object: object_of(&base.join("inside/child")),
        };
        assert_all(file_operations(&mounted.root, &last), Error(ESTALE), "last");
        assert_eq!((snapshot(base), snapshot(&outside)), before);
    }

    /// A write open of a FIFO nobody reads fails in the kernel before its kind can be checked.
    #[test]
    fn a_file_replaced_by_a_fifo_is_stale_to_every_operation() {
        let mounted = Mounted::new(AccessMode::ReadWrite);
        mounted.write("file", "data");
        let file = mounted.location("file");
        let path = mounted.base.join("file");
        std::fs::remove_file(&path).unwrap();
        let status = std::process::Command::new("mkfifo").arg(path).status();
        assert!(status.unwrap().success());
        assert_all(
            file_operations(&mounted.root, &file),
            Error(ESTALE),
            "a fifo",
        );
    }

    #[test]
    fn metadata_operations_on_a_link_cannot_change_its_target() {
        let mounted = Mounted::new(AccessMode::ReadWrite);
        let outside = tempfile::NamedTempFile::new().unwrap();
        symlink(outside.path(), mounted.base.join("link")).unwrap();
        let before = outside.as_file().metadata().unwrap();
        let link = mounted.location("link");
        let target = link.clone();
        let times = MetadataChanges {
            mode: None,
            ..changes()
        };

        let stat = target.at().set_attributes(None, &times).unwrap();
        assert_eq!(stat.modified, Some(OLD_TIME));
        assert_eq!(
            err(target.at().set_attributes(None, &changes())),
            Error(EACCES)
        );
        assert_eq!(
            err(target.at().set_attributes(Some(0), &times)),
            Error(ELOOP)
        );
        assert_eq!(err(link.at().open(Access::Write, true)), Error(ELOOP));
        assert_eq!(err(link.at().readlink()), Error(EPERM));
        let after = outside.as_file().metadata().unwrap();
        assert_eq!(
            (after.modified().unwrap(), after.permissions()),
            (before.modified().unwrap(), before.permissions())
        );
    }

    fn set_mode(path: &Path, mode: u32) {
        set_permissions(path, Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn metadata_and_names_need_no_read_permission() {
        let mounted = Mounted::new(AccessMode::ReadWrite);
        let root = &mounted.root;
        mounted.write("file", "data");
        mounted.write("search/child", "data");
        set_mode(&mounted.base.join("file"), 0o000);
        set_mode(&mounted.base.join("search"), 0o311);

        assert_eq!(root.at().lookup("file").unwrap().size, 4);
        let file = mounted.location("file");
        file.at().stat().unwrap();
        let restore = MetadataChanges {
            mode: Some(0o600),
            ..MetadataChanges::default()
        };
        file.at().set_attributes(None, &restore).unwrap();

        let parent = mounted.location("search");
        mounted.location("search/child").at().stat().unwrap();
        parent
            .at()
            .create("made", Access::Write, Disposition::Create, false, 0o644)
            .unwrap();
        parent.at().remove("made", EntryType::NonDirectory).unwrap();
        set_mode(&mounted.base.join("search"), 0o755);
    }

    /// Linux sends both when it truncates a file whose mode changes with it. Either mode may be
    /// the one that allows the write, and a refusal changes neither.
    #[test]
    fn a_new_size_needs_a_writable_old_or_new_mode() {
        let mounted = Mounted::new(AccessMode::ReadWrite);
        mounted.write("file", "data");
        let path = mounted.base.join("file");
        let file = mounted.location("file");
        let resize = |old, new, size| {
            set_mode(&path, old);
            let changes = MetadataChanges {
                mode: Some(new),
                ..MetadataChanges::default()
            };
            let result = file.at().set_attributes(Some(size), &changes);
            let metadata = path.metadata().unwrap();
            (result.err(), metadata.mode() & 0o777, metadata.len())
        };
        assert_eq!(resize(0o444, 0o644, 3), (None, 0o644, 3));
        assert_eq!(resize(0o644, 0o444, 2), (None, 0o444, 2));
        if !rustix::process::geteuid().is_root() {
            let refused = (Some(Error(EACCES)), 0o444, 2);
            assert_eq!(resize(0o444, 0o400, 1), refused);
        }
    }

    #[test]
    fn restoring_permissions_makes_a_directory_usable_again() {
        let mounted = Mounted::new(AccessMode::ReadWrite);
        mounted.write("d/child", "data");
        set_mode(&mounted.base.join("d"), 0o000);
        let directory = mounted.location("d");
        let restore = MetadataChanges {
            mode: Some(0o700),
            ..MetadataChanges::default()
        };
        let stat = directory.at().set_attributes(None, &restore).unwrap();
        assert_eq!(stat.mode.map(|mode| mode & 0o777), Some(0o700));
        directory.at().lookup("child").unwrap();

        // A refused size leaves the mode alone.
        let open = kept(mounted.open_dir("d"));
        let refused = MetadataChanges {
            mode: Some(0o500),
            ..MetadataChanges::default()
        };
        for location in [&directory, &open] {
            let error = err(location.at().set_attributes(Some(0), &refused));
            assert_eq!(error, Error(EISDIR));
            assert_eq!(location.at().stat().unwrap().mode, stat.mode);
        }
    }

    /// A host name holding `\` or `:` is listed, so the guest sees it, but every lookup of it is
    /// refused, as on a Windows host.
    #[test]
    fn host_names_holding_a_colon_or_backslash_are_listed_but_refused() {
        let mounted = Mounted::new(AccessMode::ReadWrite);
        let opened = mounted.open_dir_of_root();
        for name in ["10:00.log", "a\\b"] {
            mounted.write(name, "x");
            assert_eq!(err(mounted.root.at().lookup(name)), Error(EINVAL), "{name}");
            assert_eq!(err(opened.stat_at(name)), Error(EINVAL), "{name}");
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
}

#[cfg(target_os = "linux")]
mod linux {
    use std::time::Duration;

    use super::*;
    use crate::filesystem::share::FileId;

    /// Longer than one tick of the coarsest kernel clock, so two files get two birth times.
    const PAST_ONE_TICK: Duration = Duration::from_millis(15);

    /// A file recreated under the inode number of a removed one is another object. Whether the
    /// file system reuses numbers is its own choice, so the birth time check is also driven
    /// directly.
    #[test]
    fn a_file_reusing_an_inode_number_is_another_object() {
        let mounted = Mounted::new(AccessMode::ReadWrite);
        mounted.write("file", "data");
        if mounted.location("file").object.file.high == 0 {
            eprintln!("files have no birth time here");
            return;
        }
        let path = mounted.base.join("file");
        let mut reused = 0;
        for _ in 0..40 {
            mounted.write("file", "old");
            let old = mounted.location("file");
            std::fs::remove_file(&path).unwrap();
            std::thread::sleep(PAST_ONE_TICK);
            mounted.write("file", "replacement");
            let new = mounted.location("file");
            assert_ne!(old.object, new.object);
            if old.object.file.low == new.object.file.low {
                reused += 1;
                let before = snapshot(&mounted.base);
                assert_all(
                    file_operations(&mounted.root, &old),
                    Error(ESTALE),
                    "reused inode",
                );
                assert_eq!(snapshot(&mounted.base), before);
            }
            std::fs::remove_file(&path).unwrap();
        }
        eprintln!("inode number reused in {reused} of 40 rounds");

        mounted.write("file", "data");
        let file = mounted.location("file");
        let earlier = Place {
            object: ObjectId {
                file: FileId {
                    high: file.object.file.high - 1,
                    ..file.object.file
                },
                ..file.object
            },
            ..file
        };
        assert_all(
            file_operations(&mounted.root, &earlier),
            Error(ESTALE),
            "other birth time",
        );
    }

    /// The same for a directory, whose replacement would otherwise take every change meant for the
    /// old one. A file system may hand the number to any later directory, so the test makes some
    /// until one gets it.
    #[test]
    fn a_directory_reusing_an_inode_number_is_another_object() {
        let mounted = Mounted::new(AccessMode::ReadWrite);
        mounted.write("source", "source");
        let source = mounted.location("source");
        mounted.mkdir("d");
        let old = mounted.location("d");
        if old.object.file.high == 0 {
            eprintln!("directories have no birth time here");
            return;
        }
        std::fs::remove_dir(mounted.base.join("d")).unwrap();
        std::thread::sleep(PAST_ONE_TICK);
        let reusing = (0..256).map(|index| format!("new-{index}")).find(|name| {
            mounted.mkdir(name);
            mounted.location(name).object.file.low == old.object.file.low
        });
        let Some(reusing) = reusing else {
            eprintln!("inode number not reused");
            return;
        };
        std::fs::rename(mounted.base.join(reusing), mounted.base.join("d")).unwrap();
        mounted.mkdir("d/sub");
        mounted.write("d/child", "replacement");
        let before = snapshot(&mounted.base);
        assert_all(
            directory_operations(&mounted.root, &old, &source),
            Error(ESTALE),
            "reused inode",
        );
        assert_eq!(snapshot(&mounted.base), before);
        eprintln!("inode number reused");
    }
}

#[cfg(windows)]
mod windows {
    use super::*;

    #[test]
    fn dos_device_names_are_refused() {
        let mounted = Mounted::new(AccessMode::ReadWrite);
        let root = &mounted.root;
        for name in [
            "CON", "con", "PRN", "AUX", "NUL", "COM1", "LPT1", "CON.txt", "nul ",
        ] {
            assert_eq!(err(root.at().lookup(name)), Error(EINVAL), "{name}");
            assert_eq!(err(root.at().mkdir(name, 0o755)), Error(EINVAL), "{name}");
            assert_eq!(err(root.at().symlink(name, "t")), Error(EINVAL), "{name}");
        }
        for name in ["console", "COM0", "LPT10"] {
            assert_eq!(err(root.at().lookup(name)), Error(ENOENT), "{name}");
        }
    }
}
