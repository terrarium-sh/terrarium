# Recipe reference

A recipe is a YAML file that defines a box's resources, host access, network
and workload. `terra <box> setup` builds a box from it and saves it as the
applied recipe for future starts. After an edit, `reconfigure` or `setup`
[applies the change](#applying-changes). For a standalone recipe, use the
lowercase box name with a `.yaml` extension. A [project manifest](manifest.md)
can declare any exact recipe path.

Recipe files are limited to 2 MiB, including after YAML alias expansion and
variable substitution. Each key may appear only once per mapping.

Keep recipes and manifests outside writable mounts so the guest cannot edit
them. Every `setup` asks for approval, and `reconfigure` asks before applying a
changed recipe. See [where recipes live](security.md#where-recipes-live).

An empty recipe gives the box 2 vCPUs, 1024 MiB of RAM, a 512 MiB root
filesystem, an interactive shell and no mounts. The enabled network has an
empty allowlist, which blocks external connections. This example shows every
field except [`vars`](#variables). Create `./setup` and put a Node.js project
in `./app` with dependencies usable in the Alpine guest and a `dev` script
that accepts `--host` and `--port`.

```yaml
hw:
  cpus: 2
  mem_mib: 1024
  rootfs_mib: 4096
  rootfs_readonly: false
components:
  memory_mib: 16
volumes:
  - name: data
    guest: /data
    size_mib: 1024
    lifetime: box
  # rootfs_overlay: true needs hw.rootfs_readonly: true
  # - name: changes
  #   rootfs_overlay: true
  #   size_mib: 1024
  #   lifetime: boot
env:
  MODEL: example
env_file: ~/.config/dev.env  # outside every :rw mount; create it, or omit env_file
setup:
  run: [apk add --no-cache git nodejs npm]
  workdir: /setup
  mounts:
    - ./setup:/setup:ro
  network:
    enabled: true
    mode: allowlist
    allow: [cdn.alpinelinux.org:443]
    hosts: []
    ports: []
workload:
  workdir: /work
  mounts:
    - ./app:/work:rw
  network:
    enabled: true
    mode: allowlist
    allow: [db.local:5432]
    hosts:
      - { name: db.local, addr: HOST_LOOPBACK }
    ports: ["3000:3000"]
  on_start: [echo ready]
  pre_stop: [echo stopping]
  daemons: []
  sudo: [apk]
  run: exec npm run dev -- --host 0.0.0.0 --port 3000
```

## Resources and storage

- `hw.cpus`, `hw.mem_mib` and `hw.rootfs_mib` set the vCPU count, guest RAM
  and root filesystem size. The root image is sparse and allocates host disk
  space as data is written. CPU and RAM changes take effect at the next boot.
- `hw.rootfs_readonly: true` attaches the root image read-only on workload
  boots. See [read-only root](#read-only-root).
- `components.memory_mib` limits the memory of each Terra device component.
  The default and minimum are 16 MiB.

`volumes` defines private guest disks. `terra <box> rm` deletes them with the
box. Each volume needs the following fields.

- A case-insensitively unique `name` of 1–247 ASCII letters, digits, `.`, `-`
  or `_`. Trailing dots and Windows device names such as `CON` are reserved.
- An absolute `guest` path below `/`, or `rootfs_overlay: true` to store
  writes to a [read-only root](#overlay-volume).
- A `size_mib` of at least 8. Writes fail when the filesystem fills up.

`lifetime` sets when a volume starts empty again.

| `lifetime` | Keeps data across | Starts empty |
| --- | --- | --- |
| `box` (default) | Restarts, `reconfigure` and `setup` | After `terra <box> rm` or `storage prune` |
| `setup` | Restarts and `reconfigure` | At every setup |
| `boot` | Nothing | At every start, including after a crash |

Each phase has at most 32 mounts and volumes combined on x86_64, or 11 on
AArch64.

`terra <box> reconfigure` applies a larger `hw.rootfs_mib` or `size_mib` and
keeps the files. The guest expands a grown filesystem at its next writable
boot, and the boot fails if it cannot. Workload boots never write a read-only
root, so run `terra <box> setup` to build a larger one.

`reconfigure` refuses a smaller root, `box` volume or `setup` volume. `setup`
recreates the root and `setup` volumes, so it accepts a smaller size for them,
but never for a `box` volume. Use a new volume name to start with a smaller
image. A `boot` volume takes its new size at the next start.

Other changes to `volumes` need `setup`. Renaming a volume creates an empty one
and keeps the old image until `terra <box> storage prune` removes it. To empty
`box` volumes, remove the box with `terra <box> rm` and set it up again.

`terra <box> storage export` saves the applied recipe, including inline `env`
values, with the root image and the `box` and `setup` volume images.
`storage import` asks for approval before applying the embedded recipe. To
approve an unattended import, review the recipe and pass the reported
`--trust-recipe=HASH`, which pins the embedded recipe bytes. Relative host
paths in `workload.mounts` and `env_file` resolve against the importing
project. Their targets must exist on the new host. Import leaves the box
stopped. Run `terra <box>` to start it from the imported root image. A later
`setup` replaces that image and needs the `setup.mounts` directories.

Both commands require the root image and every `box` and `setup` volume image
the recipe names. An import also refuses duplicate and unexpected images.

### Read-only root

With `hw.rootfs_readonly: true`, setup writes the root image and workload
boots attach it read-only on the host. This protects the image even from
guest root. Data written to `lifetime: box` volumes and writable workload
mounts persists.

Writes to the read-only root fail with `EROFS` during workload boots, including
package installs and writes through `terra put`. An
[overlay volume](#overlay-volume) can make the root writable for one boot. To
make just the home directory writable, add a `lifetime: boot` volume at
`/home/terri`. `/run` always uses tmpfs in guest RAM. With a read-only root and
no overlay volume, `/tmp` and `/var/tmp` also use tmpfs.

#### Overlay volume

A volume with `rootfs_overlay: true` makes a read-only root writable for one
boot.

```yaml
hw: {rootfs_readonly: true}
volumes:
  - {name: changes, rootfs_overlay: true, size_mib: 4096, lifetime: boot}
```

The root image is the read-only lower layer. The overlay volume is the writable
upper layer and has no separate guest mount path. A box can have one overlay
volume. It requires `hw.rootfs_readonly: true` and `lifetime: boot`. Writes
fail with `ENOSPC` when the volume fills up.

Changes in the overlay last for one boot, including packages, settings in
`/etc` and files under `/home/terri` or `/var/log`. Each boot starts with the
root image prepared by setup. To keep changes across boots, make them in
`setup.run`, or write data to a writable mount or a `lifetime: box` volume. A
`lifetime: setup` volume keeps data until the next setup.

- Renaming a directory from the lower layer fails with `EXDEV`. `mv` falls
  back to copying.
- A file's inode number changes when it is first modified, and hard links to a
  file from the image split.
- Container engines cannot keep their storage on the root; see
  [containers](#containers).

## Mounts

`setup.mounts` are active while setup prepares the root image.
`workload.mounts` are active on workload boots, including for lifecycle commands
and `exec`. List a host directory in both sections if both phases need it.

Write each mount as `HOST:GUEST:MODE`. Use `ro` for read-only access or `rw`
for read-write access. `GUEST` must be an absolute path below `/` without a
colon. Relative host paths start at the project directory, and `~` expands to
your home directory. A Windows drive letter is part of `HOST`, as in
`C:\src:/src:ro`.

Every setup checks the `setup.mounts` host directories, including a dry run.
`terra <box> show` verifies the applied workload mounts and can display the
setup mount declarations after their host directories are gone. Workload
boots, imports and `reconfigure` can also run without those directories.

Mount and volume paths inside the guest must be distinct and non-nested
within each phase. A guest path can appear in both mount lists. Use a symlink
in a guest-owned directory if a tool needs a different layout. Host mount
directories must also be distinct and non-nested within each phase, regardless
of access mode. Nesting would let the guest replace an inner source through a
writable outer mount and change which directory Terra attaches at the next boot.

Paths and symlinks in a mount stay within its host directory. Read-only mounts
reject writes and metadata changes. Names containing `\` or `:` can appear in
listings, but opening them fails with `Invalid argument` on all hosts. Windows
interprets those characters as a path separator or an alternate data stream.

Mounts support the following operations.

- Ordinary file I/O, executing files and `mmap`.
- Relative symlinks. Windows hosts use the WSL on-disk format, which Windows
  itself cannot follow.
- `chmod` on Linux and macOS hosts. On Windows, `chmod` maps write bits to
  a regular file's read-only attribute.

Guest file ownership is synthetic. Use a volume to change file ownership or
use extended attributes or non-UTF-8 names. File locks on mounts do not
coordinate access between boxes.

**Shutdown.** Guest writes reach the host file as they happen. At shutdown,
Terra gives each mount one second to sync open files to disk. If the sync fails
or times out, Terra logs an I/O error and the host OS flushes writes as usual.

**File events.** Guest `inotify` reports changes made inside the box. Configure
file watchers to poll for host edits.

**Caching.** The guest caches names and attributes for up to one second.
Lookups and new opens see host changes within that interval. Open or
memory-mapped files can keep cached contents.

## Environment

`env` sets literal environment variables for guest processes in both phases.
`terra <box> show` displays applied values. Interactive reviews can display
proposed values. Unattended dry runs, unattended approval errors and
`show --diff` hide the values. File hashes cover the values written in the
recipe or manifest.

`env_file` names a dotenv file whose `KEY=VALUE` lines override `env`. Use
blank lines or lines starting with `#` for comments. Relative paths start at
the project directory, and `~/` expands to your home directory. Keep the file
outside writable mounts in both phases. `terra <box> show` omits its contents.

## Variables

`vars` declares typed YAML values and their defaults. Boxes that share a recipe
can override its variables in [`terra.yaml`](manifest.md).

- **`${{ name }}`** as a whole value preserves the variable's type, even in
  quotes. For example, `cpus: ${{ cpus }}` yields a number when `cpus` is a
  number.
- **`${{ ...name }}`** as a list item inserts the items of a list variable.
  An empty list adds zero items. A plain `${{ name }}` inserts the entire
  list as one item.
- **`${{ ...name }}:`** as a key with no value inserts the entries of a mapping
  variable. If a spread introduces a duplicate key, the later entry wins.
- **`${{ name }}` within text** inserts a string, number or boolean as text.
  For example, `listen: 127.0.0.1:${{ port }}` appends the port number. A null
  variable inserts empty text. Substitution happens after YAML parsing so the
  inserted text can contain quotes, `#`, `: ` or line breaks.

```yaml
vars:
  cpus: 2
  mode: dev
  base_allow: [cdn.alpinelinux.org:443]
  base_env: {LANG: C.UTF-8, TZ: UTC}
  shared_mounts: ["./src:/work:rw"]
hw:
  cpus: ${{ cpus }}
env:
  ${{ ...base_env }}:
  TZ: Europe/Prague
setup:
  mounts: ${{ shared_mounts }}
  network:
    allow: ${{ base_allow }}
workload:
  workdir: /work
  mounts:
    - ${{ ...shared_mounts }}
    - ./out:/out:rw
  network:
    allow: ["${{ ...base_allow }}", api.github.com:443]
  run: ./start.sh --mode ${{ mode }}
```

Terra parses and rewrites YAML when the recipe or manifest supplies variables.
Quote strings whose spelling matters. Unquoted `True`, `0x1F` and `+5` become
`true`, `31` and `5`. Quoted `'True'` and `'007'` keep their spelling. Use
quotes for decimals such as `'3.10'` in the recipe or manifest variables.
Numeric fields such as `cpus` require integers. A null mapping value or list
item is omitted, so a null section uses its defaults.

Each placeholder must name a declared variable. Placeholders in keys must be
whole mapping spreads. To insert a literal `${{`, put it in a variable value.
Terra substitutes variable values once and leaves shell syntax such as
`${HOME}` alone. Quote placeholders inside `[ ]` or `{ }`.

For recipes that declare `vars`, the applied recipe and storage exports hold
the expanded YAML with `vars` and comments removed. Keep secrets in an
`env_file` outside writable mounts.

## Network

`setup.network` applies while setup builds the root image. `workload.network`
applies on workload boots. Both accept the same fields, including port
publications scoped to their phase. By default, networking is enabled with an
empty allowlist. To share rules between phases, define them in a
[variable](#variables).

`enabled: false` disables external networking and the network broker. Guest
loopback and Terra sessions still work. Leave the phase in allowlist mode
with empty `allow`, `hosts` and `ports`. See [network enforcement](security.md#network).

- **`mode: allowlist`** permits destinations listed in `allow`. Enter a
  hostname, IP address or CIDR range, optionally with `:PORT`. Hostnames
  match exactly. `*.example.com` matches subdomains only. List `example.com`
  separately to include it. Access to the host's loopback interface requires
  `HOST_LOOPBACK`, even if the allowlist includes `0.0.0.0/0`.
- **`mode: unrestricted-public`** allows public addresses, including public
  addresses on your LAN. The host's own interface IPs, private and link-local
  ranges, and cloud-metadata addresses still need an explicit rule.
- **`hosts`** adds local DNS records. Use `HOST_LOOPBACK` as an address to name
  the Terra host. Add an `allow` rule to permit connections to the record.
- **`ports`** publishes a guest listener on host loopback. `"8080"` uses the
  same port on each side. `"3000:80"` maps host port 3000 to guest port 80.
  TCP is the default. Add `/udp` for UDP, as in `"5353:53/udp"`. TCP and UDP
  can share a host port. Bind the guest service to an address reachable from
  the guest network, such as `0.0.0.0`. A service listening only on guest
  loopback (`127.0.0.1`) is unreachable through a published port.

### Network limits and DNS

- A box supports at most 1024 network flows at once, counting outbound
  connections and published services together.
- A UDP datagram carries at most 4 KiB.
- DNS returns records for A and AAAA queries and empty answers for other types.
  The host follows CNAMEs. Add an `allow` rule for the name the guest queries.
- In allowlist mode, or with `hosts` records, all guest DNS goes to Terra's
  resolver, so an `allow` rule for port 53 is refused.
- A DNS lookup allows new connections for 60 seconds to the addresses it returns.
  Another lookup renews that window. Existing connections stay open.
- External `ping` fails because Terra forwards TCP and UDP only.

### Proxies

The network broker checks destination addresses. To filter requests by hostname
or keep API keys out of the box, allow only a proxy. This example routes both
phases through a proxy on the Terra host.

```yaml
vars:
  proxy:
    allow: [proxy.local:3128]
    hosts:
      - { name: proxy.local, addr: HOST_LOOPBACK }
setup:
  network: ${{ proxy }}
workload:
  network: ${{ proxy }}
env:
  HTTPS_PROXY: http://proxy.local:3128
  HTTP_PROXY: http://proxy.local:3128
  https_proxy: http://proxy.local:3128
  http_proxy: http://proxy.local:3128
```

The proxy decides which destinations the guest can reach and can add
credentials to requests. To add headers to HTTPS requests, terminate TLS at
the proxy and install its CA certificate in the guest. Guest clients must use
the proxy for external connections.

## Processes

Setup builds a root image in an isolated VM with the setup mounts, volumes
and network rules. `setup.run` runs as guest root and prints its output. The
`terri` user already exists. Writes to a `lifetime: boot` volume during setup
are discarded when the volume is recreated on the next boot. Every setup starts
from a new root. A box whose setup failed cannot start until a setup succeeds.

Both working directories must use absolute paths. `setup.workdir` defaults to
`/`, and `workload.workdir` defaults to `/home/terri`. After attaching its
mounts and volumes, setup creates its working directory if missing and enters
it. Setup fails if it cannot create or enter the directory.
Setup creates workload mount points as root and missing `workload.workdir`
directories as `terri`. Existing directories keep their ownership. Use
`setup.run` to change ownership if the workload needs write access. If a
mount or volume covers the working directory in the root image, that directory
must exist on the mounted filesystem or be creatable there.

On workload boots, lifecycle commands, daemons and the workload run in
`workload.workdir`.

- `workload.on_start` runs as guest root before every workload start.
- `workload.pre_stop` runs as guest root during an orderly stop, after the
  workload exits and before Terra stops the daemons.
- `workload.daemons` runs background shell commands. A nonzero exit restarts
  a daemon after one second. A zero exit ends it.
- `workload.run` runs the workload with `/bin/sh -c`. Leave it unset for an
  interactive `/bin/sh`. Use `exec PROGRAM ...` to deliver stop signals
  directly to the program.

Lifecycle commands print to the box's session and can display terminal colors
and progress bars. Each workload boot writes `/terra/README.md` with the
guest user, filesystem, workload, mounts, network policy and environment
variable names. It omits environment values, the host `env_file` path and the
setup section.

The workload and daemons run as `terri` (UID 1000) by default. `workload.sudo`
lets `terri` run the listed commands as guest root with any arguments. Each
entry is a command name or path without arguments, quotes or backslashes. Use
`terra <box> --root` to run a boot's workload and daemons as root. To run a
separate command in a running box, use `terra <box> exec -- CMD` or
`terra <box> exec --root -- CMD` for guest root.

## Containers

Rootless Podman runs as `terri`. The root image includes `terri`'s subordinate
IDs and a `containers.conf` for the guest. For a writable root, install Podman
with `apk add podman` in `setup.run` and allow `cdn.alpinelinux.org:443` in
`setup.network.allow`. Set `hw.rootfs_mib` large enough to hold the images.

Podman's default storage path is `~/.local/share/containers/storage`. For a
read-only root, use a separate writable volume for storage, even if the root
has an overlay volume. Podman's overlay driver requires storage outside the
overlay filesystem. Point `graphroot` at the writable volume in
`storage.conf`. The following recipe installs Podman from Alpine and allows
the workload to pull images from Docker Hub.

```yaml
hw: {rootfs_readonly: true}
volumes:
  - {name: changes, rootfs_overlay: true, size_mib: 4096, lifetime: boot}
  - {name: containers, guest: /var/lib/terri-containers, size_mib: 8192}
setup:
  network:
    allow: [cdn.alpinelinux.org:443]
  run:
    - apk add podman
    - |
      cat > /home/terri/.config/containers/storage.conf <<'EOF'
      [storage]
      driver = "overlay"
      graphroot = "/var/lib/terri-containers/storage"
      EOF
workload:
  network:
    allow:
      - registry-1.docker.io:443
      - auth.docker.io:443
      - production.cloudflare.docker.com:443
      - production.cloudfront.docker.com:443
```

A `lifetime: box` volume keeps pulled images across restarts. A `lifetime: boot`
volume starts each boot empty. Put the volume outside `/home/terri` to avoid
root-owned parent directories in `terri`'s home.

## WireGuard

Use `wireguard-go` in the guest. Install `wireguard-go`, `wireguard-tools`
and `iproute2` in `setup.run`, with `cdn.alpinelinux.org:443` in
`setup.network.allow`, then create and configure the TUN interface as
guest root (`terra <box> exec --root -- ...`). Start the interface with
`wireguard-go wg0` and configure it with `wg` and `ip`.

Terra's network broker carries the encrypted UDP traffic. Allow the peer's
address and port in `workload.network.allow`. A 1280-byte MTU leaves room for
WireGuard headers within Terra's 4 KiB UDP datagram limit. Use a persistent
keepalive for idle connections.

Keep the peer's outer UDP traffic outside the tunnel routes. For a full tunnel,
start `wireguard-go` in the initial guest network namespace, then move its TUN
interface into a separate workload network namespace and install the default
routes there. The process's UDP sockets remain in the initial namespace.
An ordinary `wg-quick` default-route setup is not covered by this configuration.

The broker checks the VPN peer's address and port. The peer must enforce
access restrictions on destinations inside the tunnel. See
[network security](security.md#network).

## Applying changes

Run `terra dev show --diff` to see which fields changed and which command
can apply the edit. You can do this while the box runs. Use
`terra dev show` to inspect the applied recipe and `terra dev setup --dry-run`
for a full review of the proposal.

Stop the box before applying edits. Both commands read the `dev`
[manifest entry](manifest.md), or `dev.yaml` in a project without a manifest.
If there is no such entry or file, they reuse the saved recipe.

| Change | Command | What happens to your data |
| --- | --- | --- |
| CPU, memory, `hw.rootfs_readonly`, `components`, workload commands, daemons, network or sudo rules | `reconfigure` | Keeps the root and volumes |
| A workload mount's host path or access mode | `reconfigure` | Keeps the same guest mount point |
| Larger root or volume | `reconfigure` | [Grows the image](#resources-and-storage) in place |
| `setup`, `env`, `env_file` path, `workload.workdir`, guest mount paths or their order, volume layout or lifetime | `setup` | Replaces the root and empties all `lifetime: setup` volumes |
| Smaller root or `lifetime: setup` volume | `setup` | Recreates the root and all `lifetime: setup` volumes |

Neither command shrinks a `lifetime: box` volume. Choose a new name to
create a smaller one. You can resize a `lifetime: boot` volume in either
direction with `reconfigure` because each boot creates it afresh.

`reconfigure` requires a finished setup. It runs no VM. Changes take effect
on the next start. If an edit needs a fresh root, Terra names the field and
the setup command and leaves the box unchanged. If growing an image fails,
fix the cause and run `reconfigure` again.

Starting a box uses the applied recipe and ignores later edits to the
project's files.

Comments, formatting and writing out defaults such as `cpus: 2` leave the
effective recipe unchanged. They still change the recipe file's hash. With
nothing to change or approve, `reconfigure` says so and exits without asking.
Workload paths that moved or lost their approval still need approval.

`reconfigure` refuses a box whose `box` or `setup` volume image is missing.
Restore the image, or run `setup`, which creates it empty and also replaces the
root and empties `lifetime: setup` volumes.

Run `setup` with an unchanged recipe when setup has to see a new CPU count or
memory size, changed values in the same `env_file`, changed files or a new
symlink target in a setup mount, or to install fresh packages. Every setup
shows the full recipe, names the volumes it empties and asks for approval. Add
`--dry-run` to check the recipe and see what setup would do without applying
it. Use the printed `--trust-recipe=HASH` and, for a manifest entry,
`--trust-manifest=HASH` to
[approve an unattended rebuild](usage.md#trust-files-in-unattended-runs).

See [usage](usage.md) and [security](security.md) for granting host access.
