# Host sandbox policy

Terra builds a confinement policy into the executable for each sandboxed
role. The launch mechanism depends on the host OS. Terra aborts startup if
it cannot establish confinement. [Host process sandboxing](sandboxing.md)

## Linux seccomp filters

Linux builds use a role filter for the supervisor, VM worker and network
broker. The shipped musl targets also include a generated syscall
allowlist. Once both filters are installed, every syscall must pass both.

1. The **role filter** blocks kernel interfaces such as `ptrace` and
   unsupported syscall ABIs. It also checks arguments for socket families,
   `sendto`, the parent-death signal and terminal-injection ioctls.
   See [Linux sandboxing](sandboxing-linux.md#seccomp-filters).
2. The **allowlist** admits the syscalls and `ioctl` requests each role uses.
   An unlisted syscall or `ioctl` request kills the process.

Bubblewrap installs the role filter before executing a worker. The worker
adds its allowlist at startup. The supervisor installs both filters after
launching the workers. Every compiled allowlist includes `restart_syscall`,
which the kernel uses to resume an interrupted sleep.

The checked-in policies live at
`crates/terra-sandbox/src/linux/policy/<target>.json`. Builds with glibc
use the role filters alone because the policy scan requires a statically
linked musl executable.

## How allowlists are generated

`make policy` builds one statically linked binary per role using the same
entry function as the release executable. Each binary links the code
reachable from that entry point. The generator disassembles the binaries.
For each `syscall` instruction on x86-64 or `svc` instruction on AArch64, it
traces register values backward through branches, jump tables and callers
to determine the syscall number and, for `ioctl`, the request. This includes
calls through musl wrappers such as `syscall()` and `ioctl()`.

The generator reads machine code without running the binaries. It needs no
KVM, `ptrace` or user namespaces and can scan cross-compiled AArch64 binaries.

Generation fails when the scan cannot account for a syscall site. Common
causes include the following.

- A syscall number or `ioctl` request depends on memory or arithmetic the scan
  cannot resolve.
- A function containing a syscall or affecting its arguments has undecodable
  bytes, an unrecoverable jump table or a jump into its middle.
- A syscall wrapper's address escapes, for example when code stores it in
  memory, returns it or passes it to an unknown callee.
- Syscall instruction bytes occur in executable memory outside the scanned
  code, or a function uses a legacy syscall entry such as `int 0x80` or
  `sysenter`.
- A role binary omits a constructor or destructor registered by the release
  executable.

If generation fails, make the code analyzable and regenerate the policy.

## Keeping policies current

Regenerate and review both Linux policies after changes that can alter the
syscalls a role makes, including dependency and toolchain updates. These
commands use the staged guest assets and compiled components for the selected
target. Stage the guest assets and run `make host-build` for each target
before generating its policy.

```sh
make TERRA_TARGET=x86_64-unknown-linux-musl policy
make TERRA_TARGET=aarch64-unknown-linux-musl policy
git diff crates/terra-sandbox/src/linux/policy/
```

Both Linux build jobs in CI run `make policy-check` and fail if the generated
policy for their target differs from the checked-in copy. The x86-64 job also
boots VMs under the compiled-in allowlist to exercise startup and runtime
calls. The ARM64 job boots VMs only when native VM testing is requested or an
ARM64 KVM runner is configured. Include boot-test coverage for new host
operations that run under the allowlist.
