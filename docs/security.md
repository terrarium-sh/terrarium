# Security model

Terra isolates each box in a hardware-backed virtual machine. The recipe
defines which host directories and network destinations the guest can access.

The boundary is designed to hold even if an attacker controls the guest
kernel. Anything you share remains available to that attacker. For example,
guest root can overwrite files in a writable share. See the
[limits of the VM boundary](#scope-of-the-vm-boundary) and
[remaining hardening work](todo.md).

## What is trusted

Terra treats the guest kernel, all guest processes including guest root,
guest device requests and network peers as untrusted. It also assumes that
a WebAssembly (Wasm) component can issue malicious requests or return
invalid results.

Terra trusts the user who runs it, the recipe they approve and the host
filesystems that hold box state. Isolation relies on the host OS, the
hypervisor, Terra's native host code, Wasmtime and its WASI implementation.

The build compiles Wasm components to native code and embeds them in
`terra`. Loading that code safely requires a trusted build and the exact
Wasmtime runtime it was compiled for.

## Recipe grants

Review the host access and network rules before you apply a recipe with
`terra <box> setup` or `terra <box> reconfigure`.

| Setting or command | What it grants |
| --- | --- |
| `setup.mounts`, `workload.mounts` | Host directory access during setup and workload boots, respectively. `:ro` grants read-only access. `:rw` also lets the guest create, change, and delete files. |
| `setup.network`, `workload.network` | Separate network policies for setup and workload boots. Each policy accepts `allow`, `hosts`, `mode`, `ports` and `enabled`. |
| `allow` | Outbound access to a destination, optionally restricted to one port. Use `HOST_LOOPBACK` to grant access to host loopback, directly or through a `hosts` record with a matching rule. |
| `hosts` | Local DNS records. An `allow` rule matching a record's name grants access to its address. |
| `mode: unrestricted-public` | Outbound access to public addresses, including public addresses on your LAN. The host's own interface addresses and private, link-local, and cloud-metadata addresses still need explicit grants. |
| `ports` | Publishes a guest TCP or UDP port on host loopback. |
| `enabled: false` | Disables external networking for the phase and skips the broker process. Terra's control connection still works. |
| `env`, `env_file` | Environment variables for setup and the workload. The guest can copy or keep any secret it receives. |
| `setup.run`, `workload.on_start`, `workload.pre_stop` | Commands that run as guest root. |
| `workload.sudo`, `terra <box> exec --root` | `workload.sudo` allows the workload user to run listed commands with any arguments as guest root. `exec --root` runs the requested command as guest root. |
| `terra <box> put`, `terra <box> get` | Copies one file between a host path you choose and the guest. The guest side runs as the workload user by default or as guest root with `--root`. |

Terra enforces read-only mounts on the host and rejects overlapping host
mount directories within a phase. A writable parent mount would let the
guest replace an inner mount's source before the next boot. See
[mounts](recipe.md#mounts).

### Where recipes live

Keep source recipes and `terra.yaml` outside every writable share. A guest
that can edit either file can change commands or request more access. Check
all writable shares for paths to those files, even when a separate mount
provides read-only access. A bare `--trust-recipe` or `--trust-manifest`
approves the current contents of the corresponding file.

Terra trusts the applied `recipe.yaml` in the box's host state. Direct edits
can bypass review. Edit the source recipe and [apply the changes](recipe.md#applying-changes)
with `setup` or `reconfigure`.

To pin the file reviewed, pass `--trust-recipe=HASH` for the recipe and
`--trust-manifest=HASH` for the project manifest when applicable. Each hash is
the SHA-256 of the exact file bytes before variable expansion, including
comments, formatting, and all entries in `terra.yaml`. Terra hashes the saved
recipe bytes when it falls back to the applied recipe and the embedded recipe
bytes on import. The hashes exclude defaults, resolved paths, symlink targets,
mount contents, `env_file` contents, and imported disk images.

`terra <box> setup --dry-run` previews the recipe and prints the applicable
flags with hashes. `show --diff` prints them with pending changes. Reviews
without a terminal redact inline `env` values, so check those in the source
before you pin the hashes. Variables expanded into commands or paths remain
visible. Anyone who knows the rest of a file can use its hash to test guesses
for a hidden value. See [unattended
runs](usage.md#trust-files-in-unattended-runs).

A hash approves the same file for any box in any project. Relative host paths
start at the project directory, so the same recipe in another project shares
that project's directories.

Terra validates host paths separately from file hashes and reports symlink
targets and warnings during review, including when you use trust flags. Those
flags can approve changed path targets during `setup` and `reconfigure`. Check
the resolved paths in a dry run. Every setup resolves its setup mounts and
includes the targets in the review. Workload boots refuse to start if a
workload mount or `env_file` resolves to a different path than the one
approved. Replacing a directory at the same path keeps its approval.

Keep `env_file` outside every box's writable shares. Its values override
matching `env` values at each boot. `setup`, `reconfigure`, and import reject
a recipe if a writable mount in either phase contains its `env_file`. A
refusal preserves the applied recipe. Hard links, aliases on case-insensitive
filesystems, and other boxes' mounts can give the guest another path to that
file.

## Network

By default, each phase starts with an empty outbound allowlist. The VM worker
uses a separate broker for host TCP and UDP sockets and DNS resolution. The
broker applies the network policy for the current phase even if the VM worker
is compromised. Its transport bounds uploads to one receive window per stream.

- Outbound rules authorize destination IP addresses and ports. The broker
  uses a snapshot of the host's interface addresses taken at VM startup to
  identify direct connections to those addresses. An allowed public address
  can still reach a host service through NAT.
- A hostname rule authorizes the IP addresses the broker accepts for that
  name. Only the broker's own DNS lookups create learned grants. An allowed
  IP address can serve several sites, such as sites on the same CDN. To
  filter by hostname, restrict outbound access to a [proxy](recipe.md#proxies)
  that enforces the hostname policy.
- Learned DNS grants expire for new connections after 60 seconds unless
  renewed. Open TCP connections continue. For outbound UDP sockets, the broker
  checks the peer's grant on send and receive. Replies must also come from a
  peer the socket recently sent to. Published UDP sockets accept loopback
  senders and let the guest reply to recent senders.
- The broker passes payloads through to allowed services. An allowed proxy or
  VPN can forward traffic past the allowlist. For WireGuard, the broker can
  check the outer UDP peer. Enforce tunnel destination policy at that peer.
- With the well-known NAT64 prefix `64:ff9b::/96`, the broker considers the
  embedded IPv4 address when deciding whether unrestricted public access
  applies. Filter site-specific NAT64 prefixes at the translator.

Terra trusts the broker to enforce the recipe. A compromised broker can reach
destinations permitted by its OS sandbox. A host firewall can further restrict
access to host loopback and LAN services.

## Files

Terra opens a host directory handle for each mount and confines host path
resolution for mount requests to that directory. Mount only the directories
the guest needs. Avoid mounting device directories or your entire home
directory.

Both `put` and `get` require a regular source file and reject symlinks,
directories, and special files at the final destination filename. You can
specify an existing directory as the destination, including through a
symlink, and Terra writes a file inside it. Parent path components also
follow symlinks, including links the guest creates in a writable share or
in guest `/tmp` for `put --root`. Use paths outside directories the guest can
write or check where those paths lead before copying.

`put` opens the host source before contacting the guest. For `get`, Terra
chooses the destination from your arguments. The guest supplies the bytes,
their count, and an executable bit. Terra writes to a staging file beside
the destination and renames it into place after receiving every announced
byte and the guest's completion message. The rename replaces a link that
appears at the final filename during the copy. File copies assume the source
and destination paths stay stable during the operation, including through
writable shares.

With `hw.rootfs_readonly: true`, Terra opens `rootfs.img` read-only for
workload boots. The VM worker sandbox grants read-only access to the image,
and Terra presents a read-only disk to the guest. With an overlay, writes to
the guest root go to a dedicated `lifetime: boot` volume that Terra replaces
before each workload boot. Writable mounts and `lifetime: box` and
`lifetime: setup` volumes can retain changes across workload boots.

## Layers on the host

- **Hardware virtualization.** Terra uses KVM on Linux, Hypervisor.framework
  on macOS and Windows Hypervisor Platform (WHP) on Windows. Native host
  code handles vCPU exits, checks memory-mapped I/O (MMIO) routing and replies,
  and pulses the interrupt lines assigned to that VM's devices.
- **Wasm sandboxes.** Inside the VM worker, each virtual device has its own
  Wasmtime store and linear memory. Even if an attacker takes over a component,
  its sandbox still limits direct host access to the functions and resources
  Terra grants it. For example, a share component's host filesystem access
  is limited to one mounted directory. Its guest RAM grant lets it read or
  corrupt any part of that VM's RAM. See [component authority](component-authority.md).
- **Host entry points.** A *gate* is a host entry point for guest-controlled
  data. Gates include component imports, vCPU exits, decoded messages, and
  reads from guest-writable locations. Native code checks guest memory ranges,
  disk offsets and sizes, and memory reclaim ranges before acting. It also
  checks every write the boot component proposes before loading the kernel.
  The [gate inventory](../scripts/checks/boundary-gates.json) lists which
  checks have proofs, which rely on trusted code or platform behavior, and
  where coverage is missing. `make kani` runs the proofs and reports the
  tally. See the [development guide](../README.dev.md#kani-proofs) and the
  [Kani model checker](https://model-checking.github.io/kani/).
- **OS sandboxes.** The host OS confines the VM worker and network broker
  separately. An attacker who [compromises the VM worker itself](sandboxing.md#if-a-worker-is-compromised)
  can access the disks and shares granted to that worker. The OS sandbox
  and the broker's network policy still apply. Linux musl builds add per-role
  syscall allowlists to the role filters. glibc development builds use the
  role filters alone. See [host sandbox policy](sandbox-policy.md).

Not every path crosses all of these layers. For example, the CLI runs outside
the OS sandboxes when it reads session output, copied files and logs from a
box. The [development guide](../README.dev.md#kani-proofs) lists the paths.

## Limits

Terra bounds individual operations and allocations. Hard quotas on total VM
memory, CPU time, writable share disk use, or bandwidth require host controls.

- The CLI and broker share a network policy implementation. Both enforce
  fixed policy size limits and deny access on errors.
- Device requests have deadlines, and Terra can interrupt device code.
  In-flight host I/O can continue past a deadline, and writes can persist.
- The Wasm linear memory limit is 16 MiB by default, 152 MiB for the network
  device so its 1024-flow table fits. A configured limit must be at least
  16 MiB. With external networking enabled, the vsock frontend uses its
  152 MiB minimum or the configured limit, whichever is larger. With external
  networking disabled, it uses the standard component limit. Resource tables
  and network flows have fixed caps.
- Terra limits guest diagnostic messages and writes them with an 8 MiB
  per-file cap.

By default, Terra stores state, recipes, images, logs, and control sockets
under `~/.terra` and restricts access to your account where the platform
supports it. On Linux and macOS, applying a recipe or booting a VM as host
root requires `TERRA_ALLOW_ROOT=1`. Running as host root increases the impact
of a boundary failure.

## Scope of the VM boundary

- **Guest-written files.** Treat files in writable mounts as untrusted when
  opening, running, or parsing them on the host.
- **Concurrent host changes.** Changing a mounted tree on the host while the
  box uses it is out of scope.
- **Guest users.** Guest accounts and lifecycle commands control privileges
  inside the guest only.
- **Terminal output.** A guest can send terminal control sequences in
  attached output.
- **Denial of service and side channels.** Both are outside the VM boundary's
  guarantees.

For recipe syntax and defaults, see the [recipe reference](recipe.md). To
report a vulnerability, follow the [security policy](../SECURITY.md).
