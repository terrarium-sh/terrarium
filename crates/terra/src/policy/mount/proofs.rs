use super::mount_reaches_env_file;
use std::path::Path;

/// A writable mount reaches an env file by each of the three comparisons the refusal makes: the
/// file as written under the mount as written, the file as written under the granted mount, and
/// the granted file under the granted mount. Comparisons follow path components rather than raw
/// text prefixes, so `/m` reaches `/m` and `/m/a` (and `/` reaches `/m`) but `/m` does not reach
/// `/ma`.
#[kani::proof]
#[kani::unwind(6)]
fn a_writable_mount_reaches_the_env_files_under_it() {
    let root = Path::new("/");
    let (mount, other_mount) = (Path::new("/m"), Path::new("/q"));
    let (under, sibling, other_file) = (Path::new("/m/a"), Path::new("/ma"), Path::new("/p"));
    let relation: u8 = kani::any();
    kani::assume(relation < 10);
    let is_reached = match relation {
        0 => mount_reaches_env_file(mount, other_mount, under, other_file),
        1 => mount_reaches_env_file(other_mount, mount, under, other_file),
        2 => mount_reaches_env_file(other_mount, mount, other_file, under),
        3 => mount_reaches_env_file(mount, other_mount, mount, other_file),
        4 => mount_reaches_env_file(other_mount, mount, mount, other_file),
        5 => mount_reaches_env_file(other_mount, mount, other_file, mount),
        6 => mount_reaches_env_file(root, other_mount, mount, other_file),
        7 => mount_reaches_env_file(mount, mount, sibling, sibling),
        8 => mount_reaches_env_file(under, under, mount, mount),
        _ => mount_reaches_env_file(mount, mount, other_file, other_file),
    };
    assert!(is_reached == (relation < 7));
    kani::cover!(relation == 0 && is_reached);
    kani::cover!(relation == 1 && is_reached);
    kani::cover!(relation == 2 && is_reached);
    kani::cover!(relation == 3 && is_reached);
    kani::cover!(relation == 4 && is_reached);
    kani::cover!(relation == 5 && is_reached);
    kani::cover!(relation == 6 && is_reached);
    kani::cover!(relation == 7 && !is_reached);
    kani::cover!(relation == 8 && !is_reached);
    kani::cover!(relation == 9 && !is_reached);
}
