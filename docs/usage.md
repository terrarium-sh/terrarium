# Using Terra

A **box** is a lightweight Linux virtual machine. Its **recipe** defines how
to set it up and what to run. The **workload** is the main command in the box,
which defaults to an interactive shell.

Run `terra` from the project directory. Put the box name before the command.
If the project has only one box, you can omit its name.

```sh
terra ./dev.yaml setup   # Create dev from a standalone recipe
terra dev -d             # Start the box in the background
terra dev exec -- npm test
terra dev stop
```

If your project has a [manifest](manifest.md), use `terra dev setup` to read
the `dev` entry from `terra.yaml`. See the [quickstart](../README.md#quickstart)
for a complete Node.js recipe.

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

Run `terra ./agent.yaml setup` to build the box, then `terra agent` to start it.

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

Run `terra ./dev.yaml setup` to build the box, then `terra dev` to start it.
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

To select a release, set one of these environment variables before running
the installer. Replace `x.y.z` with the version you want.

| Release | Linux and macOS | Windows PowerShell |
| --- | --- | --- |
| Specific version | `export TERRA_VERSION=x.y.z` | `$env:TERRA_VERSION="x.y.z"` |
| Include prereleases | `export TERRA_PRERELEASE=1` | `$env:TERRA_PRERELEASE=1` |

On Windows, the installer puts `terra.exe` in `%LOCALAPPDATA%\Programs\terra`
and adds that directory to your `PATH`. Open a new terminal after installing.

Verify a downloaded archive with the GitHub CLI.

```sh
gh attestation verify terra-x86_64-linux.tar.gz --repo terrarium-sh/terrarium
```

### Install from an archive

Each release archive includes an offline installer. Extract the archive and
run the installer it contains.

```sh
mkdir terra && tar -xzf terra-x86_64-linux.tar.gz -C terra
sh terra/install.sh
```

```powershell
mkdir terra; tar -xzf terra-x86_64-pc-windows-msvc.tar.gz -C terra
powershell -ExecutionPolicy Bypass -File terra\install.ps1
```

## Set up and start

### Choose the recipe

| Project | Command | Recipe Terra reads |
| --- | --- | --- |
| `terra.yaml` declares `dev` | `terra dev setup` | The entry's recipe with any variable overrides |
| No manifest | `terra ./dev.yaml setup` | The file at that path |
| Existing box without a manifest entry | `terra dev setup` | The recipe already applied to the box |

`reconfigure` reads the same source as `setup`. To apply edits, stop the
box and pass the manifest entry's name or, without a manifest, the recipe
path. Starting the box uses the saved copy, called the **applied recipe**.

- `setup` builds a new root filesystem every time and runs `setup.run` in an
  isolated VM with `setup.mounts` and the box's volumes. It empties
  `lifetime: setup` volumes and keeps `box` volumes.
- `reconfigure` applies changes that need no new root, such as CPU, memory or
  `workload.network`, and keeps the root and volumes.

See [applying changes](recipe.md#applying-changes) for what each applies. Both
show a new or changed recipe and ask for approval. `setup` also asks before it
replaces a finished root.

### Review before applying

`terra <box> show` displays the applied recipe and its review hash. For a new
box or a recipe path, it shows the proposed recipe. YAML and JSON output
include inline `env` values and omit `env_file` contents. Host paths appear
as written. The notes list symlink redirects covered by the hash.
`show --json` returns `recipe`, `notes` and `review_hash`. Omitted recipe
fields use their defaults.

Use `setup --dry-run` to check the proposed recipe without applying it or
building the root filesystem. A successful dry run prints the review hash.
For example, to review and apply the `dev` entry in `terra.yaml`, run the
first command in a terminal and replace `HASH` with the value you reviewed.

```sh
terra dev setup --dry-run
terra dev setup --trust-recipe=HASH
```

Without a terminal, `setup`, `reconfigure` and dry runs refuse wherever they
would ask, and print the recipe and hash with inline `env` values hidden.
Review those values in a terminal. You can pass `--trust-recipe=HASH` to any of
them. Terra checks the hash even for an unchanged recipe. A successful dry run
with a hash confirms the proposed recipe matches it, even for a new box.
To review changes in place, run `reconfigure` in a terminal and check the
proposal before answering. Press Enter to decline. This works even if the
setup mount directories are no longer available.

**Check host paths in each project.** A review hash can match even when
host paths differ. Relative paths in the recipe start at the project
directory. Check
[what the review covers](security.md#where-recipes-live) before reusing a hash
elsewhere. Bare `--trust-recipe` approves whatever recipe Terra reads. Use it
only for a trusted recipe that cannot have changed since review.

### Setup timeouts and errors

Setup has no time limit by default. Pass a positive duration to `--timeout`.
For example, `terra <box> setup --timeout 30m` gives boot and `setup.run` a
total of 30 minutes. The timer starts at VM launch, after approval. A timeout
stops the setup VM and leaves the box in `needs_setup`.

If the setup VM cannot mount a share or volume or enter `setup.workdir`, the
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
  Both are replayed after a failed boot. Attach to the session to see workload
  output.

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
| `setting_up` | Setup is in progress. |
| `stopped` | The box is ready to start. |
| `needs_setup` | A root filesystem exists, but its setup did not finish. |
| `not_created` | The box has no root filesystem. |
| `gone` | The box is inactive and its project directory is missing. |

For `needs_setup`, run [setup](#set-up-and-start) again.

Repeat `--state` or separate states with commas to match any of them.

- Filters work with every format, including `--json` and `--tsv`. No match
  prints nothing, or `[]` for JSON.
- `-q` (`--quiet`) prints one name per line and cannot be combined with JSON or
  TSV. With `--all`, names can repeat across projects. Use JSON or TSV to see
  each project's path.

## Startup commands

Run `setup` once for a new box. **Every setup replaces the root filesystem
and empties `lifetime: setup` volumes.** In a script or service, start the
box directly to use its saved recipe. To apply edits at startup, run
`reconfigure` first, as in the [systemd unit](../packaging/README.md).

Each boot uses the kernel and agent bundled with the CLI. After updating
Terra, stop and start the box to load them. Guest package updates leave
the kernel unchanged.

## Stop, storage and removal

`terra <box> stop` runs `workload.pre_stop` during shutdown.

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
images.
**The export includes inline `env` values.** Supply any `env_file` separately.

`terra <box> storage import FILE` restores an export to a new or stopped box.
Make sure `workload.mounts` and `env_file` paths exist in the destination
project. Every import requires recipe approval. Without a terminal, Terra
refuses the import and prints the recipe and review hash with inline `env`
values hidden. Review the recipe before passing `--trust-recipe=HASH`.

Run `terra <box>` to start the imported box. If host paths move, approve them
with `terra <box> reconfigure`, which keeps the imported root. `setup` replaces
that root, and the first one asks for approval of the setup network, commands
and local setup mount targets.

If unpacking fails, the existing box stays intact. If replacement is
interrupted, the next command that locks the box retries the replacement.

### Remove a box

`terra <box> rm` deletes storage, logs and sockets. It keeps the applied
recipe so you can set the box up again. Add `--purge` to delete that copy too.
Use `--force` to stop a running box before removal. Terra tries a graceful
shutdown first. To remove a box from another project, run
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
