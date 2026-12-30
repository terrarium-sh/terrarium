# macOS sandboxing

A trusted launcher applies a Seatbelt profile before it starts each worker.
The supervisor runs without a profile. See
[Host process sandboxing](sandboxing.md) for what each role can access.

## Process layout

```text
terra (CLI)                 your user, unconfined
└─ terra __supervisor       unconfined; prebinds the agent, control and
   │                        published listeners
   ├─ __sandbox_launcher    trusted; applies the VM profile, then execs:
   │  └→ __vm               Hypervisor.framework, granted files and
   │                        shares; no network, no child processes
   └─ __sandbox_launcher    trusted; applies the broker profile, then execs:
      └→ __network          network connections, resolver files; no
                            disks, shares or child processes

└→ is an exec: the launcher becomes the worker and keeps its PID and descriptors.

__vm ◄── socket pair ──► __network
__supervisor ── startup channel ──► __network
__supervisor ── agent and control listeners, run lock ──► __vm
terra (CLI) ── agent and control sockets ──► __vm
```

## Profiles

Terra builds in a default-deny profile for each worker. The profiles import
Apple's `system.sb` baseline and allow each worker to execute its own binary.
Neither worker can launch child processes.

| Worker | Profile-specific access |
| --- | --- |
| VM worker | Granted files and shares, including read access to `/etc/localtime` if present |
| Network broker | Resolver files, name resolution through mDNSResponder, socket creation, outbound IP connections including host loopback, UDP binds and UDP receives |

The VM worker has no host network access. The broker can accept TCP
connections on sockets passed by the supervisor. The profile denies TCP binds.

## Launcher

The supervisor writes an owner-only spec under `~/.terra` with the worker's role
and canonical grant paths. The launcher passes the executable path and grants
as parameters to `sandbox_init_with_parameters` to keep paths out of the
profile text. It then executes the worker in the same process.

Terra signs the release executable once with Hardened Runtime and
`packaging/macos.entitlements`. Both workers therefore carry the hypervisor
and unsigned-executable-memory entitlements.

## Activation check

Before initializing, each worker checks that opening the launch spec returns a
permission error. The VM worker also checks that connecting to or binding
IPv4 and IPv6 loopback TCP sockets returns a permission error. The worker
acknowledges successful checks to the supervisor, which aborts startup and
reaps the worker if activation fails.

## Files

Seatbelt matches resolved paths, so a grant for `/tmp` uses `/private/tmp`.
Terra rejects a read-only grant nested inside a writable grant. The VM worker
gets grants for its disks, `runtime-logs/`, read-only box metadata and any
approved shares. File grants do not authorize Unix sockets. The supervisor
binds the agent and control listeners and passes their descriptors to the VM
worker.

## Limits

- The profiles provide file and network rules without namespaces, seccomp
  filters or mount remapping.
- Seatbelt does not restrict Hypervisor.framework. A compromised broker could
  use its hypervisor entitlement to create a VM.
- Seatbelt's profile interface is private and deprecated, so a macOS update could
  change it.
- Seatbelt needs no GUI login session, so boxes can start over SSH.

## Validation

Run the native acceptance checks from an SSH session on Apple Silicon with
macOS 15 or later.

```sh
make TERRA_TARGET=aarch64-apple-darwin host-dist
codesign --force --sign - --options runtime --entitlements packaging/macos.entitlements dist/terra
TERRA_BIN=$PWD/dist/terra CARGO_TARGET_AARCH64_APPLE_DARWIN_RUNNER="sh $PWD/scripts/toolchain/run-macos-vm-test" \
  cargo test --target aarch64-apple-darwin -p terra-sandbox --lib macos -- --ignored --test-threads=1 --nocapture
```

Then run the packaged VM tests and exercise guest TCP, UDP, DNS, published
listeners, shares, stop, detached lifetime and abrupt supervisor or broker death.
