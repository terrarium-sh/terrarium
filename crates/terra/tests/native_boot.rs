//! Portable release acceptance through the host's native hypervisor.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::assert_matches;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

struct BoxFixture {
    name: &'static str,
    terra: PathBuf,
    project: PathBuf,
    home: PathBuf,
    directory: tempfile::TempDir,
}

impl BoxFixture {
    fn new(name: &'static str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path().join("project");
        let home = directory.path().join("home");
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(home.join(".terra")).unwrap();
        Self {
            name,
            terra: std::env::var_os("TERRA_BIN")
                .map_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_terra")), PathBuf::from),
            project,
            home,
            directory,
        }
    }

    fn command(&self, target: &str, arguments: &[&str]) -> Command {
        let mut command = Command::new(&self.terra);
        command
            .arg("--project")
            .arg(&self.project)
            .arg(target)
            .args(arguments)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env_remove("RUST_LOG")
            .stdin(Stdio::null());
        command
    }

    fn run(&self, target: &str, arguments: &[&str]) -> (ExitStatus, String) {
        let output = tempfile::NamedTempFile::new_in(self.directory.path()).unwrap();
        let mut child = self
            .command(target, arguments)
            .stdout(output.as_file().try_clone().unwrap())
            .stderr(output.as_file().try_clone().unwrap())
            .spawn()
            .expect("starting terra");
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return (status, std::fs::read_to_string(output.path()).unwrap());
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                let diagnostics = self.diagnostics();
                let cleanup = self.force_remove();
                panic!(
                    "terra {target} {arguments:?} timed out:\n{}\nguest diagnostics:\n{diagnostics}\ncleanup:\n{cleanup}",
                    std::fs::read_to_string(output.path()).unwrap(),
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn state_dir(&self) -> Option<PathBuf> {
        std::fs::read_dir(self.home.join(".terra/box"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|project| project.path().join(self.name))
            .find(|directory| directory.is_dir())
    }

    fn diagnostics(&self) -> String {
        self.state_dir()
            .and_then(|directory| {
                std::fs::read_to_string(directory.join("runtime-logs/diagnostics.log")).ok()
            })
            .unwrap_or_default()
    }

    fn force_remove(&self) -> String {
        let output = self
            .command(self.name, &["rm", "--force", "-t", "0"])
            .output();
        match output {
            Ok(output) => format!(
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
            Err(error) => format!("could not remove timed-out VM: {error}"),
        }
    }

    fn setup(&self, recipe: &serde_json::Value) -> String {
        let path = self.directory.path().join(format!("{}.yaml", self.name));
        std::fs::write(&path, yaml_serde::to_string(recipe).unwrap()).unwrap();
        self.require_success(path.to_str().unwrap(), &["setup"])
    }

    fn successful(&self, arguments: &[&str]) -> String {
        self.require_success(self.name, arguments)
    }

    fn require_success(&self, target: &str, arguments: &[&str]) -> String {
        let (status, output) = self.run(target, arguments);
        if !status.success() {
            let (_, mut diagnostics) = self.run(self.name, &["logs"]);
            diagnostics.push_str(&self.diagnostics());
            panic!("terra {target} {arguments:?}: {status}\n{output}\n{diagnostics}");
        }
        output
    }
}

impl Drop for BoxFixture {
    fn drop(&mut self) {
        let _ = self.run(self.name, &["stop", "-t", "5"]);
    }
}

#[test]
#[ignore = "requires a release binary and usable KVM, Hypervisor.framework, or WHP"]
fn bake_hook_output_uses_the_console_and_agent_diagnostics_use_the_log() {
    let fixture = BoxFixture::new("bake");
    let recipe_json = serde_json::json!({
        "hw": {"cpus": 1, "mem_mib": 256},
        "setup": {"run": ["echo BAKE_STDOUT; echo BAKE_STDERR >&2"]}
    });
    let output = fixture.setup(&recipe_json);
    assert!(output.contains("BAKE_STDOUT"), "{output}");
    assert!(output.contains("BAKE_STDERR"), "{output}");
    let diagnostics = fixture.diagnostics();
    assert!(
        diagnostics.contains("boot_stage=boot_plan_received"),
        "{diagnostics}"
    );
    assert!(!diagnostics.contains("BAKE_STDOUT"), "{diagnostics}");
    assert!(!diagnostics.contains("BAKE_STDERR"), "{diagnostics}");
    assert!(
        !output.contains("boot_stage=boot_plan_received"),
        "{output}"
    );
}

#[test]
#[ignore = "requires a release binary and usable KVM, Hypervisor.framework, or WHP"]
fn native_boot_executes_shell() {
    for cpus in [1, 2] {
        let fixture = BoxFixture::new("native");
        let recipe_json = serde_json::json!({
            "hw": {"cpus": cpus, "mem_mib": 256},
            "workload": {"run": "exec /bin/sleep 300"}
        });
        fixture.setup(&recipe_json);
        fixture.successful(&["-d"]);
        let output = fixture.successful(&[
            "exec",
            "--",
            "/bin/sh",
            "-ec",
            &format!(
                r#"test "$(nproc)" = {cpus}
                vsocks=0
                for device in /sys/bus/virtio/devices/*/device; do
                    if test "$(cat "$device")" = 0x0013; then vsocks=$((vsocks + 1)); fi
                done
                test "$vsocks" = 1
                test ! -e /sys/class/net/eth0
                test ! -e /dev/terra-agent-control
                test ! -e /dev/terra-network-control
                sleep 1
                echo BOOT_SHELL_OK"#,
            ),
        ]);
        assert!(
            output.contains("BOOT_SHELL_OK"),
            "{cpus}-CPU guest did not produce the shell marker:\n{output}\nguest diagnostics:\n{}",
            fixture.diagnostics()
        );
        fixture.successful(&["stop"]);
    }
}

#[test]
#[ignore = "requires a release binary and usable KVM, Hypervisor.framework, or WHP"]
fn native_boot_shares_host_changes_between_running_boxes() {
    let writer = BoxFixture::new("native");
    let reader = BoxFixture::new("native");
    let shared = writer.directory.path().join("shared");
    std::fs::create_dir(&shared).unwrap();
    std::fs::write(shared.join("value"), "initial").unwrap();
    for (fixture, readonly) in [(&writer, false), (&reader, true)] {
        let recipe_json = serde_json::json!({
            "hw": {"cpus": 2, "mem_mib": 256},
            "workload": {
                "mounts": [format!("{}:/shared:{}", shared.display(), if readonly { "ro" } else { "rw" })],
                "run": "exec /bin/sleep 300"
            }
        });
        fixture.setup(&recipe_json);
        fixture.successful(&["-d"]);
    }
    reader.successful(&[
        "exec",
        "--",
        "sh",
        "-ec",
        "test \"$(cat /shared/value)\" = initial; test ! -e /shared/new",
    ]);
    for generation in 0..8 {
        let value = format!("host-{generation}");
        std::fs::write(shared.join("replacement"), &value).unwrap();
        std::fs::rename(shared.join("replacement"), shared.join("value")).unwrap();
        std::fs::write(shared.join("new"), &value).unwrap();
        reader.successful(&[
            "exec",
            "--",
            "sh",
            "-ec",
            &format!(
                "test \"$(cat /shared/value)\" = {value}; test \"$(cat /shared/new)\" = {value}"
            ),
        ]);
        writer.successful(&[
            "exec",
            "--",
            "sh",
            "-ec",
            "printf guest > /shared/value; rm /shared/new; sync",
        ]);
        reader.successful(&[
            "exec", "--", "sh", "-ec",
            "test \"$(cat /shared/value)\" = guest; test ! -e /shared/new; if echo forbidden > /shared/value; then exit 1; fi",
        ]);
        assert_eq!(
            std::fs::read_to_string(shared.join("value")).unwrap(),
            "guest"
        );
        assert!(!shared.join("new").exists());
    }
    writer.successful(&["stop"]);
    reader.successful(&["exec", "--", "cat", "/shared/value"]);
    reader.successful(&["stop"]);
}

#[test]
#[ignore = "requires a release binary and usable KVM, Hypervisor.framework, or WHP"]
fn native_boot_runs_rootless_podman_on_a_private_disk() {
    run_rootless_podman_on_a_private_disk(None);
}

#[test]
#[ignore = "requires a release binary and usable KVM, Hypervisor.framework, or WHP"]
fn native_boot_runs_rootless_podman_with_slirp4netns_on_a_private_disk() {
    run_rootless_podman_on_a_private_disk(Some("slirp4netns"));
}

fn run_rootless_podman_on_a_private_disk(network: Option<&str>) {
    let fixture = BoxFixture::new("native");
    let allowed = TcpListener::bind("127.0.0.1:0").unwrap();
    allowed.set_nonblocking(true).unwrap();
    let allowed_port = allowed.local_addr().unwrap().port();
    let denied = TcpListener::bind("127.0.0.1:0").unwrap();
    denied.set_nonblocking(true).unwrap();
    let denied_port = denied.local_addr().unwrap().port();
    let readonly = fixture.directory.path().join("readonly");
    std::fs::create_dir(&readonly).unwrap();
    std::fs::write(readonly.join("seed"), "HOST_SEED").unwrap();
    let large_body = vec![b'L'; 128 * 1024];
    std::fs::write(readonly.join("large"), &large_body).unwrap();
    let packages = if network.is_some() {
        " slirp4netns"
    } else {
        ""
    };
    let network_option = network.map_or(String::new(), |network| format!("--network={network} "));
    let helper_logging = if std::env::var_os("TERRA_SLIRP_DEBUG").is_some() {
        r#"case "${1:-}" in
--help|--version|-h|-v) exec /usr/bin/slirp4netns.real "$@" ;;
esac
export SLIRP_DEBUG=call,misc G_MESSAGES_DEBUG=all
exec >>/tmp/terra-slirp-helper.log 2>&1
"#
    } else {
        ""
    };
    let helper_wrapper = if network.is_some() {
        format!(
            r#"mv /usr/bin/slirp4netns /usr/bin/slirp4netns.real
cat > /usr/bin/slirp4netns <<'SLIRP_WRAPPER'
#!/bin/sh
{helper_logging}exec /usr/bin/slirp4netns.real "$@" 2>>/tmp/terra-slirp-helper.log
SLIRP_WRAPPER
chmod 755 /usr/bin/slirp4netns
"#
        )
    } else {
        String::new()
    };
    let setup_run = format!(
        r"set -e
apk add --no-cache podman fuse-overlayfs{packages}
{helper_wrapper}d=/home/terri/rootfs
mkdir -p $d/bin $d/lib $d/etc $d/dev $d/proc $d/sys $d/tmp
chmod 1777 $d/tmp
cp -a /bin/busybox $d/bin
cp -aL /lib/* $d/lib
ln -s busybox $d/bin/sh
ln -s busybox $d/bin/sleep
ln -s busybox $d/bin/wget
tar -C $d -cf /home/terri/rootfs.tar .
rm -rf $d
chown 1000:1000 /home/terri/rootfs.tar"
    );
    let doas_denied = include_str!("../../../acceptance/guest/doas-denied.sh");
    let script = format!(
        r#"network_diagnostics() {{
status=$?
if test "$status" -eq 0; then return; fi
echo GUEST_RESOLVER
cat /etc/resolv.conf
if podman container exists rootless; then
echo CONTAINER_RESOLVER
podman exec rootless /bin/busybox cat /etc/resolv.conf || :
echo CONTAINER_NETWORK
podman inspect --format '{{{{.NetworkSettings}}}}' rootless || :
echo PODMAN_NETWORK_MODE
podman inspect --format '{{{{.HostConfig.NetworkMode}}}}' rootless || :
echo CONTAINER_NETNS
podman exec rootless /bin/busybox readlink /proc/self/ns/net || :
container_pid="$(podman inspect --format '{{{{.State.Pid}}}}' rootless)"
readlink /proc/"$container_pid"/ns/net || :
echo HELPER_PROCESSES
for process in /proc/[0-9]*; do
process_name="$(cat "$process/comm" 2>/dev/null)" || continue
case "$process_name" in slirp4netns*|conmon)
echo "$process $process_name"
/bin/busybox tr '\0' ' ' < "$process/cmdline" || :
echo
readlink "$process/ns/net" || :
ls -l "$process/fd" || :
if test -f "$process/fd/2"; then cat "$process/fd/2" 2>/dev/null || :; fi
;; esac
done
echo SLIRP_HELPER_STDERR
cat /tmp/terra-slirp-helper.log 2>/dev/null || :
echo CONTAINER_ADDRESSES
podman exec rootless /bin/busybox ip address || :
echo CONTAINER_ROUTES
podman exec rootless /bin/busybox ip route || :
echo GUEST_LOOKUP
/bin/busybox timeout 8 /bin/busybox nslookup gate.test || :
echo CONTAINER_LOOKUP
podman exec rootless /bin/busybox timeout 8 /bin/busybox nslookup gate.test 10.0.2.3 || :
fi
return "$status"
}}
trap network_diagnostics EXIT
test "$(id -u)" = 1000
test "$(stat -c %u /dev/net/tun)" = 0
test "$(stat -c %a /dev/net/tun)" = 666
test "$(stat -c '%u:%a' "$XDG_RUNTIME_DIR")" = 1000:700
test "$(stat -f -c %T /run)" = tmpfs
test ! -e "$XDG_RUNTIME_DIR/previous-boot"
touch "$XDG_RUNTIME_DIR/previous-boot"
test "$(podman info --format '{{{{.Host.CgroupManager}}}}')" = cgroupfs
if podman container exists rootless; then
test "$(podman inspect --format '{{{{.State.Status}}}}' rootless)" = exited
podman rm rootless
echo PODMAN_STORAGE_REUSED
else
podman import "$HOME/rootfs.tar" local
fi
podman run {network_option}-d --name rootless --volume /readonly:/readonly:ro local sleep 60
container_id="$(podman ps -aq --filter name=rootless)"
test -n "$container_id"
test -d /podman/containers/storage
test "$(podman exec rootless wget -q -T 10 -O - http://gate.test:{allowed_port}/)" = HOST_NETWORK
podman exec rootless wget -q -T 10 -O /tmp/large http://gate.test:{allowed_port}/
podman exec rootless /bin/busybox cmp /readonly/large /tmp/large
if podman exec rootless wget -q -T 10 -O /dev/null http://blocked.test:{denied_port}/; then exit 1; fi
if podman exec rootless wget -q -T 10 -O /dev/null http://169.254.169.254/; then exit 1; fi
test "$(podman exec rootless /bin/busybox cat /readonly/seed)" = HOST_SEED
if podman exec rootless sh -c 'echo nope > /readonly/new-file'; then exit 1; fi
podman stop rootless
test "$container_id" = "$(podman ps -aq --filter name=rootless --filter status=exited)"
{doas_denied}
echo ROOTLESS_PODMAN_OK"#
    );
    let recipe_json = serde_json::json!({
        "env": {"XDG_DATA_HOME": "/podman"},
        "setup": {"network": {"mode": "unrestricted-public"}, "run": [setup_run]},
        "volumes": [{"name": "podman", "guest": "/podman", "size_mib": 256}],
        "workload": {
            "network": {
                "mode": "unrestricted-public",
                "allow": [format!("gate.test:{allowed_port}")],
                "hosts": [
                    {"name": "gate.test", "addr": "HOST_LOOPBACK"},
                    {"name": "blocked.test", "addr": "HOST_LOOPBACK"}
                ]
            },
            "mounts": [format!("{}:/readonly:ro", readonly.display())],
            "run": format!("set -ex\n{script}")
        }
    });
    fixture.setup(&recipe_json);
    for boot in 0..2 {
        let server = allowed.try_clone().unwrap();
        let response_body = large_body.clone();
        let response = std::thread::spawn(move || {
            serve_request(&server, b"HOST_NETWORK");
            serve_request(&server, &response_body);
        });
        let output = fixture.successful(&["--foreground"]);
        response.join().unwrap();
        assert!(output.contains("ROOTLESS_PODMAN_OK"), "{output}");
        assert_eq!(
            output.contains("PODMAN_STORAGE_REUSED"),
            boot == 1,
            "{output}"
        );
    }
    assert_matches!(
        denied.accept(),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock,
        "guest reached an ungranted host-loopback service"
    );
    let logs = fixture.successful(&["logs"]);
    assert!(
        logs.contains("egress: blocked") && logs.contains("169.254.169.254"),
        "metadata denial absent from logs:\n{logs}"
    );
}

fn serve_request(listener: &TcpListener, body: &[u8]) {
    let deadline = Instant::now() + Duration::from_mins(1);
    loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut request = [0; 4096];
                assert!(stream.read(&mut request).unwrap() > 0);
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(header.as_bytes()).unwrap();
                stream.write_all(body).unwrap();
                return;
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "guest did not connect to host");
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => panic!("accepting guest connection: {error}"),
        }
    }
}

#[test]
#[ignore = "requires a release binary, a file-events probe or Zig, and usable KVM, Hypervisor.framework, or WHP"]
fn native_boot_forwards_shared_file_events() {
    let writer = BoxFixture::new("native");
    let reader = BoxFixture::new("native");
    let shared = writer.directory.path().join("shared");
    std::fs::create_dir(&shared).unwrap();
    let probe = shared.join("probe");
    prepare_file_events_probe(&probe);
    for (fixture, readonly) in [(&writer, false), (&reader, true)] {
        let recipe_json = serde_json::json!({
            "workload": {
                "mounts": [format!("{}:/shared:{}", shared.display(), if readonly { "ro" } else { "rw" })],
                "run": "exec /bin/sleep 300"
            }
        });
        fixture.setup(&recipe_json);
        fixture.successful(&["-d"]);
    }
    std::fs::create_dir(shared.join("nested")).unwrap();
    for (index, (name, expected)) in [
        ("value", "host"),
        ("value", "atomic"),
        ("value", "guest"),
        ("created", "new"),
        ("created", "absent"),
        ("nested/value", "nested"),
        ("value", "resumed"),
    ]
    .into_iter()
    .enumerate()
    {
        if index == 0 {
            std::fs::write(shared.join(name), "initial").unwrap();
        }
        let (parent, basename) = name.rsplit_once('/').unwrap_or(("", name));
        reader.successful(&["exec", "--", "rm", "-f", "/tmp/event-ready"]);
        std::thread::scope(|scope| {
            let probe = scope.spawn(|| {
                reader.successful(&[
                    "exec",
                    "--",
                    "/shared/probe",
                    &format!("/shared/{parent}"),
                    basename,
                    "/tmp/event-ready",
                    expected,
                ])
            });
            reader.successful(&["exec", "--", "sh", "-ec", "for i in $(seq 1 100); do test ! -e /tmp/event-ready || exit 0; sleep .1; done; exit 1"]);
            match index {
                0 | 3 | 5 => std::fs::write(shared.join(name), expected).unwrap(),
                1 => {
                    std::fs::write(shared.join("replacement"), expected).unwrap();
                    std::fs::rename(shared.join("replacement"), shared.join(name)).unwrap();
                }
                2 => {
                    assert_guest_write_notifies_host(&writer, &shared);
                }
                4 => std::fs::remove_file(shared.join(name)).unwrap(),
                6 => {
                    for value in 0..10_000 {
                        std::fs::write(shared.join("flood"), value.to_string()).unwrap();
                    }
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while !probe.is_finished() && Instant::now() < deadline {
                        std::fs::write(shared.join(name), expected).unwrap();
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
                _ => unreachable!(),
            }
            let output = probe.join().unwrap();
            assert!(output.contains("FILE_EVENTS_OK"), "{output}");
        });
    }
    assert_eq!(
        std::fs::read_to_string(shared.join("value")).unwrap(),
        "resumed"
    );
    writer.successful(&["stop"]);
    reader.successful(&["stop"]);
}

fn prepare_file_events_probe(probe: &std::path::Path) {
    if let Some(prebuilt) = std::env::var_os("TERRA_FILE_EVENTS_PROBE") {
        std::fs::copy(prebuilt, probe).unwrap();
    } else {
        let status = Command::new("zig")
            .args([
                "cc",
                "-target",
                &format!("{}-linux-musl", std::env::consts::ARCH),
                "-static",
                "-O2",
                "-o",
            ])
            .arg(probe)
            .arg(
                std::env::var_os("TERRA_TEST_ASSETS")
                    .map_or_else(
                        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/assets"),
                        PathBuf::from,
                    )
                    .join("file_events_probe.c"),
            )
            .status()
            .unwrap();
        assert!(status.success());
    }
}

fn assert_guest_write_notifies_host(writer: &BoxFixture, shared: &std::path::Path) {
    use notify::Watcher as _;
    let (sender, receiver) = std::sync::mpsc::channel();
    let mut watcher = notify::recommended_watcher(sender).unwrap();
    watcher
        .watch(shared, notify::RecursiveMode::Recursive)
        .unwrap();
    writer.successful(&["exec", "--", "sh", "-ec", "printf guest > /shared/value"]);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let event = receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap()
            .unwrap();
        if !matches!(event.kind, notify::EventKind::Access(_))
            && event.paths.iter().any(|path| path.ends_with("value"))
        {
            break;
        }
    }
}

#[test]
#[ignore = "requires a release binary, package downloads, and usable KVM, Hypervisor.framework, or WHP"]
fn native_boot_reloads_node_server_from_host_events() {
    let fixture = BoxFixture::new("native");
    let shared = fixture.directory.path().join("shared");
    std::fs::create_dir(&shared).unwrap();
    let script = |value| {
        format!(
            "require('node:http').createServer((req,res)=>res.end('{value}')).listen(3000,'127.0.0.1');\n"
        )
    };
    std::fs::write(shared.join("server.js"), script("initial")).unwrap();
    let recipe_json = serde_json::json!({
        "setup": {"network": {"mode": "unrestricted-public"}, "run": ["apk add --no-cache nodejs"]},
        "workload": {
            "mounts": [format!("{}:/shared:ro", shared.display())],
            "run": "exec /usr/bin/node --watch /shared/server.js"
        }
    });
    fixture.setup(&recipe_json);
    fixture.successful(&["-d"]);
    for value in ["initial", "edited", "replaced"] {
        if value == "edited" {
            std::fs::write(shared.join("server.js"), script(value)).unwrap();
        } else if value == "replaced" {
            std::fs::write(shared.join("replacement.js"), script(value)).unwrap();
            std::fs::rename(shared.join("replacement.js"), shared.join("server.js")).unwrap();
        }
        fixture.successful(&["exec", "--", "sh", "-ec", &format!("for i in $(seq 1 150); do if test \"$(wget -q -T 1 -O - http://127.0.0.1:3000/ || true)\" = {value}; then exit 0; fi; sleep .1; done; exit 1")]);
    }
    fixture.successful(&["stop"]);
}

#[cfg(windows)]
#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WindowsProcessRow {
    process_id: u32,
    parent_process_id: u32,
    name: String,
    command_line: Option<String>,
}

#[cfg(windows)]
fn windows_process_descendants(supervisor_pid: u32) -> Vec<WindowsProcessRow> {
    use std::os::windows::process::CommandExt as _;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    let script = format!(
        "$children = @(Get-CimInstance Win32_Process -Filter 'ParentProcessId = {supervisor_pid}' -ErrorAction Stop | Select-Object ProcessId,ParentProcessId,Name,CommandLine); $all = @($children); foreach ($child in $children) {{ $all += @(Get-CimInstance Win32_Process -Filter \"ParentProcessId = $($child.ProcessId)\" -ErrorAction Stop | Select-Object ProcessId,ParentProcessId,Name,CommandLine) }}; ConvertTo-Json -InputObject $all -Compress"
    );
    let output = Command::new("powershell")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "querying Windows worker processes: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[cfg(windows)]
struct WindowsProcessWatch {
    pid: u32,
    handle: std::os::windows::io::OwnedHandle,
}

#[cfg(windows)]
#[allow(unsafe_code)]
impl WindowsProcessWatch {
    fn open(pid: u32) -> Self {
        use std::os::windows::io::FromRawHandle as _;
        use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
        };

        // SAFETY: pid comes from this test's supervisor ancestry; the returned handle is owned.
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | SYNCHRONIZE,
                0,
                pid,
            )
        };
        assert!(
            !handle.is_null(),
            "opening process {pid}: {}",
            std::io::Error::last_os_error()
        );
        Self {
            pid,
            // SAFETY: OpenProcess returned a unique owned handle.
            handle: unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(handle) },
        }
    }

    fn is_running(&self) -> bool {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Threading::WaitForSingleObject;

        // SAFETY: the process handle is live and zero waits only query status.
        let status = unsafe { WaitForSingleObject(self.handle.as_raw_handle(), 0) };
        assert!(
            status == WAIT_OBJECT_0 || status == WAIT_TIMEOUT,
            "querying process {}: {}",
            self.pid,
            std::io::Error::last_os_error()
        );
        status == WAIT_TIMEOUT
    }

    fn terminate(&self) {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::System::Threading::TerminateProcess;

        // SAFETY: the retained handle pins this exact process rather than a reused PID.
        assert_ne!(
            unsafe { TerminateProcess(self.handle.as_raw_handle(), 1) },
            0,
            "terminating process {}: {}",
            self.pid,
            std::io::Error::last_os_error()
        );
    }

    fn wait_exited(&self, deadline: Instant) {
        while self.is_running() {
            assert!(
                Instant::now() < deadline,
                "process {} survived teardown",
                self.pid
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[cfg(windows)]
struct WindowsNativeBoxGuard<'a> {
    fixture: &'a BoxFixture,
    processes: Vec<WindowsProcessWatch>,
}

#[cfg(windows)]
impl<'a> WindowsNativeBoxGuard<'a> {
    fn new(fixture: &'a BoxFixture, supervisor_pid: u32, rows: &[WindowsProcessRow]) -> Self {
        let mut processes = vec![WindowsProcessWatch::open(supervisor_pid)];
        processes.extend(
            rows.iter()
                .map(|row| WindowsProcessWatch::open(row.process_id)),
        );
        Self { fixture, processes }
    }

    fn process(&self, pid: u32) -> &WindowsProcessWatch {
        self.processes
            .iter()
            .find(|process| process.pid == pid)
            .unwrap()
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
impl Drop for WindowsNativeBoxGuard<'_> {
    fn drop(&mut self) {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
        use windows_sys::Win32::System::Threading::{TerminateProcess, WaitForSingleObject};

        for process in &self.processes {
            // SAFETY: retained handles pin only the exact processes spawned by this fixture.
            if unsafe { WaitForSingleObject(process.handle.as_raw_handle(), 0) } == WAIT_TIMEOUT {
                let _ = unsafe { TerminateProcess(process.handle.as_raw_handle(), 1) };
            }
        }
        for process in &self.processes {
            // SAFETY: each retained handle remains live until this guard drops.
            let _ = unsafe { WaitForSingleObject(process.handle.as_raw_handle(), 5_000) };
        }
        let _ = self.fixture.force_remove();
    }
}

#[cfg(windows)]
fn windows_box_pid(path: &std::path::Path) -> u32 {
    std::fs::read_to_string(path)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

#[cfg(windows)]
fn windows_ports_available(tcp_port: u16, udp_port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", tcp_port)).is_ok()
        && std::net::UdpSocket::bind(("127.0.0.1", udp_port)).is_ok()
}

/// Abrupt Windows worker and supervisor deaths release published sockets.
#[cfg(windows)]
#[test]
#[ignore = "requires bundled guest artifacts, native WHP, AppContainer, and PowerShell CIM"]
fn windows_broker_and_supervisor_death_release_published_ports() {
    for kill_supervisor in [false, true] {
        let fixture = BoxFixture::new("native");
        let tcp_reservation = TcpListener::bind("127.0.0.1:0").unwrap();
        let udp_reservation = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let tcp_port = tcp_reservation.local_addr().unwrap().port();
        let udp_port = udp_reservation.local_addr().unwrap().port();
        let recipe_json = serde_json::json!({
            "workload": {
                "network": {"ports": [format!("{tcp_port}:8080/tcp"), format!("{udp_port}:8081/udp")]},
                "run": "exec /bin/sleep 300"
            }
        });
        fixture.setup(&recipe_json);
        drop((tcp_reservation, udp_reservation));
        fixture.successful(&["-d"]);
        assert!(
            TcpListener::bind(("127.0.0.1", tcp_port)).is_err(),
            "published TCP port is not held by the box"
        );
        assert!(
            std::net::UdpSocket::bind(("127.0.0.1", udp_port)).is_err(),
            "published UDP port is not held by the box"
        );

        let state = fixture.state_dir().unwrap();
        let supervisor_pid = windows_box_pid(&state.join("supervisor.pid"));
        let vm_pid = windows_box_pid(&state.join("host.pid"));
        let rows = windows_process_descendants(supervisor_pid);
        assert!(rows.iter().any(|row| row.process_id == vm_pid));
        let broker_wrappers = rows
            .iter()
            .filter(|row| {
                row.parent_process_id == supervisor_pid
                    && row.command_line.as_deref().is_some_and(|line| {
                        line.contains(" __sandbox_launcher") && line.contains(" __network")
                    })
            })
            .collect::<Vec<_>>();
        assert_eq!(
            broker_wrappers.len(),
            1,
            "box must own exactly one broker wrapper"
        );
        let broker_wrapper_pid = broker_wrappers[0].process_id;
        let worker_name = fixture.terra.file_name().unwrap().to_str().unwrap();
        let brokers = rows
            .iter()
            .filter(|row| {
                row.parent_process_id == broker_wrapper_pid
                    && row.name.eq_ignore_ascii_case(worker_name)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            brokers.len(),
            1,
            "broker wrapper must own exactly one worker"
        );
        let broker_pid = brokers[0].process_id;
        let guard = WindowsNativeBoxGuard::new(&fixture, supervisor_pid, &rows);
        assert!(guard.process(vm_pid).is_running());
        assert!(guard.process(broker_pid).is_running());
        let deadline = Instant::now() + Duration::from_secs(15);
        if kill_supervisor {
            guard.process(supervisor_pid).terminate();
            for process in &guard.processes {
                process.wait_exited(deadline);
            }
        } else {
            guard.process(broker_pid).terminate();
            guard.process(broker_pid).wait_exited(deadline);
            guard.process(broker_wrapper_pid).wait_exited(deadline);
            assert!(guard.process(supervisor_pid).is_running());
            assert!(guard.process(vm_pid).is_running());
        }
        while !windows_ports_available(tcp_port, udp_port) {
            assert!(
                Instant::now() < deadline,
                "published ports survived process death"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        if !kill_supervisor {
            fixture.successful(&["stop"]);
            let stop_deadline = Instant::now() + Duration::from_secs(15);
            for process in &guard.processes {
                process.wait_exited(stop_deadline);
            }
        }
    }
}
