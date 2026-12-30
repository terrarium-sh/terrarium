# Security model

Terra protects the host from a hostile guest by running each box in a
hardware-virtualized VM. Terra uses KVM on Linux, Hypervisor.framework on
macOS, and Windows Hypervisor Platform (WHP) on Windows. See [remaining
hardening work](todo.md).

## What is trusted

Terra treats the guest kernel, every guest process including guest root,
guest device requests, network peers, and Wasm device code as untrusted.

Terra trusts the host OS, the host filesystems that store box state, the user
who runs Terra, the recipe that user chooses, and the build that produced Terra
and its embedded components.

The embedded Wasm components are precompiled to native code. Loading them
executes that code, so Terra requires components from the matching build.

## Recipe grants

Review the host and network access a recipe grants before running
`terra <box> setup` or `reconfigure`.

| Setting or command | What it grants |
| --- | --- |
| `setup.mounts` | Access to host directories in the setup VM. Use `:rw` for write access or `:ro` for read-only access. |
| `workload.mounts` | Access to host directories on workload boots. Use `:rw` for write access or `:ro` for read-only access. |
| `setup.network`, `workload.network` | Network rules for setup and workload boots, respectively. The keys below apply to either phase. |
| `allow` | Outbound access to a destination, optionally restricted to one port. Access to host loopback requires `HOST_LOOPBACK` in `allow` or in a `hosts` record with a matching `allow` rule. |
| `hosts` | Local DNS records. A matching `allow` rule can use a record to grant access to its address. |
| `mode: unrestricted-public` | Any public address, including public addresses on your LAN. Host interface IPs and private, link-local and cloud-metadata ranges still need explicit rules. |
| `ports` | A guest listener published on host loopback only. |
| `enabled: false` | Disables external networking and the broker. Terra can still control the box. |
| `env`, `env_file` | Environment variables for setup and the workload. A guest can copy or keep any secret it receives. |
| `setup.run`, `workload.on_start`, `workload.pre_stop`, `workload.sudo`, `terra <box> exec --root` | Root privileges inside the guest. |
| `terra <box> put`, `terra <box> get` | One file copied between a host path you choose and the guest. The guest side runs as the workload's user by default or as guest root with `--root`. |

Terra enforces `:ro` on the host. A `:rw` mount lets the guest create, change,
and delete files in that directory. Terra rejects overlapping host directories
within a phase so the guest cannot move an inner mount's source through a
writable parent. See [mounts](recipe.md#mounts).

### Where recipes live

Keep recipes and `terra.yaml` out of writable shares. A guest that can edit
either file can request more access or change commands. Bare `--trust-recipe`
approves those edits without prompting. Check all writable shares for paths
to those files, even if a separate mount provides read-only access.

Terra trusts the applied `recipe.yaml` in the box's host state. Direct edits
can bypass review. Edit the source recipe and
[apply it](recipe.md#applying-changes) with `setup` or `reconfigure`. In a
project without a manifest, pass the recipe path. Passing only the box name
there reuses the applied recipe.

`setup` and `reconfigure` require approval for a new or changed recipe and for
changes to resolved workload mount or `env_file` paths. Workload boots verify
that these paths still match the approved paths. Every setup checks and
approves setup mount targets, and asks before it replaces a finished root.
Replacing a directory at the same path keeps its approval. A changed command
runs with all grants for its phase.

In an unattended run, both commands refuse an unapproved change and print the
review and hash with inline `env:` values hidden. Review those values in a
terminal with `setup --dry-run` or at the `reconfigure` prompt before pinning
the hash. Use bare `--trust-recipe` only for a trusted recipe
whose contents and host paths are under your control.

The hash covers the normalized recipe, including inline `env:` values. Terra
expands variables, normalizes guest paths, trims `workload.sudo` entries, and
fills in hardware, component, and network defaults. A change to a default can
invalidate a pinned hash. Anyone who knows the rest of the recipe can use the
hash to test guesses for a hidden inline value. Keep secrets in an `env_file`
outside writable shares.

Host paths appear as written. Terra checks for symlink redirects below the
project directory for relative paths, below the home directory for `~/` paths,
and below the first directory for absolute paths. In `/data/src`, a symlink at
`src` adds its absolute target to the review and the hash. A symlink at `/data`
alone leaves the hash unchanged. The hash includes setup mount redirects for
`reconfigure` too, although it does not use those mounts.

**A matching hash can approve a different host path.** If the `/data` symlink
changes target, Terra reports the old and new mount targets when it has a
previous approval to compare. With a matching `--trust-recipe=HASH`, it accepts
the change without prompting.

The box name and action are outside the hash. **Relative paths in another
project grant access to that project's directories.** Moving a project can
change the hash if a symlink's absolute target changes. With
`--trust-recipe=HASH`, Terra refuses a mismatch even for an applied recipe.
Use `setup --dry-run` to review a pending recipe change and `show` to view
the applied recipe of an existing box.

The hash excludes mount contents, `env_file` contents and imported disk
images. Values from `env_file` override matching `env:` values at each boot.
`setup`, `reconfigure` and import compare paths and refuse a recipe if a
writable mount in either phase contains its `env_file`. A refusal leaves the
applied recipe in place. Hard links, case-insensitive filesystems, and other
boxes' mounts can give a guest another way to write to the file. Keep it
outside every box's writable shares.

## Network

The default network policy starts with an empty outbound allowlist.

- Rules match destination addresses. An allowed public address can reach a host
  service through NAT. The broker uses the host interface addresses collected
  at VM startup to identify direct connections to the host.
- A hostname rule grants the addresses the broker accepts for that name. If a
  CDN shares one of those addresses across sites, the other sites are reachable
  too. To filter by name, allow only a [proxy](recipe.md#proxies).
- An allowed service is trusted with everything the guest sends it. The broker
  checks the destination and passes the traffic through.
- An allowed VPN or proxy can forward traffic to destinations outside the
  allowlist. For WireGuard, the broker checks the outer UDP peer. Restrict
  encrypted tunnel destinations at the peer.
- For the well-known NAT64 prefix `64:ff9b::/96`, the broker considers the
  embedded IPv4 address when deciding whether unrestricted public access
  applies. Filter site-specific NAT64 prefixes at the translator.
- Learned DNS grants expire for new connections after 60 seconds unless
  renewed. Open TCP connections continue. The broker rechecks UDP on each send
  and receive.

Every host network connection from the VM worker goes through a separate
broker. The broker checks each request against the recipe even if the worker
is compromised. Only the broker's own DNS lookups create learned grants.
The broker transport limits upload buffering to one stream window per connection.

Terra trusts the broker. If compromised, the broker can reach destinations
allowed by its OS sandbox. A host firewall can further restrict access to host
loopback or LAN services.

## Files

The host opens a directory handle for each mount and confines guest path
resolution to that directory. Mount only the directories the workload needs.
Avoid device directories or mounts of your entire home directory.

For `get`, the host derives the filename and destination from your arguments.
The guest supplies the bytes, their count, and an executable bit. Both `put`
and `get` require a regular source file and refuse symlinks, directories, and
special files at the destination filename. If you give an existing directory
as the destination, directly or through a symlink, the command writes inside it.
Symlinks in parent directories resolve normally, including links the guest
created in a writable share or in guest `/tmp` for `put --root`. Use paths
outside directories the guest can write, or check the paths first.

`put` opens its source before notifying the guest. `get` writes a new file
beside the destination and renames it into place after receiving every
announced byte and the guest's completion message. If a link appeared at the
destination file, the rename replaces it. The copy assumes the source and
destination stay stable throughout the operation, including through writable
shares.

With `hw.rootfs_readonly: true`, each workload boot opens `rootfs.img`
read-only on the host and presents a read-only disk to the guest. The VM worker
sandbox also grants read-only access to the image. With an overlay, writes to
the guest root go to a `lifetime: boot` volume that Terra replaces before every
boot and uses exclusively for the overlay. Writable mounts, `lifetime: box`
volumes and `lifetime: setup` volumes retain guest writes.

## Layers on the host

- **Hardware virtualization.** KVM, Hypervisor.framework or WHP runs the guest.
  Native code handles every vCPU exit, validates MMIO routing and replies, and
  pulses only the interrupt lines of that VM's devices.
- **Wasm components.** Each device runs in its own Wasmtime store with its own
  memory and only the host functions registered for it. Components with WASI
  CLI imports get an empty environment and argument list, closed stdin, and
  sinks for stdout and stderr. The boot component plans the kernel layout.
  Native code checks every planned write and destroys the component before
  starting the VM. See [component authority](component-authority.md).
- **Gates.** Every place guest-controlled data enters host code is a
  gate. This includes component imports, vCPU exits, messages decoded by host
  processes, and host reads from guest-writable locations. Native code checks
  every guest-memory, disk, and memory-reclaim request before acting. Disks have
  fixed sizes. The gate inventory identifies the gates with proofs, gives the
  rationale for trusted gates, and records proof gaps. `make kani` runs the
  proofs and reports the tally. See the [gate inventory](../scripts/checks/boundary-gates.json)
  and the [Kani model checker](https://model-checking.github.io/kani/).
- **OS sandbox.** The VM worker and the network broker run in separate
  sandboxes. Linux musl builds add a per-role syscall allowlist. glibc
  development builds use the broader role filters. See [host process
  sandboxing](sandboxing.md) and [host sandbox policy](sandbox-policy.md).

Component isolation protects the host and other boxes. A device with a guest
RAM grant can read and corrupt its own VM's RAM. A share component's host
filesystem access is limited to its granted directory. Not every path crosses
all of these layers. The [development guide](../README.dev.md#kani-proofs) maps
the paths.

## Limits

Terra bounds specific operations and allocations. Use OS limits or a dedicated
host when you need resource quotas or hard isolation.

- The CLI and broker use the same code to check network policies and enforce
  fixed size limits. Errors deny access.
- Device requests have deadlines, and Terra can interrupt device code.
  In-flight host I/O can continue past a deadline, and writes can persist.
- Each component has a Wasm linear memory limit of 16 MiB by default, 152 MiB
  for the network device so its 1024-flow table fits. A configured limit must
  be at least 16 MiB. The network device uses its 152 MiB minimum or the
  configured limit, whichever is larger. Resource tables and network flows
  have fixed caps.
- Guest diagnostics are size-limited and written through an 8 MiB per-file
  cap.
- Hard limits on total VM memory, CPU time, writable share disk use, and
  bandwidth require host controls.

Terra keeps its state, recipes, images, logs, and control sockets under
`~/.terra` and restricts access to your account where the platform supports it.
Running as host root increases the impact of a boundary failure. Terra
requires `TERRA_ALLOW_ROOT=1` to apply a recipe or boot a VM as host root.

## Scope of the VM boundary

- **Files the guest writes.** Treat files in writable mounts as untrusted when
  opening, running, or parsing them on the host.
- **Host changes during use.** Changing a mounted tree on the host while the
  box uses it is out of scope.
- **Guest-internal users.** Guest users, `workload.sudo`, and lifecycle
  commands control privileges inside the guest only.
- **Terminal output.** Attached output comes from the guest and can contain
  terminal control sequences.
- **Bugs in trusted code.** Component isolation runs inside one host process
  and relies on Wasmtime, WASI, Terra's native code, the hypervisor, and the
  host kernel.
- **Denial of service and side channels.** These are outside the VM boundary's
  guarantees, as are a compromised host OS or build.

For recipe syntax and defaults, see the [recipe reference](recipe.md). To report
a vulnerability, follow the [security policy](../SECURITY.md).
