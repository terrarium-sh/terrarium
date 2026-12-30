# Host process sandboxing

Each box has a trusted supervisor and one or two worker processes. Terra uses
the host OS to confine each worker and stops the box if confinement fails.

- Linux uses Bubblewrap namespaces and seccomp filters. [Linux sandboxing](sandboxing-linux.md)
- macOS uses Seatbelt profiles. [macOS sandboxing](sandboxing-macos.md)
- Windows uses Less-Privileged AppContainers and job objects. [Windows sandboxing](sandboxing-windows.md)

## Confinement by platform

The table describes confinement in release builds, including what a
compromised worker can do.

| | Linux | macOS | Windows |
| --- | --- | --- | --- |
| **Mechanism** | Namespaces + seccomp | Seatbelt profile | Less-Privileged AppContainer + job |
| **Syscall filter** | Role filter plus a generated allowlist in release builds | None | Win32k calls blocked |
| **Supervisor** | Seccomp-filtered | Unconfined | Unconfined |
| ***VM worker can…*** | | | |
| Reach the host network | No, private network namespace | No | No |
| Read files beyond its grants | No | Apple's `system.sb` baseline | System files open to all AppContainers |
| Start another program | No, `execve` is blocked | No | No, single-process job |
| ***Broker can…*** | | | |
| Connect out | Any address, including host loopback | Any address, including host loopback | Any address, including host loopback, through its wrapper |
| Open a TCP listener | No | No | No |
| Read files | Resolver files and `/proc`, including host network data in `/proc/net` | Resolver files and Apple's `system.sb` baseline | Its own executable and system files open to AppContainers |
| Create a VM | No, no `/dev` | **Yes**, has the hypervisor entitlement | No, lacks the hypervisor capability |
| Memory cap | None | None | 512 MiB commit |

On macOS and Windows, the supervisor runs unconfined. Windows also applies
job limits and process mitigations to both workers. macOS uses Apple's
private, deprecated Seatbelt interface. A host firewall can limit the
outbound access a compromised broker retains on every platform. Native
validation on macOS and Windows is pending. [Open work](todo.md)

## Processes

Every platform uses these three roles. Terra starts a network broker only when
networking is enabled for the current phase.

```text
terra (CLI)            your user; exits once a detached box is ready
└─ supervisor          box lifetime, run lock, published listeners
   ├─ VM worker        sandboxed; guest RAM, disks, shares, devices
   └─ network broker   sandboxed; host sockets, resolution, egress

VM worker ◄── IPC ──► network broker   bounded requests, no sockets
terra (CLI) ── agent and control sockets ──► VM worker
```

| Role | Holds | Never receives |
| --- | --- | --- |
| Supervisor | Box lock, configuration, worker lifetime, trusted PID files, published listener binding | Guest RAM or network packet payloads |
| VM worker | Guest RAM, disks, shares, the hypervisor, Wasm components, broker IPC | Host network sockets |
| Network broker | External TCP and UDP sockets, name resolution, published listeners from the supervisor, network policy | VM runtime handles, guest RAM or permission to create TCP listeners |

## Network broker

The VM receives bounded data and opaque resource handles from the broker.
Socket descriptors stay with the broker, which authorizes every operation even
if the VM worker is compromised. A setup boot with
`setup.network.enabled: false` or a workload boot with
`workload.network.enabled: false` runs without a broker.
[Network policy limits](security.md#network)

The supervisor binds TCP and UDP sockets for published ports on host loopback
before it starts the broker and, on Linux, before it applies its own filters.
The broker receives the sockets on its startup channel through Unix descriptor
passing or Windows socket duplication. It checks each socket against its grant
before using it for published TCP connections or UDP traffic.

## Policies

Each role's confinement policy is fixed at build time. Linux release policies
include syscall allowlists generated from the code.
[Host sandbox policy](sandbox-policy.md)

No platform sandbox supplies hard CPU, memory, disk or bandwidth quotas, except
the Windows broker's commit limit.
