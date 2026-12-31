# Running Terra under systemd

Use the [template unit](terra@.service) to run a box as a systemd service.
For macOS and Windows builds, see [Native host builds](#native-host-builds).

Set up the box [once by hand](#one-time-host-setup). Starting `terra@example`
then runs `terra example --foreground` as the `terra` user in
`/var/lib/terra/.terra`. The instance name selects the box, whose standalone
recipe is `example.yaml` in that directory.

The service boots the recipe you last applied. It ignores later edits to
`example.yaml` until you [apply them](#applying-recipe-edits).

All instances share this project directory, and each instance name is its own
box. Terra stores box state under `~/.terra/box/<project-slug>/<name>`. The
foreground command waits for the VM to exit so systemd can track the service.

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

Run these commands as root from the repository after `make dist`.

```sh
install -Dm0755 dist/terra /usr/local/bin/terra
install -Dm0644 packaging/terra@.service /etc/systemd/system/terra@.service
install -d /usr/local/share/man/man1
install -m0644 dist/man/*.1 /usr/local/share/man/man1/

useradd --system --user-group --home-dir /var/lib/terra --shell /usr/sbin/nologin --groups kvm terra
install -d -o terra -g terra -m0700 /var/lib/terra /var/lib/terra/.terra
install -o terra -g terra -m0600 example.yaml /var/lib/terra/.terra/

sudo -Hu terra /usr/local/bin/terra --project /var/lib/terra/.terra example setup --trust-recipe

systemctl daemon-reload
systemctl enable --now terra@example
journalctl -u terra@example -f
```

Use mounts to share host directories, volumes for private guest storage and
`terra <box> put` to copy individual files. Linux binaries include the
[seccomp allowlists](../docs/sandbox-policy.md).

## Applying recipe edits

Stop the service, review and apply the edit as the service user, then start the
service again.

```sh
systemctl stop terra@example
sudo -Hu terra /usr/local/bin/terra --project /var/lib/terra/.terra example reconfigure
systemctl start terra@example
```

`reconfigure` keeps the root filesystem and volumes. It refuses an edit that
[needs setup](../docs/recipe.md#applying-changes) and names the field. Run
`example setup` instead, which replaces the root filesystem and empties
`lifetime: setup` volumes.

## Graceful stop

`systemctl stop terra@example` sends `SIGTERM` to the foreground CLI.
The CLI requests a guest shutdown. The guest agent sends the workload
`SIGTERM`, then `SIGKILL` if it is still running after 30 seconds. The agent
runs `workload.pre_stop` and stops the daemons before the VM exits.

The unit sets `KillMode=mixed` and `TimeoutStopSec=65`. If shutdown takes
longer than 65 seconds, systemd sends `SIGKILL` to every remaining process
in the service, including the supervisor and VM worker.

## Logs and console

The systemd journal receives the workload's terminal output. Use the service
account and the service's project directory to read host logs, including
network denials, read guest diagnostics, or attach to the console. Press
`Ctrl-\` to detach.

```sh
sudo -Hu terra /usr/local/bin/terra --project /var/lib/terra/.terra example logs
sudo -Hu terra /usr/local/bin/terra --project /var/lib/terra/.terra example logs --diagnostics
sudo -Hu terra /usr/local/bin/terra --project /var/lib/terra/.terra example
```

## Native host builds

Build the guest assets on Linux using the host's architecture. Build the host
executable from the same revision. Terra checks the kernel and boot image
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

Windows x64 requires Windows 10 version 1809 or newer with Windows Hypervisor
Platform enabled. Windows ARM64 requires Windows 11 24H2 build 26100.3915 or
newer with the same feature. Terra checks hypervisor capabilities, including
ARM64 support on ARM hosts, before creating a partition.

### macOS

macOS requires Apple Silicon and macOS 15 or newer. The release executable must
be signed with Hardened Runtime (`--options runtime`) and
`packaging/macos.entitlements`, which grants `com.apple.security.hypervisor` and
`com.apple.security.cs.allow-unsigned-executable-memory` (Wasmtime's AOT
code). CI uses an ad-hoc signature to check the entitlements. A distributed
macOS executable needs the project's release signing identity.

### Release checks

Hosted CI checks compilation and unit tests. Linux amd64 releases require VM
acceptance. On Windows and macOS, CI runs VM acceptance only on configured
native runners. Run the [acceptance suite](../README.dev.md#acceptance-gates)
on each platform you ship. See [native test setup](../README.dev.md#verification).

`make dist` places `LICENSE` and `NOTICE` beside the executable and puts the
GPL-2.0, MIT, and other third-party license texts in `dist/LICENSES/`.
Windows builds use `windows-sys` under Apache-2.0. See the root
[LICENSE](../LICENSE) and [NOTICE](../NOTICE) for the license and Microsoft
attribution.
