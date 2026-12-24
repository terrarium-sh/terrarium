# Security model

Terra protects the host from a hostile guest by running each box in a
hardware-virtualized VM: KVM on Linux, Hypervisor.framework on macOS, WHP on
Windows. This page says what Terra trusts, what a recipe grants, and where the
protection stops. Open hardening work is in [todo.md](todo.md).

## What is trusted

**Hostile:** the guest kernel, every guest process including guest root,
device requests from the guest, network peers, and the Wasm device code.

**Trusted:** the host OS, the user who runs Terra, the recipe that user
chooses, and the build that produced Terra and its embedded components.

The embedded Wasm components are precompiled native code. Loading them means
running that code, so they must come from the matching Terra build, never from
the guest or the network.

## A recipe is a permission

Review a recipe before `terra setup`, especially one from another repository.
It decides what the box can reach:

| Recipe feature | What it grants |
| --- | --- |
| `setup.mounts` | Access to those host directories during setup's isolated VM. `:rw` lets the guest write them; `:ro` protects host inputs from changes. |
| `workload.mounts` | Access to those host directories during normal runs. `:rw` lets the guest write them; `:ro` protects host inputs from changes. |
| `setup.network`, `workload.network` | Network access for that phase only: `setup.network` while setup runs, `workload.network` on every other boot. Each holds the keys below. |
| `allow` | Outbound access to that destination and port. Services on the Terra host's loopback need `HOST_LOOPBACK`: no address range opens them, not even `0.0.0.0/0`. |
| `hosts` | DNS records only. A connection still needs a matching `allow` rule. |
| `mode: unrestricted-public` | Any public address, including public addresses on your LAN. Host interface IPs and private, link-local and cloud-metadata ranges still need explicit rules. |
| `ports` | A guest listener published on host loopback only. |
| `enabled: false` | No external network and no broker. Terra can still control the box. |
| `env`, `env_file` | Values passed to both phases and the workload. A guest can copy or keep any secret it receives. |
| `setup.run`, `workload` lifecycle commands, `workload.sudo`, `terra exec --root` | Root inside that box only. |
| `terra put`, `terra get` | One file copied between a host path you choose and the guest, as the workload's user unless `--root`. |

Both mount lists enforce `:ro` on the host, and refuse mounts that share a host
directory, so a writable mount cannot move a read-only one aside. A writable
mount lets the guest create, change and delete files in that directory.
Setup mount targets are checked and approved at build time. See
[Mounts](recipe.md#mounts).

### Where recipes live

Keep recipes and `terra.yaml` out of writable shares. A guest that can edit
either file can request more access or change commands. Bare `--trust-recipe`
would approve those edits without asking. A read-only mount of the same file
does not help if a writable share also reaches it.

Terra trusts the applied `recipe.yaml` in the box's host state. Editing
that copy directly can bypass review. Edit the source recipe and run
`setup` to apply changes.

Setup requires approval for a new or changed recipe or a new resolved path
for a workload mount or `env_file`. Setup checks previously approved setup
mount targets only when building the root filesystem. Replacing a directory
at the same path does not trigger a review. A changed command runs with every
grant the box already has.

Without a terminal, setup refuses an unapproved change and prints the
review page and hash with inline `env:` values hidden. Review those
values with `setup --dry-run` in a terminal before pinning the hash. Interactive
reviews and `show` reveal them. Use bare `--trust-recipe` only
for a trusted recipe that cannot have changed since review.

The hash covers the recipe shown for review, including inline `env:` values.
Terra expands variables, normalizes guest paths, trims `workload.sudo`
entries and fills in hardware, component and network defaults. Changing one
of those defaults can invalidate a pinned hash. Anyone who knows the rest
of the recipe can use the hash to test guesses for an inline value, even
when the page hides it. Keep secrets in an `env_file` outside writable shares.

Host paths appear as written. Terra checks for symlink redirects below the
project directory for relative paths, below the home directory for `~/`
paths and below the first directory for absolute paths. For `/data/src`,
a symlink at `/data` alone adds nothing to the hash. If `src` redirects
the path, Terra shows the absolute target and includes it in the hash.
Setup mount redirects count toward the hash even when setup keeps the root.

**A matching hash can approve a different host path.** For example, if
`/data` alone moves, setup warns about the old and new mount targets when
it checks them against a previous approval. With a matching
`--trust-recipe=HASH`, setup accepts the change without asking. A new box
has no previous approval, so setup cannot warn about a change of target.

The box name and action are outside the hash. **Relative paths in another
project grant access to that project's directories.** Moving a project can
change the hash if a redirect's absolute target changes. With
`--trust-recipe=HASH`, setup refuses a mismatch even for an already applied
recipe. Use `setup --dry-run` to review a pending manifest change. For an
existing box, `show` reviews the applied recipe.

The hash excludes mount contents, `env_file` contents and imported disk
images. Values from `env_file` override matching `env:` values at each boot.
Setup and import refuse an `env_file` reachable through a writable mount in
either phase of the proposed recipe. A refusal leaves the existing recipe
in place, so the box keeps reading its previous file until a corrected
recipe is applied. The check compares paths. Hard links, case-insensitive
filesystems and other boxes' mounts can give a guest another way to write
that file. Keep it outside every box's writable shares.

## Network

The default is an empty allowlist: nothing is reachable until a rule allows it.

- Rules match destination addresses, not which machine is behind them. A public
  address that NATs back to the host stays reachable unless it is one of the
  host's own interface addresses.
- A hostname rule grants the addresses that name resolves to. Behind a shared
  CDN address, other sites on that address are reachable too. For name-level
  filtering, allow only a [proxy](recipe.md#proxies).
- The host's interface addresses are collected once, when the VM starts.
- An allowed service is trusted with everything the guest sends it. Terra
  filters destinations, not protocols.
- An allowed VPN or proxy can forward traffic to destinations outside the
  allowlist. For WireGuard, the broker checks the outer UDP peer;
  encrypted tunnel destinations must be restricted at the peer.
- NAT64 is checked only for the well-known prefix `64:ff9b::/96`. A
  site-specific prefix needs filtering at the translator.
- Learned DNS grants expire for new connections after 60 seconds unless
  renewed. Open TCP connections continue; UDP rechecks on every send and
  receive.

The VM process has no host network access. Every connection goes through a
separate broker process, which checks each request against the recipe even if
the VM process is compromised. Only the broker's own DNS lookups create learned
addresses. Upload buffering is bounded by one stream window per connection.

The broker itself is trusted code. If it is compromised, it can reach whatever
its OS sandbox allows. Services on host loopback or the LAN may have their own
weaknesses; use a host firewall for an extra limit.

## Files

A mount is opened on the host as a directory handle. Guest paths and symlinks
cannot reach outside it. Grant only the tree the workload needs, never device
directories or your whole home directory.

`env_file` reads the host path you give it. `terra put` and `get` copy one file.
For `get`, the guest supplies only the bytes, their count and an executable bit;
the name and the place come from the paths you type. Both ends refuse a link,
directory or special file as the source or as the destination file itself. A
destination that is a link to an existing directory is entered as that
directory, and links above the file written still resolve, even one the guest
planted in a writable share (or in guest `/tmp` for `put --root`), so name
paths outside directories the guest can write, or check them first. `put` opens
its source before the guest learns of the copy. `get` writes a new file beside
the destination and renames it over the entry only after every announced byte
and the guest's completion arrive; the rename replaces a link there instead of
following it. These checks assume nothing else changes the source or the
destination during the copy, including the guest through a writable share.

With `hw.rootfs_readonly: true`, every boot after setup opens `rootfs.img`
read-only on the host and flags the disk read-only, so guest root cannot change
the root image; the VM worker's sandbox is also granted it read-only. An
overlay volume does not change that: the image stays read-only, and the guest's
root writes go to a `lifetime: boot` volume that is replaced before every boot
and never mounted at a guest path. The flag protects only the image: writable
mounts and `lifetime: box` volumes still keep whatever the guest writes.

## Layers on the host

A guest has to get through these layers to reach the host. Not every path
crosses all of them; [README.dev.md](../README.dev.md#verification) maps the
paths.

- **Hardware virtualization.** KVM, Hypervisor.framework or WHP runs the guest.
  Native code handles every vCPU exit: it validates MMIO routing and replies,
  and pulses only the interrupt lines of the VM's own devices.
- **Wasm components.** Each device runs in its own Wasmtime store with its own
  memory and only the host functions it is given. Components see an empty
  environment, no arguments and closed standard streams. [Component
  authority](component-authority.md) lists each one's imports. A short-lived
  boot component plans the kernel layout; native code checks every write it
  plans, then destroys it before the VM starts.
- **Gates.** Every place guest-controlled data enters host code is a
  gate: each component import, each vCPU exit, each message another host
  process decodes, and what the host reads from where the guest can write.
  Native code checks every guest-memory, disk and memory-reclaim request before
  acting, and disks have a fixed size the guest cannot grow. Each gate is
  proved with [Kani](https://model-checking.github.io/kani/), recorded as
  trusted with its reason, or marked unproved with what is missing, in
  `scripts/checks/boundary-gates.json`; `make kani` prints the tally.
- **OS sandbox.** The VM and the broker always run as separate sandboxed
  processes; see [host process sandboxing](sandboxing.md). Release builds add a
  per-role syscall allowlist ([host sandbox policy](sandbox-policy.md)). A glibc
  development build has no allowlist, only the broader role filters.

A device can read and corrupt its own VM's RAM. Component isolation protects
the host and other boxes, not a guest from its own devices. A share
component that is compromised still reaches only the directories it was
granted.

## Limits

Terra bounds the work a hostile guest can cause, but it is not a resource
quota.

- Network policies are checked by the same code in the CLI and the broker, with
  fixed size limits. Errors deny access.
- Device requests have deadlines, and device code can be interrupted. A
  deadline does not interrupt host I/O already running or undo a write.
- Each component has its own memory limit: 16 MiB by default, 152 MiB for the
  network device so its 1024-flow table fits. A configured limit must be at
  least 16 MiB. Resource tables and network flows have fixed caps.
- Guest diagnostics are size-limited and written through an 8 MiB per-file
  cap.
- None of these cap guest RAM, host allocations, CPU time, disk use in writable
  shares, or bandwidth. Use OS limits or a dedicated host when you need hard
  isolation.

Terra keeps its state, recipes, images, logs and control sockets under
`~/.terra`, readable only by you where the platform supports it. `terra setup`
refuses to run as host root unless `TERRA_ALLOW_ROOT=1` is set, because root
makes any boundary failure worse.

## Not protected

- **Files the guest writes.** A writable mount is shared storage. Treat
  anything the guest wrote as untrusted before you open, run or parse it on the
  host.
- **Host changes during use.** Changing a mounted tree on the host while the
  box uses it is out of scope.
- **Guest-internal users.** Guest users, guest root, `workload.sudo` and
  lifecycle commands only separate things inside the guest. They never give
  host root.
- **Terminal output.** Attached output comes from the guest and can contain
  terminal control sequences.
- **Bugs below Terra.** Component isolation runs inside one host process. It
  does not survive a bug in Wasmtime, WASI, the native code, the hypervisor or
  the host kernel.
- **Denial of service and side channels.** Terra offers no hard defense
  against these, or against a compromised host OS or build.

For recipe syntax and defaults, see the [recipe reference](recipe.md). To report
a vulnerability, follow the [security policy](../SECURITY.md).
