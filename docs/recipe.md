# Recipe reference

A recipe is a YAML file that defines a box's resources, host access, network
policy and workload.

`terra <box> setup` builds a fresh guest root filesystem and saves the
approved configuration as the **applied recipe**. The box uses that copy
on subsequent boots. To update it, see [applying changes](#applying-changes).

- Configure [resources and storage](#resources-and-storage), [mounts](#mounts)
  and [network access](#network).
- Set [environment variables](#environment) or reuse YAML values with
  [recipe variables](#variables).
- Define [setup and workload commands](#processes), run [containers](#containers)
  or use [WireGuard](#wireguard).

## Example recipe

In a project without a manifest, name the file after the lowercase box name,
such as `dev.yaml`. A [project manifest](manifest.md) can name an explicit
recipe path. Keep both files outside writable mounts so the guest cannot edit
them. See [where recipes live](security.md#where-recipes-live).

Recipes have a 2 MiB limit, including after YAML alias expansion and variable
substitution. Write each key once per mapping.

An empty recipe gives the box 2 vCPUs, 1024 MiB of RAM, a 512 MiB root
filesystem and an interactive shell. It shares no host directories. Networking
is enabled with an empty allowlist, which blocks external connections.

This example installs Node.js during setup and publishes the app on host
port 3000 when the workload runs.

- Create an empty `./setup` directory in the project directory.
- Put a Node.js project in `./app` with its dependencies already installed
  for Alpine Linux. Its `dev` script must accept `--host` and `--port`.
- Create `~/.config/dev.env` or omit `env_file`.

See [variables](#variables) and [overlay volume](#overlay-volume) for the
other recipe fields.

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
env:
  MODEL: example
env_file: ~/.config/dev.env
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
    ports: ["3000"]
  on_start: [echo ready]
  pre_stop: [echo stopping]
  daemons: []
  sudo: [apk]
  run: exec npm run dev -- --host 0.0.0.0 --port 3000
```

## Resources and storage

- `hw.cpus` and `hw.mem_mib` set the vCPU count and guest RAM. Applied
  changes take effect on the next boot.
- `hw.rootfs_mib` sets the size of the root filesystem. The root image is
  sparse, so it allocates host disk space as the guest writes data.
- `hw.rootfs_readonly: true` makes the root image [read-only](#read-only-root)
  during workload boots.
- `components.memory_mib` sets the per-device limit on Wasm linear memory.
  The default and minimum are 16 MiB. With networking enabled, the vsock
  frontend uses a higher minimum to accommodate its flow table. See
  [security limits](security.md#limits).

### Volumes

`volumes` defines private disks for a box. Each entry needs a `name`, a
`size_mib` of at least 8 and an absolute `guest` mount path below `/`. Use
`rootfs_overlay: true` in place of `guest` for an [overlay volume](#overlay-volume).
A name can use 1–247 ASCII letters, digits, dots, hyphens or underscores.
Names are case-insensitively unique. Trailing dots and Windows device names
such as `CON` are reserved.

| `lifetime` | When Terra creates an empty volume |
| --- | --- |
| `box` (default) | At setup, if the volume has no image yet. Data survives workload boots and later setups. |
| `setup` | On every setup. Data survives workload boots. |
| `boot` | On every boot, including setup and the first boot after a crash. |

Each phase supports up to 32 host mounts and volumes combined on x86-64, or
11 on ARM64. `terra <box> rm` deletes the box's storage, including all its
volumes, and keeps the applied recipe. To remove
images the applied recipe no longer names, run `terra <box> storage prune`.
Renaming a volume creates an empty one and leaves the old image available
until you prune it.

### Resizing images

`terra <box> reconfigure` grows the root image or the image of a `box` or
`setup` volume in place. On the next boot that can write to the image, the
guest expands the filesystem to fill it. If that expansion fails, the boot
fails. To build a larger filesystem for a root that stays read-only on workload
boots, run `terra <box> setup`.

For a smaller root or a smaller `lifetime: setup` volume, run setup to
recreate them. To start with a smaller `lifetime: box` volume, give it a new
name and run setup. A `lifetime: boot` volume can grow or shrink with
`reconfigure` because Terra creates it at the next boot.

### Export and import

After setup or import, stop the box and run `terra <box> storage export FILE`.
The export contains the applied recipe (including inline `env` values), the
root image and each `box` and `setup` volume image named in the recipe.
Supply any `env_file` and host mount contents separately.

`terra <box> storage import FILE` restores the export into a new or stopped
box. Relative host paths in `workload.mounts` and `env_file` resolve against
the destination project. Their targets must exist on that host. See
[export and import](usage.md#export-and-import) for image checks and
approval of the embedded recipe.

Import leaves the box stopped. Run `terra <box>` to boot the imported root
image. A later setup replaces the image and requires the `setup.mounts` host
directories.

### Read-only root

With `hw.rootfs_readonly: true`, setup prepares the root image with write
access. For workload boots, the host attaches the image read-only, which
protects it from writes even by guest root. Package installs and `terra put`
fail with `EROFS` when they write to a read-only path on the root filesystem.

Use an [overlay volume](#overlay-volume) for a writable root during one boot,
or mount a `lifetime: boot` volume at `/home/terri` for a writable home
directory. That volume starts empty at every boot, including setup, so files
that `setup.run` writes to `/home/terri` are lost. `/run` always uses tmpfs in
guest RAM. With a read-only root and no overlay, `/tmp` and `/var/tmp` also use
tmpfs.

#### Overlay volume

A volume with `rootfs_overlay: true` holds a workload boot's writes to the
root filesystem. The root image is the read-only lower layer. The overlay
volume is the writable upper layer.

```yaml
hw: {rootfs_readonly: true}
volumes:
  - {name: changes, rootfs_overlay: true, size_mib: 4096, lifetime: boot}
```

A box can have one overlay volume. Set `hw.rootfs_readonly: true` and
`lifetime: boot`, and omit `guest`. Writes fail with `ENOSPC` when the volume
fills up.

Each workload boot starts with an empty overlay over the root image from
setup. Package installs, changes in `/etc` and other overlay writes last for
that boot. To keep changes across boots, make them in `setup.run` or write
data to a writable host mount or a `lifetime: box` volume. A
`lifetime: setup` volume keeps data until the next setup.

- Renaming a directory from the lower layer fails with `EXDEV`. `mv` falls
  back to copying.
- Modifying a file from the lower layer changes its inode number and splits
  any hard links to it.
- Podman's overlay driver needs a [separate volume for storage](#containers).

## Mounts

`setup.mounts` shares host directories while setup builds the root filesystem.
`workload.mounts` shares directories during workload boots, including for
lifecycle commands and `exec`. To share a directory in both phases, list it
in both sections.

Write each mount as `HOST:GUEST:MODE`. Use `ro` for read-only access or `rw`
for read-write access. `GUEST` is an absolute path below `/` and cannot contain
a colon. Relative host paths start at the project directory. Use `~` for your
home directory or `~/` for a path inside it. A Windows drive letter is part of
`HOST`, as in `C:\src:/src:ro`.

### Path rules

- Within a phase, choose separate guest paths for mounts and volumes so no
  path contains another. The same guest path can appear in both mount lists.
  Use a symlink in a guest-owned directory if a tool needs a different layout.
- Within a phase, choose distinct host directories with no directory nested
  inside another. This applies to both access modes. A writable outer mount
  would let the guest replace an inner source before the next boot.
- Setup checks its host directories even on a dry run. `terra <box> show`
  verifies the applied workload mounts and displays the setup declarations
  even after their directories are gone. Workload boots, import and
  `reconfigure` can proceed without the setup directories.

### File operations

Mounts support file I/O, executable files, `mmap` and relative symlinks.
Paths and symlinks stay within the shared host directory. On Windows hosts,
Terra stores symlinks in the WSL format, which Windows itself cannot follow.
Names containing `\` or `:` can appear in listings, but opening them fails
with `Invalid argument` on every host. Windows interprets those characters as
a path separator or an alternate data stream.

Read-only mounts reject writes and metadata changes. On writable mounts,
`chmod` works on Linux and macOS hosts. On Windows, it maps write bits to a
regular file's read-only attribute. Guest ownership on a mount is synthetic,
so use a volume if you need to change ownership or use extended attributes or
non-UTF-8 names. File locks on mounts are local to the box.

- **File events.** Guest `inotify` reports changes made inside the box.
  Configure file watchers to poll for host edits.
- **Caching.** The guest caches names and attributes for up to one second, and
  also that a name does not exist. Lookups and new opens see host changes within
  that interval. Open or memory-mapped files can keep cached contents.
- **Shutdown.** Terra passes guest writes to the host file as they arrive. At
  shutdown, it waits up to one second per mount to sync open writable files
  to disk. If the sync fails or times out, Terra reports an I/O error and the
  host OS writes the data to disk later.

## Environment

`env` sets literal environment variables for guest processes in both phases.
`terra <box> show` displays applied inline values. Interactive reviews can show
proposed values. Unattended dry runs, unattended approval errors and
`show --diff` redact them. Recipe and manifest hashes cover the values written
in those files.

`env_file` points to a host file of up to 1 MiB. On every boot, Terra reads its
`KEY=VALUE` lines and applies them over `env`. Write one assignment per line
and use lines starting with `#` for comments. Terra skips blank lines and treats
values as text. Use a path relative to the project directory or a leading `~/`
for a path under your home directory. Keep the file outside writable mounts
in both phases. `terra <box> show` omits its contents.

## Variables

`vars` declares YAML values for reuse in a recipe. A box can override those
defaults in [`terra.yaml`](manifest.md).

| Where the placeholder appears | Effect |
| --- | --- |
| `${{ name }}` as the whole value | Preserves the variable's type even when quoted. `cpus: ${{ cpus }}` inserts an integer if the variable holds an integer. |
| `${{ name }}` within text | Inserts a string, number or boolean as text. A null variable inserts empty text. |
| `${{ ...name }}` as a list item | Inserts each item from the variable's list. An empty list adds zero items. `${{ name }}` adds the entire list as one item. |
| `${{ ...name }}:` as a mapping key with no value | Inserts the entries of the variable's mapping. If a spread introduces a duplicate key, the later entry wins. |

Every placeholder must name a declared variable. A placeholder in a key must
be a whole mapping spread. Quote placeholders inside `[ ]` or `{ }`. In the
example, both phases use the shared mount and the Alpine package server.
The workload adds a mount and another allowed destination.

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

Terra parses YAML before inserting variables. Inserted text can contain
quotes, `#`, `: ` or line breaks. Terra substitutes each variable once and
leaves shell expressions such as `${HOME}` alone. To insert a literal `${{`,
put it in a variable value.

Quote values whose spelling matters. With substitution, unquoted `True`, `0x1F`
and `+5` become `true`, `31` and `5`. Quoted values such as `'True'`, `'007'`
and `'3.10'` keep their spelling. Always quote decimals. In a recipe with
variables, Terra refuses an unquoted decimal such as `3.10`, including in the
manifest's `vars`. Fields such as `cpus` require integers. Terra drops null
values and list items during expansion, so a section set to null uses its
defaults.

When Terra expands variables, the applied recipe and storage export contain
the expanded YAML with `vars` and comments removed. Keep secrets in an
`env_file` outside writable mounts.

## Network

`setup.network` and `workload.network` accept the same fields. Each applies
only during its own phase. Both default to enabled networking with an empty
allowlist. Use a [variable](#variables) to share rules between phases.

`enabled: false` disables external networking and the network broker. Guest
loopback and Terra sessions still work. Terra refuses it in a phase that sets
`mode: unrestricted-public` or has entries in `allow`, `hosts` or `ports`.

### Outbound access

- **`mode: allowlist`** permits destinations listed in `allow`. Use a
  hostname, IP address or CIDR range. Add `:PORT` to limit the rule to one
  port, with brackets around an IPv6 address as in `[2001:db8::1]:443`.
  `*.example.com` matches subdomains. Add `example.com` to cover the domain
  itself.
- **`mode: unrestricted-public`** permits public addresses, including public
  addresses on your LAN. The host's own interface addresses, private and
  link-local ranges, and cloud-metadata addresses still need explicit rules.
- **`hosts`** adds local DNS records. To let the guest reach a service on
  host loopback, use `HOST_LOOPBACK` in `allow` or as the address of a `hosts`
  record with a matching `allow` rule. Address ranges such as `0.0.0.0/0`
  leave host loopback closed.

In both modes, Terra drops private, link-local, cloud-metadata and host
interface addresses from DNS answers. An `allow` rule such as `nas.lan:445` is
not enough if the name resolves to one of them. To reach such a host by name,
define the name in `hosts` and list it in `allow`. You can also allow its IP
address and connect to that address.

See [network enforcement](security.md#network) for how destination rules
are checked.

### Published ports

`ports` publishes guest services on host loopback. `"8080"` uses the same port
on both sides. `"3000:80"` maps host port 3000 to guest port 80. TCP is the
default. Add `/udp` for UDP, as in `"5353:53/udp"`. TCP and UDP can share a
host port. Bind the guest service to an address reachable from its network,
such as `0.0.0.0`, so Terra can forward traffic to it.

### Network limits and DNS

- A box supports at most 1024 network flows at once, counting outbound
  flows and published-port traffic together.
- A UDP datagram carries at most 4 KiB.
- In allowlist mode, or with `hosts` records, Terra handles DNS traffic on
  port 53 and rejects `allow` rules that explicitly target that port. Terra's
  resolver returns records for A and AAAA queries and empty answers for other
  types. The host follows CNAMEs. In allowlist mode, add an `allow` rule for
  the name the guest queries.
- In allowlist mode, a successful lookup for an allowed external name allows
  new connections for 60 seconds to the returned addresses on the rule's
  ports. Another lookup renews the window. Open TCP connections continue.
  Terra checks the grant for outbound UDP sends and replies.
- Terra forwards TCP and UDP only, so external `ping` fails.

### Proxies

To filter requests by hostname or keep API keys out of the box, allow only a
proxy and configure guest clients to use it. This recipe gives both phases
access to a proxy on the host's loopback interface.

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
credentials to requests. To add headers to HTTPS requests, configure the
proxy to terminate TLS and install the proxy's CA certificate in the guest.

## Processes

### Setup commands

Setup builds a fresh root filesystem in its own VM with the setup mounts,
volumes and network rules. It runs each `setup.run` command in order as guest
root and prints the output. The `terri` user already exists. A command failure
ends setup. If setup fails while building the root filesystem, run setup
again before starting the workload.

`setup.workdir` defaults to `/`. After attaching mounts and volumes, setup
creates its working directory if needed and enters it. Setup fails if either
operation fails.

### Workload commands

Lifecycle commands, daemons and the workload run in `workload.workdir`, which
defaults to `/home/terri`.

- `workload.on_start` runs shell commands as guest root before the daemons and
  workload start. If a command fails, workload startup fails.
- `workload.daemons` starts background shell commands. A failed daemon restarts
  after one second. A daemon that exits successfully ends.
- `workload.run` runs the main command with `/bin/sh -c`. Leave it unset for
  an interactive `/bin/sh`. Use `exec PROGRAM ...` to deliver stop signals
  directly to the program.
- `workload.pre_stop` runs shell commands as guest root after the workload
  exits and before Terra stops the daemons. Terra reports a failed stop hook
  and continues with the remaining hooks.

Lifecycle output goes to the box's session and can include terminal colors and
progress bars. Each workload boot writes `/terra/README.md` with the guest
user, filesystem, workload, mounts, network policy and environment variable
names. It omits environment values, the host `env_file` path and the setup
section.

### Working directories and users

Use absolute guest paths for both working directories. Setup creates workload
mount points as guest root and gives `terri` ownership of any directories it
creates for `workload.workdir`. Existing directories keep their ownership.
Use `setup.run` to change ownership if the workload needs write access. If a
mount or volume covers the working directory, the directory must exist on the
mounted filesystem or be creatable there.

The workload and daemons run as `terri` (UID 1000) by default. Use
`terra <box> --root` to run them as guest root for that boot. `workload.sudo`
allows `terri` to run specific commands as guest root with any arguments.
List each command by name or path, without arguments, quotes or backslashes.
To run a separate command in a running box, use `terra <box> exec -- CMD`
or `terra <box> exec --root -- CMD` for guest root.

## Containers

Rootless Podman runs as `terri`. The root image includes the user's
subordinate IDs and a `containers.conf`. Install Podman with `apk add podman`
in `setup.run` and allow `cdn.alpinelinux.org:443` in `setup.network.allow`.

Podman stores images under `~/.local/share/containers/storage` by default.
With a writable root, set `hw.rootfs_mib` large enough for those images. With
a read-only root, point `graphroot` in `storage.conf` to a separate writable
volume. Podman's overlay driver needs storage outside the root overlay
filesystem. This recipe installs Podman from Alpine and allows the workload
to pull images from Docker Hub.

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

Use `lifetime: box` to keep pulled images or `lifetime: boot` to start with an
empty image store each boot. Mount the volume outside `/home/terri` so setup
can create the mount's parent directories without adding root-owned
directories to `terri`'s home.

## WireGuard

Install `wireguard-go`, `wireguard-tools` and `iproute2` in `setup.run`, with
`cdn.alpinelinux.org:443` in `setup.network.allow`. As guest root, run
`wireguard-go wg0` to create the TUN interface, then configure it with `wg`
and `ip`. To run those commands from the host, use `terra <box> exec --root -- CMD`.

Allow the peer's address and port in `workload.network.allow`. Terra's
network broker carries the encrypted UDP traffic. An MTU of 1280 bytes
leaves room for WireGuard headers within Terra's 4 KiB UDP datagram limit.
Use a persistent keepalive for idle connections.

Keep the peer's UDP route outside the tunnel. For a full tunnel, start
`wireguard-go` in the initial guest network namespace. Move its TUN interface
into a separate workload network namespace and set the default routes there.
The WireGuard UDP sockets stay in the initial namespace. These steps do not
cover a default route set up by `wg-quick`.

The broker checks the VPN peer's address and port. Set access rules for
destinations inside the tunnel at the peer. See [network security](security.md#network).

## Applying changes

For a box named `dev`, run `terra dev show --diff` to see pending recipe edits
and the command Terra can use to apply them. `terra dev show` displays the
applied recipe. You can run either command while the box is running.

Stop the box before applying the edits. `reconfigure` and `setup` read the
`dev` [manifest entry](manifest.md) or, in a project without a manifest,
`dev.yaml`. Without that entry or file, they reuse the applied recipe when one
exists. A manifest without a `dev` entry also skips an existing `dev.yaml`. If
a manifest entry names a missing file, fix the path or restore the file.

| Change | Command |
| --- | --- |
| vCPUs, guest RAM, `hw.rootfs_readonly` or `components` | `reconfigure` |
| Workload command, hooks, daemons, network or sudo rules | `reconfigure` |
| Host path or access mode of a workload mount | `reconfigure` |
| Larger root image, larger `box` or `setup` volume, or a new size for a `boot` volume | `reconfigure` |
| Any `setup` field, inline `env` values or the `env_file` path | `setup` |
| `workload.workdir` | `setup` |
| Adding, removing or reordering workload mounts, or changing their guest paths | `setup` |
| Adding, removing, renaming or reordering volumes, or changing their guest path, overlay setting or lifetime | `setup` |
| Smaller root or `lifetime: setup` volume | `setup` |

See [resizing images](#resizing-images) for filesystem growth and how to
start with a smaller `lifetime: box` volume.

### Reconfigure in place

`terra dev reconfigure` needs a stopped box with a completed setup or import.
It applies changes without booting a VM and keeps the root and volume data.
The next workload boot uses the new configuration. If an edit needs a fresh
root, Terra reports the affected fields and the setup command before writing
box state. If image growth fails, fix the cause and run `reconfigure` again.

`reconfigure` asks for approval when the recipe changes or a workload mount
or `env_file` path needs approval again. A symlink pointing to a different
target needs a new approval. Edits to comments, formatting or explicit
defaults such as `cpus: 2` change the source file's hash. If the effective
recipe and the approved paths stay the same, `reconfigure` reports that nothing
changed and does not ask.

If a `box` or `setup` volume image is missing, restore the image before
reconfiguring. Setup can create an empty replacement as part of rebuilding
the root filesystem.

### Build a fresh root

`terra dev setup` replaces the root filesystem and empties the declared
`lifetime: setup` volumes. It also applies recipe changes. Run setup again
when its commands need fresh packages, changed files or a new symlink target
in a setup mount, different CPU or RAM settings, or new values from `env_file`.

Every setup requires approval. The review shows the recipe and names the
volumes setup empties. Run `terra dev setup --dry-run` to check the recipe and
preview these effects. To [approve an unattended setup](usage.md#trust-files-in-unattended-runs),
use the reported `--trust-recipe=HASH` and, for a manifest entry,
`--trust-manifest=HASH`.
