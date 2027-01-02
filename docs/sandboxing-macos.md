# macOS sandboxing

The supervisor starts each worker through a trusted launcher. The launcher
applies a Seatbelt profile and then replaces itself with the worker
executable. The supervisor runs without a Seatbelt profile.

## Process layout

```text
terra (CLI)
└─ terra __supervisor       Holds the run lock and binds listeners
   ├─ __sandbox_launcher ─► __vm         VM worker with the VM profile
   └─ __sandbox_launcher ─► __network    Network broker with the broker profile

The launcher becomes the worker and keeps its PID and inherited descriptors.

__vm ◄── socket pair ──► __network
__supervisor ── startup channel ──► __network
__supervisor ── local listeners and run lock ──► __vm
terra (CLI) ── local agent and control connections ──► __vm
```

## Profiles

Each built-in profile denies operations by default and imports Apple's
`system.sb` baseline. Terra permits each worker to execute its own binary and
denies child process creation.

| Worker | Profile-specific access |
| --- | --- |
| VM worker | Approved disks, logs, metadata and shares, with read access to `/etc/localtime` if present |
| Network broker | Resolver files, name resolution through mDNSResponder, socket creation, outbound IP connections including host loopback, and UDP binds and receives |

The VM worker has no host network access. The network broker can accept TCP
connections on published listeners passed by the supervisor. Seatbelt denies
the broker's own TCP binds.

## Launcher

The supervisor writes an owner-only launch spec under `~/.terra` with the
worker's role and canonical grant paths. The launcher passes the executable
and grant paths to `sandbox_init_with_parameters` as data so the paths cannot
change the profile's rules. After applying the profile, the launcher executes
the worker in the same process.

Terra signs the release executable with Hardened Runtime and the
entitlements in `packaging/macos.entitlements`. Both workers therefore carry
the hypervisor and unsigned executable memory entitlements.

## Activation check

Before initializing, each worker tries to open its launch spec, which sits
outside its file grants. The VM worker also tries to connect to and bind
IPv4 and IPv6 loopback TCP sockets. Each operation must fail with a permission
error. The worker acknowledges successful checks to the supervisor. If the
check fails or the acknowledgment times out, the supervisor aborts startup
and reaps the worker.

## Files

Seatbelt matches resolved paths, so a grant for `/tmp` uses `/private/tmp`.
Terra rejects a grant that would expose the launch spec or put a read-only
path inside a writable grant. The VM worker can write to `runtime-logs/` and
the disks and shares granted as writable. Its box metadata grants are
read-only.

File grants leave Unix sockets subject to the profile's network rules. The
supervisor binds the local agent and control listeners and passes their
descriptors to the VM worker.

## Limits

Seatbelt enforces file and network rules without namespaces, syscall
filters or mount remapping. It leaves access to Hypervisor.framework
available, so a compromised network broker can use its entitlement to
create a VM. macOS can change or remove the private, deprecated Seatbelt
profile interface in an OS update.

The launcher works over SSH without a GUI login session.

## Validation

Run the native sandbox probes from an SSH session on Apple silicon with macOS
15 or later. They check profile activation, access to granted files, denial
of disallowed operations and the network authority of each worker.

```sh
make TERRA_TARGET=aarch64-apple-darwin host-dist
codesign --force --sign - --options runtime --entitlements packaging/macos.entitlements dist/terra
TERRA_BIN=$PWD/dist/terra CARGO_TARGET_AARCH64_APPLE_DARWIN_RUNNER="sh $PWD/scripts/toolchain/run-macos-vm-test" \
  cargo test --target aarch64-apple-darwin -p terra-sandbox --lib macos -- --ignored --test-threads=1 --nocapture
```

For end-to-end coverage, run the packaged VM tests and exercise guest TCP, UDP,
DNS, published listeners, shares, stop, detached lifetime and abrupt supervisor
or network broker exit.
