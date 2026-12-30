# Linux sandboxing

The supervisor uses Bubblewrap, embedded in `terra`, to start the VM worker
and, when networking is enabled, the network broker. The workers and the
supervisor run under seccomp filters. See
[Host process sandboxing](sandboxing.md) for what each role can access.

## Process layout

```text
terra (CLI)                 your user, unconfined
└─ terra __supervisor       role filter + allowlist once the workers
   │                        start; holds the run lock and listeners
   ├─ bwrap ─► __vm         own user, PID, mount, IPC, UTS and
   │                        network namespaces; role filter and its
   │                        allowlist; /dev/kvm, read-only box
   │                        metadata, granted disks, logs and shares
   └─ bwrap ─► __network    own user, PID, mount, IPC and UTS
                            namespaces; host network; role filter
                            and its allowlist; empty /dev, no /tmp

__vm ◄── socket pair (fd 7) ──► __network
__supervisor ── startup channel (fd 8) ──► __network
__supervisor ── run lock (fd 3) ──► __vm
__supervisor ── agent and control listeners (fd 10, 11) ──► __vm
terra (CLI) ── agent and control sockets ──► __vm
```

## Namespaces and capabilities

- Each worker gets its own mount, user, PID, IPC and UTS namespaces and drops
  all capabilities. The VM worker's private network namespace isolates its
  sockets from the host network. The broker shares the host network namespace.
- The broker has an empty `/dev` and no `/tmp`. It can read host connection
  information and Unix socket names in `/proc/net`.
- The launcher clears the inherited environment and forwards only diagnostic
  and worker metadata. The boot plan carries guest environment grants. The
  supervisor sends broker policy and listener grants over a separate startup
  channel that the VM worker cannot modify.

## Seccomp filters

- Bubblewrap sets up namespaces and installs the role filter before executing
  the worker. The worker installs its compiled-in syscall allowlist at startup
  in musl release builds. The supervisor installs its own filters after
  launching the workers. [Host sandbox policy](sandbox-policy.md)
- Workers stay in the host session, so the role filters and allowlists deny the
  `TIOCSTI` and `TIOCLINUX` terminal-injection ioctls.
- The broker's filters prevent it from opening abstract Unix sockets, such as
  an X11 display, or using host netlink. They allow only IPv4 and IPv6 sockets
  and Unix stream socket pairs, and block `listen`. The supervisor reads host
  interface addresses for the broker.

## Lifetime

- `host.pid` records the VM worker's PID in the host namespace.
  `supervisor.pid` records the PID of the process that manages the box's
  lifetime. The workers' filesystem grants prevent them from rewriting these
  files. Stop and failed startup clean up the process tree.
- The VM worker holds a duplicate run-lock descriptor. If the supervisor
  dies, the lock keeps another boot from opening the disks while the worker
  still holds the descriptor. The lock is cooperative, so a compromised VM
  worker can release it.
- If the broker exits after startup, the VM and agent keep running without
  external networking for the rest of the boot.

## Validation

The built-in launcher targets the statically linked musl release executable.
Native KVM and negative enforcement tests are required per architecture.
