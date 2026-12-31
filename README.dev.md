# Terrarium development

See the [README](README.md) to get started with Terra and
[todo.md](docs/todo.md) for outstanding implementation and native host validation.

## Build

Linux builds need Rust (pinned by [rust-toolchain.toml](rust-toolchain.toml)),
Podman for kernel compilation, Zig for the musl C toolchain, a host C compiler
for host-target tests, Make, Python 3, `curl`, `tar`, `gzip`, and `unshare`.
Building guest filesystem images requires working unprivileged user
namespaces. Running Linux guests requires readable and writable `/dev/kvm`.

Initialize the submodules, install the component toolchain and validator, and
build the distribution.

```sh
git submodule update --init --recursive
rustup toolchain install nightly-2026-12-24 --component rustfmt,clippy --target wasm32-unknown-unknown --target wasm32-wasip3
cargo install wasm-tools --version 1.264.0 --locked --target "$(rustc -vV | sed -n 's/^host: //p')"
make dist
```

`make dist` builds `dist/terra` with embedded guest images, trusted
ahead-of-time (AOT) Wasmtime components, and Bubblewrap on Linux. It also
packages license notices. Linux releases link statically against musl. Ordinary
Cargo commands use the native host target. Production loads the embedded
components without a Wasm compiler. Run image-building Make targets
sequentially in a shared checkout.

A musl build embeds the per-role syscall and ioctl allowlists for targets with
a checked-in policy. See [host sandbox policy](docs/sandbox-policy.md).

The guest is Alpine Linux on the host's CPU architecture. Linux builds the
guest images. macOS and Windows use those images and compile AOT components
for their own host targets. See [native host builds](packaging/README.md#native-host-builds)
for the Windows build command, Linux asset staging, platform requirements, and
signing. Windows builds use PowerShell and require a checkout with the shared
WIT [interface symlinks](components/wit/README.md) materialized correctly.

## Acceptance gates

The acceptance suite exercises the `terra` CLI in disposable boxes. It takes
a few minutes and leaves existing boxes alone. On Unix the suite needs `curl`,
and fetching it also needs `tar`. The Podman step needs access to the Alpine
package mirror to install Podman.

A development build reports its version as `dev+<hash>`. Run the acceptance
suite from the same branch. The commands below use `main`. For another branch,
update the download URL and the archive's top-level directory name. Set
`--terra` or `-Terra` to the binary path.

```sh
curl -fsSL https://codeload.github.com/terrarium-sh/terrarium/tar.gz/main | tar -xz --strip-components=1 terrarium-main/acceptance && sh acceptance/run.sh --terra ./terra
```

```powershell
Invoke-WebRequest -UseBasicParsing https://codeload.github.com/terrarium-sh/terrarium/zip/main -OutFile terra-src.zip; if ($?) { Expand-Archive terra-src.zip -Force; powershell -ExecutionPolicy Bypass -File terra-src/terrarium-main/acceptance/run.ps1 -Terra .\terra.exe }
```

Each release publishes `terra-acceptance.sh` and `terra-acceptance.ps1`. A
standalone runner downloads the suite for the reported `terra` version,
verifies it against the release's `SHA256SUMS`, and runs it.

```sh
v=$(./terra --version | cut -d' ' -f2 | cut -d+ -f1) && curl -fsSL "https://github.com/terrarium-sh/terrarium/releases/download/v$v/terra-acceptance.sh" -o terra-acceptance.sh && sh terra-acceptance.sh --terra ./terra
```

```powershell
$v = ((.\terra.exe --version) -split ' ')[1] -replace '\+.*'; curl.exe -fsSL "https://github.com/terrarium-sh/terrarium/releases/download/v$v/terra-acceptance.ps1" -o terra-acceptance.ps1; if ($LASTEXITCODE -eq 0) { powershell -ExecutionPolicy Bypass -File terra-acceptance.ps1 -Terra .\terra.exe }
```

Or download `terra-acceptance.tar.gz` from the release page, extract it, and run
its `run.sh --terra ./terra` or `run.ps1 -Terra .\terra.exe`.

From a checkout, run `make dist && sh acceptance/run.sh --terra dist/terra`.
On Windows, run `powershell -File acceptance/run.ps1 -Terra dist/terra.exe`.
The runner reports each step's result and prints a timed summary in an
interactive terminal. On failure it prints the step's log and keeps the
working directory under `/tmp/terraa*` or, on Windows, `%TEMP%\terraa*`.
Add the same acceptance step to `run.sh` and `run.ps1` for each new user-facing
feature.

## Code layout

| Path | Responsibility |
| --- | --- |
| `crates/terra` | CLI, recipes and manifests, box storage, VM launch and clients |
| `crates/terra-agent` | Linux guest initialization, setup, workload lifecycle and interactive services |
| `crates/terra-protocol` | Shared guest wire protocol |
| `crates/terra-policy` | Shared network policy rules and address decisions |
| `crates/terra-network` | Host network broker and its IPC client |
| `crates/terra-limits` | Shared resource limits |
| `crates/terra-hypervisor` | Native VMs, vCPU threads and guest memory over KVM, Hypervisor.framework and WHP |
| `crates/terra-platform` | Host filesystem, local-socket and child-process APIs |
| `crates/terra-sandbox` | Host confinement with Linux Bubblewrap and seccomp, macOS Seatbelt, and Windows Less-Privileged AppContainers and jobs |
| `crates/terra-build` | Build scripts for seccomp allowlists, policy files, Bubblewrap assets and version strings |
| `crates/terra-runtime` | Wasmtime stores, guest layout, scoped host capabilities, network configuration and policy contracts, and component/VM lifecycle orchestration |
| `components` | Wasm devices and services, reusable transport code, and shared WIT interfaces |
| `kernel`, `pins.mk` | Guest kernel configuration, integration patches, Terrarium's kernel sources and pinned inputs |
| `fuzz` | Boundary fuzz targets and corpus |
| `scripts` | Build checks, benchmarks and pin maintenance |
| `packaging` | Host packages, service unit and bundled licenses |
| `web` | Project website |

`crates/terra-sandbox` enforces each role's built-in policy on every launch
through a platform-specific module. The VM launch plan supplies explicit
filesystem grants and environment values. The shared launch API dispatches
to the platform implementation, manages descriptors, and returns the host PID.

`crates/terra-sandbox/src/linux/generator` (the `seccomp-policy` tool behind
`make policy`) derives the Linux syscall allowlists from per-role binaries,
built from `crates/terra/examples/role-*.rs`, which call the same
`terra::role` entry points as production.

`terra-runtime` derives the machine layout and uses native APIs to create the
VM, RAM, disks and vCPUs. A short-lived boot component plans kernel placement.
The runtime validates its writes and result before starting the vCPUs. The VMM
component interprets exits and makes lifecycle decisions. Native MMIO routing
connects device components through bounded request and reply streams.

`component/interrupts.rs` tracks pending device interrupts, handles the guest's
register accesses on the vCPU thread, and pulses each device's edge-triggered
line. If the guest leaves a pulse unanswered for
`REPEAT_AFTER`, the runtime pulses the line again to recover from a dropped
interrupt. On x86 WHP, a separate Wasm component provides the IOAPIC in its
own store with no host imports. Native code performs hypervisor operations and
authority checks. See the [security model](docs/security.md) for trust
boundaries and resource limits.

`components/vsock-frontend` implements one standard virtio-vsock device and
uses `components/vsock-device` for packet handling and flow control. A bounded
pipe connects it to `components/agent` in a separate store. The frontend receives
guest RAM, its IRQ and broker imports. The agent receives only authorized
service streams. See [network transport](#network-transport).

Runtime entry points live in `terra-runtime::orchestration`. The `machine`
module owns the machine layout and validates and converts configuration for the
native backend. `PreparedVm::run` pairs the component runtime with its outcome
observer. `box_runtime/setup.rs` prepares devices and sequences startup.
`component/vmm.rs` initializes the VMM, and `component/mmio.rs` owns routing and
device streams.
`component/interrupt_controller.rs` validates the IOAPIC component's interrupts
before native injection. `component/vmm/vcpu.rs` hosts the vCPU rendezvous.
Device module roots own registration and selected public exports. Private
`bindings.rs` files hold generated interfaces, and `host.rs` implements native
imports.

`crates/terra-network/src/server.rs` authorizes socket operations.
`crates/terra-policy` validates network policy natively in the CLI and broker.

Each module manages shutdown for the resources it owns.

| Owner | Responsibility |
| --- | --- |
| `orchestration/observation.rs` | Observe the VM outcome and await final cleanup |
| `component/vmm/lifecycle.rs` | Publish events and outcomes and establish the shared shutdown deadline |
| `box_runtime` | Stop and join Wasmtime tasks |
| `component/vmm/teardown.rs` | Sequence native cleanup and retain resources when cleanup cannot finish |
| `component/vmm/native_task.rs` | Run cleanup independently of cancellation of a waiter |
| `terra-hypervisor` `vcpus.rs` | Stop and join native vCPU threads |

## Guest boot

`crates/terra/src/vm.rs` builds the boot plan. Setup uses `PlanMode::Setup`,
and workload boots use `PlanMode::Run`. The host sends the plan and its
environment values over vsock without writing a plan file.

The agent (`crates/terra-agent`) starts as PID 1 from the read-only 3 MiB
memory-backed boot disk. `bootstrap.rs` reads the plan from the fixed agent
vsock stream, grows the root and volume filesystems to fill their images and
enters the Alpine root with `pivot_root`. `agent.rs` dispatches on the plan
mode.

- **Setup** builds a new root filesystem. The agent mounts
  `setup.mounts` and the volumes, enters `setup.workdir`, runs `setup.run`,
  and prepares the directories needed for workload boots.
- **Run** mounts `workload.mounts` and the volumes, enters
  `workload.workdir`, runs `workload.on_start`, starts the daemons and workload,
  and runs `workload.pre_stop` on an orderly stop.

Specify each mount's access mode with `HOST:GUEST:rw` or `HOST:GUEST:ro`.

Setup unmounts its volumes and host shares, prepares the root's runtime paths,
then remounts the root read-only so the next boot needs no journal replay.
Setup retries busy mounts and fails if cleanup cannot finish. Run makes one
best-effort attempt to remount its volumes and root read-only and ignores busy
filesystems.

## Network transport

The guest kernel redirects each external TCP or UDP socket to its own vsock
stream. The frontend relays the stream to the broker, which authorizes every
destination. Guest-local addresses, loopback, namespaces and bridges use
ordinary Linux networking. The guest implementation lives in
`kernel/overlay/net/terra/` and
`kernel/patches/0004-terra-socket-vsock.patch`.

| Stream | Opened by | Guest port | Host port |
| --- | --- | --- | --- |
| Agent | Guest agent | 6000 | 6000 |
| Network control (readiness, DNS) | Guest agent, userspace AF_VSOCK | 6001 | 6001 |
| One per external TCP socket | Guest kernel | any other | 6002 |
| One per external UDP socket | Guest kernel | any other | 6003 |
| One per published TCP connection or UDP listener | Frontend | 6004 | `0x100000..0x200000` |

One virtio-vsock device carries every stream (guest CID 3, host CID 2). TCP,
UDP and publication streams share a 1024-stream admission limit. The agent
and control streams use reserved slots. Any guest process can reach ports
6001–6003, and the broker authorizes requests independently of the port.
Local-only mode (`enabled: false` in the booting phase's `setup.network` or
`workload.network`) admits only the agent stream and runs no broker.

The frontend reads headers, credits and control frames. Payload bytes move
between guest RAM and the host queue without entering Wasm once the flow has
a host peer. See [the authority inventory](docs/component-authority.md).

Each frame has an 8-byte header (opcode, reserved, payload length) and a
payload. `crates/terra-protocol/src/application.rs` and `socket.rs` define
opcodes, endpoint encoding and error codes. `network.rs` defines broker IPC.
Build the kernel, agent, components and runtime together. The runtime checks
the ABI markers in packaged kernel and boot images before boot. `make kernel-abi`
renders the kernel's copy of the constants. `scripts/kernel/check-vsock-abi.py`
checks the kernel's endpoints and kernel-only buffer limits.

- **TCP.** The guest sends `TcpOpen`. The frontend connects through the broker
  and answers `Opened` before guest `connect` returns. The opening deadline is
  30 seconds. Open failures return the corresponding error. The stream
  then carries raw bytes with vsock backpressure and half-close. Accepted bytes
  drain through every queue before FIN. A reset returns `ECONNRESET`, and an
  orderly close yields EOF.
- **UDP.** The first external use opens the stream and waits for `Opened`,
  the only synchronous round trip. `sendto` returns once the datagram is queued.
  Denied or failed sends come back as `UdpError`, which sets the socket's
  asynchronous error and adds an error-queue entry if `IP_RECVERR` is enabled.
  `connect` only filters traffic in the guest. The broker accepts inbound
  datagrams only from the 128 most recent peers the socket sent to within
  60 seconds. Datagram frames travel unchanged to the broker over the
  socket's yamux stream. Successful sends receive no acknowledgment.
- **QUIC compatibility.** External UDP accepts options used by QUIC stacks,
  including DF/MTU discovery
  (`IP_MTU_DISCOVER`, `IPV6_DONTFRAG`), ECN (`IP_RECVTOS`, `IP_TOS` and their IPv6
  forms, with markings dropped) and `SO_BROADCAST`. Each datagram carries at
  most 4096 bytes. `UDP_SEGMENT` (GSO) sends up to 64 such segments in one
  atomic run. A run larger than the carrier's credit returns `EMSGSIZE`.
  `UDP_GRO` coalesces received runs and reports their segment size. `sendmsg`
  accepts ECN, `UDP_SEGMENT` and same-source `PKTINFO` control messages. Other
  messages return `EOPNOTSUPP`. Options the host cannot honor are no-ops. For
  example, the host may fragment a path MTU probe because it ignores DF, so
  QUIC can choose an MTU larger than the path supports.
- **Control.** The agent connects and waits for `Ready` before configuring DNS.
  It serves DNS at `100.96.0.53:53` and forwards queries (16 in flight) over this
  stream for broker resolution. Losing the control stream retires all network
  streams. Agent control continues.
- **Publication.** Trusted configuration creates host loopback listeners
  (at most 32 mappings). The supervisor binds them and passes them to the
  broker, which has no ability to listen on its own.
  The frontend opens a stream to guest port 6004 for each TCP connection or UDP
  listener family and sends a header naming the configured guest port. The
  agent checks the port against the boot plan and relays traffic from
  `169.254.96.1` to `100.96.0.2:<port>`.

Each stream has separate limits for upstream and reply payload.

| Stream | Upstream | Replies |
| --- | ---: | ---: |
| Agent | 64 KiB | 256 KiB |
| Control | 32 KiB | 128 KiB |
| Each TCP/UDP/publication stream | 64 KiB | 80 KiB |

The 1024 flows' upstream windows total 64 MiB, the most flow payload they can
queue inside the frontend's 152-MiB Wasm memory floor. That minimum applies
regardless of `components.memory_mib`. The reply budget caps unacknowledged
bytes, and reply payload stays outside Wasm. Local-only boxes use the
configured component limit.

Guest UDP sockets have a 64 KiB carrier window and a decoded queue of up to
48 datagrams. The VM process and broker share one yamux connection. Yamux
grants each stream a 256 KiB receive window, so 1024 flows can queue about
256 MiB in each direction. The broker admits 2048 resources and 16 DNS lookups
at once and raises its open-file soft limit to accommodate them.

## Boot readiness and failures

The guest boot deadline is 60 seconds
(`terra_runtime::orchestration::GUEST_BOOT_TIMEOUT`). It starts when the guest
begins executing and ends when the agent sends `AgentReady` after
initialization. The agent then runs `setup.run` or `workload.on_start`. Each
workload startup or shutdown hook has a five-minute limit.
`terra setup --timeout` optionally bounds the setup
VM's boot and all of `setup.run`. `--agent-timeout` bounds a client's connection
wait.

Detached startup waits for the VM child's readiness notification. Its parent
wait is bounded to 90 seconds, which allows 30 seconds beyond the guest
deadline for preparation and cleanup. If the child never responds, the parent
kills it and allows at most 2 seconds for reaping. The CLI reports a cleanup
failure if the child still cannot exit.
If the child exits before readiness, the CLI preserves its nonzero exit code,
including `128 + signal` on Unix.

A failed boot prints no log content; it names the host log, the guest
diagnostics and `launcher.log` in the box directory. Native KVM failures include
the vCPU and operation or hardware exit reason, even if the guest agent never
runs.

`host.pid` in the box directory holds the VM's host PID and start identity for
stop and liveness checks. The supervisor writes it and the sandboxed VM has
read-only access.

## Shared mounts

Each mount handles independent filesystem requests concurrently. The guest
kernel waits for a request's dependencies before sending it. Each mount has
its own runtime with up to `MAX_BLOCKING_THREADS` blocking threads, so a stalled
mount cannot starve the other mounts or disks. Each disk runs up to
`MAX_ACTIVE_DISK_REQUESTS` concurrently. A separate blocking task closes a
released file, which retains its pool slot until the close completes.
Teardown waits up to one second for remaining tasks.

The guest sees host edits when the share's one-second name and attribute cache
expires. Host edits generate no guest inotify events. To keep the node table
bounded, the component answers the guest kernel's pending
`FUSE_TERRA_RECEIVE_PRUNE` request with up to 32 nodes to drop.

The VM sets its open-file limit to the host's hard `NOFILE` capped at
`MAX_VM_OPEN_FILES`. The pool shared by all mounts gets three quarters of
the descriptors left after reserving 128, giving 2,976 slots at a limit of
4,096 and 7,584 at 10,240. Each mounted root reserves one slot. Open files
and cached directories share the rest. The pool closes a cached directory
after three idle seconds and can evict an idle, unborrowed directory to
serve another mount's open or lookup. The VM requires enough slots for every
root plus the minimum working set for one operation. Each mount also caps
nodes at 8,192, file opens at 2,048, directory opens at 2,048 and directory
snapshots at 4 MiB. The guest sees `ENFILE` when the shared pool is exhausted
and `EMFILE` when a store hits a local limit or fills its resource table.
A lower hard limit (`LimitNOFILE`, `ulimit -Hn`) shrinks the shared pool.

Host edits do not invalidate pages the guest has mapped. An object no host
descriptor holds open is reopened through its parent and name and checked
against its recorded identity, so a host rename or delete makes it report a
stale handle until the guest looks it up again.

## Guest kernel and images

[pins.mk](pins.mk) records source URLs and SHA-256 hashes for the kernel,
Alpine and filesystem tools. The kernel combines
[kernel/terra.config](kernel/terra.config) with the architecture seed using
`allnoconfig`. `scripts/kernel/check-kernel-config.py` checks the resolved result.
Boot drivers are built in, and the boot volume contains the agent and resize
helper. Packages that need a driver require it to be built into the kernel.

The kernel's gzip artifact carries a [trusted ABI marker](#network-transport).
Terra embeds the kernel and boot disk as `.tlz4` files, each with a header
carrying its ABI marker followed by independently compressed LZ4-HC chunks.
The packer verifies the chunks by decoding them before writing the file.
The runtime checks each marker before decompressing images or creating a VM.
At boot, it streams the kernel's 1 MiB chunks into guest RAM. The block device
reads the boot disk in place and decodes each 64 KiB chunk on demand.

Make targets package both images automatically. The following commands package
verified matching images manually.

```sh
cargo run --locked -p terra-protocol --example package-kernel -- build/vmlinux build/vmlinux.gz
cargo run --locked -p terra-protocol --features packed-image --example pack-guest-image -- kernel build/vmlinux.gz build/vmlinux.tlz4
cargo run --locked -p terra-protocol --features packed-image --example pack-guest-image -- boot build/boot.img build/boot.img.tlz4
```

The kernel's 7-byte standard gzip `TK` subfield records the little-endian kernel
ABI version (`kernel_abi::VERSION`). The boot image's `TB` marker adds the agent
protocol version. `terra` refuses to compile with a stale embedded image. Direct
`VmInput` callers supplying their own images are responsible for matching their
trusted artifacts.

The pinned [kernel container](kernel/Containerfile) supplies the build tools and
the AArch64 compiler, native on AArch64 hosts and cross on x86_64. Its wrapper
mounts the repository read-only and `build/` writable, and disables network
access during compilation.

```sh
make kernel
make kernel-export
# Import an architecture-matched archive after verifying its source/provenance:
make KERNEL_ARCHIVE=/path/to/terra-kernel-x86_64.tar.gz KERNEL_ARCHIVE_SHA256=... kernel
```

Exports contain the compressed kernel, resolved configuration and input digest.
The companion `.sha256` records the archive checksum. Boot acceptance requires
native hardware. Both architectures have exports in the
[kernel workflow](.github/workflows/kernel.yml).

The x86 timer patch lets virtual guests calibrate the local APIC timer against
a known TSC frequency when the APIC timer is always running, avoiding a PIT
clockevent whose IRQ can register without a timer behind it. The existing
fallback for failed legacy IRQ registration remains for WHP. The ignored
`local_apic_timers_work_without_a_legacy_clockevent` boot test checks one and two
vCPUs for active local timers and no IRQ 0 clockevent on x86 KVM. Intel
acceptance still requires running it on the affected host.

Root and volume images start from formatted ext4 files. Setup decompresses and
sizes a new root image, empties setup-lifetime images and keeps box-lifetime
ones. `reconfigure` only grows images. Workload boots recreate boot-lifetime
images. The guest grows the root filesystem on writable boots and volume
filesystems on each boot, and a filesystem that cannot grow fails the boot.
Runtime hosts need no formatting tools or image downloads.

The read-only boot filesystem has no journal. Each boot uses the kernel and
boot disk from the binary that starts it.

On x86_64, guest RAM skips the device region from 3.25 GiB to 4 GiB, where
virtio devices and interrupt controllers sit, and continues above 4 GiB.
`hw.mem_mib` counts only mapped RAM, including what Linux reserves for boot
data. The host backs guest RAM on demand. Linux reports free pages through
the memory component so the host can reclaim them asynchronously. Guest
capacity stays fixed and host RSS includes runtime overhead. The kernel
command line uses `init_on_alloc=1 init_on_free=0` to clear memory at
allocation and avoid a full RAM clear during boot. Free memory is reported in 2 MiB blocks
(`page_reporting.page_reporting_order=9`). On Linux, guest RAM's host mapping
starts on a 2 MiB boundary, so each report frees whole transparent huge pages.
Once a minute the agent reclaims inactive guest file cache and compacts when
fragmented free memory has grown by 32 MiB. The host retains its own file cache.
The kernel's periodic compaction is disabled. Free pages that compaction
cannot consolidate stay with the guest, including pages pinned between
unmovable kernel allocations. See [usage](docs/usage.md) and [security](docs/security.md) for
the user contract and isolation limits.

Filesystem UUIDs, timestamps, and compression metadata vary between guest
ext4 builds. Keep verified build downloads for historical releases because
pinned APK URLs can disappear from Alpine's rolling package repositories.

## Verification

Run `make verify` before handing off changes. It builds and tests the
components, checks formatting and source scripts, runs Clippy, builds the
Rust API docs, and tests the workspace. Use `KEEP_GOING=1` to run independent
checks after a failure, as CI does. `make verify-source` runs the source checks
without guest images.

```sh
make verify
make verify KEEP_GOING=1
make verify-source
```

With build assets in place, you can run the native Rust fast path.

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```

`make verify-platform` tests `terra-platform` and `terra-hypervisor`
independently of `terra-runtime`. `make verify-dependency-boundaries` reads
the supported-target Cargo metadata graphs and rejects platform paths to
runtime, Wasmtime, WASI, or the guest protocol. Platform and runtime depend
on Tokio. Synchronous platform APIs can run without starting a Tokio runtime.

`crates/terra/src/cli.rs` defines the CLI used by `terra completions <shell>`
and `make man`. Run `make man` to regenerate the man pages.

### CI and seccomp policy

The Build workflow runs on pull requests and `main`. It runs `verify-source`
in a dedicated job, and its host jobs build and test each target using staged
guest assets. Tags matching `v*` trigger the Release workflow, which reuses
Build and publishes binaries and source archives after the required checks
pass. Security audits run daily and on dependency changes. Kernel changes
trigger tooling checks. Use manual dispatch to export kernel archives.

Each Linux build job runs `make policy-check`, which regenerates the seccomp
allowlists by statically scanning that architecture's role binaries and fails
when they differ from the checked-in policy. It needs no KVM. The KVM gates then
run the boot and guest suites against the distribution, whose compiled-in
allowlists kill any syscall the generator missed.

After a change that can alter the syscalls a sandboxed role makes, including
dependency and toolchain bumps, regenerate and review the policy.

```sh
make policy
make TERRA_TARGET=aarch64-unknown-linux-musl policy
git diff crates/terra-sandbox/src/linux/policy/
```

[Host sandbox policy](docs/sandbox-policy.md) explains the analysis and what makes
it refuse a site. New host operations also need boot-test coverage, which runs
under the allowlists, as [AGENTS.md](AGENTS.md) requires.

### Kani proofs

`make kani` runs [Kani](https://model-checking.github.io/kani/) proofs for
the host, the guest agent and device components. Harnesses live in
`proofs.rs` files alongside the code they check. Read the assertions,
input bounds and stubs to see what each proof covers.

Only host proofs count toward host gate coverage. The block component has
a proof for decoding discard requests. The host independently checks that
the disk is writable and the requested range fits inside it, even if the
component sends an invalid request.

The VM worker, network broker, and supervisor use Bubblewrap and generated
seccomp allowlists on Linux, AppContainer on Windows, and Seatbelt on macOS.

A device import reaches the VM worker through hardware virtualization, an exit
gate, the device's Wasmtime store, and an import gate. vCPU exit handling runs
outside Wasmtime, inside the VM worker's process sandbox. Network broker and
supervisor messages pass through message gates in their respective sandboxes.
Session replies, `terra put` and `get`, recipes, share roots at boot, and the
Windows symlink broker rely on their gates when unsandboxed code acts on guest
data. Hypervisor implementation is trusted.

`scripts/checks/boundary-gates.json` records each gate from the derived list.
A proved entry names its harnesses, a trusted entry states why it is trusted,
and an unproved entry explains what remains to prove. The inventory covers
these entry points.

- The device imports in `scripts/checks/component-authority.json`.
- Each backend's exit decoding (`crates/terra-hypervisor/src/<hypervisor>/<arch>.rs`)
  and each `VcpuExit` variant.
- The messages a host process outside the VM worker decodes.
- Host reads from locations writable by the guest or VM worker. These
  include writable shares (share roots at boot, the recipe, `put`'s source and
  `get`'s destination), runtime logs, disk images, the run lock and the terminal.

The check script derives the import and backend gates. Unit tests named
`…_is_a_recorded_boundary_gate` and
`symlink_requests_are_a_recorded_boundary_gate` pin the rest to their enums,
grants and CLI verbs in both directions. A host gate must handle guest-controlled
values without panicking and keep its effects within the VM's grants. These
cover RAM, disks, shares, interrupt lines, vCPUs, permitted egress, the file
named by `put` or `get`, and the VM's own host processes. Denial of service is
out of scope.

`make kani` records the harness output in `build/kani.log`.
`scripts/checks/check-boundary-gates.py` checks the log and gate inventory.
It fails if a run or harness fails, if a harness has a missing or unreached
`kani::cover!`, if the record differs from the derived gate list, or if it
cites a harness missing from the log or a test missing from the Rust sources.
The check prints the gate counts.

```
gates: P proved, T trusted, U unproved of M
```

CI runs `make kani` in its own job once the guest assets are built, alongside the
host builds. To run one harness, use
`cargo kani -p <crate> -Z stubbing --harness <name>` with `TMPDIR` on disk and a
memory cap (`ulimit -v 16000000`). For a device component, add
`--manifest-path components/Cargo.toml`.

The proofs trust the host kernel (KVM, HVF, WHP, namespaces, seccomp,
AppContainer, Seatbelt), Bubblewrap, Wasmtime and wasmtime-wasi, Tokio,
kvm-ioctls and applevisor, the Rust standard library, the rustix and
windows-sys wrappers, the build, and the syscalls themselves.

### Pin update workflows

Two weekly workflows open pin-update PRs. `Guest pins bump` checks patches
in the current kernel LTS series, stable e2fsprogs releases, and Alpine
releases with doas and its shim for both guest architectures. `Build tools bump`
checks stable and nightly Rust, Zig, Cargo build tools, container digests,
abuild, and Debian snapshot timestamps. Dependabot covers Cargo dependencies
and GitHub Actions. Update the kernel LTS series manually.

The updaters download guest artifacts before recording their SHA-256 hashes.
e2fsprogs tarballs and Alpine rootfs images are verified against PGP signatures
from the committed [.github/keys](.github/keys). Alpine indexes and packages are
verified against the committed Alpine repository keys and each package's
signed datahash. Alpine and its packages move together, and mismatched architecture
versions stop the update. Tool updates keep build entry points synchronized and
refresh wit-bindgen lockfiles. CI reads tool versions from the committed pins,
so generated PRs leave workflow files untouched. Generated PRs require review
and use `GITHUB_TOKEN`. Enable **Settings → Actions → General → Workflow
permissions → Allow GitHub Actions to create and approve pull requests** for
PR creation. The jobs explicitly dispatch Build so token-created PRs receive
validation.

Use `--dry-run` to preview pin updates.

```sh
python3 scripts/pins/update-pins.py alpine --dry-run
python3 scripts/pins/update-pins.py e2fsprogs --dry-run
python3 scripts/pins/update-build-tools.py rust --dry-run
python3 scripts/pins/update-build-tools.py cargo-tools --dry-run
python3 scripts/pins/update-build-tools.py zig --dry-run
python3 scripts/pins/update-build-tools.py containers --dry-run
```

### Native VM gates

Windows tests run symlink fixtures by default. Enable Developer Mode or grant
the account permission to create symbolic links before running the suite.
Host shares store guest symlinks in WSL format and use the VM's wrapper
when sandboxed. See [Windows sandboxing](docs/sandboxing-windows.md).

The Linux guest gates require `/dev/kvm`.

```sh
make dist
make test-component-boot
make test-platform-native-vm
make test-component-vmm
```

These exercise runtime/device integration, CLI boots, mounts, networking,
capacity, and memory growth and reclamation. These targets run ignored tests
that need native virtualization.

CI runs the [acceptance gates](#acceptance-gates) for builds with native VM
gates enabled. The `guest_suite` Cargo test shares the guest-side checks in
`acceptance/guest/`. `scripts/checks/test-native-gates.py` keeps the two
runners' steps and guest scripts identical.

`make test-platform-native-vm` checks preparation cleanup and repeated stop and
join calls on a native hypervisor without guest artifacts. On Apple Silicon,
the target signs the test executable with the hypervisor entitlement before
running it.

Build and release CI require native platform, runtime, and packaged VM acceptance
on Linux amd64. ARM64 Linux, macOS and Windows VM gates are opt-in until native
runners are available. Set `native_vm_tests` to request those gates.
An explicitly requested gate fails when virtualization is unavailable. Configure
`LINUX_X64_VM_RUNNER`, `LINUX_ARM64_VM_RUNNER`, `MACOS_ARM64_VM_RUNNER`,
`WINDOWS_X64_VM_RUNNER`, and `WINDOWS_ARM64_VM_RUNNER` with native runner labels.
Linux needs read/write KVM and unprivileged user namespaces, macOS needs Apple
Silicon with Hypervisor.framework access, and Windows needs working WHP.
Configured native runners run the full gates automatically. Hosted builds on
the other platforms run compiler and unit checks and report missing boot
coverage.
See the [build workflow](.github/workflows/build.yml) for the exact conditions.
Hosted Linux jobs give the runner account ownership of an existing `/dev/kvm`
with mode `0600` and a persistent udev rule before VM and policy checks. A missing
device fails required VM gates. Configure KVM permissions on self-hosted
runners.

After a native host build (and signing on macOS), install Zig 0.17.1 for the guest
probes. Use a short temporary directory with enough disk space (`TMPDIR` on Unix,
`TEMP`/`TMP` on Windows) so fixture control socket paths fit the platform limit.
Use the following commands to run the packaged gates.

```sh
TMPDIR=/tmp TERRA_BIN="$PWD/dist/terra" cargo test --locked -p terra --test native_boot --test boot --test memory -- --ignored --test-threads=1 --nocapture
```

Run the equivalent command in Windows PowerShell.

```powershell
$env:TERRA_BIN = (Resolve-Path ./dist/terra.exe).Path
cargo test --locked -p terra --test native_boot --test boot --test memory -- --ignored --test-threads=1 --nocapture
```

The packaged gates cover guest CPUs, setup and workload lifecycle commands,
writable and read-only mounts, granted networking, volume persistence, and
rootless Podman image import, run and stop on a private disk.
The Podman gate downloads Alpine packages during setup and needs public
egress. See [todo.md](docs/todo.md) for outstanding host validation.

### Coverage and fuzzing

Run the network policy coverage and boundary fuzzing tools from the checkout.

```sh
python3 scripts/checks/coverage-network-policy.py
cargo +nightly-2026-12-24 fuzz run network_policy -- -max_total_time=60 -max_len=4096
cargo +nightly-2026-12-24 fuzz run native_memory -- -max_total_time=60 -max_len=32768
```

The coverage script measures native `terra-policy` code and requires matching
LLVM tools. Set `LLVM_COV` and `LLVM_PROFDATA` to override their paths. Fuzzing
requires cargo-fuzz. Native sanitizers do not instrument ahead-of-time compiled
Wasm. Save minimized inputs in `fuzz/corpus/` and add regression tests.

## Component toolchain

Runtime versions are pinned in [terra-runtime/Cargo.toml](crates/terra-runtime/Cargo.toml),
component bindings in the component manifests, and component build commands in
[Makefile](Makefile). Vendored [WASI interfaces](components/wit/wasi/README.md)
are version 0.3.1. The `component_grants` integration tests verify that the
linker can instantiate the share component without granting access to the WASI
filesystem interface. Update these tests, WIT interfaces and host bindings
together when changing runtime versions.

## Performance tools

Keep comparison binaries outside version control and record their hashes with
results. Run the VMM and network benchmarks on Linux/KVM.

```sh
python3 scripts/bench/bench-vmm.py --legacy /path/to/baseline --component dist/terra --output build/vmm-comparison.json
python3 scripts/bench/bench-network.py --terra dist/terra --output build/network-comparison.json
```

Use `--help` for repetitions and workloads. The VMM tool measures readiness,
CPU, block and mount workloads, sampled RSS, idle CPU and terminal round trips.
The network tool measures TCP and UDP throughput, latency and connection churn.

The HTTP/3 tests and benchmark use a static Rust quinn/h3 fixture
(`crates/terra/tests/assets/http3_probe`) with certificate verification and no
TCP fallback. After `make dist`, run `make test-http3` on native Linux/KVM
to check GET and POST compatibility and verify 1 MiB uploads and downloads
on the host and inside a box. To measure throughput, run the benchmark.

```sh
python3 scripts/bench/bench-http3.py --terra dist/terra --runs 5 --mib 64 --output build/http3-benchmark/report.json
```

The host and guest clients use the same UDP-only server. The benchmark measures
loopback application throughput for one HTTP/3 stream on a warmed QUIC
connection. Uploads receive a small acknowledgment, and the client verifies
downloaded response bodies. Reports retain each sample, command output, the
fixture log, and hashes of the executable and source. Keep the host otherwise
idle and use `--probe` to reuse an already built static fixture.

## Release source archives

`make source-dist` packages the committed checkout, the pinned Bubblewrap
submodule, Linux, e2fsprogs and libcap sources, and the Alpine package recipes,
patches and upstream sources used by the guest image. Source collection needs
network access and Podman. `abuild` checks downloads against the checksums in
each pinned APKBUILD.

Releases publish `terra-source.tar.gz` beside the binaries. The ARM64 guest
job also publishes `terra-alpine-aarch64-source.tar.gz` from its own package
inventory. Each Alpine source archive includes the installed-package database
and a manifest recording source origins and aports commits.

## Troubleshooting

- **Missing musl C compiler.** Put Zig on `PATH`. `scripts/toolchain/zig-musl-*` supplies the toolchain.
- **Kernel build fails.** Check unprivileged Podman, then rerun `make kernel`. Fix pin/configuration mismatches before retrying an import.
- **Image build fails at `unshare`.** Check the host's unprivileged-user-namespace policy. Images must be built with correct root ownership.
- **Guest network is blocked.** Inspect `terra logs` and adjust the recipe's `allow:` rules or mode. Apply a `workload.network` change with `terra <box> reconfigure` and a `setup.network` change with `terra <box> setup`.
