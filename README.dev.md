# Terrarium development

Start with the [README](README.md) to use Terra. See the [project task list](docs/todo.md)
for implementation work and outstanding host validation.

- [Build Terra](#build) and [run the CLI acceptance suite](#acceptance-gates).
- Find the [code](#code-layout) and follow [guest boot](#guest-boot),
  [network transport](#network-transport), and [shared mounts](#shared-mounts).
- Run [verification](#verification), [native VM tests](#native-vm-gates), and
  [benchmarks](#performance-tools).

## Build

On Linux, install Rustup, Make, Zig 0.17.1, a native C compiler, Python 3.11
or newer, and the command-line tools `curl`, `tar`, `gzip`, `xz`, and
`unshare`. Install Podman to build the kernel. Zig supplies the musl C
toolchain, and [rust-toolchain.toml](rust-toolchain.toml) pins the host Rust
toolchain. Building guest filesystem images requires unprivileged user
namespaces. Running the VM on a Linux host requires read and write access to
`/dev/kvm`.

From the repository root, initialize the submodules, install the component
toolchain and Wasm validator, and build the distribution.

```sh
git submodule update --init --recursive
rustup toolchain install nightly-2026-12-31 --profile minimal \
    --component rustfmt,clippy --target wasm32-unknown-unknown,wasm32-wasip3
cargo install wasm-tools --version 1.264.0 --locked --target "$(rustc -vV | sed -n 's/^host: //p')"
make dist
```

`make dist` builds `dist/terra` with the guest images, Bubblewrap, and trusted
Wasm components compiled ahead of time (AOT) for Wasmtime. It also packages the
man pages and license notices. Linux releases link statically against musl. On
every host, Terra loads the precompiled components and ships no Wasm compiler.
Plain Cargo commands use the native host target. Run image-building Make
invocations one at a time in a shared checkout because they write to the same
paths in `build/`.

For musl targets with a checked-in policy, Terra embeds the syscall and ioctl
allowlists for each process role. See [host sandbox policy](docs/sandbox-policy.md).

Every host runs an Alpine Linux guest on the same CPU architecture. Build the
guest assets on Linux, then stage them on macOS or Windows and build the AOT
components for that host. Windows builds use PowerShell and require Git to
check out the shared WIT interface symlinks. See the [WIT layout](components/wit/README.md)
and [native host build instructions](packaging/README.md#native-host-builds).

## Acceptance gates

The acceptance suite exercises the CLI in disposable boxes under a temporary
home and project. Allow a few minutes. The suite needs `curl` and access to
the Alpine package mirror for its Podman step.

Run the checkout's suite after building Terra.

```sh
sh acceptance/run.sh --terra dist/terra
```

```powershell
powershell -File acceptance/run.ps1 -Terra dist/terra.exe
```

A development build reports `dev+<hash>`. If you only have the binary, fetch
the suite from the source revision used to build it. Replace `<revision>` with
the full commit hash.

```sh
revision='<revision>'
curl -fsSL "https://codeload.github.com/terrarium-sh/terrarium/tar.gz/$revision" -o terra-src.tar.gz &&
    tar -xzf terra-src.tar.gz --strip-components=1 "terrarium-$revision/acceptance" &&
    sh acceptance/run.sh --terra ./terra
```

```powershell
$revision = "<revision>"
Invoke-WebRequest -UseBasicParsing "https://codeload.github.com/terrarium-sh/terrarium/zip/$revision" -OutFile terra-src.zip
Expand-Archive terra-src.zip -DestinationPath terra-src -Force
powershell -ExecutionPolicy Bypass -File "terra-src/terrarium-$revision/acceptance/run.ps1" -Terra .\terra.exe
```

Each release publishes `terra-acceptance.sh` and `terra-acceptance.ps1`. The
standalone runner uses the binary's version to download the matching suite,
verify its archive against the release's `SHA256SUMS`, and run it. This path
requires `tar`.

```sh
v=$(./terra --version | cut -d' ' -f2 | cut -d+ -f1)
curl -fsSL "https://github.com/terrarium-sh/terrarium/releases/download/v$v/terra-acceptance.sh" -o terra-acceptance.sh &&
    sh terra-acceptance.sh --terra ./terra
```

```powershell
$v = ((.\terra.exe --version) -split ' ')[1] -replace '\+.*'
curl.exe -fsSL "https://github.com/terrarium-sh/terrarium/releases/download/v$v/terra-acceptance.ps1" -o terra-acceptance.ps1
if ($LASTEXITCODE -eq 0) {
    powershell -ExecutionPolicy Bypass -File terra-acceptance.ps1 -Terra .\terra.exe
}
```

You can also extract `terra-acceptance.tar.gz` from the release into an empty
directory. From there, run `sh run.sh --terra /path/to/terra`, or on Windows
`powershell -ExecutionPolicy Bypass -File run.ps1 -Terra C:\path\to\terra.exe`.

The runner reports each step's result and shows a timed summary in an
interactive terminal. On failure, it prints the step log and keeps the working
directory under `/tmp/terraa*` or, on Windows, `%TEMP%\terraa*`. For each new
user-facing feature, add the same step to `acceptance/run.sh` and
`acceptance/run.ps1`.

## Code layout

| Path | Responsibility |
| --- | --- |
| `crates/terra` | CLI, recipes and manifests, box storage, VM launch and clients |
| `crates/terra-agent` | Linux guest initialization, setup, workload lifecycle and interactive services |
| `crates/terra-protocol` | Guest and broker wire formats, kernel ABI, and guest image formats |
| `crates/terra-policy` | Shared network policy rules and address decisions |
| `crates/terra-network` | Host network broker and its IPC client |
| `crates/terra-limits` | Shared resource limits |
| `crates/terra-hypervisor` | Native VMs, vCPU threads, and guest memory on KVM, Hypervisor.framework, and Windows Hypervisor Platform (WHP) |
| `crates/terra-platform` | Host filesystem, local-socket and child-process APIs |
| `crates/terra-sandbox` | Host confinement with Linux Bubblewrap and seccomp, macOS Seatbelt, and Windows Less-Privileged AppContainers and jobs |
| `crates/terra-build` | Build scripts for seccomp allowlists, policy files, Bubblewrap assets and version strings |
| `crates/terra-runtime` | Machine layout, Wasmtime stores, component host functions, and VM startup and shutdown |
| `components` | Wasm devices and services, reusable transport code, and shared WIT interfaces |
| `kernel`, `pins.mk` | Guest kernel configuration, patches, overlay sources, and build input pins |
| `fuzz` | Boundary fuzz targets and corpus |
| `scripts` | Build checks, benchmarks and pin maintenance |
| `packaging` | Host packages, service unit and bundled licenses |
| `web` | Project website |

### Host processes

The supervisor launches the VM worker and, when networking is enabled, the
network broker. The launch plan supplies filesystem grants and environment
values. `terra-sandbox` applies the policy for the process role, manages
inherited descriptors or handles, and returns the child PID.

The broker authorizes socket operations in `crates/terra-network/src/server.rs`.
The CLI and broker both use `terra-policy` to validate network policy.
On Linux, `make policy` uses the generator in
`crates/terra-sandbox/src/linux/generator` to derive syscall allowlists.
It scans binaries built from the `crates/terra/examples/role-*.rs` entry
points, which call the same `terra::role` functions as the release binary.

### VM runtime

The runtime entry points are in `terra_runtime::orchestration`. The `machine`
module defines the guest layout and validates configuration for the native
backend. The runtime prepares the VM, memory, disks, and vCPUs. A short-lived
boot component plans where to place the kernel and boot data in guest RAM.
Native code checks the plan and performs the writes before starting the vCPUs.

`box_runtime/setup.rs` prepares devices and sequences startup. Device modules
register their components, keep generated WIT bindings in `bindings.rs`, and
implement native imports in `host.rs`. `component/vmm.rs` initializes the VMM
component, which manages the VM lifecycle and handles vCPU exits other than
device and IOAPIC register accesses.
`component/vmm/vcpu.rs` exchanges exits and responses with native vCPU threads.
`component/mmio.rs` routes MMIO through bounded request and reply streams to
the device components.

`component/interrupts.rs` tracks pending device interrupts, answers guest
status and acknowledgment register accesses, and pulses each device's
edge-triggered line. It repeats unanswered pulses every `REPEAT_AFTER` to
recover from dropped interrupts. On x86 WHP, an isolated Wasm component
emulates the IOAPIC without host imports. `component/interrupt_controller.rs`
validates its interrupts before injecting them through the hypervisor.
See the [security model](docs/security.md) for host checks and resource limits.

`components/vsock-frontend` implements the virtio-vsock device and uses
`components/vsock-device` for packet handling and flow control. The frontend
has access to guest RAM, its interrupt line, and broker operations. A bounded
pipe connects it to `components/agent`, whose separate Wasmtime store gets
only the authorized service streams. See [network transport](#network-transport).

### Shutdown

`PreparedVm::run` starts the component runtime and observes its outcome.
Each module shuts down the resources it owns.

| Owner | Responsibility |
| --- | --- |
| `orchestration/observation.rs` | Wait for guest readiness and the VM outcome, then coordinate cleanup |
| `component/vmm/lifecycle.rs` | Publish events and outcomes and establish the shared shutdown deadline |
| `box_runtime` | Stop and join Wasmtime tasks |
| `component/vmm/teardown.rs` | Sequence native cleanup and retain resources when cleanup cannot finish |
| `component/vmm/native_task.rs` | Keep native cleanup running if the caller stops waiting |
| `crates/terra-hypervisor/src/vcpus.rs` | Stop and join native vCPU threads |

## Guest boot

`crates/terra/src/vm.rs` builds the boot plan and selects `PlanMode::Setup` or
`PlanMode::Run`. The host sends the plan, including environment values, over
the agent vsock stream.

The guest agent in `crates/terra-agent` runs as PID 1 from a read-only 3 MiB
boot disk backed by embedded bytes. It reads the plan in `bootstrap.rs`,
grows the volume filesystems and any writable root or overlay filesystem to
fill their images, and switches to the Alpine root with `pivot_root`.
The code in `agent.rs` configures guest networking and mounts shares and
volumes before starting hooks or workloads.

- **Setup** starts from a fresh root filesystem. The agent uses `setup.mounts`
  and `setup.workdir` to run `setup.run` and prepares the directories needed
  for workload boots.
- **Run** uses `workload.mounts` and `workload.workdir` to run the startup hooks
  in `workload.on_start`. It starts the daemons and workload. After the
  workload ends, it runs `workload.pre_stop` and then stops the daemons.

Setup unmounts its volumes and host shares, prepares the root's runtime paths,
and remounts the root read-only to leave a clean journal for the next boot.
It retries busy mounts and fails if cleanup cannot finish. Workload shutdown
tries once to remount volumes and the root filesystem read-only, and continues
if a filesystem is busy.

## Network transport

The guest kernel opens a vsock stream for each external TCP or UDP socket.
The host frontend relays the stream to the broker, which checks network
policy before opening a TCP connection or sending a UDP datagram.
Guest-local traffic keeps using ordinary Linux networking, including
loopback, namespaces, and bridges. The guest implementation lives in
[`kernel/overlay/net/terra/`](kernel/overlay/net/terra/) and the
[`0004-terra-socket-vsock.patch`](kernel/patches/0004-terra-socket-vsock.patch).

| Stream | Opened by | Guest port | Host port |
| --- | --- | --- | --- |
| Agent | Guest agent | 6000 | 6000 |
| Network control (readiness and DNS) | Guest agent via `AF_VSOCK` | 6001 | 6001 |
| One per external TCP socket | Guest kernel | Nonzero, excluding 6000, 6001, and 6004 | 6002 |
| One per external UDP socket | Guest kernel | Nonzero, excluding 6000, 6001, and 6004 | 6003 |
| One per published TCP connection or UDP listener family | Frontend | 6004 | `0x100000..0x200000` |

One virtio-vsock device carries all streams. The guest's context ID (CID) is 3
and the host's is 2. TCP, UDP, and publication streams share a 1024-stream
admission limit. The agent and control streams have reserved slots. Guest
processes can connect to ports 6001–6003 directly. The broker applies the
same policy to those requests. Set `enabled: false` in `setup.network` or
`workload.network` for a local-only boot with just the agent stream.

The frontend reads headers, credits, and control frames. Once a flow has a
host peer, the native runtime can move payload bytes directly between guest
RAM and host buffers. See the [component authority inventory](docs/component-authority.md).

Application frames have an 8-byte header with an opcode, a reserved field, and
the payload length. In `crates/terra-protocol/src/`, `application.rs` and
`socket.rs` define opcodes, endpoint encoding, and error codes. `network.rs`
defines broker IPC. Build the kernel, agent, components, and runtime from the
same revision. Terra checks the ABI markers in the packaged kernel and boot
images. `make kernel-abi` generates the kernel's header from `terra-protocol`,
and `scripts/kernel/check-vsock-abi.py` checks the kernel's endpoints and
kernel-only buffer limits.

- **TCP.** The guest sends `TcpOpen`. The frontend asks the broker to connect
  and replies `Opened`. A blocking `connect` waits for that result. The opening
  deadline is 30 seconds. Open failures return the corresponding error. Once
  open, the stream carries raw bytes with vsock backpressure and half-close.
  Queues drain accepted bytes before sending FIN. A reset returns
  `ECONNRESET`, and an orderly close yields EOF.
- **UDP.** The first external `connect` or send opens a stream and waits for
  `Opened`. UDP `connect` selects a peer in the guest. A send returns once the
  datagram is queued. Datagram frames travel unchanged to the broker over the
  socket's yamux stream. A denied or failed send returns an asynchronous
  `UdpError` that sets the socket error and adds an error-queue entry if
  `IP_RECVERR` is enabled. The broker accepts inbound datagrams only from the
  128 most recent peers the socket sent to within 60 seconds.
- **QUIC compatibility.** External UDP accepts options used by QUIC stacks,
  including DF/MTU discovery (`IP_MTU_DISCOVER`, `IPV6_DONTFRAG`), ECN
  (`IP_RECVTOS`, `IP_TOS` and their IPv6 forms, with markings dropped) and
  `SO_BROADCAST`. Each datagram carries at most 4096 bytes. `UDP_SEGMENT`
  (GSO) sends up to 64 such segments in one atomic run. A run larger than the
  carrier's credit returns `EMSGSIZE`. `UDP_GRO` coalesces received runs and
  reports their segment size. `sendmsg` accepts ECN, `UDP_SEGMENT` and
  same-source `PKTINFO` control messages. Other messages return `EOPNOTSUPP`.
  Unsupported socket options return `ENOPROTOOPT`. Accepted options that the
  host cannot honor are no-ops. For example, the host may fragment a path MTU
  probe because it ignores DF, so QUIC can choose an MTU larger than the path
  supports.
- **Control.** The agent connects and waits for `Ready` before configuring DNS.
  It serves DNS at `100.96.0.53:53` and forwards queries (16 in flight) to the
  broker. Losing this stream retires all network streams. The agent stream
  stays connected.
- **Publication.** The supervisor binds the configured host loopback listeners
  (at most 32 mappings) and passes the listening sockets to the broker.
  The frontend opens a stream to guest port 6004 for each TCP connection or UDP
  listener family and sends a header naming the configured guest port. The
  agent checks the port against the boot plan and relays traffic from
  `169.254.96.1` to `100.96.0.2:<port>`.

Each stream has separate limits for guest-to-host payload and host-to-guest
replies.

| Stream | Upstream | Replies |
| --- | ---: | ---: |
| Agent | 64 KiB | 256 KiB |
| Control | 32 KiB | 128 KiB |
| Each TCP/UDP/publication stream | 64 KiB | 80 KiB |

The 1024 flows' upstream windows total 64 MiB, the most flow payload they can
queue inside the frontend's 152-MiB Wasm memory floor. With networking enabled,
the frontend uses the greater of that floor and `components.memory_mib`. The
reply budget caps unacknowledged bytes, and reply payload stays outside Wasm.
In a local-only VM, the frontend uses the configured component limit.

Guest UDP sockets have a 64 KiB carrier window and a decoded receive queue
with room for up to 48 frames within a 128 KiB buffer budget. The VM worker and
broker share one yamux connection. Yamux grants each stream a 256 KiB receive
window, so 1024 flows can queue about 256 MiB in each direction. The broker
admits 2048 resources and 16 DNS lookups at once. On Unix, it raises its
open-file soft limit to accommodate them.

## Boot readiness and failures

The guest boot deadline is 60 seconds
(`terra_runtime::orchestration::GUEST_BOOT_TIMEOUT`). Once the VM starts, the
runtime waits for the agent to send `AgentReady`. The agent sends it after
initialization and before running `setup.run` or `workload.on_start`. Each
workload startup or shutdown hook has a five-minute limit.
`terra <box> setup --timeout` sets a separate deadline for the setup VM,
including boot and `setup.run`. `--agent-timeout` controls how long a client
waits to connect to the agent.

For a detached start, the CLI waits for its supervisor child to report readiness.
That wait is bounded to 90 seconds to accommodate VM preparation and cleanup.
On timeout, the CLI kills the child and allows 2 seconds for reaping before
reporting a cleanup failure. If the child exits before reporting readiness,
the CLI preserves a nonzero exit code, including `128 + signal` on Unix.

A failed boot names the host log, guest diagnostics, and `launcher.log` in
the box directory. A native KVM failure can report the vCPU and failing
operation or hardware exit reason even during early boot.

The supervisor writes its own PID to `supervisor.pid` and the VM worker's PID
to `host.pid` in the box directory, each with the process start identity. The
VM worker cannot change either file. A box is in use while a process holds the
lock on `terra.pid`. `terra <box> stop` asks the guest to shut down. If the box
is still running when the wait ends, it kills the supervisor, or the VM worker
if there is no supervisor record.

## Shared mounts

Each share has its own Tokio runtime with up to `MAX_BLOCKING_THREADS`
threads for blocking file operations. Independent requests can run
concurrently, and the guest kernel orders requests that depend on each other.
A stalled share leaves the other shares and disks free to run. Each disk
handles up to `MAX_ACTIVE_DISK_REQUESTS` requests at a time. A blocking task
closes a released file and holds its place in the budget until the close
completes.
During shutdown, the share component waits up to one second to flush data
from writable files it still has open.

The share component keeps the guest's view: node IDs, names, lookup counts and
open-file tables. The host keeps each share's root directory open and the files
and directories the guest has open. A lookup returns metadata and identity
without keeping a handle. Every other request names an object by its path below
the root and the identity expected there. The host resolves the path for that
call, refuses to leave the share, and answers `ESTALE` if it finds another
object. See the [share component](components/share/README.md).

Open files survive rename and unlink. A host-side rename or replacement makes
an unopened node stale until the guest looks it up again. That includes the
working directory of a guest process. The guest notices host edits as its
one-second name and attribute caches expire. Pages already mapped by the guest
keep their cached data. Guest inotify reports only guest-side changes.

On Unix, the VM worker sets its soft open-file limit to the inherited hard
`RLIMIT_NOFILE`, capped at `MAX_VM_OPEN_FILES`. Windows uses
`MAX_VM_OPEN_FILES` as the basis for the budget. All shares of a VM draw on one
budget of open files. It gets three quarters of what remains after reserving 128
descriptors for other work: 2,976 at a limit of 4,096 and 7,584 at 10,240. A
lower hard limit (`LimitNOFILE` or `ulimit -Hn`) shrinks it. Each mounted root,
open file and open directory takes one place and returns it when it closes.
Lookups and changes take none. The handles one operation opens for itself come
out of the reserve.

A single mount can use all remaining places in the VM's descriptor budget.
Each mount tracks up to 8,192 nodes and holds up to 4 MiB of directory snapshots.
Paths of new names can span up to 8 KiB below the root. The guest sees `ENFILE`
when the shares exhaust their common budget and `EMFILE` when a mount runs out
of room for nodes or directory snapshots.

## Guest kernel and images

### Kernel build and packaging

The build combines the common and architecture-specific kernel configurations
with `allnoconfig`, then runs `scripts/kernel/check-kernel-config.py` on the
result. Drivers that the guest needs must be built into the kernel. See
[`pins.mk`](pins.mk) for source URLs and checksums, and the
[kernel guide](kernel/README.md) for patches and exports.

The [kernel container](kernel/Containerfile) supplies the build tools and the
AArch64 compiler. It uses a native compiler on AArch64 and a cross-compiler on
x86_64. The wrapper mounts the checkout read-only and `build/` writable, with
network access disabled during compilation.

```sh
make kernel
make kernel-export
# Import an archive for the target architecture after verifying its provenance.
make KERNEL_ARCHIVE=/path/to/terra-kernel-x86_64.tar.gz KERNEL_ARCHIVE_SHA256=... kernel
```

Kernel exports contain the compressed kernel, resolved configuration, and
build input digest. The companion `.sha256` records the archive checksum.
The [kernel workflow](.github/workflows/kernel.yml) can export both guest
architectures.

Terra embeds the kernel and boot disk as `.tlz4` files. Each header carries
an ABI marker, followed by independently compressed LZ4-HC chunks. The packer
verifies each chunk by decoding it. The build checks the markers at compile
time, and the VM worker parses the images before creating the VM. The runtime
decodes the kernel in 1 MiB chunks and copies it into guest RAM. The block
device decodes the boot disk's 64 KiB chunks on demand from the embedded image.

Make packages both images automatically. To package matching kernel and
boot images by hand, run these commands.

```sh
cargo run --locked -p terra-protocol --example package-kernel -- build/vmlinux build/vmlinux.gz
cargo run --locked -p terra-protocol --features packed-image --example pack-guest-image -- kernel build/vmlinux.gz build/vmlinux.tlz4
cargo run --locked -p terra-protocol --features packed-image --example pack-guest-image -- boot build/boot.img build/boot.img.tlz4
```

The kernel's gzip header has a 7-byte `TK` subfield that records the
little-endian kernel ABI version (`kernel_abi::VERSION`). The boot image's
`TB` marker also records the agent protocol version. Callers constructing
`VmInput` supply images and trusted component artifacts from the same
revision. See [network transport](#network-transport) for the kernel ABI header
and checks.

The [x86 timer patch](kernel/patches/0001-x86-discard-unavailable-legacy-clockevent.patch)
lets virtual guests calibrate an always-running local APIC timer against a
known TSC frequency. This avoids relying on a legacy timer IRQ that the guest
can register even when the VMM provides no PIT. The patch also clears the
legacy clock event if IRQ registration fails, as it does on WHP. The ignored
`local_apic_timers_work_without_a_legacy_clockevent` boot
test checks active local APIC timers and the absence of an IRQ 0 clock event
with one and two vCPUs. Run it on x86 KVM with the required timer capabilities.

### Filesystem images

The boot disk contains a read-only ext4 filesystem without a journal, with the
guest agent and resize helper. Each VM uses the kernel and boot disk embedded
in the Terra binary that starts it.

Terra creates root and volume disks from formatted ext4 images embedded in the
binary. Setup sizes a fresh root disk, resets setup-lifetime volumes, and
preserves box-lifetime volumes. `reconfigure` can grow existing disk images.
Each workload boot recreates boot-lifetime volumes. The guest expands writable
root and volume filesystems to fill their images during boot. A grow failure
fails the boot.

Filesystem UUIDs, timestamps, and compression metadata can vary between ext4
builds. To reproduce the inputs for a historical release, keep verified build
downloads. Pinned APK URLs can disappear from Alpine's rolling repositories.

### Guest RAM

On x86_64, guest RAM skips the device region from 3.25 GiB to 4 GiB, where
virtio devices and interrupt controllers sit, and continues above 4 GiB.
`hw.mem_mib` counts mapped RAM, including memory Linux reserves for boot data.
The host backs guest RAM on demand. Guest capacity stays fixed, and the host
process's resident set size (RSS) includes runtime overhead. The guest kernel
uses `init_on_alloc=1 init_on_free=0` to clear memory at allocation and avoid a
full RAM clear during boot.

The guest reports free memory in 2 MiB blocks through the memory component
(`page_reporting.page_reporting_order=9`). The host reclaims these pages
asynchronously. The Linux host mapping is aligned on a 2 MiB boundary so a
report can free a whole transparent huge page. Once a minute, the agent
reclaims inactive guest file cache while the host retains its own file cache.
The agent also compacts memory when fragmented free memory has grown by 32 MiB.
The kernel's own background compaction is off. Free pages that cannot be
consolidated stay with the guest. See [usage](docs/usage.md) and
[security](docs/security.md) for the user contract and isolation limits.

## Verification

From a Linux build environment, run `make verify` before handing off changes.
It builds the guest assets and components, checks formatting, runs Clippy and
the repository scripts, builds the Rust API docs, and runs tests for both Rust
workspaces. Set `KEEP_GOING=1` to continue independent checks after a failure.
`make verify-source` runs source checks and formatters without guest assets.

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

`make verify-platform` tests `terra-platform` and `terra-hypervisor` on musl
without building guest images or the runtime. `make verify-dependency-boundaries`
checks Cargo's dependency graphs for the supported targets. The platform and
hypervisor crates stay independent of the runtime, guest protocol, Wasmtime,
and WASI. The broker stays independent of the runtime, platform, hypervisor,
Wasmtime, and WASI.
The platform and runtime use Tokio, and synchronous platform APIs can run
without starting a Tokio runtime.

`crates/terra/src/cli.rs` defines the CLI used by `terra completions <shell>`
and `make man`. Run `make man` to regenerate the man pages.

### CI and seccomp policy

The [Build workflow](.github/workflows/build.yml) runs on pull requests and
`main`. It checks sources in a separate job and uses staged guest assets to
build and test each host target. A `v*` tag triggers the
[Release workflow](.github/workflows/release.yml), which reuses Build and
publishes binaries and source archives after the required checks pass.
Security audits run daily and on dependency changes. Kernel edits trigger
tooling checks. Use manual dispatch to export kernel archives.

Each Linux build job runs `make policy-check`. The generator scans that
architecture's role binaries and the check fails if its result differs from
the checked-in seccomp allowlists. This scan runs without KVM. The KVM boot
tests exercise the shipped allowlists, which terminate a confined process if
it makes a syscall outside its policy.

After a change that can alter a sandboxed role's syscalls, including a
dependency or toolchain update, regenerate and review the policy on each Linux
architecture. Build with `make dist` first so the generator has the guest
assets and compiled components for that architecture.

```sh
make dist
make policy
git diff crates/terra-sandbox/src/linux/policy/
```

New host operations need boot-test coverage under the allowlists. See
[host sandbox policy](docs/sandbox-policy.md) for what the generator analyzes
and [AGENTS.md](AGENTS.md) for the verification requirements.

### Kani proofs

`make kani` runs [Kani](https://model-checking.github.io/kani/) proofs for
host code, the guest agent, and device components. The harnesses live in
`proofs.rs` files beside the code they check. A harness's assertions, input
bounds, and stubs define what it proves.

There are two kinds of proofs.

- **Gate proofs** cover host code that accepts guest-controlled data. They show
  that a gate handles the data without panicking and keeps its effects within
  the VM's grants for RAM, disks, shares, interrupts, vCPUs, egress, file
  copies, and host processes. Denial of service is out of scope.
- **Correctness proofs** check that code computes the right result, such as when
  the guest agent can skip growing a filesystem. All guest agent and component
  proofs are of this kind and do not count toward gate coverage. For example,
  the block component proves that it decodes discard requests correctly. The
  host separately checks that the disk is writable and that the discard range
  fits inside it.

The VM worker handles vCPU exits and checks device imports inside its OS
sandbox. The network broker and supervisor check the messages they decode.
The CLI checks data it receives through session replies, file transfers, or
host files that the guest or VM worker can write. See
[host process sandboxing](docs/sandboxing.md) for the process restrictions.

The [gate inventory](scripts/checks/boundary-gates.json) names the harnesses
for each proved gate, records the reason for trusting a gate, or describes
the work left to prove it. It covers the following entry points.

- The device imports in `scripts/checks/component-authority.json`.
- Each backend's exit decoding (`crates/terra-hypervisor/src/<hypervisor>/<arch>.rs`)
  and each `VcpuExit` variant.
- The messages a host process outside the VM worker decodes.
- Host reads from locations writable by the guest or VM worker. These
  include writable shares (share roots at boot, the recipe, `put`'s source and
  `get`'s destination), runtime logs, disk images, the run lock and the terminal.

The check script derives import and backend gates. Unit tests named
`…_is_a_recorded_boundary_gate` and
`symlink_requests_are_a_recorded_boundary_gate` match the other inventory
entries against the relevant enums, grants, and CLI verbs.

`make kani` saves the harness output to `build/kani.log`.
`scripts/checks/check-boundary-gates.py` checks that all runs and harnesses
succeeded, that each harness has at least one `kani::cover!` and reached all of
them, and that the inventory matches the derived entries and cites existing
harnesses and tests. It prints a tally.

```
gates: P proved, T trusted, U unproved of M
```

CI runs `make kani` in a dedicated job with staged guest assets. To run it
locally on Linux, install the `kani-verifier` version in `Makefile`, run
`cargo kani setup`, and build the guest assets with `make guest-assets`.
To run one harness, use `cargo kani -p <crate> --harness <name>` with a
disk-backed `TMPDIR` and a memory cap (`ulimit -v 16000000`). Copy the crate's
other arguments from the `kani` target, such as `-Z stubbing`, `--lib` or
`--features packed-image`. For a device component, add
`--manifest-path components/Cargo.toml`.

The proofs trust kernel and hypervisor behavior, Bubblewrap, Wasmtime,
wasmtime-wasi, Tokio, kvm-ioctls, applevisor, the Rust standard library,
the rustix and windows-sys wrappers, and the build.

### Pin update workflows

[Guest pins bump](.github/workflows/guest-pins-bump.yml) checks weekly for
patch releases in the current kernel LTS series, stable e2fsprogs releases,
and Alpine releases with doas and its `sudo` shim for both guest
architectures. Update the kernel LTS series manually.
[Build tools bump](.github/workflows/build-tools-bump.yml) checks stable and
nightly Rust, Zig, Cargo build tools, container digests, abuild, and Debian
snapshot timestamps each week. Dependabot covers Cargo dependencies and
GitHub Actions.

The guest updater verifies downloaded kernel and e2fsprogs tarballs and Alpine
root filesystem images against PGP signatures using [.github/keys](.github/keys)
before recording their SHA-256 hashes. It verifies Alpine indexes and packages
with the repository keys and each package's signed data hash. Alpine and its
packages update together, with matching versions required across guest
architectures.

Tool updates keep build entry points synchronized and refresh the component
lockfile when wit-bindgen changes. CI reads tool versions from the committed
pins. Workflows open PRs with `GITHUB_TOKEN` and explicitly dispatch Build
to validate them. Enable **Settings → Actions → General → Workflow permissions
→ Allow GitHub Actions to create and approve pull requests** to let these
jobs open PRs for review.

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

On Linux, use a host with read and write access to `/dev/kvm` and unprivileged
user namespaces. Build the distribution and run the native test targets.

```sh
make dist
make test-component-boot
make test-platform-native-vm
make test-component-vmm
```

| Target | Tests |
| --- | --- |
| `test-component-boot` | Runtime integration with guest images and device components |
| `test-platform-native-vm` | Native VM setup, cleanup, and repeated stop and join calls, with no guest artifacts required |
| `test-component-vmm` | Packaged CLI boot and memory tests |

These targets run ignored tests that require native virtualization. On Apple
Silicon, `make test-platform-native-vm` signs its test executables with the
hypervisor entitlement. On Windows, enable Developer Mode or grant the test
account permission to create symlinks. See [Windows sandboxing](docs/sandboxing-windows.md)
for how host shares store guest symlinks in WSL format.

After building the distribution for your host and signing it on macOS, install
Zig 0.17.1 for the guest probes. Use a short temporary directory with enough
disk space (`TMPDIR` on Unix, `TEMP` and `TMP` on Windows) so fixture control
socket paths fit the platform limit. Run the tests against the packaged binary.

```sh
TMPDIR=/tmp TERRA_BIN="$PWD/dist/terra" cargo test --locked -p terra --test native_boot --test boot --test memory -- --ignored --test-threads=1 --nocapture
```

Run the equivalent command in Windows PowerShell.

```powershell
$env:TERRA_BIN = (Resolve-Path ./dist/terra.exe).Path
cargo test --locked -p terra --test native_boot --test boot --test memory -- --ignored --test-threads=1 --nocapture
```

These tests cover guest CPUs, setup and workload lifecycle commands, mounts,
granted networking, volume persistence, and rootless Podman on a private disk.
The Podman test downloads Alpine packages during setup. On Linux, add
`--test guest_suite` to exercise the guest checks shared with
`acceptance/guest/`. For full CLI acceptance, run the
[acceptance suite](#acceptance-gates). `scripts/checks/test-native-gates.py`
checks that the Unix and Windows runners use the same steps and guest scripts.

Build and Release CI require the VM tests and CLI acceptance on Linux x86_64.
On the other targets, configure a runner label for automatic VM testing or set
the Build workflow's `native_vm_tests` input. Required VM tests fail if the
runner lacks working virtualization. Jobs with VM tests disabled run compiler
and unit checks and report the missing boot coverage. See the [Build
workflow](.github/workflows/build.yml).

| Target | Runner variable | Requirements |
| --- | --- | --- |
| Linux x86_64 | `LINUX_X64_VM_RUNNER` | Read and write access to KVM and unprivileged user namespaces |
| Linux AArch64 | `LINUX_ARM64_VM_RUNNER` | Read and write access to KVM and unprivileged user namespaces |
| macOS | `MACOS_ARM64_VM_RUNNER` | Apple Silicon with Hypervisor.framework access |
| Windows x64 | `WINDOWS_X64_VM_RUNNER` | Windows Hypervisor Platform |
| Windows ARM64 | `WINDOWS_ARM64_VM_RUNNER` | Windows Hypervisor Platform with ARM64 support |

Hosted Linux jobs give the runner account ownership of an existing
`/dev/kvm` with mode `0600` and add a persistent udev rule. Configure KVM
permissions yourself on self-hosted runners.

### Coverage and fuzzing

Run the network policy coverage and boundary fuzzing tools from the checkout.

```sh
python3 scripts/checks/coverage-network-policy.py
cargo +nightly-2026-12-31 fuzz run network_policy -- -max_total_time=60 -max_len=4096
cargo +nightly-2026-12-31 fuzz run native_memory -- -max_total_time=60 -max_len=32768
```

The coverage script measures native `terra-policy` code and requires LLVM tools
matching the Rust toolchain. Set `LLVM_COV` and `LLVM_PROFDATA` to override
their paths. Install cargo-fuzz for the fuzz targets. The sanitizers instrument
the Rust host code and leave out the precompiled Wasm components. Save
minimized inputs in `fuzz/corpus/` and add regression tests.

## Component toolchain

The runtime manifest pins Wasmtime and WASI, the component manifests pin
wit-bindgen, and the Makefile defines how to build, validate, and precompile
each component. See [terra-runtime/Cargo.toml](crates/terra-runtime/Cargo.toml),
[components/Cargo.toml](components/Cargo.toml), and [Makefile](Makefile).

The vendored WASI interfaces use version 0.3.3. Terra keeps cooperative
threading disabled. Devices use scoped host interfaces such as
`terra:share/host` for file access. The `component_grants`
integration tests check that only the share linker exposes that interface and
that all linkers reject WASI filesystem imports. Update the tests, WIT
interfaces, and bindings together when changing runtime versions. See
[WASI interface provenance](components/wit/wasi/README.md).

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

### HTTP/3

The HTTP/3 tests use a static Rust quinn/h3 fixture with TLS certificate
verification over UDP. After `make dist`, run `make test-http3` on Linux with
KVM to verify HTTP/3 GET and POST requests and 1 MiB transfers on the host
and in a box. See the [probe source](crates/terra/tests/assets/http3_probe).

```sh
python3 scripts/bench/bench-http3.py --terra dist/terra --runs 5 --mib 64 --output build/http3-benchmark/report.json
```

The benchmark runs the host and guest clients against the same UDP server.
It measures loopback throughput for one HTTP/3 stream on a warmed QUIC
connection, including payload verification. Reports retain each sample,
command output, and hashes of the executable and source. The capture directory
also contains the server log. Keep the host idle and use `--probe` to reuse
a built static fixture.

## Release source archives

`make source-dist` packages the committed checkout, the pinned Bubblewrap
submodule, Linux, e2fsprogs, libcap, and the Alpine package recipes, patches,
and upstream sources used by the guest image. Source collection needs
network access and Podman. `abuild` checks downloads against the checksums in
each pinned APKBUILD.

Releases publish `terra-source.tar.gz` beside the binaries. The ARM64 guest
job also publishes `terra-alpine-aarch64-source.tar.gz` from its own package
inventory. Each Alpine source archive includes the installed-package database
and a manifest recording source origins and aports commits.

## Troubleshooting

- If the build cannot find the musl C compiler, check that the pinned Zig is
  on `PATH`. The wrappers in `scripts/toolchain/zig-musl-*` invoke it.
- If kernel compilation fails, check rootless Podman and rerun `make kernel`.
  For an archive import, check that the archive matches the architecture,
  configuration, and kernel inputs in your checkout.
- If image construction fails at `unshare`, check whether `unshare -U -r true`
  succeeds. The build needs a user namespace to give image files guest root
  ownership.
- If guest network traffic is denied, check `terra <box> logs` and the recipe's
  network mode and `allow` rules. Apply a `workload.network` change with
  `terra <box> reconfigure` and a `setup.network` change with `terra <box> setup`.
