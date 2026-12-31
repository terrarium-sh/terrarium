# Using Terra

A **box** is a lightweight Linux virtual machine. Its **recipe** defines how
to set it up and what to run. The **workload** is the main command in the box,
which defaults to an interactive shell.

Run `terra` from the project directory. Put the box name before the command.
If the project has only one box, you can omit its name.

```sh
terra dev setup          # Create dev from dev.yaml
terra dev -d             # Start the box in the background
terra dev exec -- npm test
terra dev stop
```

Box `dev` reads its recipe from `dev.yaml` in the project directory, or from
the `dev` entry if the project has a [manifest](manifest.md). See the
[quickstart](../README.md#quickstart) for a complete Node.js recipe.

Use `--project DIR` to work in another project. By default, `ls` lists the
current project's boxes and `prune` checks every project.

## Common workflows

### A terrarium for agents

Choose what the agent needs for its task. For example, a research agent
could read papers from a read-only mount (`./papers:/papers:ro`), save
summaries to a writable mount (`./reports:/reports:rw`) and connect only
to the APIs it uses. The box keeps its tools and data across restarts by
default.

1. Install the agent and its tools in [`setup.run`](recipe.md#processes).
   Allow their package registries in `setup.network.allow`.
2. Set `workload.run` to start the agent.
3. Share only the directories the agent needs. To transfer individual files,
   use `terra <box> put` and `terra <box> get`.
4. List the destinations the agent needs at runtime in
   [`workload.network.allow`](recipe.md#network).
5. Point the agent at `/terra/README.md` inside the box. Terra writes this
   file at each workload boot. It describes the guest user, filesystem
   permissions, mounts, workload and network rules. Environment variable
   values are hidden.

Save the recipe as `agent.yaml`. Run `terra agent setup` to build the box, then
`terra agent` to start it.

`terra <box> logs` shows network denials as `egress: blocked` lines. To keep
the agent running across host restarts, use the
[systemd unit](../packaging/README.md#running-terra-under-systemd).

### A development VM for coding tools

Run Claude Code, Codex or your own tools in a box with access to your project.
Install the tools in `setup.run` and allow their package registries in
`setup.network.allow`. Add the project to [`workload.mounts`](recipe.md#mounts).
Use `:ro` for read-only mounts and allow the APIs the tools call in
`workload.network.allow`.

For ready-made recipes, see
[terrarium_examples](https://github.com/terrarium-sh/terrarium_examples).

Run `terra dev setup` to build the box, then `terra dev` to start it.
Press `Ctrl-\` to detach, run `terra dev` to rejoin, or use `terra dev exec`
for one-off commands.

### Air-gapped machines

Install everything the box needs in `setup.run` so `workload.on_start` can
run offline. Both hosts must use the same CPU architecture.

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
[platform requirements](../packaging/README.md) first.

The installer verifies the release checksum. If the GitHub CLI is installed,
it also verifies the GitHub attestation. Run the installer again to upgrade.

On Linux and macOS, the installer writes to `/usr/local/bin`, which normally
needs `sudo`. To install without root, choose a directory on your `PATH`.

```sh
curl -fsSL https://raw.githubusercontent.com/terrarium-sh/terrarium/main/install.sh | TERRA_INSTALL_DIR="$HOME/.local/bin" sh
```

If you have the GitHub CLI, install this way too. It verifies the attestation
with your login, while under `sudo` it needs a login for root.

To select a release, set one of these environment variables. Replace `x.y.z`
with the version you want. On Linux and macOS, put it before `sh`, as in
`| sudo TERRA_VERSION=x.y.z sh`, because `sudo` drops exported variables. On
Windows, set it before running the installer.

| Release | Linux and macOS | Windows PowerShell |
| --- | --- | --- |
| Specific version | `TERRA_VERSION=x.y.z` | `$env:TERRA_VERSION="x.y.z"` |
| Include prereleases | `TERRA_PRERELEASE=1` | `$env:TERRA_PRERELEASE=1` |

On Windows, the installer puts `terra.exe` in `%LOCALAPPDATA%\Programs\terra`
and adds that directory to your `PATH`. Open a new terminal after installing.

Verify a downloaded archive with the GitHub CLI.

```sh
gh attestation verify terra-x86_64-linux.tar.gz --repo terrarium-sh/terrarium
```

### Install from an archive

Each release archive includes an offline installer. Extract the archive and
run the installer it contains. To install without root, replace `sudo` with
`TERRA_INSTALL_DIR="$HOME/.local/bin"`.

```sh
mkdir terra && tar -xzf terra-x86_64-linux.tar.gz -C terra
sudo sh terra/install.sh
```

```powershell
mkdir terra; tar -xzf terra-x86_64-pc-windows-msvc.tar.gz -C terra
powershell -ExecutionPolicy Bypass -File terra\install.ps1
```

## Set up and start

### Choose the recipe

| Project | Command | Recipe Terra reads |
| --- | --- | --- |
| `terra.yaml` declares `dev` | `terra dev setup` | The recipe at the entry's exact path, with any variable overrides |
| No manifest | `terra dev setup` | `dev.yaml` in the project directory |
| Set-up box with no such entry or file | `terra dev setup` | The box's saved recipe, and Terra says so |

Pass the box name to commands. For automatic lookup, use the lowercase box
name and `.yaml` extension. Declare other paths in `terra.yaml`.
To address a box of another directory, pass `--project DIR`.

`reconfigure` and `show --diff` read the same source as `setup`. Starting a box
uses the saved copy, called the **applied recipe**, and ignores later edits to
the project's files.

- `setup` builds a new root filesystem every time and runs `setup.run` in an
  isolated VM with `setup.mounts` and the box's volumes. It empties
  `lifetime: setup` volumes and keeps `box` volumes.
- `reconfigure` applies changes that need no new root, such as CPU, memory or
  `workload.network`, and keeps the root and volumes.

See [applying changes](recipe.md#applying-changes) for what each applies.
Without trust flags, both show the full effective recipe with its warnings and
ask for approval. `setup` always asks. If nothing changed, `reconfigure` exits
without asking.

### Review before applying

You can review changes while the box runs. Stop it before applying them.

| Command | What it shows |
| --- | --- |
| `terra dev show` | The applied recipe and notes |
| `terra dev show --diff` | Changed fields, how to apply the edit and the proposed trust flags |
| `terra dev setup --dry-run` | The proposed recipe, setup checks and trust flags, including for a new box |

`show` displays the saved recipe even if the project's manifest or recipe
is broken. It verifies the applied workload mounts and `env_file` path.
The output includes inline `env` values and omits `env_file` contents.
Host paths appear as written, with symlink redirects in the notes. Add
`--json` for `recipe` and `notes`. Omitted recipe fields use their defaults.

`show --diff` compares normalized recipes, hides inline `env` values and
prints `--trust-recipe=HASH` plus `--trust-manifest=HASH` when a manifest
entry supplies the recipe. A field change looks like `hw.cpus: 2 -> 1`.
`show --diff --json` returns `action` (`none`, `reconfigure` or `setup`),
`changes` (each with `field`, `before` and `after`), `advice`, `recipe_hash`
and, when applicable, `manifest_hash`. The comparison covers the recipes only.
It leaves out symlink targets and the contents of mounted directories and
`env_file`. If an approved workload path moved, the box refuses to start until
`reconfigure` approves the new target.

Both `show` views require an applied recipe. `setup --dry-run` works before
the first setup. It checks the recipe and host paths without asking for
approval or changing box state. When the checks pass, it prints the
applicable trust flags with hashes on stderr and exits `0`, including in CI.
Validation errors and mismatched hashes fail even on a dry run.

### Trust files in unattended runs

`setup` and `reconfigure` accept `--trust-recipe[=HASH]` and
`--trust-manifest[=HASH]`. Each hash is the SHA-256 of the exact file bytes,
including comments and formatting. A bare flag trusts the corresponding
file Terra reads on that run. `--trust-manifest` requires `--trust-recipe`
and a selected entry in `terra.yaml`. For a standalone recipe, use only
`--trust-recipe`. When Terra falls back to the saved recipe, supply its hash
with `--trust-recipe`.

After reviewing a standalone recipe, copy the printed flag to approve setup.

```sh
terra dev setup --dry-run
terra dev setup --trust-recipe=HASH
```

When a manifest entry supplies the recipe, pass both flags printed by the dry
run. With `--trust-recipe` alone, Terra still asks for approval. Without a
terminal, it refuses any operation that needs approval. See the
[manifest example](manifest.md).

Without a terminal, a recipe review hides inline `env` values. Check them in
the source. Expanded variables in commands and paths remain visible. Keep
secrets in an `env_file`.

**Every `setup` rebuilds the root, even with the same hashes.** A failed
rebuild leaves the box in `needs_setup`. [Export the stopped box](#export-and-import)
first if you need a backup.

**Check host paths in each project.** Relative paths in the recipe start at
the project directory. Terra checks resolved paths separately from the file
hashes. See [what the hashes cover](security.md#where-recipes-live).

### Setup timeouts and errors

All timeout options take a duration with units, such as `30s`, `5m` or `500ms`.

Setup has no time limit by default. Pass a positive duration to `--timeout`.
For example, `terra <box> setup --timeout 30m` gives boot and `setup.run` a
total of 30 minutes. The timer starts at VM launch, after approval. A timeout
stops the setup VM and leaves the box in `needs_setup`.

If the setup VM fails to open its console, check the host log with
`terra <box> logs`. If it cannot mount a share or volume or enter `setup.workdir`, the
setup console shows the path and reason. To read the error later, run
`terra <box> logs --diagnostics`.

### Start or attach

`terra <box>` starts the workload or attaches to a running box.

- `--root` runs that boot's workload and daemons as guest root.
- `-d` returns when the guest agent is ready. It does not wait for
  `workload.on_start` to finish.
- `--foreground` keeps the CLI running until the VM exits. Use it with a
  service manager such as systemd.

Without a terminal, a start needs `-d` or `--foreground`.

The workload has one shared session. Press `Ctrl-\` to detach while it keeps
running, then run `terra <box>` to rejoin. Use `terra <box> sessions` to list
attached clients. Use `terra <box> detach ID` or `terra <box> detach --all` to
disconnect clients.

For browser access on a Linux host, run `ttyd -W -i lo terra dev` with
[ttyd](https://github.com/tsl0922/ttyd) installed. Open `http://localhost:7681`.
Each tab can read and write the same session.

## Work with a running box

```sh
terra dev exec -- npm test
terra dev exec --root -- id
terra dev put ./build.sh /tmp/
terra dev get /tmp/report.pdf .
terra dev logs -f
```

- `exec` runs a command alongside the workload. `--root` runs that command as
  guest root.
- `put` and `get` copy one file into or out of the box. [Copy files](#copy-files)
- `logs` shows the host log. Use `logs --diagnostics` for guest diagnostics.
  A failed boot names both and `launcher.log` in the box directory. Attach to
  the session to see workload output.

Use `--agent-timeout 5s` to bound the wait for the guest agent when
attaching, running `exec`, copying files, listing sessions or detaching
clients. By default, Terra waits while the box runs. `--agent-timeout 0s`
times out immediately. The limit covers connecting and waiting for the
agent's handshake. New VM boots have a separate agent readiness deadline.

### Copy files

`put HOST_FILE GUEST_PATH` copies one file into a running box, and
`get GUEST_PATH HOST_PATH` copies one out. Guest paths are absolute.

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
- The source and destination files must be regular files. Terra rejects
  symlinks to files but follows symlinks to directories, including parent
  directories such as `/tmp` on macOS.
- Terra writes a temporary file beside the destination and renames it into
  place when the copy finishes. If the source changes during the copy, the
  operation fails. A failed copy leaves the destination unchanged.
- A file can be at most 16 GiB. Use [mounts](recipe.md#mounts) for directories
  or files you need to keep in sync.

## Network access

`setup.network` sets the rules for the setup VM. `workload.network` sets the
rules for every other boot. `allow` grants access to external destinations
and `ports` publishes guest services on host loopback. `enabled: false` limits
that phase to guest-local networking, including loopback, while `terra`
commands keep working. See the [recipe reference](recipe.md#network) and
[security model](security.md#network).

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

Run `setup` once for a new box. **Every setup replaces the root filesystem
and empties `lifetime: setup` volumes.** In a script or service, start the
box directly to use its applied recipe, as the
[systemd unit](../packaging/README.md) does. Review and apply edits yourself.

Each boot uses the kernel and agent bundled with the CLI. After updating
Terra, stop and start the box to load them. Guest package updates leave
the kernel unchanged.

## Stop, storage and removal

`terra <box> stop` runs `workload.pre_stop` during shutdown.
Terra waits up to `65s` for a graceful shutdown by default. Use `-t` or
`--timeout` to set the wait, as in `terra <box> stop -t 30s`. Use `0s`
to skip the graceful-stop wait.

### Inspect storage

`terra <box> storage show` lists the box state, root filesystem and volumes.
`terra <box> storage prune` deletes volume images the recipe no longer names,
including their data.

Terra stores box state under `~/.terra/box/<project-slug>/<box>/`. The slug
starts with `t-` followed by a hash of the project path.

On hosts that support sparse files, deleting files in the box gives space back
to the host. The guest keeps its full configured capacity.

Read the [security model](security.md) before using mounts, public network
access, or files from a guest on the host.

### Export and import

`terra <box> storage export FILE` exports a stopped box after setup. The file
contains the applied recipe, root filesystem and the `box` and `setup` volume
images. If an image is missing or empty, Terra refuses the export.
**The export includes inline `env` values.** Supply any `env_file` separately.

`terra <box> storage import FILE` restores an export to a new or stopped box.
Make sure `workload.mounts` and `env_file` paths exist in the destination
project. Every import requires recipe approval. Without a terminal, Terra
refuses an unapproved import and prints the recipe and `--trust-recipe=HASH`
with inline `env` values hidden. Review the recipe before passing that flag.
The hash covers the recipe bytes embedded in the export. Import uses only
`--trust-recipe`.

Run `terra <box>` to start the imported box. If host paths move, approve them
with `terra <box> reconfigure`, which keeps the imported root. `setup` replaces
that root.

The file must hold exactly the images its recipe names. Terra refuses an import
with missing, empty, duplicate or unexpected images. If unpacking fails, the existing
box stays intact. If Terra is killed while it moves the unpacked files into
place, the box cannot start. Run the import again.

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
