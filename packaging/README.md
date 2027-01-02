# Running Terra under systemd

The [systemd template unit](terra@.service) runs one box per service
instance on Linux. For supported hosts and cross-platform packaging, see
[platform requirements](#platform-requirements) and [native host builds](#native-host-builds).

Set up the box [once by hand](#one-time-host-setup). The instance name
selects the box. For example, `terra@example` runs `terra example --foreground`
as the `terra` user. The CLI stays in the foreground until the VM exits so
systemd can track the service.

All instances use `/var/lib/terra/.terra` as their project directory.
The `example` box uses `example.yaml` in that directory. Restarting the
service boots the box with its applied recipe. Edits take effect only
after you [apply them](#applying-recipe-edits).

## Service requirements

Run the service as the unprivileged `terra` user. Terra confines the VM
worker and network broker with Bubblewrap and seccomp. A host firewall can
further restrict the broker's [network access](../docs/security.md#network).

| Requirement | Purpose | Unit setting |
|---|---|---|
| Read and write access to `/dev/kvm` | Run the VM | `SupplementaryGroups=kvm` |
| Unprivileged user namespaces and `mount` | Build Bubblewrap sandboxes | Leave `RestrictNamespaces` and `SystemCallFilter` unset |
| `AF_NETLINK` | Read host interface addresses | Leave `RestrictAddressFamilies` unset |
| Host network | Open sockets through the broker | Leave `PrivateNetwork` unset |
| Writable `$HOME/.terra` | Store box state | `StateDirectory=terra terra/.terra` and `Environment=HOME=%S/terra` |

## One-time host setup

Write a [recipe](../docs/recipe.md) named `example.yaml` and set `workload.run`
to the service command. If you omit it, the service starts an interactive
shell with no terminal input from systemd. Keep the recipe in the service
account's private `~/.terra` directory, which boxes cannot mount. Give mounts in
the recipe absolute or `~/` host paths. A relative path would resolve inside
`~/.terra`, which Terra refuses to share.

After [building Terra](../README.dev.md#build) with `make dist`, run these
commands as root from the repository root. Start by installing the binary,
unit and man pages.

```sh
install -Dm0755 dist/terra /usr/local/bin/terra
install -Dm0644 packaging/terra@.service /etc/systemd/system/terra@.service
install -d /usr/local/share/man/man1
install -m0644 dist/man/*.1 /usr/local/share/man/man1/
```

Create the service account and install the recipe. Check that the account
has access to any host directories the recipe shares.

```sh
useradd --system --user-group --home-dir /var/lib/terra --shell /usr/sbin/nologin --groups kvm terra
install -d -o terra -g terra -m0700 /var/lib/terra /var/lib/terra/.terra
install -o terra -g terra -m0600 example.yaml /var/lib/terra/.terra/
```

Run setup as the service user. Review the recipe and host paths at the
prompt. Once setup succeeds, enable the service at boot and start it now.

```sh
sudo -Hu terra /usr/local/bin/terra --project /var/lib/terra/.terra example setup
systemctl daemon-reload
systemctl enable --now terra@example
journalctl -u terra@example -f
```

Use mounts to share host directories, volumes for private guest storage and
`terra <box> put` to copy individual files. Linux binaries include the
[seccomp allowlists](../docs/sandbox-policy.md).

## Applying recipe edits

Edit `/var/lib/terra/.terra/example.yaml`. Review the changes as the service
user while the box runs.

```sh
sudo -Hu terra /usr/local/bin/terra --project /var/lib/terra/.terra example show --diff
```

If Terra recommends `reconfigure`, stop the service and apply the changes
in place. This preserves the root filesystem and volumes.

```sh
systemctl stop terra@example
sudo -Hu terra /usr/local/bin/terra --project /var/lib/terra/.terra example reconfigure
systemctl start terra@example
```

For an edit that [requires setup](../docs/recipe.md#applying-changes),
replace `reconfigure` in the sequence above with `setup`. **This replaces the
root filesystem and empties `lifetime: setup` volumes.** Check that the
command succeeded before restarting the service.

## Graceful stop

`systemctl stop terra@example` sends `SIGTERM` to the foreground CLI.
The CLI requests a guest shutdown. The guest agent sends the workload
`SIGTERM`, then `SIGKILL` if it is still running after 30 seconds. The agent
runs `workload.pre_stop` and stops the daemons before the VM exits.

The unit sets `KillMode=mixed` and `TimeoutStopSec=65`. If shutdown takes
longer than 65 seconds, systemd sends `SIGKILL` to every remaining process
in the service, including the supervisor and VM worker.

## Logs and console

Use `journalctl -u terra@example -f` to follow the workload's terminal
output. From the service account, you can also read the host log (including
network denials), read guest diagnostics or attach to the shared session.
Press `Ctrl-\` to detach.

```sh
sudo -Hu terra /usr/local/bin/terra --project /var/lib/terra/.terra example logs
sudo -Hu terra /usr/local/bin/terra --project /var/lib/terra/.terra example logs --diagnostics
sudo -Hu terra /usr/local/bin/terra --project /var/lib/terra/.terra example
```

## Platform requirements

| Host | CPU | Requirements for running a box |
| --- | --- | --- |
| Linux | x86-64 or ARM64 | Linux 5.8 or later, read and write access to `/dev/kvm` and unprivileged user namespaces for [Bubblewrap](../docs/sandboxing-linux.md) |
| macOS | Apple silicon | macOS 15 or later and a signed Terra executable with the hypervisor entitlement |
| Windows | x86-64 | Windows 10 version 1809 or later with Windows Hypervisor Platform enabled |
| Windows | ARM64 | Windows 11 24H2 build 26100.3915 or later with Windows Hypervisor Platform enabled |

## Native host builds

For macOS and Windows, build the guest assets on Linux for the target
host's CPU architecture. Build the native executable from the same
revision. Terra checks the kernel and boot image
[ABI markers](../README.dev.md#network-transport) before creating a VM. See
[Guest kernel and images](../README.dev.md#guest-kernel-and-images) for manual
packaging instructions.

Compile the Wasmtime components ahead of time (AOT) for each host target.
The [vsock transport](../README.dev.md#network-transport) runs inside Terra
and requires no host `AF_VSOCK`, vhost or TAP service.

| Host target | Guest assets | Host build |
| --- | --- | --- |
| `aarch64-apple-darwin` | `make ARCH=aarch64 guest-assets` | `make TERRA_TARGET=aarch64-apple-darwin host-dist` |
| `x86_64-pc-windows-msvc` | `make ARCH=x86_64 guest-assets` | `pwsh ./scripts/toolchain/build-host.ps1 -Target x86_64-pc-windows-msvc` |
| `aarch64-pc-windows-msvc` | `make ARCH=aarch64 guest-assets` | `pwsh ./scripts/toolchain/build-host.ps1 -Target aarch64-pc-windows-msvc` |

Copy `vmlinux.tlz4`, `rootfs.img.gz`, `volume.img.gz`, `boot.img.tlz4` and
`socket-probe` from the Linux build into `build/` on the target host before
running the host build command.

### Windows

Use PowerShell 7, Rustup, and the MSVC build tools on a machine matching the
target architecture. Enable Developer Mode and clone with
`git -c core.symlinks=true clone https://github.com/terrarium-sh/terrarium.git`
so the shared WIT links are checked out correctly.

The PowerShell script installs the pinned component toolchain and `wasm-tools`,
builds the Wasm components, compiles them for Windows and builds Terra. Pass
`-ComponentsDirectory <directory>` to reuse matching prebuilt Wasm components.

Terra checks Windows Hypervisor Platform capabilities, including ARM64
support on ARM hosts, before creating a partition.

### macOS

Sign the release executable with the hardened runtime (`--options runtime`)
and [macOS entitlements](macos.entitlements). Terra uses
`com.apple.security.hypervisor` to run the VM and
`com.apple.security.cs.allow-unsigned-executable-memory` to execute
Wasmtime's ahead-of-time compiled code. CI uses an ad hoc signature to check
the entitlements. Use the project's release signing identity for distribution.

### Release checks

Hosted CI checks compilation and unit tests. Linux x86-64 releases require VM
acceptance. On Windows and macOS, CI runs VM acceptance only on configured
native runners. Run the [acceptance suite](../README.dev.md#acceptance-gates)
on each platform you ship. See [native test setup](../README.dev.md#verification).

`make dist` places `LICENSE` and `NOTICE` beside the executable and puts the
GPL-2.0, MIT, and other third-party license texts in `dist/LICENSES/`.
Windows builds use `windows-sys` under Apache-2.0. See the root
[LICENSE](../LICENSE) and [NOTICE](../NOTICE) for the license and Microsoft
attribution.
