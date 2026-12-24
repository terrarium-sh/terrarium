//! Guest mounts: the mount call itself, and the shares and volumes a plan names.

use crate::workload::GuestUser;
use anyhow::{Context, Result};
use rustix::mount::MountFlags;
use std::ffi::CStr;
use std::path::Path;

/// Mounts that hold guest data carry no setuid binaries or device nodes.
pub(crate) const DATA_MOUNT_FLAGS: MountFlags = MountFlags::NOSUID.union(MountFlags::NODEV);

pub(crate) fn mount(source: &str, target: &str, fstype: &str, flags: MountFlags) -> Result<()> {
    let data = if fstype == "ext4" && !flags.contains(MountFlags::RDONLY) {
        c"discard"
    } else {
        c""
    };
    mount_with_data(source, target, fstype, flags, data)
}

pub(crate) fn mount_with_data(
    source: &str,
    target: &str,
    fstype: &str,
    flags: MountFlags,
    data: &CStr,
) -> Result<()> {
    rustix::mount::mount(source, target, fstype, flags, data)
        .map_err(std::io::Error::from)
        .with_context(|| format!("mounting {target}"))
}

pub(crate) fn mount_shares_and_volumes(plan: &terra_protocol::Plan) -> Result<()> {
    for share in &plan.shares {
        mount_share(share)?;
    }
    mount_volumes(plan)
}

pub(crate) fn unmount_shares(plan: &terra_protocol::Plan) -> Result<()> {
    let mut cleanup = Ok(());
    for share in plan.shares.iter().rev() {
        let guest_path = share.guest.as_str();
        loop {
            match rustix::mount::unmount(guest_path, rustix::mount::UnmountFlags::DETACH) {
                Ok(()) => {}
                Err(rustix::io::Errno::NOENT | rustix::io::Errno::INVAL) => break,
                Err(error) => {
                    let error =
                        Err(error).with_context(|| format!("unmounting setup share {guest_path}"));
                    cleanup = cleanup.and(error);
                    break;
                }
            }
        }
    }
    cleanup
}

/// Mounts all volumes at once: each mount mostly waits for its own disk. Mount points that may
/// nest mount in plan order instead, so that the same volume stays on top at every boot.
fn mount_volumes(plan: &terra_protocol::Plan) -> Result<()> {
    let owner = GuestUser::from_plan(plan);
    for volume in &plan.volumes {
        // `mount_volume` reports a failure; only an existing path shows its symlinks.
        let _ = prepare_mount_point(&volume.guest);
    }
    if mount_points_may_nest(plan.volumes.iter().map(|volume| volume.guest.as_str())) {
        return plan
            .volumes
            .iter()
            .try_for_each(|volume| mount_volume(volume, owner));
    }
    std::thread::scope(|scope| {
        let mounts: Vec<_> = plan
            .volumes
            .iter()
            .map(|volume| scope.spawn(move || mount_volume(volume, owner)))
            .collect();
        mounts
            .into_iter()
            .map(|mount| {
                mount
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .fold(Ok(()), Result::and)
    })
}

/// Whether any mount point is, or lies inside, another once symlinks are followed. One that does
/// not resolve may lead into a volume that is still to be mounted.
fn mount_points_may_nest<'a>(mount_points: impl Iterator<Item = &'a str>) -> bool {
    let Ok(mut resolved) = mount_points
        .map(std::fs::canonicalize)
        .collect::<std::io::Result<Vec<_>>>()
    else {
        return true;
    };
    // Component-wise order puts a path right before the paths inside it.
    resolved.sort();
    resolved
        .windows(2)
        .any(|pair| pair[1].starts_with(&pair[0]))
}

fn mount_volume(volume: &terra_protocol::VolumeMount, owner: GuestUser) -> Result<()> {
    prepare_mount_point(&volume.guest)?;
    mount(&volume.dev, &volume.guest, "ext4", DATA_MOUNT_FLAGS)?;
    if let Err(error) =
        std::fs::File::open(&volume.guest).and_then(|root| crate::workload::hand_over(root, owner))
    {
        eprintln!(
            "terra-agent: warning: could not chown {}: {error}",
            volume.guest
        );
    }
    Ok(())
}

fn mount_share(share: &terra_protocol::Share) -> Result<()> {
    prepare_mount_point(&share.guest)?;
    let flags = if share.readonly {
        MountFlags::RDONLY
    } else {
        MountFlags::empty()
    };
    mount(
        &share.tag,
        &share.guest,
        "virtiofs",
        flags | DATA_MOUNT_FLAGS,
    )
}

pub(crate) fn prepare_mount_points(plan: &terra_protocol::Plan) -> Result<()> {
    plan.mount_points
        .iter()
        .chain(plan.volumes.iter().map(|volume| &volume.guest))
        .map(|path| prepare_mount_point(path))
        .fold(Ok(()), Result::and)
}

fn prepare_mount_point(path: &str) -> Result<()> {
    crate::workload::ensure_directory(Path::new(path), GuestUser::Root)
        .with_context(|| format!("creating mount point {path}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn mount_point_preparation_continues_after_an_error() {
        let directory = crate::create_scratch_path("mounts", "prepare-all");
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir(&directory).unwrap();
        let file = directory.join("file");
        fs::write(&file, []).unwrap();
        let valid = directory.join("valid");

        let mut plan = terra_protocol::Plan::bare_run(None);
        plan.mount_points = [&file, &valid]
            .map(|path| path.to_str().unwrap().to_owned())
            .into();
        let result = prepare_mount_points(&plan);
        assert!(valid.is_dir());
        assert_eq!(
            result.unwrap_err().to_string(),
            format!("creating mount point {}", file.display())
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn mount_points_nest_through_a_symlink() {
        let directory = crate::create_scratch_path("mounts", "nesting");
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(directory.join("data/sub")).unwrap();
        fs::create_dir(directory.join("data-2")).unwrap();
        for (link, target) in [("link", "data"), ("dangling", "data/later")] {
            std::os::unix::fs::symlink(directory.join(target), directory.join(link)).unwrap();
        }
        let nests = |names: &[&str]| {
            let paths: Vec<_> = names
                .iter()
                .map(|name| directory.join(name).to_str().unwrap().to_owned())
                .collect();
            mount_points_may_nest(paths.iter().map(String::as_str))
        };

        assert!(nests(&["link/sub", "data-2", "data"]));
        assert!(nests(&["data", "link"]));
        assert!(!nests(&["data/sub", "data-2"]));
        assert!(nests(&["data-2", "dangling"]));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_symlinked_mount_point_is_supported() {
        let real = crate::create_scratch_path("mounts", "mp-real");
        let link = crate::create_scratch_path("mounts", "mp-link");
        let fresh = crate::create_scratch_path("mounts", "mp-fresh");
        let _ = fs::remove_dir_all(&real);
        let _ = fs::remove_file(&link);
        let _ = fs::remove_dir_all(&fresh);
        fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        prepare_mount_point(&link.to_string_lossy()).unwrap();
        prepare_mount_point(&link.join("src").to_string_lossy()).unwrap();
        assert!(real.join("src").is_dir());
        assert!(prepare_mount_point(&real.to_string_lossy()).is_ok());
        assert!(prepare_mount_point(&fresh.join("a/b").to_string_lossy()).is_ok());
        assert!(fresh.join("a/b").is_dir());

        let _ = fs::remove_file(&link);
        let _ = fs::remove_dir_all(&real);
        let _ = fs::remove_dir_all(&fresh);
    }
}
