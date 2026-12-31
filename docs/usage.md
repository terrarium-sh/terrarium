# Using Terra

Use `terra` to build a Linux virtual machine from a YAML recipe, start it,
run commands and manage its storage.

Terra calls the VM a **box**. The **host** is the machine running Terra.
The **guest** is the Linux system inside the box. Its main command, the
**workload**, defaults to an interactive shell.

For a new box, prepare `dev.yaml` and the `app/` directory as shown in the
[quickstart](../README.md#quickstart). Run these commands on the host from
the directory containing `dev.yaml`. If you've already set up `dev`, skip
the first command.

```sh
terra dev setup
terra dev -d
terra dev exec -- cat /etc/os-release
terra dev stop
```

This builds `dev`, starts it in the background, prints the guest's Linux
distribution and stops the box. You can omit the name when Terra knows
only one box in the project. Use `terra --project DIR` to work in another
project directory.

| Command | When to use it |
| --- | --- |
| `terra dev` | Start the box with its existing root filesystem or reattach to its session. |
| `terra dev show --diff` | Review pending edits without applying them. |
| `terra dev reconfigure` | Apply compatible edits to a stopped box. Keeps the root filesystem and volumes. |
| `terra dev setup` | Build or rebuild the box. **Replaces the root filesystem** and empties `lifetime: setup` volumes. |

See [which changes require setup](recipe.md#applying-changes) and
[how long volume data lasts](recipe.md#volumes).

[Install](#installation-options) · [Review changes](#review-before-applying) ·
[Run commands](#work-with-a-running-box) · [Copy files](#copy-files) ·
[List boxes](#list-boxes) · [Manage storage](#stop-storage-and-removal)

## Common workflows

### A terrarium for agents

Give a research agent read-only access to papers (`./papers:/papers:ro`),
a writable directory for summaries (`./reports:/reports:rw`) and network
access to the APIs it uses.

1. Install the agent and its tools in [`setup.run`](recipe.md#processes).
   Allow their package registries in `setup.network.allow`.
2. Set `workload.run` to start the agent. Add the two directories to
   [`workload.mounts`](recipe.md#mounts) and the API destinations to
   [`workload.network.allow`](recipe.md#network).
3. Save the recipe as `agent.yaml`. Run `terra agent setup` to build the
   box, then `terra agent` to start it.

Point the agent at `/terra/README.md` inside the box. Terra writes this
file each time it starts the workload. It describes the guest user,
filesystem permissions, mounts, workload and network rules. It omits
environment variable values.

`terra agent logs` shows network denials as `egress: blocked` lines. Terra
stops logging them after a fixed number per boot. To start the agent
automatically when the host boots, use the [systemd
unit](../packaging/README.md#running-terra-under-systemd).

### A development VM for coding tools

To run Claude Code, Codex or another coding tool, install it in `setup.run`
and allow its package registries during setup. Give the workload access to
the APIs it calls and mount your source directory at `/work`. Use
`./app:/work:ro` for code review or `./app:/work:rw` to let the tool edit
files. Keep `dev.yaml` outside the writable directory.

For ready-made recipes, see
[terrarium_examples](https://github.com/terrarium-sh/terrarium_examples).

Run `terra dev setup` to build the box, then `terra dev` to start it.
Press `Ctrl-\` to detach and run `terra dev` to rejoin the same session.
Use `terra dev exec -- git status` to check the working tree from the host
if you installed Git and set `workload.workdir` to `/work`.

### Air-gapped machines

Build the box on a connected host with the same CPU architecture as the
offline host. Install dependencies in `setup.run` so the workload and its
startup commands can run offline.

1. On the connected host, set up the box and leave it stopped. Run
   `terra dev storage export dev.terra`.
2. Transfer `dev.terra` and the Terra release archive for the offline host's
   operating system. [Install Terra from the archive](#install-from-an-archive).
3. In the destination project, provide any files referenced by `env_file`
   and directories required by `workload.mounts`. The export excludes these
   host files.
4. Run `terra dev storage import dev.terra`, review the recipe and approve
   the import. Run `terra dev` to boot from the imported root filesystem.

See [export and import](#export-and-import) for details on what the file contains.

### Let an agent build the box

The [`terra-box` skill](../skills/terra-box/SKILL.md) helps an agent write a recipe
from your requirements, check it, set up the box and test it.

Install it in your agent's skills directory. For Claude Code, use
`~/.claude/skills/terra-box`.

```sh
mkdir -p ~/.claude/skills/terra-box
curl -fsSL -o ~/.claude/skills/terra-box/SKILL.md https://raw.githubusercontent.com/terrarium-sh/terrarium/main/skills/terra-box/SKILL.md
```

## Installation options

Use the [installers](../README.md#install) or
[build from source](../README.dev.md). Check the
[platform requirements](../packaging/README.md#platform-requirements) first.

The online installer checks the archive's SHA-256 checksum against the
release's `SHA256SUMS`. If it finds the GitHub CLI (`gh`), it also verifies
the release attestation, and installs nothing if that fails. `gh` needs a login
for the user running the installer, which under `sudo` is root. Run the
installer again to upgrade.

On Linux and macOS, the default destination is `/usr/local/bin`, which
normally requires `sudo`. To install as your own user and use your
`gh` login, choose a writable directory on your `PATH`.

```sh
curl -fsSL https://raw.githubusercontent.com/terrarium-sh/terrarium/main/install.sh | TERRA_INSTALL_DIR="$HOME/.local/bin" sh
```

On Windows, the installer puts `terra.exe` in `%LOCALAPPDATA%\Programs\terra`
and adds that directory to your `PATH`. Open a new terminal after installing.

The installer selects the latest stable release by default. To install a
specific version, replace `x.y.z` below with the version you want.

- **Linux and macOS.** Put the assignment immediately before `sh`, as in
  `| sudo TERRA_VERSION=x.y.z sh`. Use `TERRA_PRERELEASE=1` to include
  prereleases when selecting the latest version.
- **Windows.** In PowerShell, set `$env:TERRA_VERSION="x.y.z"` before
  running the installer. To include prereleases, set `$env:TERRA_PRERELEASE=1`.

### Install from an archive

Download the [release archive](https://github.com/terrarium-sh/terrarium/releases)
for your operating system and CPU architecture. To verify the attestation
with the GitHub CLI, use the archive's filename.

```sh
gh attestation verify terra-x86_64-linux.tar.gz \
  --repo terrarium-sh/terrarium \
  --signer-workflow terrarium-sh/terrarium/.github/workflows/release.yml
```

Each archive includes an offline installer.

**Linux and macOS** — Substitute your archive's name for the Linux x86-64
filename below. To install without root, replace `sudo` with
`TERRA_INSTALL_DIR="$HOME/.local/bin"`.

```sh
mkdir terra && tar -xzf terra-x86_64-linux.tar.gz -C terra
sudo sh terra/install.sh
```

**Windows x86-64 (PowerShell)**

```powershell
mkdir terra
tar -xzf terra-x86_64-pc-windows-msvc.tar.gz -C terra
powershell -ExecutionPolicy Bypass -File terra\install.ps1
```

## Set up and start

### Choose the recipe

For a new box, save the recipe as `dev.yaml` and run `terra dev setup`.
Use the lowercase box name as the filename. To choose another path or share
a recipe between boxes, add a [project manifest](manifest.md).

Terra uses the same lookup rules for `setup`, `reconfigure` and `show --diff`.

| Project files | Where Terra looks for `dev` |
| --- | --- |
| No `terra.yaml` | `dev.yaml` in the project directory |
| `terra.yaml` has a `dev` entry | The path in that entry, with its variable overrides |
| `terra.yaml` has no `dev` entry | The saved recipe, even if `dev.yaml` exists |

If there is no manifest and no `dev.yaml`, Terra also looks for a saved
recipe. It tells you when it uses that copy and fails if there is none.
A broken manifest or a missing file named by an entry is an error.

During setup, Terra runs `setup.run` in a VM with the setup mounts, network
rules and volumes. It saves a copy of the recipe with variables filled in.
This **applied recipe** controls subsequent boots. Editing the source file
alone leaves the box unchanged.

### Review before applying

You can review edits while the box runs. Stop it before applying them.

| Command | What it shows | Inline `env` values |
| --- | --- | --- |
| `terra dev show` | The applied recipe and notes about host paths | Visible |
| `terra dev show --diff` | Changed fields, which command to run and the approval flags | Hidden |
| `terra dev setup --dry-run` | The proposed recipe, setup checks and approval flags | Hidden without a terminal |

Before the first setup, use **`setup --dry-run`**. It checks the recipe
and host paths without prompting or changing the box. On success it prints
the approval flags and hashes to stderr and exits with status `0`. Invalid
recipes and mismatched hashes fail even on a dry run.

Once the box has an applied recipe, use **`show`** to inspect it even if the
project files are broken. It fails if a workload mount or the `env_file` is
missing or no longer resolves to the approved path. It prints host paths as
written and notes where symlinks lead. Omitted fields use their defaults. All
three commands omit the contents of `env_file`.

Use **`show --diff`** to compare the applied and proposed recipes after
variable expansion and default values. A change looks like `hw.cpus: 2 -> 1`.
The comparison excludes symlink targets, files in mounted directories and
`env_file` contents. If an approved workload path now resolves elsewhere,
the box refuses to start until you approve the new target with `reconfigure`.

For scripts, `show --json` returns `recipe` and `notes`. The output of
`show --diff --json` includes the following fields.

| Field | Meaning |
| --- | --- |
| `action` | `none`, `reconfigure` or `setup` |
| `changes` | A list of changes, each with `field`, `before` and `after` |
| `advice` | The recommended next step |
| `recipe_hash`, `manifest_hash` | SHA-256 hashes for approval. The manifest hash appears only when a manifest entry selects the recipe. |

### Trust files in unattended runs

By default, `setup` asks for approval on every run. `reconfigure` asks
when the recipe or approved host paths change. Without a terminal, Terra
refuses an operation that needs approval unless you supply the trust flags.

For a standalone recipe, review the dry run and replace `HASH` with the
printed recipe hash. Use the same flag with `reconfigure` for an in-place
change.

```sh
terra dev setup --dry-run
terra dev setup --trust-recipe=HASH
```

| Recipe source | Flags for unattended approval |
| --- | --- |
| Standalone file or saved copy | `--trust-recipe=HASH` |
| [Manifest entry](manifest.md#unattended-setup) | `--trust-recipe=HASH` and `--trust-manifest=HASH` |

Each hash covers the exact bytes of the file Terra reads, including
comments and formatting. For a manifest entry, Terra checks the recipe
before variable expansion and the **entire** `terra.yaml`. With only
`--trust-recipe`, a manifest entry still needs approval. A flag without
`=HASH` trusts the corresponding file as it exists at the time of the run.

Without a terminal, a recipe review hides inline `env` values. Check them in
the source. Expanded variables in commands and paths remain visible. Keep
secrets in an `env_file`.

**Every approved `setup` rebuilds the root filesystem, even with unchanged hashes.**
[Export the stopped box](#export-and-import) first if you need a backup.
If the setup VM fails, the box remains in `needs_setup`.

**Check host paths in each project.** Relative paths in the recipe start at
the project directory. Terra checks resolved paths separately from the file
hashes. See [what the hashes cover](security.md#where-recipes-live).

### Setup timeouts and errors

All timeout options take a duration with units, such as `30s`, `5m` or `500ms`.

Setup has no time limit by default. Pass a positive duration to `--timeout`.
For example, `terra <box> setup --timeout 30m` gives boot and `setup.run` a
total of 30 minutes. The timer starts at VM launch, after approval. A timeout
stops the setup VM and leaves the box in `needs_setup`.

If the setup console fails to open, check the host log with `terra <box> logs`.
If the guest cannot mount a share or volume or enter `setup.workdir`, the
console shows the path and the reason. To read the error later, run
`terra <box> logs --diagnostics`.

### Start or attach

`terra <box>` boots a stopped box and attaches to its workload. If the box
is running, the same command joins its existing terminal session. Terra's
**guest agent** is the system process inside the VM that starts the workload
and handles commands from the host.

- `--root` runs the workload and daemons as root inside the guest for this boot.
- `-d` starts the box in the background. It returns when Terra's guest agent
  is ready, which can be before `workload.on_start` finishes. If the box
  is already running, the command succeeds without attaching.
- `--foreground` keeps the CLI running until the VM exits so a service
  manager such as systemd can track it.

Without a terminal, use `-d` or `--foreground` to start the box. A plain
`terra <box>` exits with status `125` if the box is already running and
there is no terminal to attach.

All attached clients share one session. Press `Ctrl-\` to detach and leave
the workload running. Run `terra <box> sessions` to list clients and their
IDs. Use `terra <box> detach ID` to disconnect one client or
`terra <box> detach --all` to disconnect everyone.

For browser access on a Linux host, run `ttyd -W -i lo terra dev` with
[ttyd](https://github.com/tsl0922/ttyd) installed. Open `http://localhost:7681`.
Each tab can read and write the same session.

## Work with a running box

Run these commands from a host terminal. `exec` starts a separate process
alongside the workload. Everything after `--` is the guest command and its
arguments.

| Command | What it does |
| --- | --- |
| `terra dev exec -- npm test` | Run the project's tests in the guest |
| `terra dev exec --root -- id` | Run just this command as guest root |
| `terra dev put ./build.sh /tmp/` | Copy a script from the host to `/tmp/build.sh` in the guest |
| `terra dev get /tmp/report.pdf .` | Copy the guest's report to the current host directory |
| `terra dev logs -f` | Follow the host log, including network denials |
| `terra dev logs --diagnostics` | Read guest diagnostics |

Attach to the session with `terra dev` to see workload output. If a boot
fails, Terra reports the paths to the host log, guest diagnostics and
`launcher.log`.

Use `--agent-timeout 5s` to bound the wait for the guest agent when
attaching, running `exec`, copying files, listing sessions or detaching
clients. By default, Terra waits while the box runs. `--agent-timeout 0s`
times out immediately. The limit covers connecting and waiting for the
agent's handshake. New VM boots have a separate agent readiness deadline.

### Copy files

`put HOST_FILE GUEST_PATH` copies one file into a running box.
`get GUEST_PATH HOST_PATH` copies one out. Use absolute paths in the guest.
A file can be at most 16 GiB. Use [mounts](recipe.md#mounts) to share
directories or work on the same files from both sides.

- If the destination is a directory, Terra uses the source filename. A path
  ending in `/` must name an existing directory. Terra never creates missing
  directories.
- For `get`, specify the full destination filename if the source name contains
  `:` or `\`, or if the host filesystem cannot store the name.
- Terra copies the contents and executable bit. The destination mode is
  `0755` for executables or `0644` otherwise, subject to the receiver's umask.
  Windows hosts do not preserve the executable bit and send files as `0644`.
- Guest access uses the workload user's permissions. Pass `--root` to copy as
  guest root.
- The source and any existing destination file must be regular files. Terra
  rejects symlinks to files but follows symlinks to directories, including
  parent directories such as `/tmp` on macOS.
- Terra writes a temporary file beside the destination and renames it into
  place once the transfer is complete. If Terra detects that the source
  changed during the copy, it aborts the transfer. A failed copy leaves the
  destination unchanged.

## Network access

Set network access separately for installation (`setup.network`) and
normal boots (`workload.network`). Both phases deny external access by default.

- Use `allow` for outbound connections from the guest. For example, grant
  `cdn.alpinelinux.org:443` during setup to install Alpine packages.
- Use `ports` to publish a guest service on the host's loopback interface.
- Use `enabled: false` to limit the phase to guest-local networking.
  Guest loopback and `terra` commands still work.

See the [network options](recipe.md#network) and
[how Terra enforces network rules](security.md#network).

## List boxes

`terra ls` (or `terra ps`) lists the project's boxes. Use `--all` to list
boxes across every project. If `terra` cannot read a box's state, `ls` skips
the box, reports the error on stderr and exits nonzero.

```sh
terra ls --state running --quiet
terra ls --state needs_setup,not_created
terra ls --all --state running --json
```

| State | Meaning |
| --- | --- |
| `running` | The workload VM is running. |
| `busy` | Another command holds the box, for example during review or export. Wait for it to finish. |
| `setting_up` | Setup is in progress. |
| `stopped` | The box is ready to start. |
| `needs_setup` | A root filesystem exists without a valid setup marker. |
| `not_created` | The box has no root filesystem. |
| `gone` | The box is inactive and its project directory is missing. |

For `needs_setup`, run [setup](#set-up-and-start) again. If an import was
interrupted, [import](#export-and-import) again.

Repeat `--state` or separate states with commas to match any of them.

- Filters work with every format, including `--json` and `--tsv`. No match
  prints nothing, or `[]` for JSON.
- `-q` (`--quiet`) prints one name per line and cannot be combined with JSON or
  TSV. With `--all`, names can repeat across projects. Use JSON or TSV to see
  each project's path.

## Startup commands

Run `setup` once when you create the box. In a startup script, use
`terra dev -d` to start it with the applied recipe. For a service, use
`terra dev --foreground` as the [systemd unit](../packaging/README.md) does.
Keep `setup` out of the startup command because it rebuilds the root
filesystem on every run.

Each boot uses the kernel and agent bundled with the CLI. After updating
Terra, stop and start the box to load them. Guest package updates leave
the kernel unchanged.

## Stop, storage and removal

`terra <box> stop` runs `workload.pre_stop` during shutdown.
Terra waits up to `65s` for a graceful shutdown by default. Use `-t` or
`--timeout` to set the wait, as in `terra <box> stop -t 30s`. Use `0s`
to skip the graceful-stop wait.

### Inspect storage

`terra <box> storage show` lists the box state and each disk image's
configured capacity and actual disk usage. It also identifies unused
volume images. Add `--json` for scripts.

Removing a volume from the recipe leaves its image on disk.
`terra <box> storage prune` deletes the images the applied recipe no longer
names, including their data.

Terra stores box state under `~/.terra/box/<project-slug>/<box>/`. The slug
starts with `t-` followed by a hash of the project path.

On hosts that support sparse files, Terra can return freed disk space to
the host without reducing the guest's configured capacity.

Read the [security model](security.md) before using mounts, public network
access, or files from a guest on the host.

### Export and import

To copy a box, stop it after a successful setup. Export it on the source
host, then import the file in the destination project.

```sh
terra dev storage export dev.terra
```

The export contains the applied recipe, the root filesystem and the images
for volumes with `lifetime: box` or `lifetime: setup`. Terra refuses to
export a missing or empty image. **The export includes inline `env` values.**
Mounted host directories and the contents of `env_file` stay on the source
host. Provide them at the paths the recipe expects in the destination project.

**Import only files you trust.** Import replaces the applied recipe and
the corresponding disk images in a stopped box. You can also import into
a new box. Review the embedded recipe before approving it.

```sh
terra dev storage import dev.terra
terra dev
```

Without a terminal, an unapproved import prints the recipe with inline
`env` values hidden, prints `--trust-recipe=HASH` and stops. That hash covers
only the embedded recipe. It provides no assurance about the disk images.
Import uses no project manifest.

The imported box stays stopped until you start it. If host paths move
later, approve their new targets with `terra <box> reconfigure`. Running
`setup` would replace the imported root filesystem.

Terra rejects missing, empty, duplicate or unexpected images. If unpacking
fails, an existing box stays intact. If Terra stops partway through replacing
the files, the box cannot start. Repeat the import to finish restoring it.

### Remove a box

`terra <box> rm` deletes storage, logs and sockets. It keeps the applied
recipe so you can set the box up again. Add `--purge` to delete that copy too.
Use `--force` to stop a running box before removal. Terra tries a graceful
shutdown first, with the same `-t` and `--timeout` options as `stop`. If the VM
cannot be stopped, or another command holds the box, nothing is removed.
To remove a box from another project, run
`terra --project ~/old/app dev rm --purge`.

### Clean up missing projects

Preview the affected boxes with `terra ls --all --state gone`. **Check that
all project drives are mounted.** A project on an unmounted drive can count
as `gone`.

`terra prune` asks for confirmation, then removes all `gone` boxes and their
applied recipes across projects. Limit the scope with `--project DIR`.
Use `--yes` to skip confirmation or run without a terminal. If Terra cannot
read a box's state, it skips that box, reports the error on stderr and exits
nonzero after processing the others.
