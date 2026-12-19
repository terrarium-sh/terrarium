//! Guest symlinks the trusted launcher creates and reads for a sandboxed VM, because an
//! `AppContainer` may neither set nor read reparse points.

use super::super::windows_rules::{
    SymlinkRefusal, SymlinkRequest, SymlinkRoot, answer_symlink_request, read_text, write_text,
};
use super::super::{FileId, file_identity};
use crate::filesystem::AccessMode;
use crate::local_socket::LocalStream;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::io::FromRawSocket as _;
use std::path::Path;
use std::sync::{Mutex, OnceLock, PoisonError};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_GEN_FAILURE, ERROR_INVALID_PARAMETER,
    ERROR_NOT_A_REPARSE_POINT, ERROR_PRIVILEGE_NOT_HELD,
};

pub const SYMLINK_BROKER_ENV: &str = "TERRA_WINDOWS_SANDBOX_SYMLINKS";

/// A share root the launcher validated; links are created only beneath writable ones.
pub struct ShareRoot {
    pub directory: File,
    pub access: AccessMode,
}

/// Answers the VM's requests on `channel` until it closes the channel or misbehaves.
pub fn serve(
    channel: LocalStream,
    share_roots: Vec<ShareRoot>,
) -> io::Result<std::thread::JoinHandle<()>> {
    let roots = share_roots
        .into_iter()
        .map(|root| Ok((file_identity(&root.directory)?, root)))
        .collect::<io::Result<Vec<_>>>()?;
    std::thread::Builder::new()
        .name("sandbox-launcher-symlinks".into())
        .spawn(move || {
            let mut channel = channel;
            while let Ok(Some(request)) = SymlinkRequest::read(&mut channel) {
                let mut reply = Vec::new();
                match answer_symlink_request(&roots, &request).map_err(refusal_error) {
                    Ok(target) => {
                        reply.extend(0_u32.to_le_bytes());
                        if let Some(target) = target
                            && write_text(&mut reply, &target).is_err()
                        {
                            return;
                        }
                    }
                    Err(error) => reply.extend(error_code(&error).to_le_bytes()),
                }
                if channel.write_all(&reply).is_err() {
                    return;
                }
            }
        })
}

impl SymlinkRoot for ShareRoot {
    fn access(&self) -> AccessMode {
        self.access
    }

    fn create_symlink(
        &self,
        path: &str,
        target: &str,
        is_read_only_grant: &dyn Fn(&FileId) -> bool,
    ) -> io::Result<()> {
        super::symlink_path_at(&self.directory, path, target, is_read_only_grant)
    }

    fn read_symlink(&self, path: &str) -> io::Result<Option<String>> {
        super::read_wsl_symlink_at(&self.directory, path)
    }
}

fn refusal_error(refusal: SymlinkRefusal) -> io::Error {
    match refusal {
        SymlinkRefusal::NotGranted => io::Error::from(io::ErrorKind::PermissionDenied),
        SymlinkRefusal::NotASymlink => not_a_symlink(),
        SymlinkRefusal::TargetRefused => {
            io::Error::from_raw_os_error(ERROR_PRIVILEGE_NOT_HELD.cast_signed())
        }
        SymlinkRefusal::InvalidTarget => {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid symlink target")
        }
        SymlinkRefusal::Io(error) => error,
    }
}

fn not_a_symlink() -> io::Error {
    io::Error::from_raw_os_error(ERROR_NOT_A_REPARSE_POINT.cast_signed())
}

fn error_code(error: &io::Error) -> u32 {
    if let Some(code) = super::win32_error_code(error) {
        return code;
    }
    match error.kind() {
        io::ErrorKind::PermissionDenied => ERROR_ACCESS_DENIED,
        io::ErrorKind::AlreadyExists => ERROR_ALREADY_EXISTS,
        io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => ERROR_INVALID_PARAMETER,
        _ => ERROR_GEN_FAILURE,
    }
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

    pub fn symlink_at(
        &self,
        root: &File,
        directory: &File,
        path: &Path,
        target: &str,
    ) -> io::Result<()> {
        let (root, path) = locate(root, directory, path)?;
        self.exchange(&SymlinkRequest::Create {
            root,
            path,
            target: target.to_owned(),
        })
        .map(drop)
    }

    /// `Ok(None)` means the entry is not a WSL link.
    pub fn readlink_at(
        &self,
        root: &File,
        directory: &File,
        path: &Path,
    ) -> io::Result<Option<String>> {
        let (root, path) = locate(root, directory, path)?;
        match self.exchange(&SymlinkRequest::Read { root, path }) {
            Err(error) if error.raw_os_error() == not_a_symlink().raw_os_error() => Ok(None),
            result => result,
        }
    }

    fn exchange(&self, request: &SymlinkRequest) -> io::Result<Option<String>> {
        let bytes = request.encode()?;
        let mut channel = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        channel.write_all(&bytes)?;
        let mut status = [0; 4];
        channel.read_exact(&mut status)?;
        match (u32::from_le_bytes(status), request) {
            (0, SymlinkRequest::Create { .. }) => Ok(None),
            (0, SymlinkRequest::Read { .. }) => read_text(&mut *channel).map(Some),
            (code, _) => Err(io::Error::from_raw_os_error(
                i32::try_from(code).unwrap_or(i32::MAX),
            )),
        }
    }
}

fn locate(root: &File, directory: &File, path: &Path) -> io::Result<(FileId, String)> {
    let beneath_root = super::nt_final_path(directory)?
        .strip_prefix(super::nt_final_path(root)?)
        .map_err(|_| io::Error::from(io::ErrorKind::PermissionDenied))?
        .join(path);
    let beneath_root = beneath_root
        .to_str()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    Ok((file_identity(root)?, beneath_root.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::ERROR_PRIVILEGE_NOT_HELD;

    /// A read-only share nested in a writable one stays read-only for links: the launcher's own
    /// token could write beneath it, but a creation that walks into it through the writable share
    /// is refused, while one beside it is made.
    #[test]
    fn nested_read_only_grant_refuses_symlink_creation() {
        let writable = tempfile::tempdir().unwrap();
        let nested = writable.path().join("secrets");
        std::fs::create_dir(&nested).unwrap();
        let open = |path: &Path| {
            crate::filesystem::share::open_share_root(&path.canonicalize().unwrap()).unwrap()
        };
        let (vm, launcher) = crate::local_socket::create_local_pair().unwrap();
        let _serving = serve(
            launcher,
            vec![
                ShareRoot {
                    directory: open(writable.path()),
                    access: AccessMode::ReadWrite,
                },
                ShareRoot {
                    directory: open(&nested),
                    access: AccessMode::ReadOnly,
                },
            ],
        )
        .unwrap();
        let broker = SymlinkBroker(Mutex::new(vm));
        let root = open(writable.path());
        assert_eq!(
            broker
                .symlink_at(&root, &open(&nested), Path::new("link"), "target")
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(std::fs::symlink_metadata(nested.join("link")).is_err());
        broker
            .symlink_at(&root, &root, Path::new("link"), "target")
            .unwrap();
        assert!(std::fs::symlink_metadata(writable.path().join("link")).is_ok());
    }

    /// The launcher creates links only beneath writable roots and reads them beneath any root
    /// it holds: a read-only share refuses creation, an unknown share refuses both, a path
    /// cannot leave its root, and an absolute target is refused with the code the guest reads as
    /// `EPERM`, even from a VM that skips its own checks.
    #[test]
    fn launcher_respects_share_access() {
        let writable = tempfile::tempdir().unwrap();
        let read_only = tempfile::tempdir().unwrap();
        let unknown = tempfile::tempdir().unwrap();
        std::fs::create_dir(writable.path().join("nested")).unwrap();
        let open = |path: &Path| {
            crate::filesystem::share::open_share_root(&path.canonicalize().unwrap()).unwrap()
        };
        super::super::symlink_path_at(&open(read_only.path()), "link", "host", &|_| false).unwrap();
        let (vm, launcher) = crate::local_socket::create_local_pair().unwrap();
        let _serving = serve(
            launcher,
            vec![
                ShareRoot {
                    directory: open(writable.path()),
                    access: AccessMode::ReadWrite,
                },
                ShareRoot {
                    directory: open(read_only.path()),
                    access: AccessMode::ReadOnly,
                },
            ],
        )
        .unwrap();
        let broker = SymlinkBroker(Mutex::new(vm));
        let root = open(writable.path());
        let nested = open(&writable.path().join("nested"));
        broker
            .symlink_at(&root, &nested, Path::new("link"), "../target")
            .unwrap();
        assert_eq!(
            broker
                .readlink_at(&root, &root, Path::new("nested/link"))
                .unwrap(),
            Some("../target".into())
        );
        assert_eq!(
            broker
                .readlink_at(&root, &root, Path::new("nested"))
                .unwrap(),
            None
        );
        assert!(
            broker
                .symlink_at(&root, &root, Path::new("../escape"), "target")
                .is_err()
        );
        assert_eq!(
            broker
                .symlink_at(&root, &root, Path::new("absolute"), "/etc/passwd")
                .unwrap_err()
                .raw_os_error(),
            Some(ERROR_PRIVILEGE_NOT_HELD.cast_signed())
        );
        assert!(!writable.path().join("absolute").exists());
        let read_only_root = open(read_only.path());
        assert_eq!(
            broker
                .readlink_at(&read_only_root, &read_only_root, Path::new("link"))
                .unwrap(),
            Some("host".into())
        );
        assert_eq!(
            broker
                .symlink_at(&read_only_root, &read_only_root, Path::new("new"), "target")
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        let unknown_root = open(unknown.path());
        std::fs::write(unknown.path().join("file"), b"").unwrap();
        assert!(
            broker
                .readlink_at(&unknown_root, &unknown_root, Path::new("file"))
                .is_err()
        );
        assert_eq!(std::fs::read_dir(read_only.path()).unwrap().count(), 1);
        assert!(!writable.path().parent().unwrap().join("escape").exists());
    }
}
