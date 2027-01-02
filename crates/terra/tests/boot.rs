//! Integration checks for native VM behavior.
//! `TERRA_BIN` overrides the Cargo-built binary; VM tests require `--ignored`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::assert_matches;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn assets_dir() -> PathBuf {
    std::env::var_os("TERRA_TEST_ASSETS").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/assets"),
        PathBuf::from,
    )
}

/// Copy `recipe` into `project`, where its file name names the box, and return the setup arguments.
fn setup_args<'a>(recipe: &'a Path, project: &'a str) -> [&'a str; 5] {
    let in_project = Path::new(project).join(recipe.file_name().unwrap());
    if in_project != recipe {
        std::fs::copy(recipe, in_project).unwrap();
    }
    [
        recipe.file_stem().unwrap().to_str().unwrap(),
        "setup",
        "--trust-recipe",
        "--project",
        project,
    ]
}

struct Suite {
    terra: PathBuf,
    home: PathBuf,
    #[cfg(unix)]
    host_uid: u32,
    // Owns WORK; removed on drop, after the Drop impl stopped the server VM.
    tmp: tempfile::TempDir,
}

impl Suite {
    fn new() -> Self {
        let terra = std::env::var_os("TERRA_BIN")
            .map_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_terra")), PathBuf::from);
        assert!(
            terra.exists(),
            "terra binary not found: {}",
            terra.display()
        );
        // HOME under WORK too, so tearing WORK down removes every box this run
        // made - a real home would collect one per VM booted.
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir(home.join(".terra")).unwrap();
        #[cfg(unix)]
        let host_uid = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(tmp.path()).unwrap().uid()
        };
        Self {
            terra,
            home,
            #[cfg(unix)]
            host_uid,
            tmp,
        }
    }

    fn get_work_dir(&self) -> &Path {
        self.tmp.path()
    }

    /// Run terra, returning stdout and reporting stderr on failure.
    fn run_terra_command(&self, args: &[&str]) -> String {
        self.run_terra_status(args).0
    }

    fn run_terra_status(&self, args: &[&str]) -> (String, i32) {
        let out = self.run_terra_output(args);
        (
            String::from_utf8_lossy_owned(out.stdout),
            out.status.code().unwrap_or(-1),
        )
    }

    fn run_terra_output(&self, args: &[&str]) -> std::process::Output {
        let out = Command::new(&self.terra)
            .args(args)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env_remove("RUST_LOG")
            .stdin(Stdio::null())
            .output()
            .expect("running terra");
        let stderr = String::from_utf8_lossy(&out.stderr);
        if !out.status.success() {
            eprintln!(
                "terra command {args:?} exited {:?}: {stderr}",
                out.status.code()
            );
        }
        out
    }

    /// Where terra keeps `name`'s files - asked via `ls --tsv`, the
    /// format scripts may parse, not guessed: the state directory's name is a
    /// hash.
    fn get_box_files_path(&self, name: &str) -> PathBuf {
        let path = self.get_work_dir().join(name);
        let out = self.run_terra_command(&["ls", "--tsv", "--project", path.to_str().unwrap()]);
        let files = out
            .lines()
            .find_map(|l| l.split('\t').nth(3))
            .unwrap_or_else(|| {
                panic!("`terra ls --tsv` did not say where '{name}'s files are:\n{out}")
            });
        PathBuf::from(files)
    }

    /// Boot `recipe` in a fresh box named `name` under WORK: `setup` applies the
    /// recipe and runs setup with its console on setup's stdout, then
    /// the bare form boots it. Setup passes `--trust-recipe`: this harness has
    /// no terminal to ask on.
    /// Foreground, because this harness has no terminal and wants the VM's
    /// whole run as one captured process; a failed boot also appends the box
    /// log, which preserves guest output for its assertion.
    fn boot_recipe(&self, recipe: &Path, name: &str, extra: &[&str]) -> String {
        let path = self.create_project_dir(name);
        let project = path.to_str().unwrap();
        let setup = self.run_terra_command(&setup_args(recipe, project));
        let mut args = vec![name, "--foreground", "--project", project];
        args.extend_from_slice(extra);
        let (boot, code) = self.run_terra_status(&args);
        if code == 0 {
            setup + &boot
        } else {
            let logs = self.run_terra_command(&["logs", "--project", project]);
            format!("{setup}{boot}\nbox logs:\n{logs}")
        }
    }

    /// `name`'s project directory under WORK, created - terra refuses a
    /// `--project` that does not exist rather than minting one for a typo.
    fn create_project_dir(&self, name: &str) -> PathBuf {
        let path = self.get_work_dir().join(name);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    /// The common case: boot `<name>.yaml` from the assets directory.
    fn boot(&self, name: &str, extra: &[&str]) -> String {
        self.boot_recipe(&assets_dir().join(format!("{name}.yaml")), name, extra)
    }

    /// The asset plus a `mounts:` entry pointing /work at a directory this
    /// suite owns - nothing is shared with a sandbox unless its recipe says so.
    fn boot_with_share(&self, name: &str, extra: &[&str]) -> (String, PathBuf) {
        let prj = self.get_work_dir().join(format!("{name}-proj"));
        std::fs::create_dir_all(&prj).unwrap();
        let recipe = self.get_work_dir().join(format!("{name}.yaml"));
        let base = std::fs::read_to_string(assets_dir().join(format!("{name}.yaml"))).unwrap();
        let mounts = format!("  mounts:\n    - {}:/work:rw\n", prj.display());
        let text = match base.find("workload:\n") {
            Some(index) => {
                let at = index + "workload:\n".len();
                format!("{}{mounts}{}", &base[..at], &base[at..])
            }
            None => format!("{base}\nworkload:\n{mounts}"),
        };
        std::fs::write(&recipe, text).unwrap();
        (self.boot_recipe(&recipe, name, extra), prj)
    }

    fn boot_with_repository_mount(
        &self,
        name: &str,
        host: &Path,
        readonly: bool,
        script: &str,
    ) -> String {
        let recipe = self.get_work_dir().join(format!("{name}.yaml"));
        let script = script.replace('\n', "\n      ");
        let readonly = if readonly { ":ro" } else { ":rw" };
        std::fs::write(
            &recipe,
            format!(
                "setup:\n  network:\n    mode: unrestricted-public\n  run:\n    - apk add --no-cache git python3\nworkload:\n  network:\n    mode: unrestricted-public\n  run: |\n      set -e\n      {script}\n  mounts:\n    - {}:/work{readonly}\n",
                host.display()
            ),
        )
        .unwrap();
        self.boot_recipe(&recipe, name, &[])
    }

    fn exec(&self, root: bool, cmd: &[&str]) -> (String, i32) {
        let server = self.get_work_dir().join("server");
        self.exec_in("server", &server, root, cmd)
    }

    fn exec_in(&self, name: &str, project: &Path, root: bool, cmd: &[&str]) -> (String, i32) {
        let mut args = vec!["exec"];
        if root {
            args.push("--root");
        }
        args.extend(["--project", project.to_str().unwrap(), "--"]);
        args.extend_from_slice(cmd);
        let mut named = vec![name];
        named.extend(args);
        self.run_terra_status(&named)
    }

    #[cfg(unix)]
    fn read_file_uid(path: &Path) -> Option<u32> {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).ok().map(|m| m.uid())
    }

    fn compile_probe(&self, name: &str) -> PathBuf {
        let directory = self.get_work_dir().join("probes");
        std::fs::create_dir_all(&directory).unwrap();
        if let Some(reader) = std::env::var_os("TERRA_SOCKET_KMSG_READER") {
            std::fs::copy(reader, directory.join("kmsg-reader")).unwrap();
        }
        let probe = directory.join(format!("terra-{name}-probe"));
        let source = assets_dir().join(format!("{name}_probe.c"));
        let status = Command::new("zig")
            .args([
                "cc",
                "-target",
                &format!("{}-linux-musl", std::env::consts::ARCH),
            ])
            .args(["-static", "-O2", "-o"])
            .arg(&probe)
            .arg(source)
            .status()
            .expect("compiling guest probe");
        assert!(status.success(), "compiling guest probe failed: {status}");
        probe
    }
}

impl Drop for Suite {
    fn drop(&mut self) {
        // `stop` waits for the guest by default; without that wait the tempdir
        // would be deleted out from under a VM still running `pre_stop`.
        let server = self.get_work_dir().join("server");
        let _ = Command::new(&self.terra)
            .args(["stop", "--project", server.to_str().unwrap()])
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// One plain HTTP/1.0 GET against the host loopback; `None` until it answers.
fn http_get(addr: &str, host: &str) -> Option<String> {
    use std::io::{Read, Write};
    let mut conn = std::net::TcpStream::connect(addr).ok()?;
    conn.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    conn.write_all(format!("GET / HTTP/1.0\r\nHost: {host}\r\n\r\n").as_bytes())
        .ok()?;
    let mut body = String::new();
    let _ = conn.read_to_string(&mut body);
    (!body.is_empty()).then_some(body)
}

#[test]
#[ignore = "boots a real microVM - requires a native hypervisor: cargo test --test boot -- --ignored"]
fn pending_network_reads_do_not_block_other_downloads() {
    let s = Suite::new();
    let payloads = s.get_work_dir().join("payloads");
    std::fs::create_dir(&payloads).unwrap();
    let first: Vec<u8> = (0_u8..=255)
        .cycle()
        .map(|byte| byte.wrapping_mul(73).wrapping_add(19))
        .take(512 * 1024 + 137)
        .collect();
    let second: Vec<u8> = (0_u8..=255)
        .cycle()
        .map(|byte| byte.wrapping_mul(37).wrapping_add(101))
        .take(64 * 1024 + 29)
        .collect();
    std::fs::write(payloads.join("first"), &first).unwrap();
    std::fs::write(payloads.join("second"), &second).unwrap();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let server = std::thread::spawn(move || {
        use std::io::{BufRead, Write};

        let deadline = Instant::now() + Duration::from_secs(90);
        let mut pending = Vec::new();
        let mut completed = 0;
        while completed < 2 && Instant::now() < deadline {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            };
            // Windows hands an accepted socket its listener's nonblocking mode.
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut request = String::new();
            std::io::BufReader::new(&stream)
                .read_line(&mut request)
                .unwrap();
            if request.starts_with("GET /idle ") {
                stream
                    .write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 999999\r\n\r\nx")
                    .unwrap();
                pending.push(stream);
                continue;
            }
            assert!(pending.len() >= 2, "active download preceded idle streams");
            let body = match request.split_whitespace().nth(1) {
                Some("/first") => &first,
                Some("/second") => &second,
                _ => panic!("unexpected HTTP request: {request}"),
            };
            stream
                .write_all(
                    format!("HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).as_bytes(),
                )
                .unwrap();
            for chunk in body.chunks(1371) {
                stream.write_all(chunk).unwrap();
            }
            completed += 1;
        }
        assert_eq!(pending.len(), 2, "guest did not open both idle streams");
        assert_eq!(completed, 2, "guest did not complete both downloads");
    });

    let recipe = s.get_work_dir().join("network-buffer-reuse.yaml");
    let script = format!(
        "wget -q -T 20 -O /tmp/idle-one http://buffer.test:{port}/idle &\n\
         idle_one=$!\n\
         wget -q -T 20 -O /tmp/idle-two http://buffer.test:{port}/idle &\n\
         idle_two=$!\n\
         timeout 10 sh -c 'until test -s /tmp/idle-one && test -s /tmp/idle-two; do sleep 0.05; done'\n\
         wget -q -T 10 -O /tmp/first http://buffer.test:{port}/first\n\
         cmp /work/first /tmp/first\n\
         wget -q -T 10 -O /tmp/second http://buffer.test:{port}/second\n\
         cmp /work/second /tmp/second\n\
         kill \"$idle_one\" \"$idle_two\" 2>/dev/null || true\n\
         wait \"$idle_one\" \"$idle_two\" 2>/dev/null || true\n\
         echo NETWORK_BUFFER_REUSE_OK"
    )
    .replace('\n', "\n      ");
    std::fs::write(
        &recipe,
        format!(
            "workload:\n  network:\n    allow: [\"buffer.test:{port}\"]\n    hosts:\n      - {{name: buffer.test, addr: HOST_LOOPBACK}}\n  run: |\n      set -e\n      {script}\n  mounts:\n    - {}:/work:ro\n",
            payloads.display()
        ),
    )
    .unwrap();
    let out = s.boot_recipe(&recipe, "network-buffer-reuse", &[]);
    assert!(out.contains("NETWORK_BUFFER_REUSE_OK"), "{out}");
    server.join().unwrap();
}

fn select_socket_probe_flags() -> &'static [&'static str] {
    if std::env::var_os("TERRA_SOCKET_DMESG").is_some() {
        &["--root"]
    } else {
        &[]
    }
}

/// Boots a box that runs the socket probe with `arguments` under the `network` policy.
fn boot_socket_probe(
    suite: &Suite,
    probe: &Path,
    name: &str,
    network: &str,
    arguments: &str,
) -> String {
    let recipe = suite.get_work_dir().join(format!("{name}.yaml"));
    let text = format!(
        "{}  network: {{ {network} }}\n  mounts:\n    - {}:/work:ro\n",
        render_socket_probe_workload(arguments),
        probe.parent().unwrap().display()
    );
    std::fs::write(&recipe, text).unwrap();
    suite.boot_recipe(&recipe, name, select_socket_probe_flags())
}

fn render_socket_probe_workload(arguments: &str) -> String {
    let collect_kernel_log = !select_socket_probe_flags().is_empty();
    let run = if collect_kernel_log {
        format!(
            "mknod /dev/kmsg c 1 11 2>/dev/null || true; /work/kmsg-reader & kernel_log_reader=$!; /work/terra-socket-probe {arguments}; status=$?; kill \"$kernel_log_reader\"; wait \"$kernel_log_reader\" || true; dmesg; exit \"$status\""
        )
    } else {
        format!("exec /work/terra-socket-probe {arguments}")
    };
    format!(
        "workload:\n  run: {}\n",
        serde_json::to_string(&run).unwrap()
    )
}

/// A 24-KiB raw TCP carrier refills after consuming its separate 4-KiB first skb,
/// even when the resulting 20-KiB queue is below `SO_RCVLOWAT=21` KiB.
#[cfg(unix)]
#[test]
#[ignore = "boots a real microVM; requires a native hypervisor and Zig"]
fn raw_vsock_tcp_receive_credit_preserves_high_lowat() {
    use std::io::{Read, Write};
    use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener};
    use std::sync::atomic::{AtomicBool, Ordering};
    use terra_protocol::application::{GuestFrame, HostFrame, TcpOpenOptions};

    fn serve_credit_payload(
        listener: &TcpListener,
        marker: &Path,
        payload: &[u8],
        stop: &AtomicBool,
    ) -> std::io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(90);
        let (mut stream, _) = loop {
            if stop.load(Ordering::Relaxed) || Instant::now() >= deadline {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "raw receive-credit connection",
                ));
            }
            match listener.accept() {
                Ok(connection) => break connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) => return Err(error),
            }
        };
        // macOS hands an accepted socket the listener's non-blocking mode.
        stream.set_nonblocking(false)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        stream.write_all(&payload[..4 * 1024])?;
        while !std::fs::read_to_string(marker).is_ok_and(|value| value.trim() == "4096 1") {
            if stop.load(Ordering::Relaxed) || Instant::now() >= deadline {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "guest did not confirm separately queued first payload",
                ));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        stream.write_all(&payload[4 * 1024..])?;
        stream.shutdown(Shutdown::Write)?;
        let mut byte = [0];
        assert_eq!(
            stream.read(&mut byte)?,
            0,
            "guest sent no application payload"
        );
        Ok(())
    }

    let suite = Suite::new();
    let probe = suite.compile_probe("vsock");
    let directory = probe.parent().unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let peer = SocketAddr::new(IpAddr::V4(terra_protocol::socket::HOST_SERVICE_IPV4), port);
    let opening = GuestFrame::TcpOpen {
        peer,
        options: TcpOpenOptions::default(),
    }
    .encode()
    .unwrap();
    let opened = HostFrame::Opened(Ok(())).encode().unwrap();
    assert_eq!(opening.len(), 36);
    assert_eq!(opened.len(), 12);
    let payload: Vec<_> = (0..32 * 1024)
        .map(|offset| u8::try_from(offset % 251).unwrap())
        .collect();
    std::fs::write(directory.join("VSOCK_CREDIT_OPEN"), opening).unwrap();
    std::fs::write(directory.join("VSOCK_CREDIT_OPENED"), opened).unwrap();
    std::fs::write(directory.join("VSOCK_CREDIT_PAYLOAD"), &payload).unwrap();
    let marker = directory.join("VSOCK_CREDIT_INITIAL");
    let recipe = suite.get_work_dir().join("raw-vsock-credit-lowat.yaml");
    let recipe_json = serde_json::json!({
        "workload": {
            "network": {"allow": [format!("HOST_LOOPBACK:{port}")]},
            "mounts": [format!("{}:/work:rw", directory.display())],
            "run": "exec /work/terra-vsock-probe receive-credit-lowat > /work/VSOCK_CREDIT_PROBE_LOG 2>&1",
        },
    });
    std::fs::write(&recipe, serde_json::to_vec(&recipe_json).unwrap()).unwrap();
    let stop = AtomicBool::new(false);
    std::thread::scope(|threads| {
        let server = threads.spawn(|| serve_credit_payload(&listener, &marker, &payload, &stop));
        let output = suite.boot_recipe(&recipe, "raw-vsock-credit-lowat", &["--root"]);
        let guest_log = std::fs::read_to_string(directory.join("VSOCK_CREDIT_PROBE_LOG"))
            .unwrap_or_else(|error| format!("guest probe log unavailable: {error}"));
        stop.store(true, Ordering::Relaxed);
        let result = server.join().unwrap();
        assert!(result.is_ok(), "{result:?}\n{output}\n{guest_log}");
        assert!(
            guest_log.contains("VSOCK_RECEIVE_CREDIT_LOWAT_OK"),
            "{output}\n{guest_log}"
        );
    });
}

#[test]
#[ignore = "boots real microVMs; requires a native hypervisor and Zig"]
fn static_vsock_endpoint_classes_reject_unknown_duplicate_and_malformed_connections() {
    let suite = Suite::new();
    let probe = suite.compile_probe("vsock");
    for enabled in [false, true] {
        let name = if enabled {
            "vsock-network"
        } else {
            "vsock-local"
        };
        let mode = if enabled {
            "endpoints-network"
        } else {
            "endpoints"
        };
        let recipe = suite.get_work_dir().join(format!("{name}.yaml"));
        std::fs::write(&recipe, format!(
            "workload:\n  network:\n    enabled: {enabled}\n  run: exec /work/terra-vsock-probe {mode}\n  mounts:\n    - {}:/work:ro\n", probe.parent().unwrap().display()
        )).unwrap();
        let output = suite.boot_recipe(&recipe, name, &["--root"]);
        assert!(
            output.contains("VSOCK_ENDPOINT_CLASSES_OK"),
            "{name}: {output}"
        );
    }
}

#[test]
#[ignore = "boots real microVMs; requires a native hypervisor"]
fn static_socket_selection_preserves_local_and_namespace_routes() {
    let suite = Suite::new();
    let probe = suite.compile_probe("socket");
    for (name, enabled, mode, marker) in [
        (
            "socket-local",
            false,
            "--namespaces",
            "SOCKET_NAMESPACES_OK",
        ),
        ("socket-tsi", true, "--namespaces", "SOCKET_NAMESPACES_OK"),
        ("socket-routes", true, "--routes", "SOCKET_ROUTES_OK"),
        ("socket-errors", true, "--errors", "SOCKET_ERRORS_OK"),
    ] {
        let network = format!("enabled: {enabled}");
        let output = boot_socket_probe(&suite, &probe, name, &network, mode);
        assert!(output.contains("SOCKET_LOCAL_OK"), "{name}: {output}");
        assert!(output.contains(marker), "{name}: {output}");
    }
}

#[test]
#[ignore = "boots real microVMs; requires a native hypervisor"]
fn static_libc_dns_resolves_configured_names() {
    let suite = Suite::new();
    let probe = suite.compile_probe("socket");
    let recipe = suite.get_work_dir().join("socket-dns.yaml");
    let text = format!(
        "workload:\n  network:\n    hosts:\n      - name: many.test\n        addr: 192.0.2.1\n  run: exec /work/terra-socket-probe --dns\n  mounts:\n    - {}:/work:ro\n",
        probe.parent().unwrap().display()
    );
    std::fs::write(&recipe, text).unwrap();
    let output = suite.boot_recipe(&recipe, "socket-dns", &[]);
    assert!(output.contains("SOCKET_DNS_OK"), "{output}");
}

fn serve_socket_probe_tcp(listener: &std::net::TcpListener, stop: &std::sync::atomic::AtomicBool) {
    use std::io::{Read, Write};

    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(90);
    while !stop.load(std::sync::atomic::Ordering::Relaxed) && Instant::now() < deadline {
        match listener.accept() {
            Ok((mut stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(15)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(15)))
                    .unwrap();
                let mut bytes = Vec::new();
                std::io::Read::by_ref(&mut stream)
                    .take(8 << 20)
                    .read_to_end(&mut bytes)
                    .unwrap();
                stream.write_all(&bytes).unwrap();
                stream.shutdown(std::net::Shutdown::Write).unwrap();
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("socket probe accept: {error}"),
        }
    }
}

fn serve_socket_probe_udp(
    socket: &std::net::UdpSocket,
    stop: &std::sync::atomic::AtomicBool,
    reply_marker: &Path,
) -> Vec<usize> {
    socket
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut bytes = [0; 8192];
    let mut datagram_lengths = Vec::new();
    while !stop.load(std::sync::atomic::Ordering::Relaxed) && Instant::now() < deadline {
        match socket.recv_from(&mut bytes) {
            Ok((length, peer)) => {
                assert_ne!(&bytes[..length], b"TERRA_NESTED_FORWARDING");
                datagram_lengths.push(length);
                assert_eq!(socket.send_to(&bytes[..length], peer).unwrap(), length);
                if &bytes[..length] == b"TERRA_ERRQUEUE_RESUME" {
                    std::fs::write(reply_marker, []).unwrap();
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(error) => panic!("socket probe UDP: {error}"),
        }
    }
    datagram_lengths
}

#[test]
#[ignore = "boots a real microVM; requires a native hypervisor and matching kernel"]
fn static_tcp_send_limits_preserve_user_overrides_and_queued_fin() {
    use std::io::{Read, Write};

    let suite = Suite::new();
    let probe = suite.compile_probe("socket");
    let directory = probe.parent().unwrap();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let refused = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let refused_port = refused.local_addr().unwrap().port();
    drop(refused);
    let stop = std::sync::atomic::AtomicBool::new(false);
    let output = std::thread::scope(|threads| {
        let server = threads.spawn(|| {
            let deadline = Instant::now() + Duration::from_secs(90);
            let mut connections = 0;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) && Instant::now() < deadline {
                let (mut stream, _) = match listener.accept() {
                    Ok(stream) => stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    Err(error) => panic!("send limit peer: {error}"),
                };
                stream.set_nonblocking(false).unwrap();
                connections += 1;
                stream
                    .set_read_timeout(Some(Duration::from_secs(15)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(15)))
                    .unwrap();
                let mut expected_prefix = None;
                if connections == 6 {
                    std::fs::write(directory.join("SEND_LIMIT_PEER_READY"), []).unwrap();
                    loop {
                        expected_prefix =
                            std::fs::read_to_string(directory.join("SEND_LIMIT_SHRINK_READY"))
                                .ok()
                                .and_then(|length| length.trim().parse::<usize>().ok());
                        if expected_prefix.is_some()
                            || stop.load(std::sync::atomic::Ordering::Relaxed)
                        {
                            break;
                        }
                        assert!(
                            Instant::now() < deadline,
                            "guest did not release paused peer"
                        );
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
                let mut bytes = Vec::new();
                Read::by_ref(&mut stream)
                    .take((16 << 20) + 1)
                    .read_to_end(&mut bytes)
                    .unwrap();
                assert_eq!(bytes.len(), expected_prefix.unwrap_or(0));
                stream.write_all(&bytes).unwrap();
                stream.shutdown(std::net::Shutdown::Write).unwrap();
            }
            connections
        });
        let recipe = suite.get_work_dir().join("socket-send-limits.yaml");
        std::fs::write(&recipe, format!(
            "{}  network:\n    allow: [HOST_LOOPBACK:{port}, HOST_LOOPBACK:{refused_port}]\n  mounts:\n    - {}:/work:rw\n",
            render_socket_probe_workload(&format!("--send-limits 100.96.0.1 {port} {refused_port}")),
            directory.display()
        )).unwrap();
        let mut flags = select_socket_probe_flags().to_vec();
        if !flags.contains(&"--root") {
            flags.push("--root");
        }
        let output = suite.boot_recipe(&recipe, "socket-send-limits", &flags);
        eprintln!("{output}");
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(server.join().unwrap(), 6, "{output}");
        output
    });
    assert!(output.contains("SOCKET_SEND_LIMITS_OK"), "{output}");
    assert!(output.contains("SOCKET_SEND_LIMIT_SHRINK_OK"), "{output}");
}

/// Consuming only `MSG_ERRQUEUE` frees the shared UDP receive budget and resumes a buffered reply.
#[test]
#[ignore = "boots a real microVM; requires a native hypervisor and matching kernel"]
fn static_udp_error_queue_consumption_resumes_buffered_reply() {
    let suite = Suite::new();
    let probe = suite.compile_probe("socket");
    let socket = std::net::UdpSocket::bind(("127.0.0.1", 0)).unwrap();
    let port = socket.local_addr().unwrap().port();
    let reply_marker = probe.parent().unwrap().join("UDP_ERROR_REPLY_SENT");
    let stop = std::sync::atomic::AtomicBool::new(false);
    let output = std::thread::scope(|threads| {
        threads.spawn(|| serve_socket_probe_udp(&socket, &stop, &reply_marker));
        let output = boot_socket_probe(
            &suite,
            &probe,
            "socket-udp-error-budget",
            &format!("allow: [HOST_LOOPBACK:{port}]"),
            &format!("--udp-error-budget 100.96.0.1 {port}"),
        );
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        output
    });
    assert!(
        output.contains("SOCKET_ERROR_QUEUE_BUDGET_PAUSED"),
        "{output}"
    );
    assert!(output.contains("SOCKET_ERROR_QUEUE_BUDGET_OK"), "{output}");
}

/// QUIC options survive the first external send; ECN/GSO controls preserve native delivery,
/// external GSO reaches the host as separate intact datagrams, echoed segments may return UDP
/// GRO-merged only as whole same-size runs, and rejected controls send nothing.
#[test]
#[ignore = "boots a real microVM; requires a native hypervisor and matching kernel"]
fn static_quic_socket_options_and_gso_preserve_udp_boundaries() {
    let suite = Suite::new();
    let probe = suite.compile_probe("socket");
    let ipv4 = std::net::UdpSocket::bind(("127.0.0.1", 0)).unwrap();
    let port = ipv4.local_addr().unwrap().port();
    let ipv6 = std::net::UdpSocket::bind(("::1", port)).unwrap();
    let reply_marker = probe.parent().unwrap().join("UDP_ERROR_REPLY_SENT");
    let stop = std::sync::atomic::AtomicBool::new(false);
    let output = std::thread::scope(|threads| {
        let ipv4_server = threads.spawn(|| serve_socket_probe_udp(&ipv4, &stop, &reply_marker));
        let ipv6_server = threads.spawn(|| serve_socket_probe_udp(&ipv6, &stop, &reply_marker));
        let output = boot_socket_probe(
            &suite,
            &probe,
            "socket-quic",
            &format!("allow: [HOST_LOOPBACK:{port}]"),
            &format!("--quic-socket 100.96.0.1 {port}"),
        );
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            ipv4_server.join().unwrap(),
            [
                7, 7, 7, 7, 1200, 1200, 1200, 1200, 1200, 1200, 1200, 1200, 1000, 1000, 401, 7, 7
            ],
            "IPv4 host datagrams: {output}"
        );
        assert_eq!(
            ipv6_server.join().unwrap(),
            [
                7, 7, 7, 1200, 1200, 1200, 1200, 1200, 1200, 1200, 1200, 1000, 1000, 401, 7, 7
            ],
            "IPv6 host datagrams: {output}"
        );
        output
    });
    assert!(output.contains("SOCKET_QUIC_OK"), "{output}");
}

/// A consumed seven-byte datagram leaves 49,117 bytes of a 48-KiB peer window available.
/// A 49,120-byte GSO batch must request fresh credit from a peer that sends no replies.
#[test]
#[ignore = "boots a real microVM; requires a native hypervisor and matching kernel"]
fn static_quic_gso_requests_credit_for_an_atomic_batch() {
    let suite = Suite::new();
    let probe = suite.compile_probe("socket");
    let socket = std::net::UdpSocket::bind(("127.0.0.1", 0)).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let port = socket.local_addr().unwrap().port();
    let directory = probe.parent().unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    let output = std::thread::scope(|threads| {
        let sink = threads.spawn(|| {
            let deadline = Instant::now() + Duration::from_secs(90);
            let mut datagrams = 0;
            let mut bytes = [0; 1201];
            while !stop.load(std::sync::atomic::Ordering::Relaxed) && Instant::now() < deadline {
                match socket.recv_from(&mut bytes) {
                    Ok((length, _peer)) => {
                        if datagrams == 0 {
                            assert_eq!(&bytes[..length], b"CREDIT!");
                            std::fs::write(directory.join("UDP_CREDIT_FIRST_RECEIVED"), [])
                                .unwrap();
                        } else {
                            assert!(datagrams <= 40);
                            assert_eq!(length, 1200);
                            let payload_start = (datagrams - 1) * 1200;
                            assert!(bytes[..length].iter().enumerate().all(|(offset, byte)| {
                                let index = payload_start + offset;
                                usize::from(*byte) == (index * 17 + index / 1200) % 251
                            }));
                        }
                        datagrams += 1;
                        if datagrams == 41 {
                            std::fs::write(directory.join("UDP_CREDIT_BATCH_RECEIVED"), [])
                                .unwrap();
                        }
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(error) => panic!("one-way QUIC credit sink: {error}"),
                }
            }
            datagrams
        });
        let output = boot_socket_probe(
            &suite,
            &probe,
            "socket-quic-credit",
            &format!("allow: [HOST_LOOPBACK:{port}]"),
            &format!("--quic-credit 100.96.0.1 {port}"),
        );
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(sink.join().unwrap(), 41, "{output}");
        output
    });
    assert!(output.contains("SOCKET_QUIC_CREDIT_OK"), "{output}");
}

#[test]
#[ignore = "boots a real microVM; requires a native hypervisor"]
fn static_socket_calls_forward_tcp_and_udp_through_authorized_broker() {
    let suite = Suite::new();
    let probe = suite.compile_probe("socket");
    let tcp = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let first_udp = std::net::UdpSocket::bind(("127.0.0.1", 0)).unwrap();
    let second_udp = std::net::UdpSocket::bind(("127.0.0.1", 0)).unwrap();
    let ports = [
        tcp.local_addr().unwrap().port(),
        first_udp.local_addr().unwrap().port(),
        second_udp.local_addr().unwrap().port(),
    ];
    let ipv6_udp = std::net::UdpSocket::bind(("::1", ports[1])).unwrap();
    let reply_marker = probe.parent().unwrap().join("UDP_ERROR_REPLY_SENT");
    let stop = std::sync::atomic::AtomicBool::new(false);
    let output = std::thread::scope(|threads| {
        threads.spawn(|| serve_socket_probe_tcp(&tcp, &stop));
        threads.spawn(|| serve_socket_probe_udp(&first_udp, &stop, &reply_marker));
        threads.spawn(|| serve_socket_probe_udp(&second_udp, &stop, &reply_marker));
        threads.spawn(|| serve_socket_probe_udp(&ipv6_udp, &stop, &reply_marker));
        let [tcp_port, first_port, second_port] = ports;
        let output = boot_socket_probe(
            &suite,
            &probe,
            "socket-external",
            &format!(
                "allow: [HOST_LOOPBACK:{tcp_port}, HOST_LOOPBACK:{first_port}, HOST_LOOPBACK:{second_port}]"
            ),
            &format!("--external 100.96.0.1 {tcp_port} {first_port} {second_port}"),
        );
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        output
    });
    assert!(output.contains("SOCKET_EXTERNAL_OK"), "{output}");
    assert!(output.contains("SOCKET_TCP_PEEK_OFFSET_OK"), "{output}");
    assert!(output.contains("SOCKET_TCP_KEEPALIVE_OK"), "{output}");
    assert!(
        output.contains("SOCKET_NESTED_FORWARDING_UNSUPPORTED_OK"),
        "{output}"
    );
}

/// UDP publication retains datagrams and distinct relay peers, keeps the boundaries and order of a
/// burst relayed as segmented runs, excludes loopback-only services, and releases both transport
/// listeners on stop before the same box restarts.
#[test]
#[ignore = "boots a real microVM; requires a native hypervisor and Zig"]
#[allow(clippy::too_many_lines)]
fn published_udp_preserves_peers_datagrams_and_transport_isolation() {
    use std::io::{Read as _, Write as _};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};

    let suite = Suite::new();
    let probe = suite.compile_probe("socket");
    let project = suite.create_project_dir("server");
    let (tcp_reservation, udp_reservation) = loop {
        let tcp = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        match UdpSocket::bind(tcp.local_addr().unwrap()) {
            Ok(udp) => break (tcp, udp),
            // Windows reserves port ranges per transport, refusing a free TCP port's UDP twin.
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied
                ) => {}
            Err(error) => panic!("reserve publication port: {error}"),
        }
    };
    let port = udp_reservation.local_addr().unwrap().port();
    let local_reservation = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let local_port = local_reservation.local_addr().unwrap().port();
    let recipe = suite.get_work_dir().join("server.yaml");
    let recipe_json = serde_json::json!({
        "workload": {
            "network": {"ports": [format!("{port}:18083/udp"), format!("{port}:18085/tcp"), format!("{local_port}:18084/udp")]},
            "mounts": [format!("{}:/work:ro", probe.parent().unwrap().display())],
            "daemons": [
                "/work/terra-socket-probe --published-udp 18083 > /tmp/udp-published.log 2>&1",
                "/work/terra-socket-probe --published-udp-loopback 18084 > /tmp/udp-loopback.log 2>&1",
                "while true; do printf 'TCP_PUBLICATION' | busybox nc -l -p 18085; done",
            ],
            "run": "exec /bin/sleep infinity",
        },
    });
    std::fs::write(&recipe, serde_json::to_vec(&recipe_json).unwrap()).unwrap();
    let project = project.to_str().unwrap();
    assert_eq!(suite.run_terra_status(&setup_args(&recipe, project)).1, 0);
    drop((tcp_reservation, udp_reservation, local_reservation));
    let clients = [
        UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap(),
        UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap(),
        UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap(),
    ];
    for client in &clients {
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
    }
    let mut bytes = [0; 4097];
    for _ in 1..=2 {
        assert_eq!(
            suite
                .run_terra_status(&["server", "-d", "--project", project])
                .1,
            0
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let (logs, _) = suite.exec_in(
                "server",
                Path::new(project),
                false,
                &[
                    "sh",
                    "-c",
                    "cat /tmp/udp-published.log /tmp/udp-loopback.log 2>/dev/null || true",
                ],
            );
            if logs.matches("UDP_PUBLISHED_READY").count() == 2 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "UDP publication guest service did not start: {logs}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        for (index, client) in clients.iter().enumerate() {
            let address = SocketAddr::new(client.local_addr().unwrap().ip(), port);
            for payload in [
                vec![u8::try_from(index).unwrap(), 0, 255, 7],
                Vec::new(),
                vec![91; 4096],
            ] {
                client.send_to(&payload, address).unwrap();
                let received = client.recv_from(&mut bytes);
                if let Err(error) = &received {
                    let (guest_logs, _) = suite.exec_in(
                        "server",
                        Path::new(project),
                        false,
                        &[
                            "sh",
                            "-c",
                            "cat /tmp/udp-published.log /tmp/udp-loopback.log",
                        ],
                    );
                    let diagnostics = suite.run_terra_command(&[
                        "server",
                        "logs",
                        "--diagnostics",
                        "--project",
                        project,
                    ]);
                    panic!(
                        "UDP peer {index}, payload {} bytes: {error}\nguest services:\n{guest_logs}\ndiagnostics:\n{diagnostics}",
                        payload.len()
                    );
                }
                let (length, peer) = received.unwrap();
                assert_eq!(peer, address);
                assert_eq!(&bytes[..length], payload);
            }
        }
        let client = &clients[0];
        client
            .set_read_timeout(Some(Duration::from_millis(150)))
            .unwrap();
        client
            .send_to(&[73; 4097], (Ipv4Addr::LOCALHOST, port))
            .unwrap();
        let oversized = client.recv_from(&mut bytes).unwrap_err();
        assert_matches!(
            oversized.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        );
        client
            .send_to(b"local-only", (Ipv4Addr::LOCALHOST, local_port))
            .unwrap();
        let isolated = client.recv_from(&mut bytes).unwrap_err();
        assert_matches!(
            isolated.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        );
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client
            .send_to(b"after-oversize", (Ipv4Addr::LOCALHOST, port))
            .unwrap();
        let (length, _) = client.recv_from(&mut bytes).unwrap();
        assert_eq!(&bytes[..length], b"after-oversize");
        let burst: Vec<Vec<u8>> = (0..20_u8).map(|index| vec![index; 1200]).collect();
        for datagram in &burst {
            client
                .send_to(datagram, (Ipv4Addr::LOCALHOST, port))
                .unwrap();
        }
        for datagram in &burst {
            let (length, _) = client.recv_from(&mut bytes).unwrap();
            assert_eq!(&bytes[..length], datagram.as_slice());
        }
        let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
        let mut tcp = TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        tcp.write_all(b"tcp-request").unwrap();
        tcp.shutdown(std::net::Shutdown::Write).unwrap();
        let mut response = Vec::new();
        tcp.read_to_end(&mut response).unwrap();
        assert_eq!(response, b"TCP_PUBLICATION");
        let (logs, status) = suite.exec_in(
            "server",
            Path::new(project),
            false,
            &["cat", "/tmp/udp-published.log"],
        );
        assert_eq!(status, 0);
        let relay_ports: std::collections::BTreeSet<_> = logs
            .lines()
            .filter_map(|line| {
                line.split_once("UDP_PUBLISHED_PEER_OK port=")?
                    .1
                    .split_whitespace()
                    .next()
            })
            .collect();
        assert!(
            relay_ports.len() == 3,
            "UDP publication must keep one distinct guest relay socket per host peer: {logs}"
        );
        assert_eq!(
            suite
                .exec_in(
                    "server",
                    Path::new(project),
                    false,
                    &[
                        "rm",
                        "-f",
                        "/tmp/udp-published.log",
                        "/tmp/udp-loopback.log"
                    ]
                )
                .1,
            0
        );
        assert_eq!(
            suite
                .run_terra_status(&["server", "stop", "--project", project])
                .1,
            0
        );
        assert!(TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok());
        assert!(UdpSocket::bind((Ipv4Addr::LOCALHOST, port)).is_ok());
        assert!(UdpSocket::bind((Ipv6Addr::LOCALHOST, port)).is_ok());
        assert!(UdpSocket::bind((Ipv4Addr::LOCALHOST, local_port)).is_ok());
    }
}

/// A native reset after remote FIN reaches the guest while the guest write half remains open.
#[cfg(unix)]
#[test]
#[ignore = "boots a real microVM; requires a native hypervisor and Zig"]
fn native_tcp_reset_after_fin_preserves_the_socket_error() {
    use std::io::Read as _;
    use std::net::{Ipv4Addr, Shutdown, TcpListener};

    let suite = Suite::new();
    let probe = suite.compile_probe("socket");
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream.shutdown(Shutdown::Write).unwrap();
        let mut observed_fin = [0];
        stream.read_exact(&mut observed_fin).unwrap();
        assert_eq!(&observed_fin, b"R");
        rustix::net::sockopt::set_socket_linger(&stream, Some(Duration::ZERO)).unwrap();
    });
    let output = boot_socket_probe(
        &suite,
        &probe,
        "socket-reset-after-fin",
        &format!("allow: [HOST_LOOPBACK:{port}]"),
        &format!("--reset-after-fin 100.96.0.1 {port}"),
    );
    server.join().unwrap();
    assert!(output.contains("SOCKET_RESET_AFTER_FIN_OK"), "{output}");
}

/// Completed execs release their agent streams and client slots before the 64-stream limit.
#[test]
#[ignore = "boots a real microVM - requires a native hypervisor: cargo test --test boot -- --ignored"]
fn sequential_execs_reuse_agent_client_slots() {
    let suite = Suite::new();
    let project = suite.create_project_dir("server");
    let recipe = suite.get_work_dir().join("server.yaml");
    std::fs::write(&recipe, "workload:\n  run: exec /bin/sleep infinity\n").unwrap();
    let project = project.to_str().unwrap();
    assert_eq!(suite.run_terra_status(&setup_args(&recipe, project)).1, 0);
    assert_eq!(
        suite
            .run_terra_status(&["server", "-d", "--project", project])
            .1,
        0
    );

    for attempt in 1..=70 {
        let mut command = Command::new(&suite.terra)
            .args(["server", "exec", "--project", project, "--", "/bin/true"])
            .env("HOME", &suite.home)
            .env("USERPROFILE", &suite.home)
            .env_remove("RUST_LOG")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = command.try_wait().unwrap() {
                assert!(status.success(), "exec {attempt} failed: {status}");
                break;
            }
            if Instant::now() >= deadline {
                command.kill().unwrap();
                command.wait().unwrap();
                panic!("exec {attempt} stalled");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// An exec whose input stays open returns as soon as its command ends, and the command gets all
/// input written so far, also past the 4 KiB one terminal read returns.
#[test]
#[ignore = "boots a real microVM - requires a native hypervisor: cargo test --test boot -- --ignored"]
fn exec_with_open_input_neither_waits_for_it_nor_holds_it_back() {
    use std::io::{Read as _, Write as _};

    const INPUT_BYTES: usize = 6000;
    /// How long the input thread waits between two looks at whether the exec has ended.
    const INPUT_CHECK_INTERVAL: Duration = Duration::from_millis(100);

    let suite = Suite::new();
    let project = suite.create_project_dir("server");
    let recipe = suite.get_work_dir().join("server.yaml");
    std::fs::write(&recipe, "workload:\n  run: exec /bin/sleep infinity\n").unwrap();
    let project = project.to_str().unwrap();
    assert_eq!(suite.run_terra_status(&setup_args(&recipe, project)).1, 0);
    assert_eq!(
        suite
            .run_terra_status(&["server", "-d", "--project", project])
            .1,
        0
    );
    let spawn_exec = |command: &[&str]| {
        Command::new(&suite.terra)
            .args(["server", "exec", "--project", project, "--"])
            .args(command)
            .env("HOME", &suite.home)
            .env("USERPROFILE", &suite.home)
            .env_remove("RUST_LOG")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap()
    };

    let fastest = (0..10)
        .map(|_| {
            let started = Instant::now();
            let mut child = spawn_exec(&["/bin/true"]);
            let open_input = child.stdin.take();
            assert!(child.wait().unwrap().success());
            drop(open_input);
            started.elapsed()
        })
        .min()
        .unwrap();
    assert!(
        fastest < INPUT_CHECK_INTERVAL,
        "every exec waited for its input thread: {fastest:?}"
    );

    let mut child = spawn_exec(&["head", "-c", &INPUT_BYTES.to_string()]);
    let mut open_input = child.stdin.take().unwrap();
    open_input.write_all(&[b'x'; INPUT_BYTES]).unwrap();
    let mut output = child.stdout.take().unwrap();
    let (sender, echoed) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        output.read_to_end(&mut bytes).unwrap();
        let _ = sender.send(bytes.len());
    });
    let echoed = echoed.recv_timeout(Duration::from_secs(10));
    drop(open_input);
    child.wait().unwrap();
    assert_eq!(echoed, Ok(INPUT_BYTES), "input stuck until the next write");
}

#[cfg(target_os = "linux")]
mod linux_share_descriptor_tests {
    use super::*;

    fn read_vm_pid(suite: &Suite, name: &str) -> u32 {
        read_linux_process_identity(&suite.get_box_files_path(name).join("host.pid"))
    }

    /// The guest can read more files than the node table holds, and the host keeps a handle only
    /// on those the guest has open.
    #[test]
    #[ignore = "boots a real microVM - requires a native hypervisor: cargo test --test boot -- --ignored"]
    fn share_host_descriptors_follow_open_files() {
        use std::sync::atomic::{AtomicBool, Ordering};

        fn count_share_descriptors(pid: u32, shared: &Path) -> usize {
            std::fs::read_dir(format!("/proc/{pid}/fd"))
                .unwrap()
                .flatten()
                .filter(|fd| {
                    std::fs::read_link(fd.path()).is_ok_and(|target| target.starts_with(shared))
                })
                .count()
        }
        const DIRECTORIES: usize = 60;
        const FILES_PER_DIRECTORY: usize = 150;
        const FILES: usize = DIRECTORIES * FILES_PER_DIRECTORY;
        const HOLD_FILES: usize = 40;
        const MARGIN: usize = 32;
        const IDLE_DESCRIPTOR_CEILING: usize = 4;
        const { assert!(FILES > terra_limits::MAX_SHARE_NODES) };
        let suite = Suite::new();
        let project = suite.create_project_dir("server");
        let shared = suite.get_work_dir().join("shared");
        let library = shared.join("lib");
        std::fs::create_dir_all(&library).unwrap();
        for directory in 0..DIRECTORIES {
            let directory = library.join(directory.to_string());
            std::fs::create_dir(&directory).unwrap();
            for index in 0..FILES_PER_DIRECTORY {
                std::fs::write(directory.join(format!("file-{index}")), "x").unwrap();
            }
        }
        let held = shared.join("held");
        std::fs::create_dir_all(&held).unwrap();
        for index in 0..HOLD_FILES {
            std::fs::write(held.join(format!("{index}")), "x").unwrap();
        }
        let shared = shared.canonicalize().unwrap();
        let recipe = suite.get_work_dir().join("server.yaml");
        std::fs::write(
            &recipe,
            format!(
                "workload:\n  mounts:\n    - {}:/work:rw\n  run: exec /bin/sleep infinity\n",
                shared.display()
            ),
        )
        .unwrap();
        let project_arg = project.to_str().unwrap();
        assert_eq!(
            suite.run_terra_status(&setup_args(&recipe, project_arg)).1,
            0
        );
        assert_eq!(
            suite
                .run_terra_status(&["server", "-d", "--project", project_arg])
                .1,
            0
        );
        let pid = read_vm_pid(&suite, "server");

        let stop = AtomicBool::new(false);
        let (output, code, peak) = std::thread::scope(|scope| {
            let poller = scope.spawn(|| {
                let mut peak = 0;
                while !stop.load(Ordering::Relaxed) {
                    peak = peak.max(count_share_descriptors(pid, &shared));
                    std::thread::sleep(Duration::from_millis(5));
                }
                peak
            });
            let (output, code) = suite.exec_in(
            "server",
            &project,
            false,
            &[
                "/bin/sh",
                "-ec",
                "for directory in /work/lib/*; do cat \"$directory\"/* > /dev/null || exit; done",
            ],
        );
            stop.store(true, Ordering::Relaxed);
            (output, code, poller.join().unwrap())
        });
        assert_eq!(code, 0, "{output}");
        assert!(
            peak <= MARGIN,
            "the VM held {peak} host descriptors on the share while the guest read {FILES} files"
        );
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut held = count_share_descriptors(pid, &shared);
        while held > IDLE_DESCRIPTOR_CEILING && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
            held = count_share_descriptors(pid, &shared);
        }
        assert!(
            held <= IDLE_DESCRIPTOR_CEILING,
            "the VM still holds {held} host descriptors on the share after the guest read {FILES} files"
        );

        let (held, (output, code)) = std::thread::scope(|scope| {
            let holder = scope.spawn(|| {
                suite.exec_in(
                "server",
                &project,
                false,
                &[
                    "/bin/sh",
                    "-c",
                    "timeout 60 tail -f /work/held/* > /dev/null & echo $! > /tmp/tail.pid; wait",
                ],
            )
            });
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut held = count_share_descriptors(pid, &shared);
            while held < HOLD_FILES && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
                held = count_share_descriptors(pid, &shared);
            }
            std::thread::sleep(Duration::from_secs(1));
            let held = count_share_descriptors(pid, &shared);
            let killed = suite.exec_in(
                "server",
                &project,
                false,
                &[
                    "/bin/sh",
                    "-c",
                    "until [ -s /tmp/tail.pid ]; do sleep 0.1; done; kill $(cat /tmp/tail.pid)",
                ],
            );
            holder.join().unwrap();
            (held, killed)
        });
        assert_eq!(code, 0, "{output}");
        assert!(
            (HOLD_FILES..=HOLD_FILES + MARGIN).contains(&held),
            "the VM holds {held} host descriptors on the share while the guest holds {HOLD_FILES} files"
        );
    }

    /// A box started from a shell whose soft open-file limit is 1024 still holds hundreds of
    /// share files open at once: the VM used to inherit that limit, which split across five
    /// shares left ~60 nodes per share, and a build failed lookups with EMFILE after ~40 opens.
    #[test]
    #[ignore = "boots a real microVM - requires a native hypervisor: cargo test --test boot -- --ignored"]
    fn a_low_launcher_file_limit_still_holds_hundreds_of_share_files_open() {
        use std::fmt::Write as _;
        const FILES: usize = 200;
        let suite = Suite::new();
        let project = suite.create_project_dir("server");
        let shares = suite.get_work_dir().join("shares");
        let deep = shares.join("tree/node_modules/.pnpm/pkg@1.0.0/node_modules/pkg/dist");
        std::fs::create_dir_all(&deep).unwrap();
        for index in 0..FILES {
            std::fs::write(deep.join(index.to_string()), "x").unwrap();
        }
        let mut mounts = format!("    - {}:/work:rw\n", shares.join("tree").display());
        for index in 0..4 {
            let other = shares.join(format!("other{index}"));
            std::fs::create_dir_all(&other).unwrap();
            writeln!(mounts, "    - {}:/other{index}:rw", other.display()).unwrap();
        }
        let recipe = suite.get_work_dir().join("server.yaml");
        std::fs::write(
            &recipe,
            format!("workload:\n  mounts:\n{mounts}  run: exec /bin/sleep infinity\n"),
        )
        .unwrap();
        let project_arg = project.to_str().unwrap();
        assert_eq!(
            suite.run_terra_status(&setup_args(&recipe, project_arg)).1,
            0
        );
        let started = Command::new("/bin/sh")
            .args(["-c", "ulimit -Sn 1024 && exec \"$@\"", "sh"])
            .arg(&suite.terra)
            .args(["server", "-d", "--project", project_arg])
            .env("HOME", &suite.home)
            .env_remove("RUST_LOG")
            .stdin(Stdio::null())
            .status()
            .unwrap();
        assert!(started.success());
        let (output, code) = suite.exec_in(
            "server",
            &project,
            false,
            &[
                "/bin/sh",
                "-c",
                "cd /work/node_modules/.pnpm/pkg@1.0.0/node_modules/pkg/dist && \
             exec tail -f * > /dev/null & sleep 2; ls /proc/$!/fd | wc -l; kill $!",
            ],
        );
        assert_eq!(code, 0, "{output}");
        let held: usize = output.trim().parse().unwrap();
        assert!(
            held >= FILES,
            "tail held {held} descriptors for {FILES} share files"
        );
    }

    /// A single `tail -f` holding files across two mounts under a low launcher hard
    /// open-file limit reports no error, and sampling `/proc/<pid>/fd` shows the
    /// VM's aggregate host descriptor count rises by at least 180 over idle. The box
    /// is local-only: its network broker would refuse a hard limit this low.
    #[test]
    #[ignore = "boots a real microVM - requires a native hypervisor: cargo test --test boot -- --ignored"]
    fn one_tail_across_two_mounts_raises_aggregate_vm_fds() {
        use std::fmt::Write as _;
        const FILES: usize = 100;
        const HOST_LIMIT: usize = 512;
        let suite = Suite::new();
        let project = suite.create_project_dir("server");
        let mut mounts = String::new();
        for name in ["one", "two"] {
            let mount = suite.get_work_dir().join(name);
            std::fs::create_dir_all(&mount).unwrap();
            for index in 0..FILES {
                std::fs::write(mount.join(format!("file-{index}")), "x").unwrap();
            }
            let _ = writeln!(mounts, "    - {}:/{name}:rw", mount.display());
        }
        let recipe = suite.get_work_dir().join("server.yaml");
        std::fs::write(
            &recipe,
            format!(
                "workload:\n  network: {{enabled: false}}\n  mounts:\n{mounts}  run: exec /bin/sleep infinity\n"
            ),
        )
        .unwrap();
        let project_arg = project.to_str().unwrap();
        assert_eq!(
            suite.run_terra_status(&setup_args(&recipe, project_arg)).1,
            0
        );
        let started = Command::new("/bin/sh")
            .args([
                "-c",
                &format!("ulimit -Sn {HOST_LIMIT} && ulimit -Hn {HOST_LIMIT} && exec \"$@\""),
                "sh",
            ])
            .arg(&suite.terra)
            .args(["server", "-d", "--project", project_arg])
            .env("HOME", &suite.home)
            .env_remove("RUST_LOG")
            .stdin(Stdio::null())
            .status()
            .unwrap();
        assert!(started.success());
        let pid = read_vm_pid(&suite, "server");
        let count_fds = || {
            std::fs::read_dir(format!("/proc/{pid}/fd"))
                .unwrap()
                .flatten()
                .count()
        };
        let idle = count_fds();
        let stop = std::sync::atomic::AtomicBool::new(false);
        let (output, code, peak) = std::thread::scope(|scope| {
            let poller = scope.spawn(|| {
                let mut peak = 0;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    peak = peak.max(count_fds());
                    std::thread::sleep(Duration::from_millis(5));
                }
                peak
            });
            let (output, code) = suite.exec_in(
            "server",
            &project,
            false,
            &[
                "/bin/sh",
                "-c",
                "tail -f /one/* /two/* > /dev/null 2> /tmp/tail.err & pid=$!; sleep 2; kill $pid; wait $pid; ! cat /tmp/tail.err | grep .",
            ],
        );
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            (output, code, poller.join().unwrap())
        });
        assert_eq!(code, 0, "{output}");
        assert!(
            peak >= idle + 180,
            "the two mounts only reached {peak} aggregate host descriptors from {idle} idle"
        );
    }
}

/// One sequential run: later groups lean on the detached server VM the ports
/// group boots, so the order is part of the suite.
#[allow(clippy::too_many_lines)]
#[test]
#[ignore = "boots real microVMs - requires a native hypervisor: cargo test --test boot -- --ignored"]
fn run_boot_suite() {
    let s = Suite::new();
    let listener = std::net::TcpListener::bind("127.0.0.1:18080")
        .expect("the boot suite needs host port 18080 free for its server VM");
    drop(listener);

    // == egress: a name is exact, and the subtree is opted into ==
    let out = s.boot("egress", &[]);
    assert!(
        out.contains("ALLOWED_OK"),
        "allowed host unreachable:\n{out}"
    );
    assert!(
        out.contains("SUB_BLOCKED"),
        "a subdomain of an exact rule got out:\n{out}"
    );
    assert!(
        out.contains("DENIED_BLOCKED"),
        "denied host reachable:\n{out}"
    );
    // Host diagnostics stay out of the workload's terminal: they belong in the
    // box's log - and the refusal message is terra's own policy talking.
    let log = std::fs::read_to_string(
        s.get_box_files_path("egress")
            .join("runtime-logs/terra.log"),
    )
    .unwrap_or_default();
    assert!(
        log.contains("policy denied name lookup"),
        "the log does not name the refused query:\n{log}"
    );
    assert!(
        !out.contains("virtio-net:"),
        "guest stream carries host log lines:\n{out}"
    );

    let out = s.boot("egress-wildcard", &[]);
    assert!(
        out.contains("SUB_OK"),
        "wildcard did not reach the subtree:\n{out}"
    );
    assert!(
        out.contains("APEX_BLOCKED"),
        "wildcard reached the apex:\n{out}"
    );

    // == every setup bakes a new root; a restart and reconfigure keep it ==
    let find_bake_id = |out: &str| {
        out.lines()
            .find_map(|l| l.strip_prefix("BAKE_ID=").map(str::to_owned))
    };
    let first = find_bake_id(&s.boot("bake", &[]));
    assert!(first.is_some(), "the workload misses setup's files");
    let bake_project = s.create_project_dir("bake");
    let bake_project = bake_project.to_str().unwrap();
    let restart =
        || find_bake_id(&s.run_terra_command(&["bake", "--foreground", "--project", bake_project]));
    assert_eq!(restart(), first, "a restart replaced the root");
    let (out, code) = s.run_terra_status(&["bake", "reconfigure", "--project", bake_project]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(restart(), first, "reconfigure replaced the root");
    let second = find_bake_id(&s.boot("bake", &[]));
    assert!(
        second.is_some() && second != first,
        "setup kept the root: {second:?} after {first:?}"
    );

    // == a setup whose run fails leaves an unstamped root; the next one replaces it ==
    let flaky_project = s.create_project_dir("flaky");
    let flaky = s.get_work_dir().join("flaky.yaml");
    std::fs::write(
        &flaky,
        "setup:\n  run:\n    - touch /leftover\n    - \"false\"\n",
    )
    .unwrap();
    let set_up_flaky = || s.run_terra_status(&setup_args(&flaky, flaky_project.to_str().unwrap()));
    assert_ne!(set_up_flaky().1, 0, "a failing setup.run passed setup");
    let flaky_files = s.get_box_files_path("flaky");
    assert!(flaky_files.join("rootfs.img").exists());
    assert!(!flaky_files.join("setup-complete").exists());
    std::fs::write(
        &flaky,
        "setup:\n  run:\n    - test ! -e /leftover\n    - echo cleaned > /baked\nworkload:\n  run: exec /bin/cat /baked\n",
    )
    .unwrap();
    assert_eq!(set_up_flaky().1, 0, "setup did not start from a clean root");
    let flaky_boot = s.run_terra_command(&[
        "flaky",
        "--foreground",
        "--project",
        flaky_project.to_str().unwrap(),
    ]);
    assert!(flaky_boot.contains("cleaned"), "{flaky_boot}");

    // == a failed setup of a finished box leaves it unable to start ==
    std::fs::write(&flaky, "setup:\n  run:\n    - \"false\"\n").unwrap();
    assert_ne!(set_up_flaky().1, 0, "a failing setup.run passed setup");
    assert!(!flaky_files.join("setup-complete").exists());
    let refused =
        s.run_terra_output(&["flaky", "-d", "--project", flaky_project.to_str().unwrap()]);
    let reason = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success() && reason.contains("is not set up"),
        "{reason}"
    );

    // == ports + isolation: one VM publishes, another reaches it via hosts ==
    let server = s.create_project_dir("server");
    s.run_terra_command(&setup_args(
        &assets_dir().join("server.yaml"),
        server.to_str().unwrap(),
    ));
    s.run_terra_command(&["server", "-d", "--project", server.to_str().unwrap()]);
    // The gateway binds the host port before the guest listens, so poll for
    // content; ~60s covers the server VM's boot plus its `apk add`.
    let deadline = Instant::now() + Duration::from_mins(1);
    let mut body = String::new();
    while Instant::now() < deadline {
        if let Some(b) = http_get("127.0.0.1:18080", "127.0.0.1")
            && b.contains("HELLO_FROM_VMA")
        {
            body = b;
            break;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    let (server_logs, server_logs_status) =
        s.run_terra_status(&["logs", "--project", server.to_str().unwrap()]);
    assert!(
        body.contains("HELLO_FROM_VMA"),
        "published port never answered on the host loopback (logs status {server_logs_status}):\n{server_logs}"
    );

    // == the state directory is what guards the agent's port ==
    // The supervisor binds `a` for the VMM, and its exec service runs commands as guest
    // root, so the one thing between another account on this host and that
    // port is the mode of the directory it is bound in. terra's own umask
    // cannot be it. Asserted on a box that is *running*, since that is when
    // the sockets exist.
    #[cfg(unix)]
    {
        let files = s.get_box_files_path("server");
        let mode = std::fs::metadata(&files).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode,
            0o700,
            "{} is {mode:o} - another account can reach the root-capable exec service",
            files.display()
        );
        assert!(
            files.join("a").exists(),
            "a running box is missing its agent socket"
        );
    }

    let out = s.boot("client-allowed", &[]);
    assert!(
        out.contains("HELLO_FROM_VMA"),
        "VM with a hosts rule could not reach the exposed port:\n{out}"
    );
    let out = s.boot("client-isolated", &[]);
    assert!(
        !out.contains("HELLO_FROM_VMA") && !out.contains("REACHED"),
        "VM without a hosts rule reached the port:\n{out}"
    );

    let (namespaces, status) = s.exec(
        false,
        &[
            "sh",
            "-ec",
            "test -d /proc/self/ns; test -e /proc/self/ns/user; test -e /proc/self/ns/pid; test -e /proc/self/ns/net; test -e /proc/self/ns/ipc; test -e /proc/self/ns/uts; test -e /proc/self/ns/mnt; test -r /proc/sys/user/max_user_namespaces; test $(cat /proc/sys/user/max_user_namespaces) -gt 0",
        ],
    );
    assert_eq!(status, 0, "unprivileged namespace basics: {namespaces}");
    let namespace_probe = s.compile_probe("namespace");
    s.run_terra_command(&[
        "server",
        "put",
        namespace_probe.to_str().unwrap(),
        "/tmp/terra-namespace-probe",
        "--project",
        server.to_str().unwrap(),
    ]);
    // A file sent from Windows arrives without the executable bit.
    let (namespace_probe, status) = s.exec(
        false,
        &[
            "sh",
            "-ec",
            "chmod 755 /tmp/terra-namespace-probe; exec /tmp/terra-namespace-probe",
        ],
    );
    assert_eq!(
        status, 0,
        "unprivileged namespace creation: {namespace_probe}"
    );
    let (kernel_basics, status) = s.exec(
        true,
        &[
            "sh",
            "-ec",
            "mkdir -p /dev/net; if test ! -e /dev/net/tun; then mknod /dev/net/tun c 10 200; fi; test -c /dev/net/tun; : <> /dev/net/tun; apk add --no-cache iproute2; ip link add terra-veth0 type veth peer name terra-veth1; ip link add terra-br0 type bridge; ip link set terra-veth0 master terra-br0; ip link del terra-veth0; ip link del terra-br0",
        ],
    );
    assert_eq!(status, 0, "guest kernel container basics: {kernel_basics}");
    // The workload beside it is untouched: still uid 1000, no standing
    // escalation of its own - a `sudo:` grant is the thing this is not.
    assert!(s.exec(false, &["id", "-u"]).0.contains("1000"));
    // == detach: -d hands the box to a background VM ==
    // Fire-and-forget once the box is confirmed up: exit 0 whatever the
    // workload later does; console and state stay reachable via logs/status.
    // (A child that dies *before* owning the box names its logs and passes on its exit
    // code - boot/lock failure, which no recipe can arrange.)
    let oneshot = s.get_work_dir().join("oneshot.yaml");
    std::fs::write(&oneshot, "workload:\n  run: 'echo ONESHOT_RAN; exit 7'\n").unwrap();
    let oneshot_box = s.create_project_dir("oneshot");
    s.run_terra_command(&setup_args(&oneshot, oneshot_box.to_str().unwrap()));
    let out = Command::new(&s.terra)
        .args(["oneshot", "-d", "--project", oneshot_box.to_str().unwrap()])
        .env("HOME", &s.home)
        .env("USERPROFILE", &s.home)
        .env_remove("RUST_LOG")
        .stdin(Stdio::null())
        .output()
        .expect("running terra");
    let narration = String::from_utf8_lossy(&out.stderr);
    assert!(
        narration.contains("started"),
        "-d did not say the box started:\n{narration}"
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "-d did not exit 0 after handing the box over"
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline
        && !s
            .run_terra_command(&["ls", "--project", oneshot_box.to_str().unwrap()])
            .contains("stopped")
    {
        std::thread::sleep(Duration::from_secs(1));
    }
    assert!(
        s.run_terra_command(&["ls", "--project", oneshot_box.to_str().unwrap()])
            .contains("stopped"),
        "the box did not run to completion in the background"
    );
    // The log is the box's diagnostics - the boot is in it, the workload's
    // terminal is not. A detached run nobody attaches to is broadcast to the
    // session and to nothing else, which is why a box that wants a record of
    // its own output writes one to a volume it keeps.
    let log = s.run_terra_command(&["logs", "--project", oneshot_box.to_str().unwrap()]);
    assert!(
        log.contains("starting"),
        "the boot is not in the log:\n{log}"
    );
    assert!(
        !log.contains("ONESHOT_RAN"),
        "the workload's terminal reached the log:\n{log}"
    );

    // == daemons: background commands restarted on failure ==
    // Each line runs beside the workload as guest root; a non-zero exit
    // respawns it after a second, exit 0 leaves it done. The workload waits a
    // few seconds, so the console shows both the one-shot daemon and the
    // crash loop's restarts - then the box exits 0.
    let daemon_recipe = s.get_work_dir().join("daemon.yaml");
    std::fs::write(
        &daemon_recipe,
        "workload:
  daemons:
    - echo DAEMON_STARTED
    - \"echo CRASH; exit 3\"
  run: 'sleep 4; echo WORKLOAD_DONE'
",
    )
    .unwrap();
    let daemon_project = s.create_project_dir("daemon");
    let daemon_dir = daemon_project.to_str().unwrap();
    s.run_terra_command(&setup_args(&daemon_recipe, daemon_dir));
    let (out, code) = s.run_terra_status(&["daemon", "--foreground", "--project", daemon_dir]);
    assert_eq!(
        code, 0,
        "a box with daemons did not exit with its workload:\n{out}"
    );
    assert!(out.contains("DAEMON_STARTED"), "{out}");
    assert!(out.contains("WORKLOAD_DONE"), "{out}");
    assert!(
        out.matches("CRASH").count() >= 2,
        "the crashing daemon was not restarted:\n{out}"
    );

    let status_recipe = s.get_work_dir().join("exit-status.yaml");
    std::fs::write(&status_recipe, "workload:\n  run: kill -TERM $$\n").unwrap();
    let status_project = s.create_project_dir("exit-status");
    let status_dir = status_project.to_str().unwrap();
    s.run_terra_command(&setup_args(&status_recipe, status_dir));
    // A signal death is `128 + signal`, the way a shell spells it - and the way
    // `terra exec` already reports one, so a box and a command agree.
    assert_eq!(
        s.run_terra_status(&["exit-status", "--foreground", "--project", status_dir])
            .1,
        128 + 15,
        "a signalled workload was not reported as 128 + signal"
    );
}

#[test]
#[ignore = "requires a native hypervisor"]
#[allow(clippy::too_many_lines)]
fn run_mount_boot_suite() {
    let s = Suite::new();

    // == workdir: created when missing, owned by the workload user ==
    let (out, _) = s.boot_with_share("workdir", &[]);
    assert!(out.contains("PWD=/work/nested/deep"), "{out}");
    assert!(out.contains("ON_START_DIR=/work/nested/deep"), "{out}");
    assert!(out.contains("OWNER=1000:1000"), "{out}");
    assert!(out.contains("WRITE_OK"), "{out}");

    // == ownership: the FS always maps to terri; --root is exec-only ==
    let (out, prj) = s.boot_with_share("ownership", &[]);
    assert!(
        out.contains("EXEC=1000"),
        "default workload not terri:\n{out}"
    );
    assert!(out.contains("WORK=1000:1000"), "{out}");
    assert!(
        out.contains("NOFILE=1024:524288"),
        "the workload's open-file limits are not the agent's:\n{out}"
    );
    assert!(out.contains("WF_OK"), "{out}");
    assert!(out.contains("VOL=1000:1000"), "{out}");
    assert_eq!(std::fs::read(prj.join("wf")).unwrap(), b"w\n");
    #[cfg(unix)]
    assert_eq!(
        Suite::read_file_uid(&prj.join("wf")),
        Some(s.host_uid),
        "host file not owned by the launching user"
    );
    let (out, prj) = s.boot_with_share("ownership", &["--root"]);
    assert!(out.contains("EXEC=0"), "--root workload not root:\n{out}");
    assert!(
        out.contains("WORK=1000:1000"),
        "--root changed the FS mapping:\n{out}"
    );
    assert!(out.contains("WF_OK"), "{out}");
    assert_eq!(std::fs::read(prj.join("wf")).unwrap(), b"w\n");
    #[cfg(unix)]
    assert_eq!(Suite::read_file_uid(&prj.join("wf")), Some(s.host_uid));

    // == a guest repository keeps Git metadata, links, mmap writes, and atomic replaces ==
    let repository = s.create_project_dir("shared-repository");
    #[cfg(unix)]
    let setgid = if cfg!(target_os = "linux") { 0o2000 } else { 0 };
    #[cfg(unix)]
    {
        let shared = repository.join("shared");
        std::fs::create_dir(&shared).unwrap();
        let mode = PermissionsExt::from_mode(0o775 | setgid);
        std::fs::set_permissions(&shared, mode).unwrap();
    }
    let out = s.boot_with_repository_mount(
        "mount-repository",
        &repository,
        false,
        &r#"
git -C /work init
git -C /work config user.email terra@example.test
git -C /work config user.name terra
printf base > /work/base
ln /work/base /work/hard
ln -s base /work/link
git -C /work add base hard link
git -C /work commit -m base
base=$(git -C /work branch --show-current)
git -C /work checkout -b feature
printf feature > /work/feature
git -C /work add feature
git -C /work commit -m feature
git -C /work checkout "$base"
printf main > /work/main
git -C /work add main
git -C /work commit -m main
git -C /work merge --no-edit feature
git -C /work repack -ad
git -C /work fsck --no-dangling
inode=$(stat -c %i /work/link)
test "$(stat -c %i /work/link)" = "$inode"
git -C /work status --porcelain
git -C /work --no-pager diff
test -z "$(git -C /work status --porcelain)"
test -z "$(git -C /work diff)"
python3 - <<'PY'
import glob
import errno
import mmap
import os
import py_compile
import time
from pathlib import Path
path = '/work/mapped'
with open(path, 'wb') as file:
    file.truncate(4096)
with open(path, 'r+b') as file:
    mapped = mmap.mmap(file.fileno(), 0)
    mapped[:4] = b'mmap'
    mapped.flush()
    mapped.close()
with open(path, 'r+b') as file:
    file.truncate(2)
with open(path, 'r+b') as file:
    assert file.read() == b'mm'
with open(glob.glob('/work/.git/objects/pack/*.pack')[0], 'rb') as file:
    packed = mmap.mmap(file.fileno(), 0, access=mmap.ACCESS_READ)
    assert len(packed) > 0
    packed.close()
Path('/work/edited').write_text('old')
with open('/work/edited') as previous:
    Path('/work/edited.tmp').write_text('new')
    os.replace('/work/edited.tmp', '/work/edited')
    assert previous.read() == 'old'
assert Path('/work/edited').read_text() == 'new'
Path('/work/build.py').write_text('answer = 42\n')
py_compile.compile('/work/build.py', cfile='/work/build.pyc', doraise=True)
assert Path('/work/build.pyc').stat().st_size > 0
Path('/work/kept').write_text('kept')
os.link('/work/kept', '/work/alias')
os.unlink('/work/alias')
assert Path('/work/kept').read_text() == 'kept'
os.unlink('/work/kept')
with open('/work/scratch', 'w+b') as scratch:
    os.unlink('/work/scratch')
    scratch.write(b'scratch')
    time.sleep(1.5)
    scratch.seek(0)
    assert scratch.read() == b'scratch'
    os.ftruncate(scratch.fileno(), 3)
    assert os.fstat(scratch.fileno()).st_size == 3

def unsupported(name, operation):
    try:
        operation()
    except OSError as error:
        assert error.errno == errno.EOPNOTSUPP, (name, error)
    else:
        raise AssertionError(f'{name} unexpectedly succeeded')

HOST_MODE_ASSERTIONS
for _ in range(2):
    unsupported('setxattr', lambda: os.setxattr(path, 'user.terra', b'guest-value'))
    unsupported('getxattr', lambda: os.getxattr(path, 'user.terra'))
    unsupported('listxattr', lambda: os.listxattr(path))
    unsupported('removexattr', lambda: os.removexattr(path, 'user.terra'))
with open(path, 'r+b') as file:
    unsupported('fallocate', lambda: os.posix_fallocate(file.fileno(), 0, 1))
    unsupported('seek-data', lambda: os.lseek(file.fileno(), 0, os.SEEK_DATA))
try:
    os.open(b'/work/\xff', os.O_WRONLY | os.O_CREAT, 0o600)
except OSError as error:
    assert error.errno == errno.EILSEQ, error
else:
    raise AssertionError('non-UTF-8 name unexpectedly succeeded')
print('UNSUPPORTED_MOUNT_OPERATIONS_OK')
PY
git -C /work add mapped edited build.py build.pyc
git -C /work commit -m mmap
echo REPOSITORY_OK
"#
        .replace(
            "HOST_MODE_ASSERTIONS",
            if cfg!(windows) {
                "os.chmod(path, 0o400)\nassert os.stat(path).st_mode & 0o7777 == 0o555\nos.chmod(path, 0o600)\nassert os.stat(path).st_mode & 0o7777 == 0o755\nos.mkdir('/work/modes')\nunsupported('chmod directory', lambda: os.chmod('/work/modes', 0o700))\nos.rmdir('/work/modes')"
            } else {
                "os.chmod(path, 0o600)\nassert os.stat(path).st_mode & 0o7777 == 0o600\nos.umask(0)\nos.close(os.open('/work/shared/file', os.O_CREAT, 0o666))\nassert os.stat('/work/shared/file').st_mode & 0o7777 == 0o666\nos.unlink('/work/shared/file')\nos.mkdir('/work/shared/made', 0o777)"
            },
        ),
    );
    assert!(out.contains("REPOSITORY_OK"), "{out}");
    assert!(out.contains("UNSUPPORTED_MOUNT_OPERATIONS_OK"), "{out}");
    assert!(repository.join(".git/objects/pack").is_dir());
    assert_eq!(std::fs::read(repository.join("mapped")).unwrap(), b"mm");
    #[cfg(unix)]
    {
        let made = std::fs::metadata(repository.join("shared/made")).unwrap();
        assert_eq!(made.permissions().mode() & 0o7777, 0o777 | setgid);
    }
    let out = s.boot_with_repository_mount(
        "mount-repo-ro",
        &repository,
        true,
        r#"
git -C /work fsck --no-dangling
git -C /work status --porcelain
test -z "$(git -C /work status --porcelain)"
test "$(cat /work/feature)" = feature
echo REPOSITORY_READONLY_OK
"#,
    );
    assert!(out.contains("REPOSITORY_READONLY_OK"), "{out}");
}

/// Setup shares default to writable and honor explicit read-only access.
/// Each phase's shares are absent from the other; the same guest path can back
/// both phases with different hosts, and setup copies into the root persist.
#[test]
#[ignore = "requires a native hypervisor"]
fn setup_and_workload_mounts_are_phase_scoped() {
    let suite = Suite::new();
    let setup_input = suite.get_work_dir().join("setup-input");
    let setup_only = suite.get_work_dir().join("setup-only");
    let runtime_input = suite.get_work_dir().join("runtime-input");
    let setup_output = suite.get_work_dir().join("setup-output");
    for directory in [&setup_input, &setup_only, &runtime_input, &setup_output] {
        std::fs::create_dir(directory).unwrap();
    }
    std::fs::write(setup_input.join("seed"), "SETUP_SEED").unwrap();
    std::fs::write(setup_only.join("seed"), "SETUP_SEED").unwrap();
    std::fs::write(runtime_input.join("seed"), "RUNTIME_SEED").unwrap();
    std::fs::write(runtime_input.join("runtime-only"), "RUNTIME_ONLY").unwrap();
    let recipe = suite.get_work_dir().join("phases.yaml");
    std::fs::write(
        &recipe,
        format!(
            "\
hw: {{cpus: 1, mem_mib: 256}}
setup:
  workdir: /work
  mounts:
    - {}:/work:ro
    - {}:/setup-only:ro
    - {}:/setup-writable:rw
  run:
    - test \"$(pwd)\" = /work
    - test \"$(cat /work/seed)\" = SETUP_SEED
    - if touch /work/forbidden 2>/dev/null; then exit 1; fi
    - test ! -e /work/runtime-only
    - printf HOST_WRITE > /setup-writable/written
    - printf SETUP_COPY > /setup-output
    - echo SETUP_PHASE_OK
workload:
  workdir: /work/nested/deep
  mounts:
    - {}:/work:rw
  on_start:
    - test \"$(pwd)\" = /work/nested/deep && printf ON_START > /work/on-start
  pre_stop:
    - test \"$(pwd)\" = /work/nested/deep && printf PRE_STOP > /work/pre-stop
  daemons:
    - test \"$(pwd)\" = /work/nested/deep && printf DAEMON > /work/daemon && exec sleep 600
  run: |
    set -e
    test \"$(pwd)\" = /work/nested/deep
    test \"$(cat /work/seed)\" = RUNTIME_SEED
    test -f /work/runtime-only
    test ! -e /work/forbidden
    test ! -e /setup-only/seed
    test ! -e /setup-writable/written
    test \"$(cat /setup-output)\" = SETUP_COPY
    test \"$(cat /work/on-start)\" = ON_START
    printf RUNTIME_PHASE_OK > /work/runtime
    exec sleep 600
",
            setup_input.display(),
            setup_only.display(),
            setup_output.display(),
            runtime_input.display(),
        ),
    )
    .unwrap();
    let project = suite.create_project_dir("phases");
    let project = project.to_str().unwrap();
    let (setup, code) = suite.run_terra_status(&setup_args(&recipe, project));
    assert_eq!(code, 0, "{setup}");
    assert!(setup.contains("SETUP_PHASE_OK"), "{setup}");
    assert_eq!(
        std::fs::read(setup_output.join("written")).unwrap(),
        b"HOST_WRITE"
    );
    assert!(
        !setup_input.join("forbidden").exists(),
        "a setup mount accepted a write"
    );

    let (start, code) = suite.run_terra_status(&["phases", "-d", "--project", project]);
    assert_eq!(code, 0, "{start}");
    let deadline = Instant::now() + Duration::from_secs(10);
    for (name, expected) in [("runtime", "RUNTIME_PHASE_OK"), ("daemon", "DAEMON")] {
        let marker = runtime_input.join(name);
        while !std::fs::read_to_string(&marker).is_ok_and(|contents| contents == expected) {
            assert!(Instant::now() < deadline, "missing {name} marker");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    let (stop, code) = suite.run_terra_status(&["phases", "stop", "--project", project]);
    assert_eq!(code, 0, "{stop}");
    assert_eq!(
        std::fs::read(runtime_input.join("pre-stop")).unwrap(),
        b"PRE_STOP"
    );
}

#[cfg(unix)]
#[test]
#[ignore = "requires a native hypervisor"]
fn retargeting_a_setup_mount_takes_effect_at_the_next_approved_setup() {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;

    let suite = Suite::new();
    let project = suite.create_project_dir("retarget");
    let source = project.join("sdk");
    let recipe = "setup:
  network: {enabled: false}
  mounts: [./sdk:/sdk:ro]
  run: [cp /sdk/seed /baked-seed]
workload: {network: {enabled: false}, run: cat /baked-seed}
";
    std::fs::write(project.join("retarget.yaml"), recipe).unwrap();
    let mut pin = String::from("--trust-recipe=");
    for byte in Sha256::digest(recipe) {
        write!(pin, "{byte:02x}").unwrap();
    }
    let project = project.to_str().unwrap();
    let setup = ["retarget", "setup", &pin, "--project", project];
    let set_source = |seed: &str| {
        let directory = suite.get_work_dir().join(seed);
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(directory.join("seed"), seed).unwrap();
        std::os::unix::fs::symlink(directory, &source).unwrap();
    };
    let assert_baked_seed = |seed: &str| {
        let (output, code) =
            suite.run_terra_status(&["retarget", "--foreground", "--project", project]);
        assert_eq!(code, 0, "{output}");
        assert!(output.contains(seed), "{output}");
    };
    set_source("FIRST_SOURCE");
    let (output, code) = suite.run_terra_status(&setup);
    assert_eq!(code, 0, "{output}");

    std::fs::remove_file(&source).unwrap();
    set_source("SECOND_SOURCE");
    let (output, code) = suite.run_terra_status(&["retarget", "reconfigure", "--project", project]);
    assert_eq!(code, 0, "{output}");
    assert_baked_seed("FIRST_SOURCE");

    let refused = suite.run_terra_output(&["retarget", "setup", "--project", project]);
    assert!(!refused.status.success(), "{refused:?}");
    let reason = String::from_utf8_lossy(&refused.stderr);
    for expected in ["resolves to", "SECOND_SOURCE", "--trust-recipe"] {
        assert!(reason.contains(expected), "{reason}");
    }
    let output = suite.run_terra_output(&setup);
    assert!(output.status.success(), "{output:?}");
    let reason = String::from_utf8_lossy(&output.stderr);
    assert!(
        reason.contains("setup.mounts[0] resolves to") && reason.contains("SECOND_SOURCE"),
        "{reason}"
    );
    assert_baked_seed("SECOND_SOURCE");
}

/// Volumes retain setup's writes without journal recovery, even when a leftover
/// process holds a file open. Setup and runtime can enter volume workdirs with
/// a read-only root image and separate read-only shares.
/// Setup may unmount a volume itself and remove its mount point before cleanup.
/// A symlink in the root image can provide a different layout for workload paths.
#[test]
#[ignore = "requires a native hypervisor"]
fn setup_leaves_volumes_clean_with_readonly_shares() {
    for workdir in ["/cache/run/deep", "/data/run/deep", "/build/cache/run/deep"] {
        assert_setup_leaves_clean_volumes(workdir);
    }
}

fn assert_setup_leaves_clean_volumes(workdir: &str) {
    let suite = Suite::new();
    let source = suite.get_work_dir().join("setup-input");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("host-seed"), "HOST_SEED").unwrap();
    let recipe = suite.get_work_dir().join("setup-volumes.yaml");
    std::fs::write(
        &recipe,
        format!(
            "\
hw: {{cpus: 1, mem_mib: 256, rootfs_readonly: true}}
volumes:
  - {{name: cache, guest: /cache, size_mib: 8}}
  - {{name: data, guest: /data, size_mib: 8}}
setup:
  network: {{enabled: false}}
  workdir: /cache/setup/deep
  mounts:
    - {}:/work:ro
  run:
    - mkdir -p /build && ln -s /cache /build/cache
    - printf VOLUME_SEED > /cache/seed
    - printf DETACHED_SEED > /data/seed
    - umount /data
    - if test {workdir} = /data/run/deep; then rmdir /data; fi
    - if touch /work/forbidden 2>/dev/null; then exit 1; fi
    - setsid sh -c 'exec 3>>/cache/held; touch /run/volume-writer-ready; exec sleep 1000' </dev/null >/dev/null 2>&1 &
    - while test ! -e /run/volume-writer-ready; do sleep 0.01; done
workload:
  network: {{enabled: false}}
  workdir: {workdir}
  mounts:
    - {}:/work:ro
  run: |
    set -e
    test \"$(cat /cache/seed)\" = VOLUME_SEED
    test \"$(cat /data/seed)\" = DETACHED_SEED
    test \"$(cat /work/host-seed)\" = HOST_SEED
    test \"$(id -u)\" != 0
    printf RUNTIME_WRITE > runtime-output
    echo SETUP_VOLUMES_OK
",
            source.display(),
            source.display(),
        ),
    )
    .unwrap();
    let project = suite.create_project_dir("setup-volumes");
    let project = project.to_str().unwrap();
    let (setup, code) = suite.run_terra_status(&setup_args(&recipe, project));
    assert_eq!(code, 0, "{setup}");
    let files = suite.get_box_files_path("setup-volumes");
    for image in ["rootfs.img", "vol-cache.img", "vol-data.img"] {
        assert_clean_ext4_image(&files.join(image));
    }
    let (boot, code) =
        suite.run_terra_status(&["setup-volumes", "--foreground", "--project", project]);
    assert_eq!(code, 0, "{boot}");
    assert!(boot.contains("SETUP_VOLUMES_OK"), "{boot}");
    assert_eq!(
        std::fs::read(source.join("host-seed")).unwrap(),
        b"HOST_SEED"
    );
    assert!(!source.join("seed").exists());
    assert!(!source.join("run").exists());
    assert!(!source.join("forbidden").exists());
}

fn assert_clean_ext4_image(image: &std::path::Path) {
    use std::io::{Read as _, Seek as _};
    const SUPERBLOCK_INCOMPAT_OFFSET: u64 = 1024 + 0x60;
    const INCOMPAT_RECOVER: u32 = 0x4;
    let mut file = std::fs::File::open(image).unwrap();
    file.seek(std::io::SeekFrom::Start(SUPERBLOCK_INCOMPAT_OFFSET))
        .unwrap();
    let mut incompat = [0; 4];
    file.read_exact(&mut incompat).unwrap();
    assert_eq!(
        u32::from_le_bytes(incompat) & INCOMPAT_RECOVER,
        0,
        "{} still needs journal recovery after setup",
        image.display()
    );
}

#[test]
#[ignore = "requires a native hypervisor"]
fn a_busy_setup_volume_still_leaves_the_root_and_other_volume_clean() {
    let suite = Suite::new();
    let project = suite.create_project_dir("busy-volume");
    let recipe = project.join("busy-volume.yaml");
    std::fs::write(
        &recipe,
        "volumes:
  - {name: free, guest: /free, size_mib: 8}
  - {name: busy, guest: /busy, size_mib: 8}
setup:
  network: {enabled: false}
  run:
    - mkdir /busy/nested && mount -t tmpfs tmpfs /busy/nested
    - echo VOLUME_BUSY
",
    )
    .unwrap();
    let output = suite.run_terra_output(&setup_args(&recipe, project.to_str().unwrap()));
    let setup = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{setup}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("VOLUME_BUSY"),
        "{setup}"
    );
    let diagnostics = suite.run_terra_command(&[
        "busy-volume",
        "logs",
        "--diagnostics",
        "--project",
        project.to_str().unwrap(),
    ]);
    assert!(
        diagnostics
            .lines()
            .any(|line| line.contains("unmounting setup volume /busy:")
                && line.contains("os error 16")),
        "{diagnostics}"
    );
    let files = suite.get_box_files_path("busy-volume");
    assert!(!files.join("setup-complete").exists());
    assert_clean_ext4_image(&files.join("vol-free.img"));
    assert_clean_ext4_image(&files.join("rootfs.img"));
}

/// A setup share and a tmpfs stacked over it must both be detached before the
/// root's per-boot links and nested workload mount point can be restored.
/// Setup can detach another input itself before finalization.
#[test]
#[ignore = "requires a native hypervisor"]
fn setup_detaches_shares_before_restoring_per_boot_links() {
    let suite = Suite::new();
    let source = suite.get_work_dir().join("setup-input");
    let detached = suite.get_work_dir().join("detached-input");
    for directory in [&source, &detached] {
        std::fs::create_dir(directory).unwrap();
        std::fs::write(directory.join("README.md"), "HOST_INPUT").unwrap();
    }
    let recipe = suite.get_work_dir().join("per-boot-links.yaml");
    std::fs::write(
        &recipe,
        format!(
            "\
hw: {{cpus: 1, mem_mib: 256, rootfs_readonly: true}}
setup:
  network: {{enabled: false}}
  workdir: /terra
  mounts:
    - {}:/terra:ro
    - {}:/detached:ro
  run:
    - test \"$(cat README.md)\" = HOST_INPUT
    - test \"$(cat /detached/README.md)\" = HOST_INPUT && umount /detached
    - mount -t tmpfs tmpfs /terra
workload:
  network: {{enabled: false}}
  mounts:
    - {}:/terra/input:ro
  run: |
    set -e
    test -L /terra/README.md
    test \"$(cat /terra/README.md)\" != HOST_INPUT
    test \"$(cat /terra/input/README.md)\" = HOST_INPUT
    test ! -e /detached/README.md
    echo PER_BOOT_LINKS_OK
",
            source.display(),
            detached.display(),
            source.display(),
        ),
    )
    .unwrap();
    let project = suite.create_project_dir("per-boot-links");
    let project = project.to_str().unwrap();
    let (setup, code) = suite.run_terra_status(&setup_args(&recipe, project));
    assert_eq!(code, 0, "{setup}");
    let (boot, code) =
        suite.run_terra_status(&["per-boot-links", "--foreground", "--project", project]);
    assert_eq!(code, 0, "{boot}");
    assert!(boot.contains("PER_BOOT_LINKS_OK"), "{boot}");
    assert_eq!(
        std::fs::read(source.join("README.md")).unwrap(),
        b"HOST_INPUT"
    );
}

/// Setup's workdir is created inside the root image and its copies persist.
/// Setup can remove the runtime workdir, which is restored before a read-only
/// runtime boot enters it. An existing shared setup/workload workdir keeps root ownership.
#[test]
#[ignore = "requires a native hypervisor"]
fn setup_workdir_is_prepared_in_the_root() {
    for (setup_cleanup, expected_owner) in [
        ("test -d /prepared/deep", "0"),
        ("rm -rf /prepared/deep", "$(id -u)"),
    ] {
        let suite = Suite::new();
        let recipe = suite.get_work_dir().join("setup-workdir.yaml");
        std::fs::write(
            &recipe,
            format!(
                "\
hw: {{cpus: 1, mem_mib: 256, rootfs_readonly: true}}
setup:
  workdir: /prepared/deep
  run:
    - test \"$(pwd)\" = /prepared/deep
    - printf ROOT_WORKDIR > /prepared/value
    - {setup_cleanup}
workload:
  workdir: /prepared/deep
  run: |
    set -e
    test \"$(pwd)\" = /prepared/deep
    test \"$(stat -c %u .)\" = \"{expected_owner}\"
    test \"$(cat /prepared/value)\" = ROOT_WORKDIR
    echo SETUP_WORKDIR_OK
"
            ),
        )
        .unwrap();
        let project = suite.create_project_dir("setup-workdir");
        let project = project.to_str().unwrap();
        let (setup, code) = suite.run_terra_status(&setup_args(&recipe, project));
        assert_eq!(code, 0, "{setup}");
        let (boot, code) =
            suite.run_terra_status(&["setup-workdir", "--foreground", "--project", project]);
        assert_eq!(code, 0, "{boot}");
        assert!(boot.contains("SETUP_WORKDIR_OK"), "{boot}");
    }
}

#[test]
#[ignore = "requires a native hypervisor"]
fn setup_reports_mount_and_workdir_failures_on_the_console_and_in_diagnostics() {
    for (name, setup, cause) in [
        (
            "setup-bad-workdir",
            "workdir: /etc/passwd",
            "creating setup workdir /etc/passwd",
        ),
        (
            "setup-bad-mount",
            "mounts: [.:/etc/passwd:ro]",
            "creating mount point /etc/passwd",
        ),
    ] {
        let suite = Suite::new();
        let recipe = suite.get_work_dir().join(format!("{name}.yaml"));
        std::fs::write(
            &recipe,
            format!(
                "hw: {{cpus: 1, mem_mib: 256}}\nsetup:\n  network: {{enabled: false}}\n  {setup}\n"
            ),
        )
        .unwrap();
        let project = suite.create_project_dir(name);
        let output = suite.run_terra_output(&setup_args(&recipe, project.to_str().unwrap()));
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{stderr}");
        assert!(stdout.contains(cause), "stdout: {stdout}\nstderr: {stderr}");
        let diagnostics = suite.run_terra_command(&[
            name,
            "logs",
            "--diagnostics",
            "--project",
            project.to_str().unwrap(),
        ]);
        assert!(diagnostics.contains(cause), "{diagnostics}");
        assert!(stderr.contains("setup failed - fix the recipe"), "{stderr}");
        let retry = stderr
            .split('`')
            .find(|word| word.starts_with("terra --project "));
        assert!(
            retry.is_some_and(|command| command.ends_with(&format!(" {name} setup"))),
            "{stderr}"
        );
        assert!(
            !suite
                .get_box_files_path(name)
                .join("setup-complete")
                .exists()
        );
    }
}

/// Opens both pty ends through std, which sets `O_CLOEXEC` atomically, so a terra another test
/// spawns meanwhile cannot inherit the console and keep it open after this test's terra exits.
#[cfg(unix)]
#[allow(unsafe_code)]
fn console_input() -> (std::fs::File, std::fs::File) {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    static PTSNAME_BUFFER: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let open_console_end = |path: &Path| {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(path)
            .unwrap()
    };
    let master = open_console_end(Path::new("/dev/ptmx"));
    let fd = master.as_raw_fd();
    // SAFETY: `fd` is an open pty master.
    let is_slave_unlocked = unsafe { libc::grantpt(fd) == 0 && libc::unlockpt(fd) == 0 };
    assert!(is_slave_unlocked, "{}", std::io::Error::last_os_error());
    let slave_path = {
        let _buffer = PTSNAME_BUFFER.lock().unwrap();
        // SAFETY: `fd` is an open pty master, and the lock keeps other callers from overwriting
        // ptsname's static buffer before it is copied out.
        unsafe {
            let name = libc::ptsname(fd);
            assert!(!name.is_null(), "{}", std::io::Error::last_os_error());
            std::ffi::CStr::from_ptr(name).to_str().unwrap().to_owned()
        }
    };
    (master, open_console_end(Path::new(&slave_path)))
}

#[cfg(unix)]
fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(unix)]
#[derive(Clone, Copy)]
enum ConsoleStdout {
    Console,
    Pipe,
}

#[cfg(unix)]
#[derive(Clone, Copy)]
enum ConsoleEnd {
    /// Presses the detach key, in the form this terminal sends it.
    DetachAtReady(&'static [u8]),
    CommandExits,
}

/// Runs terra with stdin on a pty and stderr there too unless stdout is piped, waits for `ready`
/// in the pipe or else on the pty, ends the run as `end` says, and returns the output up to and
/// after `ready`.
#[cfg(unix)]
fn run_at_console(
    suite: &Suite,
    args: &[&str],
    stdout: ConsoleStdout,
    ready: &[u8],
    end: ConsoleEnd,
) -> (Vec<u8>, Vec<u8>, std::process::ExitStatus) {
    use std::io::{Read as _, Write as _};
    let (mut master, slave) = console_input();
    let (stdout, stderr) = match stdout {
        ConsoleStdout::Console => (
            Stdio::from(slave.try_clone().unwrap()),
            Stdio::from(slave.try_clone().unwrap()),
        ),
        ConsoleStdout::Pipe => (Stdio::piped(), Stdio::inherit()),
    };
    let mut child = Command::new(&suite.terra)
        .args(args)
        .env("HOME", &suite.home)
        .env("USERPROFILE", &suite.home)
        .env("TERM", "xterm-256color")
        .env_remove("RUST_LOG")
        .stdin(slave)
        .stdout(stdout)
        .stderr(stderr)
        .spawn()
        .unwrap();
    let mut source: Box<dyn std::io::Read + Send> = match child.stdout.take() {
        Some(pipe) => Box::new(pipe),
        None => Box::new(master.try_clone().unwrap()),
    };
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = [0; 4096];
        loop {
            match source.read(&mut bytes) {
                Ok(0) => break,
                Ok(len) => {
                    if sender.send(bytes[..len].to_vec()).is_err() {
                        break;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    });
    // Longer than terra's own 90 s boot budget, so a slow boot reports its own error instead of
    // the harness timing out first.
    let deadline = Instant::now() + Duration::from_secs(180);
    let mut output = Vec::new();
    let mut is_ready = false;
    let status = loop {
        match receiver.recv_timeout(Duration::from_millis(50)) {
            Ok(bytes) => output.extend_from_slice(&bytes),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
        if !is_ready && find_bytes(&output, ready).is_some() {
            is_ready = true;
            if let ConsoleEnd::DetachAtReady(detach_key) = end {
                master
                    .write_all(detach_key)
                    .expect("pressing the detach key on the console");
            }
        }
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("{args:?} timed out: {:?}", String::from_utf8_lossy(&output));
        }
    };
    // The reset is written just before exit; read until the console closes rather than for a
    // fixed window a loaded host could outlast.
    let drain_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < drain_deadline {
        match receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(bytes) => output.extend_from_slice(&bytes),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    let split = find_bytes(&output, ready).unwrap_or_else(|| {
        panic!(
            "{args:?} never printed {:?}: {:?}",
            String::from_utf8_lossy(ready),
            String::from_utf8_lossy(&output)
        )
    }) + ready.len();
    let after = output.split_off(split);
    (output, after, status)
}

/// Part of the fixed reset terra writes when it hands the terminal back.
#[cfg(unix)]
const TERMINAL_RESET_PARTS: [&[u8]; 15] = [
    b"\x1b[?2026l",
    b"\x1b[?1049h\x1b[=0u\x1b[?1049l",
    b"\x1b[>4m\x1b[=0u",
    b"\x1b[?9l",
    b"\x1b[?1000l",
    b"\x1b[?1005l",
    b"\x1b[?1006l",
    b"\x1b[?1015l",
    b"\x1b[?1016l",
    b"\x1b[?1004l",
    b"\x1b[?5l",
    b"\x1b[?25h",
    b"\x1b[?2004l",
    b"\x1b[?7h",
    b"\x1b[0 q",
];

#[cfg(unix)]
fn assert_terminal_reset(output: &[u8], context: &str) {
    for part in TERMINAL_RESET_PARTS {
        assert!(
            find_bytes(output, part).is_some(),
            "{context}: {:?} missing from {:?}",
            String::from_utf8_lossy(part),
            String::from_utf8_lossy(output)
        );
    }
}

/// The exec half of `handing_back_the_terminal_resets_the_modes_the_box_switched_on`.
#[cfg(unix)]
fn assert_exec_resets_the_terminal(suite: &Suite, project: &str) {
    for tty_flag in ["--tty", "--no-tty"] {
        let exec = [
            "modes",
            "exec",
            tty_flag,
            "--project",
            project,
            "--",
            "sh",
            "-c",
            "printf '\\033[?1000hEXEC_ON'",
        ];
        let (_, ended, status) = run_at_console(
            suite,
            &exec,
            ConsoleStdout::Console,
            b"EXEC_ON",
            ConsoleEnd::CommandExits,
        );
        assert!(status.success(), "{tty_flag} exec exited {status}");
        assert_terminal_reset(&ended, &format!("{tty_flag} exec"));
    }
}

/// The host terminal is handed back with a fixed reset however the box's program switched it:
/// detaching after the program entered the alternate screen with mouse reporting resets the
/// terminal, a redirected stdout gets no reset, and exec resets the terminal whether or not the
/// command had a tty. Attaching again switches the modes back on, because the program will not.
#[cfg(unix)]
#[test]
#[ignore = "boots a real VM and requires a native hypervisor"]
fn handing_back_the_terminal_resets_the_modes_the_box_switched_on() {
    let suite = Suite::new();
    let project = suite.create_project_dir("server");
    let project = project.to_str().unwrap();
    let recipe = suite.get_work_dir().join("modes.yaml");
    std::fs::write(
        &recipe,
        "hw: {cpus: 1, mem_mib: 512}\nworkload:\n  run: printf '\\033[?1049h\\033[?1000h\\033[?1006h\\033[?2004h\\033[>4;2mMODES_ON'; sleep 600\n",
    )
    .unwrap();
    let (_, setup_code) = suite.run_terra_status(&setup_args(&recipe, project));
    assert_eq!(setup_code, 0);
    let attach = ["modes", "--project", project];

    let (_, detached, status) = run_at_console(
        &suite,
        &attach,
        ConsoleStdout::Console,
        b"MODES_ON",
        ConsoleEnd::DetachAtReady(b"\x1c"),
    );
    assert!(status.success(), "first detach exited {status}");
    assert_terminal_reset(&detached, "first detach");

    let (repainted, detached, status) = run_at_console(
        &suite,
        &attach,
        ConsoleStdout::Pipe,
        b"MODES_ON",
        ConsoleEnd::DetachAtReady(b"\x1b[27;5;92~"),
    );
    let reconnected = [repainted, detached].concat();
    assert!(status.success(), "piped detach exited {status}");
    assert!(
        find_bytes(&reconnected, b"\x1b[?1000l").is_none(),
        "a redirected stdout got the reset: {:?}",
        String::from_utf8_lossy(&reconnected)
    );
    for mode in [
        "\x1b[?1049h",
        "\x1b[?1000h",
        "\x1b[?1006h",
        "\x1b[?2004h",
        "\x1b[>4;2m",
    ] {
        assert!(
            find_bytes(&reconnected, mode.as_bytes()).is_some(),
            "{mode:?} not restored: {:?}",
            String::from_utf8_lossy(&reconnected)
        );
    }

    assert_exec_resets_the_terminal(&suite, project);

    let (_, stop_code) = suite.run_terra_status(&["modes", "stop", "--project", project]);
    assert_eq!(stop_code, 0);
}

/// Foreground owns the VM process and lock, so killing the command cannot leave a detached VM.
#[test]
#[ignore = "boots a real VM and requires a native hypervisor"]
fn foreground_process_owns_the_vm_and_releases_its_lock_on_death() {
    use std::io::BufRead as _;

    let suite = Suite::new();
    let project = suite.create_project_dir("server");
    let recipe = suite.get_work_dir().join("server.yaml");
    std::fs::write(
        &recipe,
        "workload:\n  run: 'echo FOREGROUND_READY; sleep 300'\n",
    )
    .unwrap();
    let (_, setup_code) = suite.run_terra_status(&setup_args(&recipe, project.to_str().unwrap()));
    assert_eq!(setup_code, 0);
    let box_dir = suite.get_box_files_path("server");
    let mut child = Command::new(&suite.terra)
        .args([
            "server",
            "--foreground",
            "--project",
            project.to_str().unwrap(),
        ])
        .env("HOME", &suite.home)
        .env("USERPROFILE", &suite.home)
        .env_remove("RUST_LOG")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let result = std::io::BufReader::new(stdout).read_line(&mut line);
        let _ = sender.send(result.map(|_| line));
    });
    let ready = receiver.recv_timeout(Duration::from_secs(90));
    let published = std::fs::read_to_string(box_dir.join("host.pid"));
    let _ = child.kill();
    child.wait().unwrap();
    let ready = ready.unwrap().unwrap();
    assert!(ready.trim_end().ends_with("FOREGROUND_READY"), "{ready:?}");
    let published_pid: u32 = published
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert_ne!(published_pid, child.id(), "foreground VM ran in the parent");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (listing, code) =
            suite.run_terra_status(&["ls", "--json", "--project", project.to_str().unwrap()]);
        assert_eq!(code, 0);
        let boxes: serde_json::Value = serde_json::from_str(&listing).unwrap();
        let stopped = boxes[0]["state"] == "stopped";
        #[cfg(target_os = "linux")]
        let vm_exited = !linux_process_is_live(published_pid);
        #[cfg(not(target_os = "linux"))]
        let vm_exited = true;
        if stopped && vm_exited {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "foreground death left VM running: {listing}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(unix)]
#[test]
#[ignore = "boots a real VM and requires a native hypervisor"]
fn attached_console_streams_hooks_before_workload_and_exit() {
    use std::io::Read;
    let suite = Suite::new();
    let project = suite.create_project_dir("server");
    let recipe = suite.get_work_dir().join("hooks.yaml");
    std::fs::write(
        &recipe,
        "hw: {cpus: 2, mem_mib: 512}\nworkload:\n  on_start:\n    - printf 'HOOK_START\\n'; sleep 2; printf 'HOOK_STDERR\\n' >&2\n  pre_stop:\n    - printf 'HOOK_STOP\\n'; printf 'STOP_STDERR\\n' >&2; exit 9\n  run: \"printf 'WORKLOAD_READY\\n'; exit 7\"\n",
    )
    .unwrap();
    let (_, setup_code) = suite.run_terra_status(&setup_args(&recipe, project.to_str().unwrap()));
    assert_eq!(setup_code, 0);
    let (_master, slave) = console_input();
    let mut child = Command::new(&suite.terra)
        .args(["hooks", "--project", project.to_str().unwrap()])
        .env("HOME", &suite.home)
        .env("USERPROFILE", &suite.home)
        .env_remove("RUST_LOG")
        .stdin(slave)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = [0; 4096];
        while let Ok(len) = stdout.read(&mut bytes) {
            if len == 0 || sender.send(bytes[..len].to_vec()).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut output = String::new();
    let mut hook_started = None;
    let mut workload_started = None;
    loop {
        if let Ok(bytes) = receiver.recv_timeout(Duration::from_millis(50)) {
            output.push_str(&String::from_utf8_lossy(&bytes));
        }
        if hook_started.is_none() && output.contains("HOOK_START") {
            hook_started = Some(Instant::now());
        }
        if workload_started.is_none() && output.contains("WORKLOAD_READY") {
            workload_started = Some(Instant::now());
        }
        if child.try_wait().unwrap().is_some() {
            for bytes in receiver {
                output.push_str(&String::from_utf8_lossy(&bytes));
            }
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("hook console timed out: {output}");
        }
    }
    assert_eq!(child.wait().unwrap().code(), Some(7), "{output}");
    if workload_started.is_none() && output.contains("WORKLOAD_READY") {
        workload_started = Some(Instant::now());
    }
    assert!(
        workload_started
            .unwrap()
            .duration_since(hook_started.unwrap())
            >= Duration::from_secs(1),
        "startup output was delayed until after the hook: {output}"
    );
    for marker in ["HOOK_STDERR", "HOOK_STOP", "STOP_STDERR"] {
        assert!(output.contains(marker), "missing {marker}: {output}");
    }
    assert!(
        output.contains("HOOK_START\r\n"),
        "terminal line endings: {output:?}"
    );
    assert!(output.find("WORKLOAD_READY").unwrap() < output.find("HOOK_STOP").unwrap());
}

/// Volumes and shares share a few edge-triggered interrupt lines here, so an interrupt lost between
/// two devices of one line would stall the workload. The hundred reads at the end wait for an
/// interrupt each: a platform that lost every pulse would take 100 ms for each of them.
#[test]
#[ignore = "boots a VM at platform CPU/storage capacity and requires a native hypervisor"]
fn capacity_machine_vcpus_and_storage_devices() {
    const STORAGE_PER_KIND: usize = terra_runtime::machine::MAX_GUEST_STORAGE_DEVICES / 2;
    let cpus = terra_runtime::machine::MAX_VCPUS;
    let last_cpu = cpus - 1;
    let last_mount = STORAGE_PER_KIND - 1;
    let suite = Suite::new();
    let host_dirs = (0..STORAGE_PER_KIND)
        .map(|index| {
            let path = suite.get_work_dir().join(format!("capacity-mount-{index}"));
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("host-seed"), format!("host-{index}")).unwrap();
            path
        })
        .collect::<Vec<_>>();
    let recipe = suite.get_work_dir().join("capacity.yaml");
    let volumes = (0..STORAGE_PER_KIND)
        .map(|index| {
            format!("  - name: volume-{index}\n    guest: /volume-{index}\n    size_mib: 8")
        })
        .collect::<Vec<_>>()
        .join("\n");
    let targets = (0..STORAGE_PER_KIND)
        .map(|index| format!("/mount-{index}"))
        .chain((0..STORAGE_PER_KIND).map(|index| format!("/volume-{index}")))
        .collect::<Vec<_>>()
        .join(" ");
    let mounts = host_dirs
        .iter()
        .enumerate()
        .map(|(index, host)| format!("    - {}:/mount-{index}:rw", host.display()))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(
        &recipe,
        format!(
            "hw: {{cpus: {cpus}, mem_mib: 512}}\nvolumes:\n{volumes}\nworkload:\n  mounts:\n{mounts}\n  run: |\n      set -e\n      test \"$(nproc)\" = {cpus}\n      test \"$(cat /sys/devices/system/cpu/online)\" = 0-{last_cpu}\n      grep -Eq '0x0*5' /sys/bus/virtio/devices/*/device\n      for target in {targets}; do\n        (\n          i=0\n          while test \"$i\" -lt 16; do\n            value=\"$target:$i\"\n            printf '%s' \"$value\" > \"$target/roundtrip\"\n            test \"$(cat \"$target/roundtrip\")\" = \"$value\"\n            i=$((i + 1))\n          done\n        ) &\n      done\n      wait\n      grep virtio /proc/interrupts > /tmp/lines\n      grep -qi edge /tmp/lines\n      test -z \"$(grep -vi edge /tmp/lines)\"\n      start=$(cut -d. -f1 /proc/uptime)\n      for index in $(seq 100); do cat /mount-0/host-seed > /dev/null; done\n      test $(($(cut -d. -f1 /proc/uptime) - start)) -lt 10\n      for index in $(seq 0 {last_mount}); do test \"$(cat /mount-$index/host-seed)\" = host-$index; done\n      echo CAPACITY_OK\n"
        ),
    )
    .unwrap();

    let output = suite.boot_recipe(&recipe, "capacity", &[]);
    assert!(output.contains("CAPACITY_OK"), "{output}");
    for (index, host) in host_dirs.iter().enumerate() {
        assert_eq!(
            std::fs::read_to_string(host.join("roundtrip")).unwrap(),
            format!("/mount-{index}:15")
        );
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
#[ignore = "boots a VM with 32 volumes and requires a native hypervisor"]
fn capacity_32_volumes_reaches_vdah() {
    const VOLUMES: usize = 32;
    let suite = Suite::new();
    let recipe = suite.get_work_dir().join("capacity-volumes.yaml");
    let volumes = (0..VOLUMES)
        .map(|index| {
            format!("  - name: volume-{index}\n    guest: /volume-{index}\n    size_mib: 8")
        })
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(
        &recipe,
        format!(
            "hw: {{cpus: 2, mem_mib: 512}}\nvolumes:\n{volumes}\nworkload:\n  run: |\n      set -e\n      test -b /dev/vdah\n      for index in $(seq 0 31); do\n        value=volume-$index\n        printf '%s' \"$value\" > \"/volume-$index/roundtrip\"\n        test \"$(cat \"/volume-$index/roundtrip\")\" = \"$value\"\n      done\n      echo VOLUME_CAPACITY_OK\n"
        ),
    )
    .unwrap();

    let output = suite.boot_recipe(&recipe, "capacity-volumes", &[]);
    assert!(output.contains("VOLUME_CAPACITY_OK"), "{output}");
}

/// `reconfigure` grows the root and volume in place and keeps their files; the
/// volume grows past 1024x the prebaked 8 MiB, where a resize inode would run
/// out. A smaller `rootfs_mib` needs `setup`, which keeps the volume. Both
/// filesystems span their devices, also on restart.
#[test]
#[ignore = "boots a VM several times and requires a native hypervisor"]
fn grown_filesystems_span_their_devices_after_restart() {
    const MIB: u64 = 1024 * 1024;
    let suite = Suite::new();
    let project = suite.create_project_dir("grow");
    let project = project.to_str().unwrap();
    let recipe = Path::new(project).join("grow.yaml");
    let apply = |verb: &str, rootfs_mib: u64, volume_mib: u64| {
        std::fs::write(
            &recipe,
            format!(
                "hw: {{cpus: 1, mem_mib: 256, rootfs_mib: {rootfs_mib}}}\nvolumes:\n  - name: data\n    guest: /data\n    size_mib: {volume_mib}\nworkload:\n  run: |\n      set -e\n      if [ -e /home/terri/kept ]; then echo ROOT_KEPT; fi\n      if [ -e /data/kept ]; then echo VOLUME_KEPT; fi\n      touch /home/terri/kept /data/kept\n      for target in / /data; do\n        device=$(awk -v t=$target '$2==t {{print $1}}' /proc/mounts | tail -n 1)\n        sectors=$(cat /sys/class/block/${{device##*/}}/size)\n        echo \"SPAN $target $((sectors * 512)) $(stat -f -c '%S %b' $target)\"\n      done\n"
            ),
        )
        .unwrap();
        suite
            .run_terra_status(&["grow", verb, "--trust-recipe", "--project", project])
            .1
    };
    let boot_and_measure = || {
        let (output, code) =
            suite.run_terra_status(&["grow", "--foreground", "--project", project]);
        assert_eq!(code, 0, "{output}");
        let spans = output
            .lines()
            .filter_map(|line| line.trim().strip_prefix("SPAN "))
            .map(|line| {
                let numbers: Vec<u64> = line
                    .split_whitespace()
                    .skip(1)
                    .map(|number| number.parse().unwrap())
                    .collect();
                (numbers[0], numbers[1] * numbers[2])
            })
            .collect::<Vec<_>>();
        assert_eq!(spans.len(), 2, "{output}");
        let kept = ["ROOT_KEPT", "VOLUME_KEPT"].map(|marker| output.contains(marker));
        (spans, kept)
    };
    let assert_spans = |spans: &[(u64, u64)], rootfs_mib: u64, volume_mib: u64| {
        for (&(device_bytes, filesystem_bytes), mib) in spans.iter().zip([rootfs_mib, volume_mib]) {
            assert_eq!(device_bytes, mib * MIB, "{spans:?}");
            assert!(filesystem_bytes > device_bytes * 8 / 10, "{spans:?}");
            assert!(filesystem_bytes <= device_bytes, "{spans:?}");
        }
    };

    // A clean exit leaves no journal to replay, so the next boot's mounts skip recovery.
    let assert_journals_clean = || {
        use std::io::{Read as _, Seek as _};
        const SUPERBLOCK_INCOMPAT_OFFSET: u64 = 1024 + 0x60;
        const INCOMPAT_RECOVER: u32 = 0x4;
        let files = suite.get_box_files_path("grow");
        for image in ["rootfs.img", "vol-data.img"] {
            let mut file = std::fs::File::open(files.join(image)).unwrap();
            file.seek(std::io::SeekFrom::Start(SUPERBLOCK_INCOMPAT_OFFSET))
                .unwrap();
            let mut incompat = [0; 4];
            file.read_exact(&mut incompat).unwrap();
            assert_eq!(
                u32::from_le_bytes(incompat) & INCOMPAT_RECOVER,
                0,
                "{image} still needs journal recovery after a clean exit"
            );
        }
    };

    let assert_boot = |rootfs_mib: u64, volume_mib: u64, expected_kept: [bool; 2]| {
        let (spans, kept) = boot_and_measure();
        assert_spans(&spans, rootfs_mib, volume_mib);
        assert_eq!(kept, expected_kept, "{rootfs_mib} {volume_mib}");
        assert_journals_clean();
    };
    assert_eq!(apply("setup", 256, 64), 0);
    assert_boot(256, 64, [false, false]);
    assert_eq!(apply("reconfigure", 512, 9 * 1024), 0);
    assert_boot(512, 9 * 1024, [true, true]);
    assert_boot(512, 9 * 1024, [true, true]);

    assert_ne!(
        apply("reconfigure", 256, 9 * 1024),
        0,
        "reconfigure accepted a smaller root"
    );
    assert_eq!(apply("setup", 256, 9 * 1024), 0);
    assert_boot(256, 9 * 1024, [false, true]);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
#[ignore = "requires x86 KVM with a known TSC frequency and an always-running APIC timer"]
fn local_apic_timers_work_without_a_legacy_clockevent() {
    let suite = Suite::new();
    for cpus in [1, 2] {
        let name = format!("pitless-{cpus}");
        let recipe = suite.get_work_dir().join(format!("{name}.yaml"));
        std::fs::write(
            &recipe,
            format!(
                r#"hw: {{cpus: {cpus}, mem_mib: 512}}
workload:
  run: |
      set -e
      ! grep -Eq '^[[:space:]]*0:' /proc/interrupts
      for timer in /sys/devices/system/clockevents/clockevent[0-9]*/current_device; do
        grep -Eq '^lapic(-deadline)?$' "$timer"
      done
      before=$(awk '/LOC:/ {{for (i=2; i<=NF; i++) n+=$i; print n}}' /proc/interrupts)
      sleep 1
      after=$(awk '/LOC:/ {{for (i=2; i<=NF; i++) n+=$i; print n}}' /proc/interrupts)
      test "$after" -gt "$before"
      echo PITLESS_TIMERS_OK
"#
            ),
        )
        .unwrap();
        let output = suite.boot_recipe(&recipe, &name, &[]);
        assert!(output.contains("PITLESS_TIMERS_OK"), "{output}");
    }
}

/// Readiness ends the boot deadline before either kind of hook runs. Detached
/// startup acknowledges readiness while the startup hook is still blocked.
#[test]
#[ignore = "requires a native hypervisor and about 130 seconds for hooks"]
fn agent_readiness_precedes_long_bake_and_start_hooks() {
    let suite = Suite::new();
    let project = suite.create_project_dir("server");
    let share = suite.get_work_dir().join("hook-share");
    std::fs::create_dir(&share).unwrap();
    let recipe = suite.get_work_dir().join("server.yaml");
    std::fs::write(&recipe, format!(
        "hw: {{cpus: 2, mem_mib: 512}}\nsetup:\n  run:\n    - sleep 65; touch /baked\nworkload:\n  on_start:\n    - while [ ! -e /work/release ]; do sleep 1; done; touch /work/finished\n  run: exec /bin/sleep infinity\n  mounts:\n    - {}:/work:rw\n",
        share.display(),
    )).unwrap();
    let project = project.to_str().unwrap();
    let (_, setup_code) = suite.run_terra_status(&setup_args(&recipe, project));
    assert_eq!(setup_code, 0, "long bake was mistaken for a stalled boot");
    let (_, start_code) = suite.run_terra_status(&["server", "-d", "--project", project]);
    assert_eq!(start_code, 0);
    assert!(
        !share.join("finished").exists(),
        "detached startup waited for hooks"
    );
    std::thread::sleep(Duration::from_secs(65));
    std::fs::write(share.join("release"), b"").unwrap();
    let (_, code) = suite.exec_in(
        "server",
        Path::new(project),
        false,
        &["/bin/sh", "-ec", "test -e /baked; test -e /work/finished"],
    );
    assert_eq!(code, 0, "long startup hook was mistaken for a stalled boot");
}

#[cfg(target_os = "linux")]
fn linux_process_is_live(pid: u32) -> bool {
    let status = match std::fs::read_to_string(format!("/proc/{pid}/status")) {
        Ok(status) => status,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(error) => panic!("reading VM status: {error}"),
    };
    !status
        .lines()
        .any(|line| line.starts_with("State:") && line.split_whitespace().nth(1) == Some("Z"))
}

#[cfg(target_os = "linux")]
fn linux_descendant_pids(pid: u32) -> Vec<u32> {
    let children = std::fs::read_dir(format!("/proc/{pid}/task"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|task| std::fs::read_to_string(task.path().join("children")).unwrap_or_default())
        .collect::<String>();
    let mut descendants = Vec::new();
    for child in children.split_whitespace() {
        let child = child.parse().unwrap();
        descendants.push(child);
        descendants.extend(linux_descendant_pids(child));
    }
    descendants
}

#[cfg(target_os = "linux")]
fn read_linux_process_identity(path: &Path) -> u32 {
    std::fs::read_to_string(path)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

#[cfg(target_os = "linux")]
fn find_network_broker(workers: &[u32]) -> u32 {
    let brokers = workers
        .iter()
        .copied()
        .filter(|worker| {
            std::fs::read(format!("/proc/{worker}/cmdline"))
                .unwrap_or_default()
                .split(|byte| *byte == 0)
                .nth(1)
                == Some(b"__network".as_slice())
        })
        .collect::<Vec<_>>();
    assert_eq!(brokers.len(), 1, "box must own exactly one network broker");
    brokers[0]
}

/// A port in `setup.network.ports` is published while setup runs: the host
/// reads a reply served by a setup command, and setup ends once it is served.
#[test]
#[ignore = "boots a real VM, requires a native hypervisor"]
fn setup_publishes_its_own_ports() {
    let suite = Suite::new();
    let project = suite.create_project_dir("served");
    let project = project.to_str().unwrap();
    let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = reservation.local_addr().unwrap().port();
    drop(reservation);
    let recipe = suite.get_work_dir().join("served.yaml");
    std::fs::write(
        &recipe,
        format!(
            "setup:\n  network:\n    ports: ['{port}:8080']\n  \
             run: [printf SETUP_PORT | busybox nc -l -p 8080]\n"
        ),
    )
    .unwrap();
    std::thread::scope(|scope| {
        let setup = scope.spawn(|| suite.run_terra_status(&setup_args(&recipe, project)));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        let mut reply = String::new();
        while reply != "SETUP_PORT" {
            assert!(
                std::time::Instant::now() < deadline && !setup.is_finished(),
                "setup's published port never answered"
            );
            std::thread::sleep(std::time::Duration::from_millis(200));
            reply.clear();
            if let Ok(mut stream) = std::net::TcpStream::connect(("127.0.0.1", port)) {
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .unwrap();
                let _ = std::io::Read::read_to_string(&mut stream, &mut reply);
            }
        }
        let (out, code) = setup.join().unwrap();
        assert_eq!(code, 0, "{out}");
    });
}

/// Broker loss disables networking while agent exec and stop remain live;
/// supervisor loss tears down all workers, and the same box can start again.
/// Pidfds wait for every thread even when a process leader is already a zombie.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires native KVM and Bubblewrap user namespaces"]
#[allow(clippy::too_many_lines)]
fn broker_loss_preserves_agent_and_supervisor_loss_stops_the_box() {
    let suite = Suite::new();
    let project = suite.create_project_dir("server");
    let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = reservation.local_addr().unwrap().port();
    let recipe = suite.get_work_dir().join("server.yaml");
    std::fs::write(
        &recipe,
        format!(
            "workload:\n  network:\n    ports: ['{port}:8080']\n  run: exec /bin/sleep infinity\n"
        ),
    )
    .unwrap();
    let project = project.to_str().unwrap();
    assert_eq!(suite.run_terra_status(&setup_args(&recipe, project)).1, 0);
    drop(reservation);
    for kill_supervisor in [true, false] {
        assert_eq!(
            suite
                .run_terra_status(&["server", "-d", "--project", project])
                .1,
            0
        );
        let directory = suite.get_box_files_path("server");
        let supervisor = read_linux_process_identity(&directory.join("supervisor.pid"));
        let vm = read_linux_process_identity(&directory.join("host.pid"));
        let mut workers = linux_descendant_pids(supervisor);
        assert!(
            workers.contains(&vm),
            "VM {vm} is outside supervisor {supervisor} descendants: {workers:?}",
        );
        let broker = find_network_broker(&workers);
        workers.push(supervisor);
        let worker_exit_handles = workers
            .iter()
            .map(|worker| {
                let pid = rustix::process::Pid::from_raw(i32::try_from(*worker).unwrap()).unwrap();
                let descriptor =
                    rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()).unwrap();
                (*worker, descriptor)
            })
            .collect::<Vec<_>>();
        assert!(std::net::TcpListener::bind(("127.0.0.1", port)).is_err());
        rustix::process::kill_process(
            rustix::process::Pid::from_raw(
                i32::try_from(if kill_supervisor { supervisor } else { broker }).unwrap(),
            )
            .unwrap(),
            rustix::process::Signal::KILL,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        if !kill_supervisor {
            loop {
                let diagnostics =
                    std::fs::read_to_string(directory.join("runtime-logs/diagnostics.log"))
                        .unwrap_or_default();
                if !linux_process_is_live(broker)
                    && diagnostics.contains("network unavailable: control: Network is down")
                    && std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
                {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "broker loss did not retire networking: {diagnostics}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(linux_process_is_live(vm), "VM died with broker");
            assert!(
                linux_process_is_live(supervisor),
                "supervisor died with broker"
            );
            assert_eq!(
                suite.exec_in(
                    "server",
                    Path::new(project),
                    false,
                    &["printf", "agent-after-broker-loss"]
                ),
                ("agent-after-broker-loss".into(), 0),
            );
            assert_eq!(
                suite
                    .run_terra_status(&["server", "stop", "--project", project])
                    .1,
                0,
                "agent stop failed after broker loss",
            );
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        for (worker, descriptor) in worker_exit_handles {
            let timeout = rustix::event::Timespec::try_from(
                deadline.saturating_duration_since(Instant::now()),
            )
            .unwrap();
            let mut exited = [rustix::event::PollFd::new(
                &descriptor,
                rustix::event::PollFlags::IN,
            )];
            assert_eq!(
                rustix::event::poll(&mut exited, Some(&timeout)).unwrap(),
                1,
                "worker {worker} survived {}",
                if kill_supervisor {
                    "supervisor loss"
                } else {
                    "agent stop"
                }
            );
        }
        drop(std::net::TcpListener::bind(("127.0.0.1", port)).unwrap());
    }
}

/// The built-in policy reaches the live VM and every thread, including vCPUs.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a native hypervisor and Bubblewrap user namespaces"]
#[allow(clippy::too_many_lines)]
fn bwrap_enforces_vm_and_vcpu_threads() {
    let suite = Suite::new();
    let project = suite.create_project_dir("server");
    let recipe = suite.get_work_dir().join("server.yaml");
    std::fs::write(
        &recipe,
        "hw: {cpus: 2, mem_mib: 512}\nworkload:\n  run: exec /bin/sleep infinity\n",
    )
    .unwrap();
    let project = project.to_str().unwrap();
    assert_eq!(suite.run_terra_status(&setup_args(&recipe, project)).1, 0);
    assert_eq!(
        suite
            .run_terra_status(&["server", "-d", "--project", project])
            .1,
        0
    );

    let box_dir = suite.get_box_files_path("server");
    let pid = read_linux_process_identity(&box_dir.join("host.pid"));
    let mut workers = vec![pid];
    let supervisor = read_linux_process_identity(&box_dir.join("supervisor.pid"));
    assert_ne!(supervisor, pid);
    workers.extend(linux_descendant_pids(supervisor));
    workers.push(supervisor);
    let broker = find_network_broker(&workers);
    assert_eq!(
        std::fs::read_link(format!("/proc/{broker}/ns/net")).unwrap(),
        std::fs::read_link("/proc/self/ns/net").unwrap(),
        "broker lost host networking"
    );
    assert_ne!(
        std::fs::read_link(format!("/proc/{broker}/ns/mnt")).unwrap(),
        std::fs::read_link(format!("/proc/{pid}/ns/mnt")).unwrap(),
        "broker shares VM filesystem grants"
    );
    for namespace in ["pid", "mnt", "user", "ipc", "uts", "net"] {
        let parent_ns = std::fs::read_link(format!("/proc/self/ns/{namespace}")).unwrap();
        let vm_ns = std::fs::read_link(format!("/proc/{pid}/ns/{namespace}")).unwrap();
        assert_ne!(
            vm_ns, parent_ns,
            "VM still uses the parent's {namespace} namespace"
        );
    }

    let task_dir = format!("/proc/{pid}/task");
    let tasks = std::fs::read_dir(&task_dir)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(tasks.len() > 1, "VM has no visible vCPU or worker threads");
    let mut checked_threads = 0;
    for task in tasks {
        let status = match std::fs::read_to_string(task.path().join("status")) {
            Ok(status) => status,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => panic!("reading thread {}: {error}", task.path().display()),
        };
        checked_threads += 1;
        for (field, expected) in [("Seccomp:", "2"), ("NoNewPrivs:", "1")] {
            let actual = status
                .lines()
                .find_map(|line| line.strip_prefix(field))
                .map(str::trim);
            assert_eq!(
                actual,
                Some(expected),
                "thread {} has wrong {field}: {status}",
                task.path().display()
            );
        }
    }
    assert!(
        checked_threads > 1,
        "VM threads exited before policy inspection"
    );

    std::fs::write(box_dir.join("terra.pid"), b"forged by a guest").unwrap();
    std::fs::remove_file(box_dir.join("c")).unwrap();

    assert_eq!(
        suite
            .run_terra_status(&["server", "stop", "--timeout", "0s", "--project", project])
            .1,
        0
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while let Some(worker) = workers
        .iter()
        .copied()
        .find(|pid| linux_process_is_live(*pid))
    {
        assert!(
            Instant::now() < deadline,
            "box worker {worker} survived stop"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(target_os = "linux")]
mod read_only_rootfs {
    use super::*;

    const WORKLOAD_SCRIPT: &str = r#"exec 2>&1
echo "UID=$(id -u)"
echo "WHO=$(grep -m1 '^- You run as' /terra/README.md)"
echo "HOME_WRITE=$(touch $HOME/x 2>&1)"
echo "SUDO_ETC=$(sudo touch /etc/x 2>&1)"
sudo touch /tmp/sudo-ok && echo SUDO_OK
touch /tmp/t /var/tmp/t && echo TMP_OK
getent hosts many.test | grep -q 192.0.2.1 && echo DNS_OK
grep -q ' /kept ' /proc/mounts && grep -q ' /scratch ' /proc/mounts && grep -q ' /work ' /proc/mounts && echo MOUNTS_OK
echo "SCRATCH=$([ -e /scratch/marker ] && echo present || echo gone)"
echo "KEPT=$(cat /kept/marker 2>/dev/null || echo gone)"
echo "ONSTART=$(cat /kept/onstart 2>/dev/null)"
touch /scratch/marker
echo kept > /kept/marker
sync
if [ -e /work/hang ]; then echo HANGING; sleep 300; fi
"#;

    const OVERLAY_WORKLOAD_SCRIPT: &str = r#"exec 2>&1
echo "ROOT_TYPE=$(awk '$2 == "/" {print $3}' /proc/mounts | tail -n1)"
echo "OVERLAY_DEVICE_MOUNTS=$(grep -c '^/dev/vdd ' /proc/mounts)"
grep -q '^/dev/vdc /kept ' /proc/mounts && grep -q '^/dev/vde /scratch ' /proc/mounts && echo MOUNTS_OK
echo "ONSTART_ETC_X=$([ -e /etc/x ] && echo present || echo gone)"
echo "ETC_Y=$([ -e /etc/y ] && echo present || echo gone)"
echo "HOME_Y=$([ -e $HOME/y ] && echo present || echo gone)"
echo "ONCREATE=$(cat /oncreate-marker 2>/dev/null || echo gone)"
sudo touch /etc/y && touch $HOME/y && echo WRITES_OK
sync
if [ -e /work/hang ]; then echo HANGING; sleep 300; fi
"#;

    const READONLY_VOLUMES: &str = "  - {name: kept, guest: /kept, size_mib: 32}\n  - {name: scratch, guest: /scratch, size_mib: 32, lifetime: boot}\n";
    const OVERLAY_VOLUMES: &str = "  - {name: kept, guest: /kept, size_mib: 32}\n  - {name: changes, rootfs_overlay: true, size_mib: 32, lifetime: boot}\n  - {name: scratch, guest: /scratch, size_mib: 32, lifetime: boot}\n";

    struct ReadOnlyBox {
        name: &'static str,
        suite: Suite,
        project: PathBuf,
        recipe: PathBuf,
    }

    impl ReadOnlyBox {
        fn new() -> Self {
            Self::with_setup(&[])
        }

        fn with_setup(setup_run: &[&str]) -> Self {
            Self::build("readonly", READONLY_VOLUMES, WORKLOAD_SCRIPT, setup_run)
        }

        fn overlay() -> Self {
            Self::build(
                "overlay",
                OVERLAY_VOLUMES,
                OVERLAY_WORKLOAD_SCRIPT,
                &["echo CREATED > /oncreate-marker"],
            )
        }

        fn build(
            name: &'static str,
            volumes: &str,
            workload_script: &str,
            setup_run: &[&str],
        ) -> Self {
            use std::fmt::Write as _;
            let setup = if setup_run.is_empty() {
                String::new()
            } else {
                let mut setup = String::from("setup:\n  run:\n");
                for line in setup_run {
                    writeln!(setup, "    - {line:?}").unwrap();
                }
                setup
            };
            let suite = Suite::new();
            let project = suite.create_project_dir(name);
            let recipe = suite.get_work_dir().join(format!("{name}.yaml"));
            let script = workload_script.replace('\n', "\n      ");
            std::fs::write(
                &recipe,
                format!(
                    "hw: {{cpus: 1, mem_mib: 256, rootfs_mib: 256, rootfs_readonly: true}}\nvolumes:\n{volumes}{setup}workload:\n  network:\n    hosts:\n      - name: many.test\n        addr: 192.0.2.1\n  mounts:\n    - {}:/work:rw\n  on_start:\n    - touch /etc/x 2> /kept/onstart || true\n  sudo: [touch]\n  run: |\n      {script}\n",
                    project.display()
                ),
            )
            .unwrap();
            Self {
                name,
                suite,
                project,
                recipe,
            }
        }

        fn project(&self) -> &str {
            self.project.to_str().unwrap()
        }

        fn setup(&self) {
            let args = setup_args(&self.recipe, self.project());
            let (out, code) = self.suite.run_terra_status(&args);
            assert_eq!(code, 0, "{out}");
        }

        fn boot(&self, extra: &[&str]) -> String {
            let mut args = vec![self.name, "--foreground", "--project", self.project()];
            args.extend_from_slice(extra);
            let (out, code) = self.suite.run_terra_status(&args);
            assert_eq!(code, 0, "{out}");
            out
        }

        fn rootfs_bytes(&self) -> Vec<u8> {
            std::fs::read(self.suite.get_box_files_path(self.name).join("rootfs.img")).unwrap()
        }

        /// Boots with the workload hanging, then SIGKILLs the VM process and
        /// returns what the killed boot printed.
        fn boot_and_kill_vm(&self) -> String {
            use std::io::BufRead as _;
            let box_dir = self.suite.get_box_files_path(self.name);
            std::fs::write(self.project.join("hang"), "").unwrap();
            let mut child = Command::new(&self.suite.terra)
                .args([self.name, "--foreground", "--project", self.project()])
                .env("HOME", &self.suite.home)
                .env("USERPROFILE", &self.suite.home)
                .env_remove("RUST_LOG")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap();
            let stdout = child.stdout.take().unwrap();
            let (sender, receiver) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut seen = String::new();
                for line in std::io::BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    seen = seen + &line + "\n";
                    if line.contains("HANGING") {
                        let _ = sender.send(seen);
                        return;
                    }
                }
                let _ = sender.send(seen);
            });
            let seen = receiver.recv_timeout(Duration::from_secs(90));
            let pid = std::fs::read_to_string(box_dir.join("host.pid"));
            let vm_pid: u32 = pid
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .parse()
                .unwrap();
            let _ = Command::new("kill")
                .args(["-KILL", &vm_pid.to_string()])
                .status();
            let _ = child.kill();
            child.wait().unwrap();
            std::fs::remove_file(self.project.join("hang")).unwrap();
            let seen = seen.unwrap();
            assert!(seen.contains("HANGING"), "{seen}");
            let deadline = Instant::now() + Duration::from_secs(10);
            while linux_process_is_live(vm_pid) {
                assert!(Instant::now() < deadline, "VM survived SIGKILL");
                std::thread::sleep(Duration::from_millis(50));
            }
            let lock = std::fs::File::open(box_dir.join("terra.pid")).unwrap();
            loop {
                match lock.try_lock() {
                    Ok(()) => return seen,
                    Err(std::fs::TryLockError::WouldBlock) => {
                        assert!(
                            Instant::now() < deadline,
                            "supervisor kept the box lock after SIGKILL"
                        );
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Err(std::fs::TryLockError::Error(error)) => {
                        panic!("probing the box lock: {error}");
                    }
                }
            }
        }
    }

    fn assert_workload_facts(out: &str) {
        for expected in [
            "UID=1000",
            "HOME_WRITE=touch: /home/terri/x: Read-only file system",
            "SUDO_ETC=touch: /etc/x: Read-only file system",
            "SUDO_OK",
            "TMP_OK",
            "DNS_OK",
            "MOUNTS_OK",
        ] {
            assert!(out.contains(expected), "missing {expected:?}:\n{out}");
        }
    }

    #[test]
    #[ignore = "boots a real VM and requires a native hypervisor"]
    fn read_only_rootfs_boots_the_workload_and_stays_byte_identical() {
        let readonly = ReadOnlyBox::new();
        readonly.setup();
        let pristine = readonly.rootfs_bytes();

        let first = readonly.boot(&[]);
        assert_workload_facts(&first);
        assert!(first.contains("WHO=- You run as `terri`"), "{first}");
        assert!(
            first.contains("SCRATCH=gone") && first.contains("KEPT=gone"),
            "{first}"
        );
        assert!(
            readonly.rootfs_bytes() == pristine,
            "rootfs.img changed after a stop"
        );

        let second = readonly.boot(&[]);
        assert!(
            second.contains("SCRATCH=gone") && second.contains("KEPT=kept"),
            "{second}"
        );
        assert!(
            second.contains("ONSTART=touch: /etc/x: Read-only file system"),
            "the on_start write reached the root:\n{second}"
        );
        assert!(
            readonly.rootfs_bytes() == pristine,
            "rootfs.img changed after a restart"
        );
    }

    /// A process that setup leaves holding a root file open for writing is killed before
    /// setup ends, so the image is left clean and the next read-only boot can mount it.
    #[test]
    #[ignore = "boots a real VM and requires a native hypervisor"]
    fn setup_kills_a_leftover_root_writer_so_the_read_only_boot_mounts() {
        let readonly = ReadOnlyBox::with_setup(&[
            "setsid sh -c 'exec 3>>/var/lib/terra-writer; exec sleep 1000' </dev/null >/dev/null 2>&1 &",
        ]);
        readonly.setup();
        assert_workload_facts(&readonly.boot(&[]));
    }

    #[test]
    #[ignore = "boots a real VM and requires a native hypervisor"]
    fn read_only_rootfs_survives_sigkill_and_volumes_follow_their_lifetime() {
        let readonly = ReadOnlyBox::new();
        readonly.setup();
        let pristine = readonly.rootfs_bytes();

        readonly.boot_and_kill_vm();
        assert!(
            readonly.rootfs_bytes() == pristine,
            "rootfs.img changed after SIGKILL"
        );

        let after_kill = readonly.boot(&[]);
        assert!(
            after_kill.contains("SCRATCH=gone") && after_kill.contains("KEPT=kept"),
            "{after_kill}"
        );
        assert!(
            readonly.rootfs_bytes() == pristine,
            "rootfs.img changed after the restart that followed SIGKILL"
        );
    }

    #[test]
    #[ignore = "boots a real VM and requires a native hypervisor"]
    fn read_only_rootfs_rejects_root_writes_and_describes_a_root_boot() {
        let readonly = ReadOnlyBox::new();
        readonly.setup();

        std::fs::write(readonly.project.join("hang"), "").unwrap();
        let root = Command::new(&readonly.suite.terra)
            .args(["readonly", "-d", "--root", "--project", readonly.project()])
            .env("HOME", &readonly.suite.home)
            .env("USERPROFILE", &readonly.suite.home)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(root.status.success(), "{root:?}");
        let (out, _) = readonly.suite.exec_in(
            "readonly",
            &readonly.project,
            true,
            &[
                "sh",
                "-c",
                "touch /etc/x 2>&1; grep -m1 '^- You run as' /terra/README.md",
            ],
        );
        assert!(out.contains("Read-only file system"), "{out}");
        assert!(
            out.contains("- You run as `root`"),
            "README ignores --root:\n{out}"
        );
        let _ =
            readonly
                .suite
                .run_terra_status(&["readonly", "stop", "--project", readonly.project()]);
    }

    /// The overlay volume sits between two guest volumes, so their devices
    /// prove it keeps its disk slot, and nothing mounts its own device. Every
    /// boot starts without the previous boot's root writes and with setup's.
    fn assert_overlay_workload_facts(out: &str) {
        for expected in [
            "ROOT_TYPE=overlay",
            "OVERLAY_DEVICE_MOUNTS=0",
            "MOUNTS_OK",
            "ONSTART_ETC_X=present",
            "ETC_Y=gone",
            "HOME_Y=gone",
            "ONCREATE=CREATED",
            "WRITES_OK",
        ] {
            assert!(out.contains(expected), "missing {expected:?}:\n{out}");
        }
    }

    #[test]
    #[ignore = "boots a real VM and requires a native hypervisor"]
    fn rootfs_overlay_changes_last_one_boot_and_leave_the_image_untouched() {
        let overlay = ReadOnlyBox::overlay();
        overlay.setup();
        let pristine = overlay.rootfs_bytes();

        for boot_number in 1..=2 {
            let out = overlay.boot(&[]);
            assert_overlay_workload_facts(&out);
            assert!(
                overlay.rootfs_bytes() == pristine,
                "rootfs.img changed after boot {boot_number}"
            );
        }
    }

    #[test]
    #[ignore = "boots a real VM and requires a native hypervisor"]
    fn rootfs_overlay_changes_do_not_survive_sigkill() {
        let overlay = ReadOnlyBox::overlay();
        overlay.setup();
        let pristine = overlay.rootfs_bytes();

        assert_overlay_workload_facts(&overlay.boot_and_kill_vm());
        assert!(
            overlay.rootfs_bytes() == pristine,
            "rootfs.img changed after SIGKILL"
        );

        let after_kill = overlay.boot(&[]);
        assert_overlay_workload_facts(&after_kill);
        assert!(
            overlay.rootfs_bytes() == pristine,
            "rootfs.img changed after the restart that followed SIGKILL"
        );
    }

    #[test]
    #[ignore = "boots a real VM and requires a native hypervisor"]
    fn setup_replaces_a_finished_read_only_root() {
        let readonly = ReadOnlyBox::new();
        readonly.setup();
        readonly.setup();
        let out = readonly.boot(&[]);
        assert_workload_facts(&out);
    }
}

/// The acceptance fixture requires guest root to create `wireguard-go` TUN
/// interfaces, exchanges IPv4 and IPv6 payloads through default tunnel routes
/// using native loopback and direct brokered UDP sockets, and rejects unknown
/// peers, disallowed addresses and outer UDP ports.
#[test]
#[ignore = "boots a real VM, requires a native hypervisor and downloads wireguard-tools and wireguard-go"]
fn userspace_wireguard_tunnels_through_direct_udp_with_explicit_root() {
    let suite = Suite::new();
    let project = suite.create_project_dir("wireguard");
    let allowed_socket = std::net::UdpSocket::bind(("127.0.0.1", 0)).unwrap();
    let denied_socket = std::net::UdpSocket::bind(("127.0.0.1", 0)).unwrap();
    let allowed_port = allowed_socket.local_addr().unwrap().port().to_string();
    let denied_port = denied_socket.local_addr().unwrap().port().to_string();
    drop((allowed_socket, denied_socket));
    let guest_scripts = project.join("suite/guest");
    std::fs::create_dir_all(&guest_scripts).unwrap();
    let acceptance = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../acceptance");
    std::fs::copy(
        acceptance.join("guest/wireguard.sh"),
        guest_scripts.join("wireguard.sh"),
    )
    .unwrap();
    let recipe = suite.get_work_dir().join("wireguard.yaml");
    let recipe_source = std::fs::read_to_string(acceptance.join("recipes/wireguard.yaml"))
        .unwrap()
        .replace("{wireguard_port}", &allowed_port)
        .replace("{wireguard_denied_port}", &denied_port);
    std::fs::write(&recipe, recipe_source).unwrap();
    let project_arg = project.to_str().unwrap();
    for args in [
        setup_args(&recipe, project_arg).to_vec(),
        vec!["wireguard", "-d", "--project", project_arg],
    ] {
        let (out, code) = suite.run_terra_status(&args);
        assert_eq!(code, 0, "{args:?}: {out}");
    }
    let outcomes = [false, true].map(|root| {
        suite.exec_in(
            "wireguard",
            &project,
            root,
            &[
                "sh",
                "-e",
                "/suite/guest/wireguard.sh",
                &allowed_port,
                &denied_port,
            ],
        )
    });
    let (out, code) =
        suite.run_terra_status(&["wireguard", "stop", "--project", project.to_str().unwrap()]);
    assert_eq!(code, 0, "{out}");
    for ((out, code), expected) in outcomes
        .into_iter()
        .zip(["WIREGUARD_UNPRIVILEGED_OK", "WIREGUARD_OK"])
    {
        assert_eq!(code, 0, "{expected}: {out}");
        assert!(out.contains(expected), "missing {expected}: {out}");
    }
}

/// Rootless podman needs the network to install, so it runs apart from
/// `read_only_rootfs`.
#[cfg(target_os = "linux")]
mod containers {
    use super::*;

    /// The recipe in the recipe reference's Containers section runs rootless
    /// podman on its overlay driver, with its overlay volume and without one:
    /// either way podman's storage is on an ext4 volume.
    #[test]
    #[ignore = "boots a real VM, requires a native hypervisor and downloads podman"]
    fn the_documented_podman_recipe_runs_containers_on_read_only_and_overlay_roots() {
        const SCRIPT: &str = "cd /tmp && tar -C / -chf bb.tar bin/busybox lib/ld-musl-$(uname -m).so.1 \
             && podman import -q bb.tar localhost/bb >/dev/null \
             && podman run --rm localhost/bb /bin/busybox printf 'CONTAINER_%s\\n' OK; \
             podman info --format 'DRIVER={{.Store.GraphDriverName}}'";
        let reference = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/recipe.md"),
        )
        .unwrap();
        let documented = reference
            .split("## Containers")
            .nth(1)
            .and_then(|section| section.split("```yaml\n").nth(1))
            .and_then(|block| block.split("```").next())
            .unwrap();
        let without_overlay = documented
            .lines()
            .filter(|line| !line.contains("rootfs_overlay"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let suite = Suite::new();
        let project = suite.create_project_dir("podman");
        let project = project.to_str().unwrap();
        for (name, recipe) in [
            ("podman-overlay", documented),
            ("podman-readonly", without_overlay.as_str()),
        ] {
            let path = suite.get_work_dir().join(format!("{name}.yaml"));
            let mut recipe: yaml_serde::Value = yaml_serde::from_str(recipe).unwrap();
            recipe["workload"]["run"] = "exec /bin/sleep infinity".into();
            std::fs::write(&path, yaml_serde::to_string(&recipe).unwrap()).unwrap();
            for args in [
                setup_args(&path, project).to_vec(),
                vec![name, "-d", "--project", project],
            ] {
                let (out, code) = suite.run_terra_status(&args);
                assert_eq!(code, 0, "{args:?}: {out}");
            }
            let (out, _) = suite.exec_in(
                name,
                Path::new(project),
                false,
                &["sh", "-c", &format!("{{ {SCRIPT}; }} 2>&1")],
            );
            let _ = suite.run_terra_status(&[name, "stop", "--project", project]);
            for expected in ["CONTAINER_OK", "DRIVER=overlay"] {
                assert!(
                    out.contains(expected),
                    "{name}: missing {expected:?}:\n{out}"
                );
            }
        }
    }
}

/// The root image ships the workload identity and links its per-boot files
/// into tmpfs: setup already sees `terri`, the home belongs to it, the
/// sudo list is the whole doas policy, and a rule dropped into `/etc/doas.d`
/// is gone after a restart instead of persisting in the image. Setup
/// replaces two links with a regular file and a directory (a `sed -i` edit),
/// and setup puts the links back, so neither rule outlives setup. The links
/// point outside `/run`: CLI sandboxes such as Codex's and Claude Code's mount
/// a private tmpfs over `/run`, and a link into it would leave every lookup
/// inside them without `/etc/resolv.conf`.
#[test]
#[ignore = "boots a real VM and requires a native hypervisor"]
fn the_image_ships_the_identity_and_regenerates_per_boot_files() {
    let suite = Suite::new();
    let project = suite.create_project_dir("identity");
    let project = project.to_str().unwrap();
    let recipe = suite.get_work_dir().join("identity.yaml");
    std::fs::write(
        &recipe,
        "setup:\n  run:\n    - echo \"CREATE_TERRI=$(id -u terri)\"\n    - sed -i 's/^#.*/permit nopass terri/' /etc/doas.conf\n    - rm /etc/doas.d && mkdir /etc/doas.d && echo 'permit nopass terri' > /etc/doas.d/x.conf\nworkload:\n  sudo: [id]\n  run: exec /bin/sleep infinity\n",
    )
    .unwrap();
    let (setup, code) = suite.run_terra_status(&setup_args(&recipe, project));
    assert_eq!(code, 0, "{setup}");
    assert!(setup.contains("CREATE_TERRI=1000"), "{setup}");

    let start = || {
        let (out, code) = suite.run_terra_status(&["identity", "-d", "--project", project]);
        assert_eq!(code, 0, "{out}");
    };
    let exec = |root: bool, script: &str| {
        let (out, code) =
            suite.exec_in("identity", Path::new(project), root, &["sh", "-c", script]);
        assert_eq!(code, 0, "{script}: {out}");
        out
    };
    let stop = || {
        let (out, code) = suite.run_terra_status(&["identity", "stop", "--project", project]);
        assert_eq!(code, 0, "{out}");
    };

    start();
    let facts = exec(
        false,
        "echo HOME_OWNER=$(stat -c %u:%g /home/terri); \
         for f in /etc/resolv.conf /etc/doas.conf /etc/doas.d /etc/localtime /terra/README.md; do \
           echo LINK $f $(readlink $f); done; \
         echo SUDO_ID=$(sudo id -u); \
         sudo true 2>/dev/null && echo SUDO_TRUE_ALLOWED || echo SUDO_TRUE_DENIED; \
         unshare -rm sh -c 'mount -t tmpfs tmpfs /run && echo SANDBOXED_$(cat /etc/resolv.conf)'",
    );
    assert!(facts.contains("HOME_OWNER=1000:1000"), "{facts}");
    for (link, target) in [
        ("/etc/resolv.conf", "/etc/terra/resolv.conf"),
        ("/etc/doas.conf", "/etc/terra/doas.conf"),
        ("/etc/doas.d", "/etc/terra/doas.d"),
        ("/etc/localtime", "/etc/terra/localtime"),
        ("/terra/README.md", "/etc/terra/README.md"),
    ] {
        assert!(facts.contains(&format!("LINK {link} {target}")), "{facts}");
    }
    assert!(facts.contains("SANDBOXED_nameserver "), "{facts}");
    assert!(facts.contains("SUDO_ID=0"), "{facts}");
    assert!(facts.contains("SUDO_TRUE_DENIED"), "{facts}");
    exec(true, "echo 'permit nopass 1000' > /etc/doas.d/extra.conf");
    stop();

    start();
    // As root: doas.d is 0750 root, so terri's `ls` would print nothing whatever it held.
    let after = exec(
        true,
        "ls -A /etc/doas.d >/dev/null && echo DOAS_D=[$(ls -A /etc/doas.d)]",
    );
    assert!(after.contains("DOAS_D=[]"), "{after}");
    stop();
}
