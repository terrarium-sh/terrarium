# Host sandbox policy

Terra applies a built-in sandbox to the VM worker and network broker. The
launcher uses Bubblewrap on Linux, Seatbelt on macOS and AppContainer on
Windows. Policies are fixed at build time. The box stops if the sandbox fails
to start. See [Host process sandboxing](sandboxing.md) for each role and
platform.

## Linux seccomp filters

In Linux musl release builds, each syscall must pass two stacked seccomp
filters after startup.

1. A **role filter** restricts kernel interfaces and syscall ABIs. It also checks
   arguments for socket families, `sendto`, the parent-death signal and
   terminal-injection ioctls. [Linux sandboxing](sandboxing-linux.md)
2. An **allowlist** admits the syscalls and `ioctl` requests the role can make.
   A call outside the allowlist kills the process.

Both filters are compiled into the executable. Bubblewrap applies the role
filter before it executes the worker. The worker applies its allowlist at
startup. The supervisor applies both filters after it starts the workers.
Every allowlist includes `restart_syscall`, which the kernel uses to resume an
interrupted sleep.

The generated allowlists for each static musl target are checked in at
`crates/terra-sandbox/src/linux/policy/<target>.json`. Development builds with
glibc use the role filters alone because their libc is outside the static scan.

## How allowlists are generated

`make policy` builds a binary for each role and scans its machine code. Each
binary uses the same entry function as the release executable and links only
that role's code. For each `syscall` instruction on x86-64 or `svc` instruction
on AArch64, the generator traces registers backward through the function, jump
tables and callers of wrappers such as musl's `syscall()` and `ioctl()`. This
determines the syscall number and, for `ioctl`, the request.

The scan covers all reachable paths without running the binaries. Generation
needs no KVM, `ptrace` or user namespaces and can scan cross-compiled AArch64
binaries.

The generator rejects the binary in these cases.

- A syscall number or request comes from memory or arithmetic the scan cannot trace.
- A function contains undecodable bytes or a jump table the scan cannot recover,
  or another function jumps into its middle.
- Code stores a wrapper's address, returns it or passes it to an unknown callee.
- Syscall instruction bytes appear outside the scanned code, or code uses a
  legacy syscall entry (`int 0x80` or `sysenter`).
- The binary registers constructors that would run outside the scanned code.

If the scan fails, adjust the code so the generator can analyze it, then
regenerate the policy.

## Keeping policies current

Regenerate the policies for both Linux architectures after changes that can
alter which syscalls a role makes, including dependency and toolchain upgrades.

```sh
make TERRA_TARGET=x86_64-unknown-linux-musl policy
make TERRA_TARGET=aarch64-unknown-linux-musl policy
git diff crates/terra-sandbox/src/linux/policy/
```

Every Linux build job runs `make policy-check` and fails if the generated
policies differ from the checked-in copies. The KVM runners boot VMs under the
compiled-in allowlists to verify that startup and runtime calls pass the filters.
