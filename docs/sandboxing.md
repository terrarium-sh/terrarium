# Host process sandboxing

A trusted supervisor manages each box. The host OS confines the VM worker
and, when networking is enabled, the network broker. The supervisor aborts
startup if confinement fails.

## Confinement by platform

The VM worker has no direct access to the host network. The network broker
owns the host sockets and enforces the recipe's network policy. It can
accept TCP connections on listeners supplied by the supervisor. Its sandbox
prevents it from creating new TCP listeners.

The following restrictions apply to release builds.

| Platform | Worker confinement | Supervisor |
| --- | --- | --- |
| [Linux](sandboxing-linux.md) | Bubblewrap namespaces, a seccomp filter for each role and a generated syscall allowlist | Installs seccomp filters after starting the workers |
| [macOS](sandboxing-macos.md) | Seatbelt profiles without a syscall filter | Unsandboxed |
| [Windows](sandboxing-windows.md) | Less-Privileged AppContainers, job objects and process mitigations that block Win32k calls | Unsandboxed |

### If a worker is compromised

The **VM worker** can access the files granted to the box. A compromised
**network broker** can connect to any reachable IP address, including host
loopback. On Windows it can request sockets from its trusted wrapper. A host
firewall can further restrict those connections.

On every platform, neither worker can start another program. The OS determines
what else each process can do.

- **Linux.** The VM worker sees only the files granted to it, plus its own
  `/proc`, a minimal `/dev` and a private `/tmp`. The broker can read its
  executable, resolver files and `/proc`, including host network data in
  `/proc/net`. Seccomp and the absence of `/dev/kvm` prevent it from creating a
  VM.
- **macOS.** Both profiles include Apple's `system.sb` baseline. Each worker
  can execute its own binary but cannot spawn children. The broker can read
  resolver files and retains the hypervisor entitlement to create a VM.
- **Windows.** Each worker can read system files accessible to its AppContainer.
  A single-process job and a child-process policy apply to both. The broker can
  read its executable and lacks the hypervisor capability required to create a
  VM.

The process sandboxes impose no hard CPU, disk or bandwidth quotas. Their
only memory cap is a 512 MiB commit limit on the Windows network broker.
See [remaining containment work](todo.md#containment-and-sustained-operation).

CI, including release builds, skips the native macOS and Windows sandbox
probes by default. They run when native VM testing is requested or a runner
with hypervisor access is configured.

## Processes

```text
terra (CLI)
└─ supervisor          Box lifetime, run lock, published listeners
   ├─ VM worker        Guest RAM, disks, shares, devices
   └─ network broker   Host sockets, name resolution, egress policy

VM worker ◄── broker IPC ──► network broker
terra (CLI) ── local agent and control connections ──► VM worker
```

The supervisor creates the box's PID files and binds its published ports
before launching the network broker. It also binds the local agent listener
and, for workload boots, the local control listener. It passes those local
listeners and a copy of the run lock to the VM worker. The CLI can exit once
a detached box is ready.

The VM worker holds the hypervisor handles, guest RAM and Wasm device
components. Its filesystem grants cover the box's disks, runtime logs,
read-only metadata and approved shares. The network broker receives its
startup policy and socket grants from the supervisor over a separate channel.
Guest RAM, VM handles and packet payloads stay out of the supervisor.

## Network broker

The VM worker and broker exchange requests, data and opaque resource handles
over a bounded interprocess communication (IPC) channel. The broker checks
requests against the [network policy](security.md#network) even if the VM
worker is compromised. Setting `enabled: false` in `setup.network` or
`workload.network` skips the broker for that phase.

The supervisor binds published TCP and UDP sockets on host loopback. On
Linux, binding happens before the supervisor installs its own seccomp
filters. The supervisor transfers the sockets over the broker's startup
channel through Unix descriptor passing or Windows socket duplication. The
broker checks each socket's bound address and type against its grant before
using it. If the broker exits after the box is ready, the VM and agent keep
running without external networking for the rest of the boot.

## Policies

Each role's confinement policy is fixed at build time. For Linux releases,
Terra [generates syscall allowlists](sandbox-policy.md) from the code.
