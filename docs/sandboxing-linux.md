# Linux sandboxing

The supervisor launches the VM worker and optional network broker through the
Bubblewrap executable embedded in `terra`. Bubblewrap sets up the workers'
namespaces and installs their initial seccomp filters. The supervisor
installs its own filters after launching the workers.

## Process layout

```text
terra (CLI)
└─ terra __supervisor       Holds the run lock and binds listeners
   ├─ bwrap ─► __vm         VM worker in a private network namespace
   └─ bwrap ─► __network    Network broker in the host network namespace

__vm ◄── socket pair (fd 7) ──► __network
__supervisor ── startup channel (fd 8) ──► __network
__supervisor ── run lock (fd 3) ──► __vm
__supervisor ── agent and control listeners (fd 10, 11) ──► __vm
terra (CLI) ── local agent and control connections ──► __vm
```

## Namespaces and capabilities

Both workers run in their own mount, user, PID, IPC and UTS namespaces.
Bubblewrap drops all Linux capabilities and disables the creation of further
user namespaces.

The VM worker runs in a private network namespace. Its filesystem includes
`/dev/kvm`, a private `/tmp`, read-only box metadata and the grants for its
disks, logs and shares. The network broker shares the host network
namespace. It can read resolver files and inspect host connection
information and Unix socket names through `/proc/net`. Its `/dev` is empty
and its filesystem has no `/tmp`.

The launcher clears inherited environment variables and sets only those
needed for diagnostics and worker metadata. Guest environment variables
arrive in the boot plan. The supervisor sends the network broker its policy
and listener grants over a startup channel inaccessible to the VM worker.

## Seccomp filters

Bubblewrap installs the role filter before executing the worker. The worker
checks that it runs under a seccomp filter and then adds its compiled-in
syscall allowlist on the shipped musl targets. The supervisor installs both
filters after starting the workers. [Host sandbox policy](sandbox-policy.md)

- Both workers stay in the host session. The role filters block the
  terminal-injection ioctls `TIOCSTI` and `TIOCLINUX`.
- The VM worker's role filter prevents it from binding or connecting to host
  sockets, including Unix sockets reachable through an approved share. It
  accepts CLI connections through the local listeners passed by the
  supervisor.
- The network broker can create IPv4 and IPv6 sockets and Unix stream socket
  pairs. Its role filter blocks `listen`, netlink sockets and standalone Unix
  sockets, including the abstract sockets used by X11. The supervisor gathers
  the host interface addresses for the network policy.

## Lifetime

`host.pid` records the VM worker's PID in the host namespace.
`supervisor.pid` records the supervisor's PID. Terra checks the process
start identity in each record before using its PID to guard against PID reuse.
The workers' filesystem grants prevent them from rewriting these files. The
supervisor cleans up the process tree after a stop or startup failure.

The VM worker holds a duplicate of the run-lock descriptor. If the supervisor
dies, the lock keeps another boot from opening the disks while the worker
holds the descriptor. The lock is cooperative, so a compromised VM worker
can release it.

## Validation

The embedded launcher requires a statically linked worker executable. Run
the sandbox enforcement probes with KVM and Linux user namespaces on each
release architecture. Build Bubblewrap first and have Zig available to
compile the static probe programs.

```sh
make "build/bwrap-$(uname -m)"
cargo test -p terra-sandbox --lib linux::bwrap -- --ignored --test-threads=1
```
