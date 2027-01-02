//! The trusted launcher's part in guest symlinks. An `AppContainer` may neither set nor read reparse
//! points, so a sandboxed VM opens the link itself and the launcher works on the VM's handle.

use super::super::FileError;
use super::super::windows_rules::{SymlinkRequest, read_text, write_text};
use super::{link_target, map_io, set_link_target};
use crate::local_socket::LocalStream;
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, FromRawSocket as _, OwnedHandle};
use std::sync::{Mutex, OnceLock, PoisonError};

pub const SYMLINK_BROKER_ENV: &str = "TERRA_WINDOWS_SANDBOX_SYMLINKS";

/// Answers the requests of the process `vm` on `channel` until it closes the channel or misbehaves.
pub fn serve(mut channel: LocalStream, vm: OwnedHandle) -> io::Result<()> {
    std::thread::Builder::new()
        .name("sandbox-launcher-symlinks".into())
        .spawn(move || {
            while let Ok(request) = SymlinkRequest::read(&mut channel) {
                let (errno, target) = match answer(&vm, &request) {
                    Ok(target) => (0, target),
                    Err(FileError(errno)) => (errno, String::new()),
                };
                let mut reply = errno.to_le_bytes().to_vec();
                if write_text(&mut reply, &target).is_err() || channel.write_all(&reply).is_err() {
                    return;
                }
            }
        })
        .map(drop)
}

fn answer(vm: &OwnedHandle, request: &SymlinkRequest) -> Result<String, FileError> {
    let link = duplicate_link(vm, request).map_err(map_io)?;
    match &request.target {
        Some(target) => set_link_target(&link, target).map(|()| String::new()),
        None => link_target(&link),
    }
}

#[allow(unsafe_code)]
fn duplicate_link(vm: &OwnedHandle, request: &SymlinkRequest) -> io::Result<File> {
    use windows_sys::Win32::Foundation::DuplicateHandle;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let link = usize::try_from(request.link).map_err(io::Error::other)?;
    let mut duplicate = std::ptr::null_mut();
    // SAFETY: both process handles are live, duplicate is writable, and the system checks that the
    // VM has the handle.
    let is_duplicated = unsafe {
        DuplicateHandle(
            vm.as_raw_handle(),
            link as _,
            GetCurrentProcess(),
            &raw mut duplicate,
            request.link_access(),
            0,
            0,
        )
    } != 0;
    if !is_duplicated {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful DuplicateHandle returns one owned handle.
    Ok(File::from(unsafe {
        OwnedHandle::from_raw_handle(duplicate)
    }))
}

/// The VM's channel to the launcher; each request waits for its reply under the lock.
pub struct SymlinkBroker(Mutex<LocalStream>);

impl SymlinkBroker {
    /// The channel the Windows sandbox passed this process, or `None` outside the sandbox.
    #[allow(unsafe_code)]
    pub fn inherited() -> Option<&'static Self> {
        static BROKER: OnceLock<Option<SymlinkBroker>> = OnceLock::new();
        BROKER
            .get_or_init(|| {
                let socket = crate::process::claim_socket(SYMLINK_BROKER_ENV).ok()?;
                // SAFETY: the trusted launcher passed this inherited socket to this process alone.
                Some(Self(Mutex::new(unsafe {
                    LocalStream::from_raw_socket(socket)
                })))
            })
            .as_ref()
    }

    /// Makes the new file `link` a symlink to `target`, or returns what the link holds without one.
    pub(super) fn ask(&self, link: &File, target: Option<&str>) -> Result<String, FileError> {
        let request = SymlinkRequest {
            link: link.as_raw_handle() as u64,
            target: target.map(str::to_owned),
        };
        match self.exchange(&request).map_err(map_io)? {
            (0, target) => Ok(target),
            (errno, _) => Err(FileError(errno)),
        }
    }

    fn exchange(&self, request: &SymlinkRequest) -> io::Result<(i32, String)> {
        let request = request.encode()?;
        let mut channel = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        channel.write_all(&request)?;
        let mut errno = [0; 4];
        channel.read_exact(&mut errno)?;
        Ok((i32::from_le_bytes(errno), read_text(&mut *channel)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filesystem::share::windows::{
        NtOpen, RelativeName, open_child, open_share_root, stat_at,
    };
    use crate::filesystem::share::{Kind, native};
    use terra_limits::errno::{EACCES, EBADF, EINVAL, EPERM};
    use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    /// A broker whose VM is this process.
    #[allow(unsafe_code)]
    fn broker() -> SymlinkBroker {
        let (vm, launcher) = crate::local_socket::create_local_pair().unwrap();
        let mut process = std::ptr::null_mut();
        // SAFETY: the pseudo handle is always valid and process is writable.
        let is_duplicated = unsafe {
            let current = GetCurrentProcess();
            DuplicateHandle(
                current,
                current,
                current,
                &raw mut process,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        assert_ne!(is_duplicated, 0);
        // SAFETY: a successful DuplicateHandle returns one owned handle.
        serve(launcher, unsafe { OwnedHandle::from_raw_handle(process) }).unwrap();
        SymlinkBroker(Mutex::new(vm))
    }

    fn open(directory: &File, name: &str, open: NtOpen) -> File {
        open_child(directory, RelativeName::validated(name).unwrap(), open).unwrap()
    }

    /// The launcher writes a link only through a handle that may write, and accepts no target that
    /// the guest could not read back, even from a VM that skips its own checks.
    #[test]
    fn the_launcher_acts_only_with_the_rights_of_the_vms_handle() {
        let temp = tempfile::tempdir().unwrap();
        let root = open_share_root(&temp.path().canonicalize().unwrap()).unwrap();
        let broker = broker();
        let link = open(&root, "link", NtOpen::new_symlink());
        for target in ["/etc/passwd", "C:\\host"] {
            assert_eq!(broker.ask(&link, Some(target)), Err(FileError(EPERM)));
        }
        assert_eq!(stat_at(&root, "link").unwrap().kind, Kind::RegularFile);
        let reader = open(&root, "link", NtOpen::read_attributes());
        assert_eq!(broker.ask(&reader, Some("target")), Err(FileError(EACCES)));
        assert_eq!(broker.ask(&reader, None), Err(FileError(EINVAL)));

        broker.ask(&link, Some("../target")).unwrap();
        assert_eq!(broker.ask(&reader, None), Ok("../target".into()));
        let object = stat_at(&root, "link").unwrap().object();
        let target = native::readlink_at(&root, "link", object);
        assert_eq!(target, Ok("../target".into()));

        let unknown = SymlinkRequest {
            link: 0xffff_fff0,
            target: None,
        };
        assert_eq!(broker.exchange(&unknown).unwrap().0, EBADF);
    }
}
