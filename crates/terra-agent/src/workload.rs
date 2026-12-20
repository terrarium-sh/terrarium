//! The guest user a workload runs as, and handing processes and files to it.

use rustix::fs::{Mode, OFlags};
use rustix::process::{Gid, Uid};
use std::os::fd::AsFd;
use std::path::Path;
use terra_protocol::{Plan, WORKLOAD_ID};

const WORKLOAD_UID: Uid = Uid::from_raw_unchecked(WORKLOAD_ID);
const WORKLOAD_GID: Gid = Gid::from_raw_unchecked(WORKLOAD_ID);

/// The account a workload process runs as; the agent itself runs as root.
#[derive(Clone, Copy)]
pub(crate) enum GuestUser {
    Root,
    Workload,
}

impl GuestUser {
    pub(crate) const fn from_plan(plan: &Plan) -> Self {
        if plan.as_root {
            Self::Root
        } else {
            Self::Workload
        }
    }
}

/// Gives `created`, which the agent made as root, to `user`. Handing it to root changes nothing,
/// and a share refuses a chown to root.
pub(crate) fn hand_over(created: impl std::os::fd::AsFd, user: GuestUser) -> std::io::Result<()> {
    match user {
        GuestUser::Root => Ok(()),
        GuestUser::Workload => Ok(rustix::fs::fchown(
            created,
            Some(WORKLOAD_UID),
            Some(WORKLOAD_GID),
        )?),
    }
}

#[allow(unsafe_code)]
pub(crate) fn run_as(command: &mut std::process::Command, user: GuestUser) {
    use std::os::unix::process::CommandExt as _;

    match user {
        GuestUser::Root => {}
        // SAFETY: a post-fork/pre-exec hook that only calls async-signal-safe
        // id-setting syscalls.
        GuestUser::Workload => unsafe {
            command.pre_exec(drop_privileges);
        },
    }
}

fn drop_privileges() -> std::io::Result<()> {
    rustix::thread::set_thread_groups(&[])?;
    rustix::thread::set_thread_gid(WORKLOAD_GID)?;
    rustix::thread::set_thread_uid(WORKLOAD_UID)?;
    Ok(())
}

/// Gives the calling thread the workload user's file access: the kernel checks each file operation
/// as that user and gives it what the thread creates. The thread keeps its root uids, so the
/// workload user cannot signal, prlimit or renice it as a thread of its own, and drops its
/// capabilities so checks such as `CAP_SYS_PTRACE` cannot bypass file permissions.
#[allow(unsafe_code)]
pub(crate) fn take_workload_file_access() -> std::io::Result<()> {
    rustix::thread::set_thread_groups(&[])?;
    // SAFETY: setfsgid and setfsuid take plain ids and change only the calling thread's file
    // credentials; an id of -1 changes nothing and returns the current one.
    let (gid, uid) = unsafe {
        libc::setfsgid(WORKLOAD_ID);
        libc::setfsuid(WORKLOAD_ID);
        (libc::setfsgid(u32::MAX), libc::setfsuid(u32::MAX))
    };
    if u32::try_from(gid) != Ok(WORKLOAD_ID) || u32::try_from(uid) != Ok(WORKLOAD_ID) {
        return Err(std::io::Error::other(
            "the agent could not take the workload user's file access",
        ));
    }
    rustix::thread::set_capabilities(
        None,
        rustix::thread::CapabilitySets {
            effective: rustix::thread::CapabilitySet::empty(),
            permitted: rustix::thread::CapabilitySet::empty(),
            inheritable: rustix::thread::CapabilitySet::empty(),
        },
    )?;
    Ok(())
}

pub(crate) fn ensure_directory(path: &Path, owner: GuestUser) -> std::io::Result<()> {
    let mut missing = Vec::new();
    let mut parent = 'ancestors: {
        for ancestor in path.ancestors() {
            match open_directory(rustix::fs::CWD, ancestor, OFlags::empty()) {
                Ok(handle) => break 'ancestors handle,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    missing.push(
                        ancestor
                            .file_name()
                            .ok_or_else(|| std::io::Error::other("missing parent has no name"))?,
                    );
                }
                Err(error) => return Err(error),
            }
        }
        return Err(std::io::Error::other("no existing parent directory"));
    };
    for name in missing.into_iter().rev() {
        rustix::fs::mkdirat(&parent, name, Mode::from_raw_mode(0o755))
            .or_else(|error| (error == rustix::io::Errno::EXIST).ok_or(error))?;
        parent = open_directory(&parent, name, OFlags::NOFOLLOW)?;
        hand_over(&parent, owner)?;
    }
    Ok(())
}

fn open_directory(
    base: impl AsFd,
    path: impl rustix::path::Arg,
    symlink_flags: OFlags,
) -> std::io::Result<std::fs::File> {
    Ok(rustix::fs::openat(
        base,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | symlink_flags | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into())
}
