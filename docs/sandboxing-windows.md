# Windows sandboxing

Each worker gets a Less-Privileged AppContainer with a unique profile and
package SID. A trusted wrapper creates the worker suspended and assigns it to a
single-process job. After the wrapper resumes it, the worker verifies its
confinement before initializing. See
[Host process sandboxing](sandboxing.md) for what each role can access.

## Process layout

```text
terra.exe (CLI)             your user, unconfined
└─ terra.exe __supervisor   unconfined; binds published listeners
   ├─ __sandbox_launcher    trusted wrapper: DACL grants, console
   │  │                     relay, guest symlinks
   │  └─ __vm               AppContainer and job; HypervisorPlatform,
   │                        registryRead; granted box files, shares
   └─ __sandbox_launcher    trusted wrapper: opens TCP and UDP
      │                     sockets for the broker
      └─ __network          AppContainer and job, 512-MiB commit
                            limit; internetClient, registryRead

__vm ◄── socket pair ──► __network
__supervisor ── startup channel ──► __network
__network ── socket requests ──► wrapper ── sockets ──► __network
__vm ── symlink requests ──► wrapper
terra.exe (CLI) ── agent and control sockets ──► __vm
```

## Capabilities

| Worker | Capabilities | Files | Networking | Other limits |
| --- | --- | --- | --- | --- |
| VM | `HypervisorPlatform`, `registryRead` | Approved grants | None | Dynamic code allowed for Wasmtime's AOT components |
| Broker | `internetClient`, `registryRead` | Its executable and system files open to AppContainers | Sockets opened by its wrapper, published sockets from the supervisor, name resolution | 512 MiB commit limit, dynamic code disabled |

## Job and process mitigations

The job object terminates the worker when the last job handle closes, prevents
child processes and blocks access to the desktop, clipboard, global atoms and
USER handles. Process mitigations block Win32k calls, force ASLR with high entropy,
enforce permanent strict handle checks, terminate on heap corruption, protect
modules from tampering, restrict indirect branch prediction and disable
speculative store bypass. Workers load DLLs from System32 first and cannot load
legacy extension DLLs, non-system fonts or images from remote shares or with a
low integrity label.

Workers have no console. The wrapper supplies `NUL` as input and replaces
control characters in output, preventing a worker from queueing keystrokes for
the user's shell or sending terminal escape sequences. Before initializing,
each worker verifies its AppContainer token, the exact capabilities for its
role, membership in its job and the lack of a reachable console. A failed
check aborts startup.

## VM grants

Terra adds only the VM worker's package SID to approved file DACLs and removes
the grants and profile on orderly exit. Read-only grants explicitly deny
writing, deletion and permission changes. Writable directory grants omit
`FILE_DELETE_CHILD`.

The worker receives grants on the root disk and approved shares and can write
configured volumes and `runtime-logs/`. The configuration determines whether
the root disk is writable. Box metadata grants are read-only.
The box directory itself receives no grant. Traversal grants access to guest
symlinks without following their targets and skips all other reparse points. Share
roots cannot be reparse points. Guest filesystem operations resolve paths
within an approved share. To bound the traversal, a launch may grant at most
16,384 objects. See [Guest symlinks](#symlinks).

## WHP

The VM worker uses `HypervisorPlatform` to access Windows Hypervisor Platform
(WHP). The `registryRead` capability lets Winsock initialize for inherited IPC.
A WHP failure aborts the launch.

## Broker sockets

AppContainer isolation blocks host loopback on a worker's own sockets. The
broker uses TCP and UDP sockets bound by the supervisor for published ports.
Published TCP listeners use `SO_EXCLUSIVEADDRUSE` to reserve their ports from
other local processes.

An inherited channel lets the broker request outbound IPv4 or IPv6 sockets
from its wrapper, including connections to destinations covered by
`HOST_LOOPBACK` rules. The wrapper connects TCP sockets to peers the broker
has approved and binds UDP sockets to ephemeral ports. It completes TCP
connections within 30 seconds and at most 64 at a time, then duplicates the
sockets into the broker. The broker cannot open TCP listeners
on its own, and the VM worker uses bounded IPC for network operations without
receiving native network sockets.

## Lifetime

The wrapper stops the worker if the supervisor exits. Workers inherit only
standard I/O, IPC sockets, the broker's socket channel, the VM's symlink
channel, approved listeners and the run-lock handle as applicable. If the
wrapper is killed, the job still terminates the worker, leaving DACL and profile
cleanup incomplete. Terra assigns a new profile name for each launch.

## Symlinks

Terra stores guest symlinks in shared directories using WSL's
`IO_REPARSE_TAG_LX_SYMLINK` format. AppContainer cannot read or set reparse
points, so the VM worker sends link requests to its wrapper over an inherited
channel. Each request names a share validated by the supervisor and a path
beneath it. The wrapper reads links beneath any share and creates links only
beneath writable shares. It refuses absolute targets.

Windows does not follow WSL links. Tools outside WSL see files they cannot
open, so guest-created links cannot redirect host programs. The guest can also
read existing Windows symlinks in a share.

## Limits

AppContainer and the job object provide confinement without mount, PID or user
namespaces or seccomp. A compromised broker can request wrapper connections
outside the guest's network policy, including connections to host loopback.
It can also receive on the UDP sockets supplied by the wrapper.

## Validation

The native probe launches both workers under their policies and reads back their
process mitigations. It checks VM grants, WHP access, symlinks through the
wrapper and denial of VM networking.

```powershell
$env:TERRA_BIN = (Resolve-Path dist\terra.exe).Path
cargo test -p terra-sandbox --lib windows::tests::native_roles_enforce_vm_grants_and_broker_job -- --ignored
```

Native validation must also verify that broker IPC works while VM TCP and UDP
fail for loopback, private and public destinations. Check that the VM worker
cannot connect through host `AF_UNIX` paths in shares or replace the PID files.
Killing the supervisor or wrapper at any phase must leave no worker or live
socket.
