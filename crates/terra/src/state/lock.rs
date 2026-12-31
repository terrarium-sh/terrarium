//! Who holds a box: the run lock, the process that holds it, and how to ask it to stop.
use super::{BoxRef, BoxSetupState, CONTROL_SOCKET};
use anyhow::{Context, Result, anyhow, bail};
use std::fs::{File, TryLockError};
use std::time::{Duration, Instant};

pub(crate) const PID_FILE: &str = "terra.pid";

pub(crate) const HOST_PID_FILE: &str = "host.pid";

pub(crate) const SUPERVISOR_PID_FILE: &str = "supervisor.pid";

const SETUP_MARK: &str = "setup";
const RUNNING_MARK: &str = "running";
const MAX_LOCK_MARK_BYTES: u64 = 8;
const _: () = assert!((SETUP_MARK.len() as u64) < MAX_LOCK_MARK_BYTES);
const _: () = assert!((RUNNING_MARK.len() as u64) < MAX_LOCK_MARK_BYTES);

const LOCK_CONTENTION_GRACE: Duration = Duration::from_millis(500);
const FREE_CHECK_INTERVAL: Duration = Duration::from_millis(10);

/// A published host process and its start identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub pid: u32,
    /// The process start identity when the pid was published, by which
    /// [`crate::sys::terminate_process`] tells this process from a stranger later
    /// recycled onto the pid. `None` cannot be signalled.
    pub process_identity: Option<u64>,
}

/// Who holds a box's run lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Holder {
    Free,
    Busy,
    SettingUp,
    Running,
}

impl Holder {
    pub fn holds(self) -> bool {
        self != Holder::Free
    }
}

impl BoxRef {
    pub(crate) fn lock_unless_gone(&self) -> Result<File> {
        self.ensure_project_dir_exists()?;
        self.lock_run()
    }

    /// [`Self::lock_unless_gone`] a box that has a state directory; `Ok(None)`
    /// for one that does not, which nothing can hold, and which locking would
    /// create.
    pub(crate) fn lock_if_present(&self) -> Result<Option<File>> {
        if !self.get_dir().try_exists()? {
            return Ok(None);
        }
        self.lock_unless_gone().map(Some)
    }

    pub(crate) fn lock_after_review(&self, held: Option<File>) -> Result<File> {
        if let Some(lock) = held {
            return Ok(lock);
        }
        let lock = self.lock_unless_gone()?;
        anyhow::ensure!(
            self.get_setup_state()? == BoxSetupState::Missing,
            "{self} was created during review - run the command again to review the new box"
        );
        Ok(lock)
    }

    pub(crate) fn lock_finished(&self) -> Result<File> {
        match self.lock_if_present()? {
            Some(lock) if self.get_setup_state()? == BoxSetupState::SetUp => Ok(lock),
            Some(_) | None => bail!(self.describe_missing_setup()),
        }
    }

    /// See `the_run_lock_line_is_never_read_as_the_vm_process`.
    pub fn read_vm_process(&self) -> Option<ProcessIdentity> {
        self.read_process_identity(HOST_PID_FILE)
    }

    pub(crate) fn read_supervisor_process(&self) -> Option<ProcessIdentity> {
        self.read_process_identity(SUPERVISOR_PID_FILE)
    }

    /// Read what [`Self::publish_pid`] wrote; anything else names no process.
    fn read_process_identity(&self, file_name: &str) -> Option<ProcessIdentity> {
        let line = std::fs::read_to_string(self.dir.join(file_name)).ok()?;
        let mut words = line.split_whitespace();
        let pid = words.next()?.parse().ok().filter(|pid| *pid > 0)?;
        let process_identity = Some(words.next()?.parse().ok()?);
        if words.next().is_some() {
            return None;
        }
        Some(ProcessIdentity {
            pid,
            process_identity,
        })
    }

    fn clear_published_pids(&self) -> std::io::Result<()> {
        for file_name in [SUPERVISOR_PID_FILE, HOST_PID_FILE] {
            crate::sys::remove_file_if_present(&self.dir.join(file_name))?;
        }
        Ok(())
    }

    pub fn request_stop(&self) -> Result<()> {
        use std::io::Write as _;

        let mut control =
            terra_platform::local_socket::LocalStream::connect(self.dir.join(CONTROL_SOCKET))
                .with_context(|| format!("connecting to {self}'s stop service"))?;
        control
            .write_all(&[terra_protocol::STOP_SIGNAL])
            .with_context(|| format!("asking {self} to stop"))
    }

    fn classify_held_lock(&self) -> Holder {
        use std::io::Read as _;

        let mut mark = String::new();
        let read_mark = File::open(self.dir.join(PID_FILE))
            .and_then(|file| file.take(MAX_LOCK_MARK_BYTES).read_to_string(&mut mark));
        match read_mark.map(|_| mark.as_str()) {
            Ok(SETUP_MARK) => Holder::SettingUp,
            Ok(RUNNING_MARK) => Holder::Running,
            _ if self.read_vm_process().is_some() || self.read_supervisor_process().is_some() => {
                Holder::Running
            }
            _ => Holder::Busy,
        }
    }

    fn rewrite_in_place(mut file: &File, line: &str) -> std::io::Result<()> {
        use std::io::{Seek as _, Write as _};
        file.seek(std::io::SeekFrom::Start(0))?;
        file.set_len(0)?;
        file.write_all(line.as_bytes())?;
        file.sync_all()
    }

    pub fn publish_pid(pid_file: &File, pid: u32) -> std::io::Result<()> {
        let process_identity = crate::sys::read_process_start_time(pid).ok_or_else(|| {
            std::io::Error::other(format!("reading start identity for pid {pid}"))
        })?;
        Self::rewrite_in_place(pid_file, &format!("{pid} {process_identity}"))
    }

    pub fn get_holder(&self) -> Result<Holder> {
        let path = self.dir.join(PID_FILE);
        if !crate::sys::holds_run_lock(&path)
            .with_context(|| format!("probing run lock {}", path.display()))?
        {
            return Ok(Holder::Free);
        }
        Ok(self.classify_held_lock())
    }

    pub(crate) fn ensure_free_or_running(&self) -> Result<Holder> {
        match self.get_holder()? {
            Holder::Busy => Err(self.another_command_holds_it()),
            Holder::SettingUp => Err(self.setup_holds_it()),
            holder @ (Holder::Free | Holder::Running) => Ok(holder),
        }
    }

    /// `Ok(false)` when the box is still held at `deadline`.
    pub(crate) fn wait_until_free(&self, deadline: Instant) -> Result<bool> {
        while self.get_holder()?.holds() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            std::thread::sleep(FREE_CHECK_INTERVAL.min(remaining));
        }
        Ok(true)
    }

    pub fn mark_setting_up(lock: &File) -> std::io::Result<()> {
        Self::rewrite_in_place(lock, SETUP_MARK)
    }

    pub(crate) fn mark_running(lock: &File) -> std::io::Result<()> {
        Self::rewrite_in_place(lock, RUNNING_MARK)
    }

    pub(crate) fn another_command_holds_it(&self) -> anyhow::Error {
        anyhow!(
            "{self} is locked by another terra command, such as a storage export or an \
             open approval prompt - try again when it finishes"
        )
    }

    pub fn setup_holds_it(&self) -> anyhow::Error {
        anyhow!(
            "{self} is being set up - follow progress with `{logs}` and try again when setup finishes",
            logs = self.build_box_command("logs")
        )
    }

    /// Take the box's exclusive lock, held for as long as the returned `File`
    /// lives. The OS drops it when the process dies, so it never goes stale.
    #[must_use = "the box is locked only while this File lives"]
    pub fn lock_run(&self) -> Result<File> {
        let path = self.dir.join(PID_FILE);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let deadline = Instant::now() + LOCK_CONTENTION_GRACE;
        let locked = loop {
            match crate::sys::try_lock_run(&path) {
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(crate::sys::POLL);
                }
                settled => break settled,
            }
        };
        match locked {
            Ok(file) => {
                file.set_len(0)
                    .with_context(|| format!("truncating lock {}", path.display()))?;
                self.clear_published_pids()
                    .with_context(|| format!("clearing stale pids in {}", self.dir.display()))?;
                crate::staging::sweep_staging_temps(&self.dir);
                Ok(file)
            }
            Err(TryLockError::WouldBlock) => Err(match self.classify_held_lock() {
                Holder::SettingUp => self.setup_holds_it(),
                Holder::Running => anyhow!(
                    "{self} is running - stop it first with `{}`",
                    self.build_box_command("stop")
                ),
                Holder::Busy | Holder::Free => self.another_command_holds_it(),
            }),
            Err(TryLockError::Error(e)) => {
                Err(e).with_context(|| format!("locking {}", path.display()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::PID_FILE;
    use crate::state::tests::publish_host_pid;
    use crate::state::{self, resolve_box_ref};
    use crate::sys::TestHome;
    use std::fs::OpenOptions;

    #[test]
    fn graceful_stop_reaches_the_box_control_socket() {
        use std::io::Read as _;

        let dir = tempfile::tempdir().unwrap();
        let bx = BoxRef::from_state_dir(dir.path().join("dev"), dir.path());
        std::fs::create_dir_all(&bx.dir).unwrap();
        let listener =
            terra_platform::local_socket::LocalListener::bind(bx.dir.join(CONTROL_SOCKET)).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0];
            stream.read_exact(&mut request).unwrap();
            request
        });

        bx.request_stop().unwrap();
        assert_eq!(server.join().unwrap(), [terra_protocol::STOP_SIGNAL]);
    }

    /// A VM killed without cleanup leaves host.pid and supervisor.pid behind. Taking the lock
    /// proves no process owns the box, so the files go, or `ls --json` would report the dead
    /// VM's pid while an export or import holds the box.
    #[test]
    fn taking_the_run_lock_clears_a_dead_holders_pids() {
        let _home = TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let b = resolve_box_ref(dir.path());
        std::fs::create_dir_all(b.get_dir()).unwrap();
        for file in [HOST_PID_FILE, SUPERVISOR_PID_FILE] {
            std::fs::write(b.get_dir().join(file), "4242 1\n").unwrap();
        }
        assert!(b.read_vm_process().is_some() && b.read_supervisor_process().is_some());
        let _lock = b.lock_run().unwrap();
        assert_eq!(b.read_vm_process(), None);
        assert_eq!(b.read_supervisor_process(), None);
    }

    /// A boot waits out both another command's exclusive lock and a shared
    /// probe from `terra ls` or `terra stop` within [`LOCK_CONTENTION_GRACE`].
    #[test]
    fn lock_run_outlasts_a_momentary_holder() {
        let _home = TestHome::new();
        for lock in [File::try_lock, File::try_lock_shared] {
            let dir = tempfile::tempdir().unwrap();
            let bx = resolve_box_ref(dir.path());
            std::fs::create_dir_all(bx.get_dir()).unwrap();
            let probe = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(bx.get_dir().join(PID_FILE))
                .unwrap();
            lock(&probe).unwrap();
            let released = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(30));
                drop(probe);
            });
            let acquired = bx.lock_run();
            released.join().unwrap();
            acquired.expect("a momentary holder was taken for a live box");
        }
    }

    /// Only a running VM is there to stop: a setup or a storage export legitimately keeps the box
    /// for minutes, so the refusal then says to wait.
    #[test]
    fn contention_advises_a_stop_only_for_a_running_box() {
        let _home = TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let b = resolve_box_ref(dir.path());
        std::fs::create_dir_all(b.get_dir()).unwrap();

        let lock = b.lock_run().unwrap();
        let refusal = || b.lock_run().expect_err("the box is held").to_string();
        let held = refusal();
        assert!(held.contains("locked by another terra command"), "{held}");
        assert!(!held.contains("dev stop"), "{held}");

        BoxRef::mark_running(&lock).unwrap();
        let running = refusal();
        assert!(running.contains("is running"), "{running}");
        assert!(
            running.contains(&format!("`{}`", b.build_box_command("stop"))),
            "{running}"
        );

        BoxRef::mark_setting_up(&lock).unwrap();
        let setting_up = refusal();
        assert!(setting_up.contains("being set up"), "{setting_up}");
    }

    /// Asking who holds a box must not itself look like holding it: the probe
    /// takes a *shared* lock, so a second probe in flight - `terra ls` beside
    /// the poll loop in `terra stop`, which is a pairing that happens
    /// constantly - still reads the truth. With an exclusive probe each saw the
    /// other and called a stopped box running.
    #[test]
    fn a_probe_in_flight_does_not_make_a_stopped_box_look_running() {
        let _home = TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let b = resolve_box_ref(dir.path());
        std::fs::create_dir_all(b.get_dir()).unwrap();
        std::fs::write(b.get_dir().join(PID_FILE), "").unwrap();

        let in_flight = OpenOptions::new()
            .read(true)
            .open(b.get_dir().join(PID_FILE))
            .unwrap();
        in_flight.try_lock_shared().unwrap();
        assert_eq!(
            b.get_holder().unwrap(),
            Holder::Free,
            "another probe was mistaken for a live holder"
        );
        drop(in_flight);

        let held = b.lock_run().unwrap();
        assert_eq!(b.get_holder().unwrap(), Holder::Busy);
        drop(held);
        assert!(
            b.wait_until_free(Instant::now() + Duration::from_secs(5))
                .unwrap()
        );
        assert_eq!(b.get_holder().unwrap(), Holder::Free);
    }

    /// The lock and the setup mark are one file: taking the lock empties whatever
    /// the last run left, so a mark a killed setup left behind can never make the
    /// next boot read as a setup.
    ///
    /// [`BoxRef::get_holder`] is the whole of the answer, so it is read here rather
    /// than the mark: a mark nobody is holding the lock over is nobody's, which
    /// is what a setup killed between writing it and taking the lock leaves.
    #[test]
    fn the_lock_carries_the_setup_mark_and_taking_it_empties_what_the_last_run_left() {
        let _home = TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let b = resolve_box_ref(dir.path());
        std::fs::create_dir_all(b.get_dir()).unwrap();

        for line in ["", "  ", "nonsense", SETUP_MARK, RUNNING_MARK] {
            std::fs::write(b.get_dir().join(PID_FILE), line).unwrap();
            assert_eq!(
                b.get_holder().unwrap(),
                Holder::Free,
                "{line:?} under no lock"
            );
        }

        let lock = b.lock_run().unwrap();
        assert_eq!(
            b.get_holder().unwrap(),
            Holder::Busy,
            "a previous holder's mark outlived its lock"
        );
        BoxRef::rewrite_in_place(&lock, "running extra").unwrap();
        assert_eq!(b.get_holder().unwrap(), Holder::Busy);

        // Still the same inode being locked, not a fresh file beside it.
        assert!(b.get_dir().join(PID_FILE).exists());
        assert!(b.lock_run().is_err(), "a second run got the same box");

        BoxRef::mark_setting_up(&lock).unwrap();
        assert_eq!(b.get_holder().unwrap(), Holder::SettingUp);

        drop(lock);
        assert!(
            b.wait_until_free(Instant::now() + Duration::from_secs(5))
                .unwrap()
        );
        assert_eq!(b.get_holder().unwrap(), Holder::Free);
    }

    #[test]
    fn publication_requires_a_live_identity_and_a_writable_file() {
        let dir = tempfile::tempdir().unwrap();
        let b = BoxRef::from_state_dir(dir.path().to_owned(), dir.path());
        let lock = b.lock_run().unwrap();
        BoxRef::publish_pid(&lock, std::process::id()).unwrap();
        let original = std::fs::read(b.get_dir().join(PID_FILE)).unwrap();
        assert!(BoxRef::publish_pid(&lock, u32::MAX).is_err());
        assert_eq!(std::fs::read(b.get_dir().join(PID_FILE)).unwrap(), original);
        let readonly = File::open(b.get_dir().join(PID_FILE)).unwrap();
        assert!(BoxRef::publish_pid(&readonly, std::process::id()).is_err());
        assert!(BoxRef::mark_setting_up(&readonly).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn taking_a_run_lock_rejects_symlink_redirection() {
        let directory = tempfile::tempdir().unwrap();
        let box_dir = directory.path().join("box");
        std::fs::create_dir(&box_dir).unwrap();
        let bx = BoxRef::from_state_dir(box_dir, directory.path());
        let redirected = directory.path().join("outside");
        std::fs::write(&redirected, b"original").unwrap();
        crate::sys::symlink_file(&redirected, bx.get_dir().join(PID_FILE)).unwrap();

        assert!(bx.lock_run().is_err());
        assert_eq!(std::fs::read(&redirected).unwrap(), b"original");
        std::fs::remove_file(&redirected).unwrap();
        assert!(bx.lock_run().is_err());
        assert!(!redirected.exists());
    }

    /// `host.pid` names the VM process with its start identity, which round-trips from the host.
    /// A record without a start identity, with trailing words, or with something other than a pid
    /// names no process: signalling `0` reaches the process group.
    #[test]
    fn host_pid_names_the_vm_process_and_invalid_records_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let bx = BoxRef::from_state_dir(dir.path().to_owned(), dir.path());
        let host_pid = bx.get_dir().join(HOST_PID_FILE);
        assert_eq!(bx.read_vm_process(), None, "no host.pid at all");

        publish_host_pid(&bx, std::process::id());
        assert_eq!(
            bx.read_vm_process(),
            Some(ProcessIdentity {
                pid: std::process::id(),
                process_identity: crate::sys::read_process_start_time(std::process::id()),
            })
        );
        for invalid in [
            "",
            "  ",
            "0 1",
            "-1 1",
            "nonsense",
            SETUP_MARK,
            "4242",
            "4242 invalid",
            "4242 7 other",
        ] {
            std::fs::write(&host_pid, invalid).unwrap();
            assert_eq!(bx.read_vm_process(), None, "{invalid:?}");
        }
        std::fs::remove_file(&host_pid).unwrap();
        std::fs::create_dir(&host_pid).unwrap();
        assert_eq!(bx.read_vm_process(), None);
        assert!(bx.clear_published_pids().is_err());
        std::fs::remove_dir(&host_pid).unwrap();
    }

    /// The VM worker holds the run lock writable, so the lock's line holds whatever pid the
    /// worker writes there, while `host.pid` is the supervisor's. With `host.pid` missing or
    /// empty, as while the supervisor spawns the worker, the VM process is still not read from
    /// the line, or a stop would kill whichever process the worker chose.
    #[test]
    fn the_run_lock_line_is_never_read_as_the_vm_process() {
        let dir = tempfile::tempdir().unwrap();
        let bx = BoxRef::from_state_dir(dir.path().to_owned(), dir.path());
        let lock = bx.lock_run().unwrap();
        BoxRef::publish_pid(&lock, std::process::id()).unwrap();
        assert_eq!(bx.read_vm_process(), None);
        for host_pid in ["", "nonsense"] {
            std::fs::write(bx.get_dir().join(HOST_PID_FILE), host_pid).unwrap();
            assert_eq!(bx.read_vm_process(), None, "{host_pid:?}");
        }
    }

    /// The worker can overwrite its lock line. The supervisor still identifies a VM to stop.
    #[test]
    fn a_published_vm_keeps_the_running_state_without_a_mark() {
        let dir = tempfile::tempdir().unwrap();
        let bx = BoxRef::from_state_dir(dir.path().to_owned(), dir.path());
        let lock = bx.lock_run().unwrap();
        BoxRef::mark_running(&lock).unwrap();
        publish_host_pid(&bx, std::process::id());
        for line in ["", "forged by a worker"] {
            BoxRef::rewrite_in_place(&lock, line).unwrap();
            assert_eq!(bx.get_holder().unwrap(), Holder::Running);
        }
    }

    #[test]
    fn supervisor_identity_is_separate_validated_and_cleared_before_boot() {
        let directory = tempfile::tempdir().unwrap();
        let bx = BoxRef::from_state_dir(directory.path().into(), directory.path());
        let _lock = bx.lock_run().unwrap();
        std::fs::write(bx.get_dir().join(HOST_PID_FILE), "42 7").unwrap();
        let supervisor_pid = bx.get_dir().join(SUPERVISOR_PID_FILE);
        std::fs::write(&supervisor_pid, "123 456").unwrap();
        assert_eq!(
            bx.read_supervisor_process(),
            Some(ProcessIdentity {
                pid: 123,
                process_identity: Some(456),
            })
        );
        assert_eq!(bx.read_vm_process().map(|process| process.pid), Some(42));
        for invalid in ["", "123", "123 invalid", "0 456", "123 456 other"] {
            std::fs::write(&supervisor_pid, invalid).unwrap();
            assert_eq!(bx.read_supervisor_process(), None, "{invalid:?}");
        }
        bx.clear_published_pids().unwrap();
        assert!(!supervisor_pid.exists());
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_lock_is_not_a_free_box() {
        let dir = tempfile::tempdir().unwrap();
        let invalid_parent = dir.path().join("file");
        std::fs::write(&invalid_parent, b"not a directory").unwrap();
        let b = BoxRef::from_state_dir(invalid_parent, dir.path());
        assert!(b.get_holder().is_err());
        assert!(b.get_state().is_err());
    }

    /// The lock file is rewritten in place, never renamed over: the run lock
    /// is held on its inode, and a replacement file would hand the next
    /// opener a fresh, unlocked inode while the box stayed locked on the old
    /// one.
    #[test]
    fn marking_a_setup_preserves_the_held_lock() {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let _home = TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let b = resolve_box_ref(dir.path());
        std::fs::create_dir_all(b.get_dir()).unwrap();
        let held = b.lock_run().unwrap();

        // Longer than the mark, so a surviving tail shows.
        BoxRef::rewrite_in_place(&held, "a line longer than the mark").unwrap();
        #[cfg(unix)]
        let identity = |p: &std::path::Path| {
            let meta = std::fs::metadata(p).unwrap();
            (meta.dev(), meta.ino())
        };
        #[cfg(unix)]
        let before = identity(&b.get_dir().join(PID_FILE));

        BoxRef::mark_setting_up(&held).unwrap();
        #[cfg(unix)]
        assert_eq!(
            identity(&b.get_dir().join(PID_FILE)),
            before,
            "the lock file was replaced"
        );
        assert_eq!(
            std::fs::read_to_string(b.get_dir().join(PID_FILE)).unwrap(),
            SETUP_MARK
        );
        assert!(
            b.get_holder().unwrap().holds(),
            "the lock outlived the rewrites"
        );
        drop(held);
    }

    /// What [`BoxRef::setup_holds_it`] says, pinned at the definition that
    /// owns it: it is the one refusal for a box mid-`terra setup`, and
    /// `session` and `cmd::start` both hand it straight to their callers -
    /// which used to assert its wording themselves, so rewording it here broke
    /// two tests that are about neither the wording nor this message.
    #[test]
    fn the_refusal_for_a_box_being_set_up_names_the_setup_and_the_way_to_watch_it() {
        let _home = TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let b = resolve_box_ref(dir.path());

        let refusal = b.setup_holds_it().to_string();
        assert!(refusal.contains("being set up"), "{refusal}");
        assert!(refusal.contains(b.get_name()), "which box: {refusal}");
        assert!(
            refusal.contains(&b.build_box_command("logs")),
            "the way to watch it: {refusal}"
        );
    }

    /// A box boots only once a setup VM succeeded over its root image.
    #[test]
    fn a_box_whose_setup_did_not_finish_is_not_locked_for_a_boot() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::sys::TestHome::new();
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        std::fs::write(bx.get_dir().join(state::RECIPE_FILE), "{}").unwrap();
        let rootfs = bx.get_dir().join(state::ROOTFS_FILE);
        let stamp = bx.get_dir().join(state::SETUP_STAMP);
        let refusal = || {
            bx.lock_finished()
                .expect_err("an unfinished setup must not boot")
                .to_string()
        };

        assert!(refusal().contains(&bx.build_box_command("setup")));
        std::fs::write(&stamp, b"").unwrap();
        assert!(
            refusal().contains(&bx.build_box_command("setup")),
            "stamp without a root image"
        );
        std::fs::remove_file(&stamp).unwrap();
        std::fs::write(&rootfs, b"").unwrap();
        assert!(
            refusal().contains(&bx.build_box_command("setup")),
            "root image without a stamp"
        );
        bx.write_setup_stamp().unwrap();
        bx.lock_finished().unwrap();
    }

    /// A set-up box whose project directory is gone is listed as `gone`, so
    /// booting it is refused the way a box for a typo'd directory is.
    #[test]
    fn a_set_up_box_whose_project_directory_is_gone_is_not_locked_for_a_boot() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::sys::TestHome::new();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let bx = BoxRef::resolve(&project, "dev").unwrap();
        bx.write_finished_setup("{}");
        std::fs::remove_dir(&project).unwrap();

        let refusal = bx
            .lock_finished()
            .expect_err("a box without its project directory must not boot")
            .to_string();

        assert!(
            refusal.contains(&project.display().to_string()),
            "{refusal}"
        );
    }

    /// Every command that takes the lock clears what a killed one staged, `storage prune` too.
    #[test]
    fn taking_the_lock_removes_what_a_killed_command_staged() {
        let _home = TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let b = resolve_box_ref(dir.path());
        std::fs::create_dir_all(b.get_dir()).unwrap();
        let staged = b.get_dir().join(".terra-stage.0.4242.tmp");
        std::fs::write(&staged, "image").unwrap();
        let _lock = b.lock_run().unwrap();
        assert!(!staged.exists());
    }

    /// Locking a box creates its state directory, so a box nobody set up is
    /// reported as unheld instead of being locked into existence.
    #[test]
    fn a_box_with_no_state_is_not_locked_into_existence() {
        let _home = TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let b = resolve_box_ref(dir.path());
        assert!(b.lock_if_present().unwrap().is_none());
        assert!(!b.get_dir().exists(), "asking created the box");

        std::fs::create_dir_all(b.get_dir()).unwrap();
        let held = b
            .lock_if_present()
            .unwrap()
            .expect("a box with state is locked");
        assert!(b.lock_run().is_err(), "the lock was not held");
        drop(held);
    }

    /// A box for a project directory that does not exist is refused before the
    /// lock creates its state directory: that directory would carry no origin
    /// label, so `ls --all` and a bare `prune` could not find it.
    #[test]
    fn a_box_for_a_missing_project_is_not_locked_into_existence() {
        let _home = TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let b = resolve_box_ref(&dir.path().join("missing"));
        assert!(b.lock_unless_gone().is_err());
        assert!(!b.get_dir().exists(), "the refusal created the box");
    }
}
