# Windows sandboxing

Each worker runs in a Less-Privileged AppContainer (LPAC) with a unique
profile and package security identifier (SID). A trusted wrapper creates
the worker suspended and attaches it to a single-process job at creation.
The wrapper resumes the worker, which checks its confinement before
initializing.

## Process layout

```text
terra.exe (CLI)
└─ terra.exe __supervisor   Holds the run lock and binds listeners
   ├─ __sandbox_launcher    Grants file access and serves symlink requests
   │  └─ __vm               VM worker in an AppContainer and job
   └─ __sandbox_launcher    Opens outbound sockets on request
      └─ __network          Network broker in an AppContainer and job
                            with a 512-MiB commit limit

__vm ◄── socket pair ──► __network
__supervisor ── startup channel ──► __network
__supervisor ── local listeners and run lock ──► __vm
__network ── socket requests ──► wrapper ── sockets ──► __network
__vm ── symlink requests ──► wrapper
terra.exe (CLI) ── local agent and control connections ──► __vm
```

## Capabilities

Both workers can read system files accessible to their AppContainer.

- The **VM worker** has `HypervisorPlatform` and `registryRead`. It can
  access the [files granted to the VM](#vm-grants) and has no direct access
  to the host network.
- The **network broker** has `internetClient` and `registryRead`. It can read
  its executable, resolve names and use [sockets](#broker-sockets) supplied
  by its wrapper and the supervisor.

## Job and process mitigations

The job object ends the worker when the last job handle closes. It prevents
child processes and restricts access to desktops, the clipboard, global
atoms and USER handles. It also caps the network broker's commit at 512 MiB.
Process creation policy separately prohibits child processes and blocks
Win32k calls.

Both workers use forced image relocation, bottom-up and high-entropy ASLR,
strict handle checks, heap corruption termination, module tampering
protection, restricted indirect branch prediction and speculative store
bypass protection. They prefer DLLs from System32 and block legacy extension
points, non-system fonts, and images from remote shares or with low integrity
labels. The network broker also blocks dynamic code. The VM worker permits
executable memory for Wasmtime's ahead-of-time compiled components.

Workers run detached from the console. The wrapper substitutes `NUL` for
console input and relays console output through pipes, replacing control
characters before they reach the terminal. This prevents a worker from
injecting keystrokes or passing terminal escape sequences through its console
output. Before initializing, each worker checks for an AppContainer token
with the exact capabilities for its role, verifies job membership and
checks that it cannot open the console. A failed check aborts startup.

## VM grants

Terra adds file access control entries for the VM worker's package SID to
each approved object's discretionary access control list (DACL). It removes
the entries and profile on orderly exit. Read-only grants explicitly deny
writes, deletion and permission changes. Writable directory grants omit
`FILE_DELETE_CHILD` so they leave read-only children protected.

The VM worker receives grants on its root disk, configured volumes,
`runtime-logs/`, approved shares and read-only box metadata. The volumes and
runtime logs are writable. The boot configuration determines whether the
root disk is writable. Terra grants access to individual box files and
directories and leaves the box directory itself ungranted.

When applying file grants, Terra opens [guest symlinks](#symlinks) without
following their targets and skips all other reparse points. Share roots must
be ordinary directories. Guest file operations resolve paths within an approved
share. To bound the traversal, a launch may grant at most 16,384 objects.

## WHP

The VM worker needs `HypervisorPlatform` to access Windows Hypervisor Platform
(WHP) and `registryRead` to initialize Winsock for inherited IPC. A WHP
failure aborts the launch.

## Broker sockets

AppContainer isolation blocks host loopback access on the network broker's own
sockets. It receives published sockets from the supervisor. The supervisor
sets `SO_EXCLUSIVEADDRUSE` on published TCP listeners to reserve their ports
from other local processes.

The network broker can use an inherited channel to request IPv4 and IPv6
sockets from its wrapper. The wrapper connects TCP sockets to peers the
broker has approved, including host loopback destinations allowed by the
box's network policy. It completes TCP connection attempts within 30 seconds
and at most 64 at a time. For UDP it binds sockets to ephemeral ports. The
wrapper duplicates the resulting sockets into the network broker.

The network broker accepts TCP only on listeners granted by the supervisor.
The VM worker makes network requests through bounded IPC and receives no
native network sockets.

## Lifetime

The wrapper monitors the supervisor. If the supervisor exits, the wrapper
closes its job handle and waits for the worker to terminate. Workers inherit
only the handles needed for their role, including standard I/O, IPC,
approved listeners, the run lock and the relevant wrapper channel.

Killing the wrapper closes the job and terminates the worker. The wrapper
may leave DACL entries and its AppContainer profile behind if killed. Terra
assigns a new profile name for each launch.

## Symlinks

Terra stores guest symlinks on shares in the Windows Subsystem for Linux
(WSL) format, with the `IO_REPARSE_TAG_LX_SYMLINK` tag. The VM worker relies on
the wrapper to read and set these reparse points. It opens the link itself and
sends the number of its handle, with the target if the link is new. The wrapper
works on a duplicate of that handle, which Windows gives no more access than the
worker's own has. So it reads only links the worker can open, and makes a link
only of a file the worker can write. New guest symlinks require relative targets.

Windows does not follow WSL links, so guest-created links cannot redirect
native Windows file opens. The guest can also read existing Windows
symlinks within a share.

## Limits

The AppContainer and job object impose process, file and network restrictions.
A compromised network broker can request wrapper connections outside the
guest's network policy, including connections to host loopback. It can also
receive on the UDP sockets supplied by the wrapper.

## Validation

The native sandbox probe launches both workers and reads back their process
mitigations. It checks VM file grants, WHP access, symlinks through the
wrapper, denial of VM TCP, UDP and Unix socket access on the host, and
broker access to sockets opened by its wrapper.

```powershell
$env:TERRA_BIN = (Resolve-Path dist\terra.exe).Path
cargo test -p terra-sandbox --lib windows::tests::native_roles_enforce_vm_grants_and_broker_job -- --ignored --exact
```

For end-to-end coverage, check that broker IPC works while VM worker TCP and
UDP attempts to host loopback, private and public destinations fail. Verify
that the VM worker cannot replace the PID files and that killing the
supervisor or a wrapper during startup or operation leaves no worker or
live socket.
