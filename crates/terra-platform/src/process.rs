//! Child-process handoff and supervision.

use std::io::Result;
use std::process::{Child, ExitStatus};

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use unix::signal_vm_child;
#[cfg(windows)]
use windows::signal_vm_child;

#[cfg(unix)]
pub use unix::{
    VmChildGuard, attach_vm_child, claim_ipc, detach, pass_descriptor, pass_ipc, supervise_vm_child,
};
#[cfg(windows)]
pub use windows::{
    IPC_HANDLE_VARIABLES, LISTENER_HANDLE_VARIABLES, LOCK_HANDLE_VARIABLE, VmChildGuard,
    attach_vm_child, claim_ipc, claim_socket, detach, handle_variable, inherited_handle,
    initialize_winsock, pass_handle, pass_ipc, set_inheritable, spawn_without_standard_handles,
    supervise_vm_child,
};

/// Requests VM termination. `Ok(Some(status))` means the VM had already exited.
pub fn kill_vm_child(child: &mut Child) -> Result<Option<ExitStatus>> {
    // On Unix a reaped child's PID may already name another process or group.
    if let Some(status) = child.try_wait()? {
        return Ok(Some(status));
    }
    match signal_vm_child(child) {
        Ok(()) => Ok(None),
        Err(error) => match child.try_wait()? {
            Some(status) => Ok(Some(status)),
            None => Err(error),
        },
    }
}

/// Environment a host sandbox sets on the worker it launches, which the worker reads back.
pub mod sandbox_env {
    pub const ROLE: &str = "TERRA_SANDBOX_ROLE";
    pub const VM_ROLE: &str = "vm";

    /// Whether a host sandbox launched this process as its VM worker.
    #[must_use]
    pub fn is_vm_worker() -> bool {
        std::env::var_os(ROLE).is_some_and(|role| role == VM_ROLE)
    }
}

#[cfg(test)]
mod tests {
    use super::kill_vm_child;
    use std::process::{Command, Stdio};

    #[test]
    fn killing_an_exited_vm_returns_its_status() {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let status = child.wait().unwrap();
        assert_eq!(kill_vm_child(&mut child).unwrap(), Some(status));
    }
}
