//! Unix process, file and control-channel operations.
use std::fs::File;
use std::io::Result;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use terra_platform::process::{VmChildGuard, pass_descriptor};

#[cfg(target_os = "macos")]
mod macos;

pub(crate) fn open_regular_file_for_read_no_follow(path: &Path) -> Result<File> {
    super::open_regular_file_no_follow(path, std::fs::OpenOptions::new().read(true))
}

pub(crate) fn is_executable(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    terra_protocol::is_executable(metadata.permissions().mode())
}

/// POSIX record locks would let an unrelated close of the pid file unlock a running box.
pub fn try_lock_run(path: &Path) -> std::result::Result<File, std::fs::TryLockError> {
    let file =
        super::open_regular_file_for_write(path, true).map_err(std::fs::TryLockError::Error)?;
    file.try_lock()?;
    Ok(file)
}

pub fn holds_run_lock(path: &Path) -> Result<bool> {
    let file = match std::fs::OpenOptions::new().read(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

#[allow(unsafe_code)]
pub fn host_addresses() -> Result<Vec<std::net::IpAddr>> {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    let mut first = std::mem::MaybeUninit::<*mut libc::ifaddrs>::uninit();
    // SAFETY: `first` is writable and `freeifaddrs` releases exactly the list returned on success.
    if unsafe { libc::getifaddrs(first.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the call above succeeded, so it initialized the list head.
    let first = unsafe { first.assume_init() };
    let mut addresses = Vec::new();
    let mut current = first;
    while !current.is_null() {
        // SAFETY: every node up to the null terminator belongs to the list returned above.
        let entry = unsafe { &*current };
        if !entry.ifa_addr.is_null() {
            // SAFETY: `ifa_addr` has the family selected by `sa_family`.
            let address = unsafe {
                match i32::from((*entry.ifa_addr).sa_family) {
                    libc::AF_INET => {
                        let socket = &*entry.ifa_addr.cast::<libc::sockaddr_in>();
                        Some(IpAddr::V4(Ipv4Addr::from(u32::from_be(
                            socket.sin_addr.s_addr,
                        ))))
                    }
                    libc::AF_INET6 => {
                        let socket = &*entry.ifa_addr.cast::<libc::sockaddr_in6>();
                        Some(IpAddr::V6(Ipv6Addr::from(socket.sin6_addr.s6_addr)))
                    }
                    _ => None,
                }
            };
            if let Some(address) = address {
                addresses.push(address.to_canonical());
            }
        }
        current = entry.ifa_next;
    }
    // SAFETY: `first` is the allocation returned by `getifaddrs`.
    unsafe { libc::freeifaddrs(first) };
    addresses.sort_unstable();
    addresses.dedup();
    Ok(addresses)
}

/// Max usable `AF_UNIX` socket path length: `sun_path` minus its NUL - 103 on
/// Darwin/BSD, 107 elsewhere.
#[cfg(target_vendor = "apple")]
pub const MAX_SOCK_PATH: usize = 103;
#[cfg(not(target_vendor = "apple"))]
pub const MAX_SOCK_PATH: usize = 107;

static PERSON_UMASK: OnceLock<u32> = OnceLock::new();

pub fn restrict_new_files() {
    let person = rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o077));
    // RawMode is u16 on macOS and u32 on Linux.
    #[allow(clippy::useless_conversion)]
    let _ = PERSON_UMASK.set(u32::from(person.as_raw_mode()));
}

/// The umask terra started with, before [`restrict_new_files`] tightened its own.
pub(crate) fn person_umask() -> u32 {
    PERSON_UMASK.get().copied().unwrap_or(0o022)
}

/// Huge pages only where memory asks for them (guest RAM does), for this process and every box
/// process it starts: under THP `always`, mimalloc's sparsely used regions fault in whole 2 MiB
/// pages. Kernels before 6.18 refuse the flag and keep THP everywhere.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
pub fn limit_transparent_huge_pages_to_advised_memory() {
    const PR_THP_DISABLE_EXCEPT_ADVISED: libc::c_ulong = 1 << 1;
    // SAFETY: PR_SET_THP_DISABLE takes integer arguments only.
    unsafe {
        libc::prctl(
            libc::PR_SET_THP_DISABLE,
            1 as libc::c_ulong,
            PR_THP_DISABLE_EXCEPT_ADVISED,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        );
    }
}

/// Through the handle rather than the path: the path may have become a symlink
/// since it was opened.
pub fn set_open_file_mode(file: &File, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(std::fs::Permissions::from_mode(mode))
}

#[allow(
    clippy::unnecessary_wraps,
    reason = "matches the fallible Windows implementation"
)]
pub fn make_sparse(_file: &File) -> Result<()> {
    Ok(())
}

pub fn allocated_size(_path: &Path, metadata: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    metadata.blocks() * 512
}

/// The descriptor a boot hands its VM process the box's run lock on, already
/// held.
const LOCK_FD: std::os::fd::RawFd = 3;

/// Hand `lock` to the spawned child as [`LOCK_FD`]. A duplicate descriptor
/// holds the same `flock`, released only when every one of them closes.
pub fn pass_lock(cmd: &mut Command, lock: &File) -> Result<File> {
    pass_descriptor(cmd, lock, LOCK_FD)
}

#[cfg(target_os = "linux")]
#[allow(
    clippy::unnecessary_wraps,
    reason = "other platforms retain a parent guard"
)]
#[allow(unsafe_code)]
pub(crate) fn supervise_supervisor_child(
    command: &mut Command,
    die_with_parent: bool,
) -> Result<Option<VmChildGuard>> {
    use std::os::unix::process::CommandExt;
    terra_platform::process::detach(command);
    if die_with_parent {
        // SAFETY: getpid and the child callback's prctl/getppid calls use no pointers or allocations.
        unsafe {
            let parent = libc::getpid();
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
    }
    Ok(None)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn supervise_supervisor_child(
    command: &mut Command,
    die_with_parent: bool,
) -> Result<Option<VmChildGuard>> {
    terra_platform::process::supervise_vm_child(command, die_with_parent)
}

pub(crate) fn pass_listener(
    command: &mut Command,
    listener: &std::os::unix::net::UnixListener,
    target: i32,
) -> Result<std::os::unix::net::UnixListener> {
    Ok(std::os::unix::net::UnixListener::from(
        std::os::fd::OwnedFd::from(pass_descriptor(command, listener, target)?),
    ))
}

#[allow(unsafe_code)]
pub(crate) fn claim_listener(
    descriptor: i32,
    expected: &Path,
) -> Result<std::os::unix::net::UnixListener> {
    use std::os::fd::FromRawFd;
    // SAFETY: fcntl checks the inherited descriptor before ownership is claimed.
    if unsafe { libc::fcntl(descriptor, libc::F_GETFD) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the supervisor transfers this prebound listener exclusively to the worker.
    let listener = unsafe { std::os::unix::net::UnixListener::from_raw_fd(descriptor) };
    if rustix::net::sockopt::socket_type(&listener).map_err(std::io::Error::from)?
        != rustix::net::SocketType::STREAM
        || listener.local_addr()?.as_pathname() != Some(expected)
    {
        return Err(std::io::Error::other(
            "inherited listener does not match its grant",
        ));
    }
    rustix::io::fcntl_setfd(&listener, rustix::io::FdFlags::CLOEXEC)
        .map_err(std::io::Error::from)?;
    Ok(listener)
}

#[allow(unsafe_code)]
pub(crate) fn close_unrelated_descriptors(kept: &[i32]) -> Result<()> {
    #[cfg(target_os = "linux")]
    let descriptors = std::fs::read_dir("/proc/self/fd")?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().parse::<i32>().ok()))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    #[cfg(not(target_os = "linux"))]
    // SAFETY: getdtablesize reads the descriptor limit without pointers.
    let descriptors = {
        let max_fd = unsafe { libc::getdtablesize() };
        if max_fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        (3..max_fd).collect::<Vec<_>>()
    };
    for descriptor in descriptors
        .into_iter()
        .filter(|fd| *fd > 2 && !kept.contains(fd))
    {
        // SAFETY: role dispatch runs before threads and closes only unrelated inherited descriptors.
        unsafe {
            libc::close(descriptor);
        }
    }
    Ok(())
}

/// The run lock a boot passed down, or `None` when [`LOCK_FD`] is not the file
/// `expected` names - which is what `terra __vm` typed at a shell looks like.
/// Identity is checked rather than assumed: running the VM without really
/// holding the box would let a second one boot over it.
#[allow(unsafe_code)]
pub fn claim_inherited_lock(expected: &Path) -> Option<File> {
    use std::os::fd::FromRawFd;
    let same = fd_opens_file(LOCK_FD, expected);
    same.then(|| {
        // SAFETY: fd 3 is ours (dup'd in by `pass_lock` before exec) and the
        // check above already proved it is the box's lock.
        let file = unsafe { File::from_raw_fd(LOCK_FD) };
        rustix::io::fcntl_setfd(&file, rustix::io::FdFlags::CLOEXEC).ok()?;
        file.try_lock().ok()?;
        Some(file)
    })
    .flatten()
}

/// Whether the descriptor `fd` opens the file `path` names, compared through
/// dev+ino without taking `fd` over.
#[allow(unsafe_code)]
fn fd_opens_file(fd: i32, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let mut opened = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: fstat accepts invalid descriptor numbers and initializes the writable output only on success.
    if unsafe { libc::fstat(fd, opened.as_mut_ptr()) } != 0 {
        return false;
    }
    // SAFETY: fstat succeeded and initialized the stat value.
    let opened = unsafe { opened.assume_init() };
    let want = std::fs::metadata(path).ok();
    #[allow(
        clippy::unnecessary_cast,
        clippy::cast_sign_loss,
        reason = "matches std MetadataExt device ID conversion on Unix hosts"
    )]
    want.is_some_and(|want| want.dev() == opened.st_dev as u64 && want.ino() == opened.st_ino)
}

/// The signal a child was killed by, or `None` if it exited on its own.
pub fn find_terminating_signal(status: std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

/// Process start identity: Linux clock ticks since boot, or Darwin wall-clock
/// microseconds.
#[cfg_attr(target_os = "macos", allow(unsafe_code))]
pub fn read_process_start_time(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The comm field may hold spaces and parentheses of its own, so field
        // counting resumes after its last `)`; state (field 3) is first here, and
        // starttime (field 22) is the 20th token from there.
        stat.rsplit_once(')')?
            .1
            .split_whitespace()
            .nth(19)?
            .parse()
            .ok()
    }
    #[cfg(target_os = "macos")]
    {
        let pid = i32::try_from(pid).ok()?;
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
        let size = i32::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
        // SAFETY: the buffer has the size required by PROC_PIDTBSDINFO.
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if written != size {
            return None;
        }
        // SAFETY: proc_pidinfo initialized the complete structure.
        let info = unsafe { info.assume_init() };
        info.pbi_start_tvsec
            .checked_mul(1_000_000)?
            .checked_add(info.pbi_start_tvusec)
    }
}

/// `IdentityUnknown` means the process cannot be pinned and verified against its published identity.
pub fn terminate_process(
    pid: u32,
    published_start_time: Option<u64>,
) -> Result<super::SignalResult> {
    let Ok(target) = i32::try_from(pid) else {
        return Err(std::io::Error::other(format!(
            "{pid} is not a process id, so nothing was signalled"
        )));
    };
    let Some(target) = rustix::process::Pid::from_raw(target) else {
        return Err(std::io::Error::other(format!(
            "{pid} is not a process id, so nothing was signalled"
        )));
    };
    #[cfg(target_os = "linux")]
    {
        signal_pidfd(
            target,
            published_start_time,
            rustix::process::Signal::KILL,
            |target| rustix::process::pidfd_open(target, rustix::process::PidfdFlags::empty()),
            read_process_start_time,
        )
    }
    #[cfg(target_os = "macos")]
    {
        macos::terminate_process(target.as_raw_pid(), published_start_time)
    }
}

#[cfg(target_os = "linux")]
fn signal_pidfd(
    target: rustix::process::Pid,
    published_start_time: Option<u64>,
    signal: rustix::process::Signal,
    open_pidfd: impl FnOnce(rustix::process::Pid) -> rustix::io::Result<std::os::fd::OwnedFd>,
    read_start_time: impl FnOnce(u32) -> Option<u64>,
) -> Result<super::SignalResult> {
    let Ok(fd) = open_pidfd(target) else {
        return Ok(super::SignalResult::IdentityUnknown);
    };
    if published_start_time.is_none_or(|published| {
        read_start_time(target.as_raw_pid().cast_unsigned()) != Some(published)
    }) {
        return Ok(super::SignalResult::IdentityUnknown);
    }
    match rustix::process::pidfd_send_signal(&fd, signal) {
        Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(super::SignalResult::Sent),
        Err(error) => Err(std::io::Error::from(error)),
    }
}

/// `-1` while no control connection is registered, and the swap out is what
/// sends exactly once. Never closed: a signal lands at a moment no code
/// chose, so an fd a handler may still be writing to must never be recycled
/// onto something else.
static STOP_FD: AtomicI32 = AtomicI32::new(-1);

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Async-signal-safe: one atomic and one `write`. The write cannot block -
/// the plan frame before it was `write_all`'d to completion, so the socket
/// has room for one byte.
#[allow(unsafe_code)]
fn send_stop() {
    let fd = STOP_FD.swap(-1, Ordering::SeqCst);
    if fd < 0 {
        return;
    }
    let byte = [terra_protocol::STOP_SIGNAL];
    // SAFETY: `fd` is the control connection, open for the rest of this
    // process's life (see [`STOP_FD`]); one byte from a live buffer.
    unsafe {
        let fd = rustix::fd::BorrowedFd::borrow_raw(fd);
        let _ = rustix::io::write(fd, &byte);
    }
}

/// Both statics are `SeqCst` for the one interleaving that matters: if the
/// handler reads [`STOP_FD`] before this store, this call reads
/// [`STOP_REQUESTED`] after the handler's, so whichever ran first, the other
/// sends.
pub fn register_stop_channel(channel: std::os::fd::OwnedFd) {
    use std::os::fd::IntoRawFd;
    STOP_FD.store(channel.into_raw_fd(), Ordering::SeqCst);
    if STOP_REQUESTED.load(Ordering::SeqCst) {
        send_stop();
    }
}

/// SIGINT/SIGTERM/SIGHUP ask the guest for its graceful stop - a host
/// shutdown and a closed `--foreground` terminal included. Detached boxes
/// hear none of this: [`detach`](terra_platform::process::detach) starts a session without a controlling terminal.
#[allow(unsafe_code)]
pub fn install_stop_signal_handlers() {
    // SAFETY: `handler` does atomic stores and one `write`, both
    // async-signal-safe; nothing else about these calls can fail on us.
    unsafe {
        libc::signal(libc::SIGINT, handler as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, handler as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, handler as *const () as libc::sighandler_t);
    }
}

extern "C" fn handler(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
    send_stop();
}

#[must_use]
pub fn is_host_root() -> bool {
    rustix::process::getuid().as_raw() == 0
}

/// The terminal in raw mode; dropping it restores the earlier mode.
pub struct RawTerminal(());

impl RawTerminal {
    pub fn enable() -> Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        Ok(Self(()))
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/// Reads what `stdin` holds; empty at its end.
pub fn read_input(stdin: &mut std::io::StdinLock<'_>) -> Result<Vec<u8>> {
    super::read_buffered_input(stdin)
}

/// Waits up to [`POLL`](super::POLL) for a read on `fd` to return without blocking.
pub fn wait_for_input(fd: impl std::os::fd::AsFd) -> bool {
    poll_input(fd, super::POLL)
}

/// Whether a read on `fd` would return without blocking.
pub fn input_is_ready(fd: impl std::os::fd::AsFd) -> bool {
    poll_input(fd, std::time::Duration::ZERO)
}

fn poll_input(fd: impl std::os::fd::AsFd, timeout: std::time::Duration) -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};

    let mut read_fds = [PollFd::new(&fd, PollFlags::IN)];
    let timeout = Timespec {
        tv_sec: 0,
        tv_nsec: timeout.subsec_nanos().into(),
    };
    poll(&mut read_fds, Some(&timeout)).is_ok_and(|ready| ready > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::SignalResult;
    use std::assert_matches;
    use std::fs::OpenOptions;

    #[test]
    fn input_readiness_waits_for_a_byte() {
        use std::io::Write as _;

        let (mut writer, reader) = terra_platform::local_socket::create_local_pair().unwrap();
        assert!(!wait_for_input(&reader));
        writer.write_all(b"x").unwrap();
        assert!(wait_for_input(&reader));
    }

    #[test]
    fn input_readiness_reports_eof() {
        use std::io::Read as _;

        let (writer, mut reader) = terra_platform::local_socket::create_local_pair().unwrap();
        drop(writer);
        assert!(wait_for_input(&reader));
        assert_eq!(reader.read(&mut [0]).unwrap(), 0);
    }

    fn create_scratch_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("terra-sys-{}-{name}", std::process::id()))
    }

    /// A run that has already gone is what `terra stop` wanted, so `ESRCH` is not
    /// an error - and `rm --force`, which kills after a stop it just asked for,
    /// races exactly this.
    #[test]
    fn signalling_a_process_that_is_already_gone_is_not_an_error() {
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap(); // reaped: the pid names nothing at all now
        assert_eq!(
            terminate_process(pid, None).unwrap(),
            SignalResult::IdentityUnknown
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn failed_pidfd_open_never_falls_back_to_numeric_signalling() {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let target = rustix::process::Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap();
        let identity = read_process_start_time(child.id());
        for signal in [rustix::process::Signal::TERM, rustix::process::Signal::KILL] {
            let result = signal_pidfd(
                target,
                identity,
                signal,
                |_| Err(rustix::io::Errno::ACCESS),
                |_| panic!("identity checks cannot make numeric signalling safe"),
            )
            .unwrap();
            assert_eq!(result, SignalResult::IdentityUnknown);
            assert!(child.try_wait().unwrap().is_none());
        }
        child.kill().unwrap();
        child.wait().unwrap();
    }

    /// Simulate PID reuse by resolving a numeric PID to the original child's handle,
    /// then reaping that child during identity verification. The numeric PID names
    /// a live stranger; only the original handle may receive the signal.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_exit_after_identity_verification_cannot_signal_a_replacement() {
        for signal in [rustix::process::Signal::TERM, rustix::process::Signal::KILL] {
            let mut original = Command::new("sleep").arg("30").spawn().unwrap();
            let mut stranger = Command::new("sleep").arg("30").spawn().unwrap();
            let original_pid =
                rustix::process::Pid::from_raw(i32::try_from(original.id()).unwrap()).unwrap();
            let reused_pid =
                rustix::process::Pid::from_raw(i32::try_from(stranger.id()).unwrap()).unwrap();
            let identity = read_process_start_time(original.id()).unwrap();
            let result = signal_pidfd(
                reused_pid,
                Some(identity),
                signal,
                |_| rustix::process::pidfd_open(original_pid, rustix::process::PidfdFlags::empty()),
                |_| {
                    original.kill().unwrap();
                    original.wait().unwrap();
                    Some(identity)
                },
            )
            .unwrap();
            let stranger_survived = stranger.try_wait().unwrap().is_none();
            stranger.kill().unwrap();
            stranger.wait().unwrap();
            assert_eq!(result, SignalResult::Sent);
            assert!(stranger_survived);
        }
    }

    /// A pid too large for `pid_t` used to convert to `-1`, and `kill(-1)`
    /// signals every process this user can reach - `terra rm --force` on a box
    /// whose pid file held a large number would have killed the session that
    /// typed it.
    #[test]
    fn a_number_that_is_not_a_pid_signals_nothing() {
        for not_a_pid in [u32::MAX, u32::MAX / 2 + 1] {
            let err = terminate_process(not_a_pid, None)
                .expect_err("a number past pid_t must not be signalled")
                .to_string();
            assert!(err.contains("not a process id"), "{err}");
        }
        assert!(terminate_process(u32::MAX / 2, None).is_ok());
    }

    /// The starttime field is counted from the end of the comm field, which
    /// the kernel pads with whatever the process's name made of it - spaces
    /// included.
    #[cfg(target_os = "linux")]
    #[test]
    fn process_start_time_reads_field_22_wherever_the_comm_ends() {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        let started_at = read_process_start_time(pid).expect("a live child has a stat");
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(started_at > 0);
        assert_eq!(
            read_process_start_time(u32::MAX - 1),
            None,
            "no stat, no answer"
        );
    }

    /// The stop byte leaves from the signal handler itself, and a signal that
    /// lands *before* the guest has dialled its control port is not lost: the
    /// channel is registered afterwards and sends what was latched. That
    /// ordering is the whole reason [`STOP_REQUESTED`] still exists, and it is
    /// the case a thread polling the flag used to cover for free.
    ///
    /// These statics are process-global, so this is the one test that touches
    /// them.
    #[test]
    fn a_stop_signalled_before_the_channel_opens_is_sent_when_it_does() {
        use std::io::Read;
        let (guest, host) = std::os::unix::net::UnixStream::pair().unwrap();

        // No channel yet: latched, and nothing on the wire to send it on.
        handler(libc::SIGTERM);
        assert!(STOP_REQUESTED.load(Ordering::SeqCst));
        assert_eq!(
            STOP_FD.load(Ordering::SeqCst),
            -1,
            "a channel appeared out of nowhere"
        );

        register_stop_channel(std::os::fd::OwnedFd::from(host));
        let mut byte = [0u8; 1];
        (&guest).read_exact(&mut byte).unwrap();
        assert_eq!(byte[0], terra_protocol::STOP_SIGNAL);

        // A second signal does not put a second byte on the connection - the
        // guest reads one and starts `pre_stop`.
        handler(libc::SIGINT);
        guest
            .set_read_timeout(Some(std::time::Duration::from_millis(50)))
            .unwrap();
        assert!(
            (&guest).read_exact(&mut byte).is_err(),
            "a repeated signal wrote a second stop byte"
        );
    }

    /// The box's run lock is handed to the VM process on a descriptor, never
    /// released and re-taken: a boot that dropped it first left a window in
    /// which a second terra could take the box and boot over the filesystem
    /// this one is about to start. The window is invisible from outside - it
    /// shows up only as two VMs on one disk image - so it is pinned here.
    #[test]
    fn a_passed_lock_survives_the_handover_and_dies_with_the_child() {
        use std::fs::TryLockError;
        let path = create_scratch_path("handover.pid");
        let _ = std::fs::remove_file(&path);
        let lock = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .unwrap();
        lock.try_lock().unwrap();

        // A child that holds whatever it inherited until its stdin closes.
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg("read line")
            .stdin(std::process::Stdio::piped());
        let inheritance = pass_lock(&mut cmd, &lock).unwrap();
        let mut child = cmd.spawn().unwrap();
        drop(inheritance);

        // The taker lets go: from here the box is held by the child alone.
        drop(lock);
        let probe = OpenOptions::new().read(true).open(&path).unwrap();
        assert_matches!(
            probe.try_lock_shared(),
            Err(TryLockError::WouldBlock),
            "the box was unlocked the moment the boot dropped its copy"
        );

        drop(child.stdin.take());
        child.wait().unwrap();
        // …and it is the child's death that frees it, so it never goes stale.
        assert!(
            probe.try_lock_shared().is_ok(),
            "the lock outlived the process holding it"
        );
        let _ = probe.unlock();
        let _ = std::fs::remove_file(&path);
    }

    /// The lock descriptor is claimed only when it really opens the pid file:
    /// an unrelated fd 3 - what `terra __vm` typed at a shell inherits from
    /// whatever spawned it - must read as not-the-lock, or a VM would run
    /// without holding the box.
    #[test]
    fn the_handed_lock_descriptor_is_matched_by_identity() {
        use std::os::fd::AsRawFd;
        let lock_path = create_scratch_path("identity.pid");
        let _ = std::fs::remove_file(&lock_path);
        let lock = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        let unrelated_path = create_scratch_path("not-a-lock.txt");
        std::fs::write(&unrelated_path, b"x").unwrap();
        let unrelated = std::fs::File::open(&unrelated_path).unwrap();

        assert!(fd_opens_file(lock.as_raw_fd(), &lock_path));
        assert!(!fd_opens_file(-1, &lock_path));
        assert!(!fd_opens_file(i32::MAX, &lock_path));
        assert!(
            !fd_opens_file(unrelated.as_raw_fd(), &lock_path),
            "an unrelated descriptor passed as the box's lock"
        );
    }
}
