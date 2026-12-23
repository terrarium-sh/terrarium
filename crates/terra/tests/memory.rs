//! Native-hypervisor demand-memory regression.

#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const MIB_KIB: u64 = 1024;
const SAMPLE_INTERVAL: Duration = Duration::from_millis(200);
const MEMORY_SETTLE_TIMEOUT: Duration = Duration::from_secs(15);
/// The agent trims guest memory once a minute; a full reporting sweep can take another half
/// minute.
const TRIM_TIMEOUT: Duration = Duration::from_secs(120);

struct RunningBox {
    terra: PathBuf,
    home: PathBuf,
    project: PathBuf,
    _temp: tempfile::TempDir,
}

impl RunningBox {
    fn run(&self, args: &[&str]) -> String {
        let output = run_command(&self.terra, &self.home, args, Duration::from_secs(30));
        let stdout = String::from_utf8_lossy_owned(output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "terra command {args:?} exited {:?}: {stderr}",
            output.status.code()
        );
        stdout
    }

    fn exec(&self, args: &[&str]) -> String {
        let mut command = vec![
            "mem",
            "exec",
            "-T",
            "--agent-timeout",
            "15",
            "--project",
            self.project.to_str().unwrap(),
            "--",
        ];
        command.extend_from_slice(args);
        self.run(&command)
    }

    fn logs(&self) -> String {
        let project = self.project.to_str().unwrap();
        let output = run_command(
            &self.terra,
            &self.home,
            &["logs", "--project", project],
            Duration::from_secs(10),
        );
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    }
}

impl Drop for RunningBox {
    fn drop(&mut self) {
        let project = self.project.to_str().unwrap();
        let _ = run_command(
            &self.terra,
            &self.home,
            &["stop", "-t", "5", "--project", project],
            Duration::from_secs(10),
        );
    }
}

fn run_command(terra: &Path, home: &Path, args: &[&str], timeout: Duration) -> Output {
    let mut child = Command::new(terra)
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("RUST_LOG")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("running terra {args:?}: {error}"));
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().expect("collecting terra output"),
            Ok(None) if started.elapsed() < timeout => thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                let _ = child.kill();
                let output = child
                    .wait_with_output()
                    .expect("collecting timed-out terra output");
                panic!(
                    "terra command {args:?} exceeded {} seconds:\n{}{}",
                    timeout.as_secs(),
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            Err(error) => panic!("waiting for terra {args:?}: {error}"),
        }
    }
}

fn vm_pid(running: &RunningBox) -> u32 {
    let project = running.project.to_str().unwrap();
    let listing = running.run(&["ls", "--tsv", "--project", project]);
    let files = listing
        .lines()
        .find_map(|line| line.split('\t').nth(3))
        .unwrap_or_else(|| panic!("`terra ls --tsv` did not report box files:\n{listing}"));
    std::fs::read_to_string(Path::new(files).join("terra.pid"))
        .unwrap_or_else(|error| panic!("reading {files}/terra.pid: {error}"))
        .split_whitespace()
        .next()
        .expect("pid field")
        .parse()
        .unwrap_or_else(|error| panic!("parsing {files}/terra.pid: {error}"))
}

/// The VM process's host memory. On macOS, guest-touched pages show in
/// `phys_footprint` but not in the `resident_size` sysinfo reports.
#[cfg(target_os = "macos")]
#[allow(unsafe_code, reason = "proc_pid_rusage has no safe binding here")]
fn host_memory_kib(pid: u32) -> std::io::Result<u64> {
    let pid = i32::try_from(pid).map_err(|_| std::io::Error::other("VM pid out of range"))?;
    let mut usage = std::mem::MaybeUninit::<libc::rusage_info_v4>::uninit();
    // SAFETY: `proc_pid_rusage` initializes the buffer it is given.
    let result =
        unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, usage.as_mut_ptr().cast()) };
    if result != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the call above succeeded, so the buffer is initialized.
    Ok(unsafe { usage.assume_init() }.ri_phys_footprint / 1024)
}

#[cfg(not(target_os = "macos"))]
fn host_memory_kib(pid: u32) -> std::io::Result<u64> {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

    let pid = Pid::from_u32(pid);
    let mut system = System::new().map_err(std::io::Error::other)?;
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing().with_memory(),
    );
    system
        .process(pid)
        .map(|process| process.memory() / 1024)
        .ok_or_else(|| std::io::Error::other("VM process is absent"))
}

fn wait_for_memory(
    running: &RunningBox,
    pid: u32,
    description: &str,
    timeout: Duration,
    mut predicate: impl FnMut(u64) -> bool,
) -> u64 {
    let started = Instant::now();
    let mut samples = Vec::new();
    loop {
        match host_memory_kib(pid) {
            Ok(kib) => {
                samples.push(kib.to_string());
                if predicate(kib) {
                    return kib;
                }
            }
            Err(error) => samples.push(format!("error: {error}")),
        }
        assert!(
            started.elapsed() < timeout,
            "{description} after {} seconds; host memory samples (KiB): {samples:?}\nbox logs:\n{}",
            timeout.as_secs(),
            running.logs()
        );
        thread::sleep(SAMPLE_INTERVAL);
    }
}

fn wait_for_idle_memory(running: &RunningBox, pid: u32) -> u64 {
    let mut previous = 0;
    let mut settled_since = Instant::now();
    wait_for_memory(
        running,
        pid,
        "idle demand-backed host memory did not settle below 512 MiB",
        MEMORY_SETTLE_TIMEOUT,
        |kib| {
            if kib.abs_diff(previous) > 16 * MIB_KIB {
                previous = kib;
                settled_since = Instant::now();
            }
            kib < 512 * MIB_KIB && settled_since.elapsed() >= Duration::from_secs(3)
        },
    )
}

/// Terra picks the page size of a booted guest's RAM (`hg` or `nh`) by the host's free huge pages,
/// and never leaves it to the host's own setting.
#[cfg(target_os = "linux")]
fn assert_guest_memory_page_size_is_chosen(pid: u32) {
    let guest_memory_size = 2048 * MIB_KIB;
    let smaps = std::fs::read_to_string(format!("/proc/{pid}/smaps")).unwrap();
    let guest_memory_flags = smaps
        .lines()
        .skip_while(|line| {
            let mut fields = line.split_ascii_whitespace();
            fields.next() != Some("Size:")
                || fields.next() != Some(guest_memory_size.to_string().as_str())
        })
        .find(|line| line.starts_with("VmFlags:"))
        .expect("guest memory mapping");
    assert!(
        guest_memory_flags
            .split_ascii_whitespace()
            .any(|flag| flag == "hg" || flag == "nh"),
        "{guest_memory_flags}"
    );
}

/// Sets up and starts a 2 GiB box named `mem` in a fresh home and project.
fn start_memory_box() -> RunningBox {
    let terra = std::env::var_os("TERRA_BIN")
        .map_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_terra")), PathBuf::from);
    assert!(
        terra.exists(),
        "terra binary not found: {}",
        terra.display()
    );

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("h");
    let project = temp.path().join("p");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir(home.join(".terra")).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    let recipe = project.join("mem.yaml");
    std::fs::write(
        &recipe,
        "hw: {cpus: 2, mem_mib: 2048}\nworkload:\n  run: 'while :; do sleep 60; done'\n",
    )
    .unwrap();

    let recipe_path = recipe.to_str().unwrap();
    let project_path = project.to_str().unwrap();
    let setup = run_command(
        &terra,
        &home,
        &[
            recipe_path,
            "setup",
            "--trust-recipe",
            "--project",
            project_path,
        ],
        Duration::from_mins(1),
    );
    assert!(
        setup.status.success(),
        "setting up memory box failed:\n{}{}",
        String::from_utf8_lossy(&setup.stdout),
        String::from_utf8_lossy(&setup.stderr)
    );

    let running = RunningBox {
        terra,
        home,
        project: project.clone(),
        _temp: temp,
    };
    running.run(&["mem", "-d", "--project", project_path]);
    running.exec(&["true"]);
    running
}

#[test]
#[ignore = "boots a real 2 GiB microVM and requires a native hypervisor: cargo test -p terra --test memory -- --ignored"]
fn guest_memory_grows_and_shrinks_with_its_working_set() {
    let running = start_memory_box();
    let command_line = running.exec(&["cat", "/proc/cmdline"]);
    for flag in [
        "init_on_alloc=1",
        "init_on_free=0",
        "rcupdate.rcu_expedited=1",
    ] {
        assert!(
            command_line
                .split_ascii_whitespace()
                .any(|word| word == flag),
            "missing {flag} in guest command line: {command_line}"
        );
    }
    let reporting_order = running.exec(&[
        "cat",
        "/sys/module/page_reporting/parameters/page_reporting_order",
    ]);
    assert_eq!(
        reporting_order.trim(),
        "9",
        "guest reports free memory in 2 MiB blocks, the host huge page"
    );
    let compaction_proactiveness = running.exec(&["cat", "/proc/sys/vm/compaction_proactiveness"]);
    assert_eq!(
        compaction_proactiveness.trim(),
        "0",
        "guest kernel compacts, but only when the agent asks"
    );

    let rcu_expedited = running.exec(&["cat", "/sys/kernel/rcu_expedited"]);
    assert_eq!(
        rcu_expedited.trim(),
        "0",
        "only the boot expedites RCU grace periods"
    );

    let pid = vm_pid(&running);
    let initial = wait_for_memory(
        &running,
        pid,
        "initial demand-backed host memory did not settle below 512 MiB",
        MEMORY_SETTLE_TIMEOUT,
        |kib| kib < 512 * MIB_KIB,
    );

    #[cfg(target_os = "linux")]
    assert_guest_memory_page_size_is_chosen(pid);

    for cycle in 1..=2 {
        let before = wait_for_idle_memory(&running, pid);
        running.exec(&[
            "dd",
            "if=/dev/zero",
            "of=/dev/shm/terra-memory-test",
            "bs=1M",
            "count=256",
        ]);
        let grown = wait_for_memory(
            &running,
            pid,
            &format!("host memory did not grow by 128 MiB from {before} KiB in cycle {cycle}"),
            MEMORY_SETTLE_TIMEOUT,
            |kib| kib >= before + 128 * MIB_KIB,
        );
        running.exec(&["rm", "-f", "/dev/shm/terra-memory-test"]);
        let shrunk = wait_for_memory(
            &running,
            pid,
            &format!("host memory did not release 128 MiB in cycle {cycle}"),
            MEMORY_SETTLE_TIMEOUT,
            |kib| kib + 128 * MIB_KIB <= grown,
        );
        println!(
            "cycle {cycle}: initial={initial} KiB, before={before} KiB, grown={grown} KiB, shrunk={shrunk} KiB"
        );
        assert!(
            grown >= before + 128 * MIB_KIB && shrunk + 128 * MIB_KIB <= grown,
            "cycle {cycle} did not grow then shrink: before={before} KiB, grown={grown} KiB, shrunk={shrunk} KiB, initial={initial} KiB"
        );
    }
}

/// The cache of a file read once and then left alone is not working set: the agent's periodic
/// trim drops it from the guest, so its memory returns to the host while the file stays.
#[test]
#[ignore = "boots a real 2 GiB microVM and requires a native hypervisor: cargo test -p terra --test memory -- --ignored"]
fn cold_file_cache_returns_to_the_host() {
    let running = start_memory_box();
    let pid = vm_pid(&running);
    let cached_file = "/tmp/terra-memory-cache-test";
    let before = wait_for_idle_memory(&running, pid);
    running.exec(&[
        "sh",
        "-c",
        &format!(
            "dd if=/dev/zero of={cached_file} bs=1M count=256 && sync && cat {cached_file} >/dev/null"
        ),
    ]);
    let grown = wait_for_memory(
        &running,
        pid,
        &format!("host memory did not grow by 128 MiB from {before} KiB while caching a file"),
        MEMORY_SETTLE_TIMEOUT,
        |kib| kib >= before + 128 * MIB_KIB,
    );
    let trimmed = wait_for_memory(
        &running,
        pid,
        "host memory did not release 128 MiB of cold file cache",
        TRIM_TIMEOUT,
        |kib| kib + 128 * MIB_KIB <= grown,
    );
    println!("cached file: before={before} KiB, grown={grown} KiB, trimmed={trimmed} KiB");
    assert_eq!(
        running.exec(&["stat", "-c", "%s", cached_file]).trim(),
        (256 * 1024 * 1024).to_string()
    );
}

/// Free memory scattered in single pages between live ones never forms a block free page
/// reporting returns, so once such memory grows the agent's trim compacts: deleting one of two
/// page-interleaved tmpfs files must start a compaction within a trim. Whether the compaction
/// then frees whole blocks depends on where the kernel placed the pages - it returned about
/// 180 MiB in two of three runs and almost nothing in the rest, where a second compaction moved
/// nothing either - so the test pins the trigger, not the kernel's result.
#[test]
#[ignore = "boots a real 2 GiB microVM and requires a native hypervisor: cargo test -p terra --test memory -- --ignored"]
fn fragmented_free_memory_starts_a_compaction() {
    let running = start_memory_box();
    running.exec(&[
        "awk",
        r#"BEGIN { page = sprintf("%4096s", ""); for (i = 0; i < 60000; i++) {
            printf "%s", page > "/dev/shm/freed"; fflush("/dev/shm/freed");
            printf "%s", page > "/dev/shm/kept"; fflush("/dev/shm/kept") } }"#,
    ]);
    let scanned_before = read_compaction_scanned_pages(&running);
    running.exec(&["rm", "/dev/shm/freed"]);
    let started = Instant::now();
    while read_compaction_scanned_pages(&running) == scanned_before {
        assert!(
            started.elapsed() < TRIM_TIMEOUT,
            "the agent did not compact within {} seconds of fragmenting free memory",
            TRIM_TIMEOUT.as_secs()
        );
        thread::sleep(Duration::from_secs(2));
    }
}

fn read_compaction_scanned_pages(running: &RunningBox) -> u64 {
    running
        .exec(&[
            "awk",
            "/^compact_migrate_scanned /{print $2}",
            "/proc/vmstat",
        ])
        .trim()
        .parse()
        .unwrap()
}
