# Using Terra

`terra` manages the boxes of the project in the current directory. Put the box
name before the verb: `terra [BOX] [VERB]`. With one box, the name is optional.

```sh
terra dev setup
terra dev
terra dev exec -- npm test
terra dev stop
```

`BOX` is a name from `terra.yaml` or an existing box. In a project without
`terra.yaml`, `setup` and `show` also take a recipe path such as `./ci.yaml`,
which names the box after the file. See
[the manifest reference](manifest.md) and [the recipe reference](recipe.md).
Every command that addresses a box, and `ls` without `--all`, accepts
`--project DIR` to work on another project. A bare `prune` covers every
project; `--project DIR` limits it to `DIR`.

## Primary uses

Terra is built around two uses, but any workload that needs a clear boundary
fits in a box.

### A terrarium for agents

Give a long-lived agent a box of its own. By default, the root filesystem and
volumes survive restarts, so its tools and state stay put.

1. Install the agent and its tools in [`setup.run`](recipe.md#processes), and
   allow their package registries in `setup.network`.
2. Make the agent the recipe's [workload](recipe.md#processes), in `workload.run`.
3. Share only the directories it should touch, or none, and hand files over
   with `terra <box> sync`.
4. [Allow](recipe.md#network) in `workload.network` only the destinations the
   agent needs while it runs. Setup's registries are not reachable then.
5. Point the agent at `/terra/README.md`. Every workload boot rewrites it with what
   the agent may do there: its user, whether the root filesystem keeps
   writes, the shared directories, the workload, the runtime configuration with
   environment values hidden, and the egress policy.

`terra ./agent.yaml setup` builds the box once; `terra agent` boots it.

`terra <box> logs` shows network denials as `egress: blocked` lines. To keep
the agent running across host restarts, use the
[systemd unit](../packaging/README.md#running-terra-under-systemd).

### A dev VM for your harness

Run Claude Code, Codex or your own tooling against a project without handing it
your host. Install the harness in `setup.run`, with its package registries in
`setup.network`. [Mount](recipe.md#mounts) the project in `workload.mounts`, add
`:ro` to anything the harness only reads, and allow in `workload.network` only
the APIs it calls. For ready-made recipes, see
[terrarium_examples](https://github.com/terrarium-sh/terrarium_examples).
`terra ./dev.yaml setup` builds the box; `terra dev` starts the harness. Detach
with `Ctrl-\`, rejoin with `terra dev`, and run one-off commands with
`terra dev exec`.

### Air-gapped machines

A set-up box boots without the network, so you can prepare it online and use it
offline. On a connected machine, run `setup` so `setup.run` installs the harness
and its tools, then `terra dev storage export dev.terra`. Copy `dev.terra` and
the `terra` release archive for the offline host's platform. The offline host
needs the same CPU architecture. There, install `terra` from the archive (see
[Install from an archive](#install-from-an-archive)) and run
`terra dev storage import dev.terra`. The import skips setup, so the box can
boot offline without rerunning setup. Keep downloads out of `on_start`, which
runs on every boot. See [Stop, storage and removal](#stop-storage-and-removal)
for what the file carries.

### Let an agent build the box

The [terra-box skill](../skills/terra-box/SKILL.md) teaches Claude Code, Codex
and other agents to turn your requirements into a recipe, check it, set it up
and test it. Install it into your agent's skills folder, for Claude Code:

```sh
mkdir -p ~/.claude/skills/terra-box
curl -fsSL -o ~/.claude/skills/terra-box/SKILL.md https://raw.githubusercontent.com/terrarium-sh/terrarium/main/skills/terra-box/SKILL.md
```

## Installation options

Use the [quickstart installers](../README.md#quickstart) or
[build from source](../README.dev.md). Check the
[platform requirements](../packaging/README.md) first.

The installer verifies the release checksum, and its GitHub attestation when the
GitHub CLI is installed. Run it again to upgrade.

| | Linux and macOS | Windows |
| --- | --- | --- |
| Pin a version | `curl -fsSL …/install.sh \| TERRA_VERSION=x.y.z sh` | `$env:TERRA_VERSION="x.y.z"; irm …/install.ps1 \| iex` |
| Include prereleases | `curl -fsSL …/install.sh \| TERRA_PRERELEASE=1 sh` | `$env:TERRA_PRERELEASE=1; irm …/install.ps1 \| iex` |

On Windows, `terra.exe` goes to `%LOCALAPPDATA%\Programs\terra`, which the
installer adds to your `PATH`; open a new terminal afterwards.

To verify a downloaded archive yourself:

```sh
gh attestation verify terra-x86_64-linux.tar.gz --repo terrarium-sh/terrarium
```

### Install from an archive

Each release archive carries an installer that needs no network, for hosts the
web installers cannot reach. Extract the archive and run the installer inside.
It puts `terra` where the web installer does.

```sh
mkdir terra && tar -xzf terra-x86_64-linux.tar.gz -C terra
sh terra/install.sh
```

```powershell
mkdir terra; tar -xzf terra-x86_64-pc-windows-msvc.tar.gz -C terra
powershell -ExecutionPolicy Bypass -File terra\install.ps1
```

## Set up and start

`terra <box> setup` reads the recipe of the box's `terra.yaml` entry, filled
with the entry's vars. A box set up before without an entry reapplies its
applied recipe; a new box needs an entry, or a recipe path in a project without
`terra.yaml`. It shows a new or changed recipe and asks before applying it,
then creates storage. When it needs to build the root image,
it checks `setup.mounts`, then starts an isolated VM with those mounts and the
box's volumes and runs `setup.run`. After editing a source recipe, run
`terra <box> setup` in a project with a `terra.yaml`, or pass the recipe's path
(`terra ./dev.yaml setup`) in one without. Edits that affect the
root filesystem rebuild it and rerun setup, keeping volumes. See
[applying changes](recipe.md#applying-changes) for changes that need `--rebuild`.

`terra <box> setup --dry-run` checks the recipe without applying it or building
the root filesystem. Use it to review a pending `terra.yaml` change. Without a
terminal, setup and dry runs refuse an unapproved change and print the recipe
and its hash. The refusal hides inline `env:` values. Review them in a terminal
before passing `--trust-recipe=HASH` to either command.

Every successful dry run prints the review hash. Setup checks a pinned hash
even for an unchanged recipe. A successful pinned dry run means the proposed
recipe matches, even if the box is new or has an older recipe applied.

**Check host paths in each project.** A matching pin can approve a different
resolved path. Relative paths refer to the project applying the recipe. Check
[what the review covers](security.md#where-recipes-live) before reusing a hash
elsewhere. Bare `--trust-recipe` approves whatever recipe setup reads. Use it
only for a trusted recipe that cannot have changed since review.

If the setup VM cannot mount a share or volume or enter `setup.workdir`, the
setup console shows the failing path and reason. You can read the same error
later with `terra <box> logs --diagnostics`.

`terra <box>` starts a box that `setup` finished, or attaches if it is already
running. It never builds or re-applies: after editing a recipe, run `setup` again.
It runs the recipe's workload; `terra <box> exec -- CMD` runs anything else.

- `--root` runs that boot's workload and daemons as guest root.
- `-d` starts the box in the background.
- `--foreground` is for a service manager: the VM stops when the command exits.

Without a terminal, a start needs `-d` or `--foreground`.

The workload has one shared session. Press `Ctrl-\` to detach without stopping
it and `terra <box>` to rejoin. `terra <box> sessions` lists attached clients;
`terra <box> detach ID` or `--all` disconnects them.

For a browser terminal, run the attach under [ttyd](https://github.com/tsl0922/ttyd):
`ttyd -W -i lo terra dev` serves it on `http://localhost:7681`, and each tab is one
more client of the shared session. ttyd's `-c user:pass` and `--ssl` secure a
wider bind.

## Work with a running box

```sh
terra dev exec -- make test
terra dev exec --root -- apk add strace
terra dev sync ./src/ :/app/
terra dev sync :/app/output/ ./output/
terra dev logs -f
```

- `exec` runs a command beside the workload; `--root` applies to that command
  only.
- `logs` shows Terra's host diagnostics, and `--diagnostics` the guest's. Both
  are replayed after a failed boot. Workload output goes to the session.
- `show` prints the applied recipe and its review hash. For a new box or a
  recipe path, it shows the proposed recipe. Both YAML and JSON show inline
  `env:` values and omit `env_file` contents. When the final YAML comment offers
  a setup command, copy the command after `# `. On Windows use PowerShell.
  `--json` prints `{"recipe": ..., "notes": [...], "review_hash": ...}`.
  Omitted recipe fields use their defaults. Host paths appear as written.
  The `notes` list includes the [symlink redirects covered by the hash](security.md#where-recipes-live).
  Setup warnings go to stderr only. `show` can succeed and print a hash even
  if setup would refuse the recipe. Use `setup --dry-run` to check it.

### Sync files

`sync` copies one way between the host and a running box. `box:/path` and
`:/path` both mean a path in the selected box.

- A source folder ending in `/` copies its contents; without `/`, it lands as a
  subfolder of the destination.
- Files with the same size and modification time are skipped. `--checksum`
  compares SHA-256 contents instead.
- `--delete` removes destination files the source lacks, inside the destination
  folder only.
- `--dry-run` shows what would change without changing it.

Sync keeps modification times and permission bits. Windows hosts keep only the
read-only attribute, so their files arrive as `0755`, or `0555` when read-only.
Symlinks are copied as links, never followed, and downloaded links must point
inside the synced tree. A source that is itself a symlink is copied as a link;
give its target path to sync the folder. Special files and non-UTF-8 names are refused.

Sync is not a transaction: a failed file keeps its old copy, but files already
synced stay changed. Keep the source and the host destination still while a
sync runs, including through a writable share. Sync refuses:

- names that would collide on the destination, such as two spellings that a
  case-insensitive filesystem treats as one.
- a folder replacing a file or the reverse, even with `--delete`. Remove the
  destination entry first.
- metadata-only updates to a file with several hard links. Replace it with an
  independent copy first.
- on Windows, device names, invalid characters, trailing dots or spaces, and
  names or link targets containing `~`.

Downloads need a writable destination folder, even for `--dry-run`, because
Terra briefly creates and removes test names there to detect collisions.

## Network access

`setup.network` holds the rules setup runs under, and `workload.network` the
rules for every other boot. `allow` grants external destinations and `ports`
publishes guest services on host loopback. Guest
localhost and guest-local routes stay inside the guest. `enabled: false` turns
off external networking for that phase while Terra commands keep working. See [the recipe reference](recipe.md#network) and
[the security model](security.md#network).

## List boxes

`terra ls` (or `terra ps`) lists the project's boxes; `--all` lists every
project's. A box whose state terra cannot read is reported on stderr and left
out, and `ls` then exits nonzero, so a script can tell a partial listing apart.

```sh
terra ls --state running --quiet
terra ls --state needs_setup,not_created
terra ls --all --state running --json
```

- States are `running`, `setting_up`, `stopped`, `needs_setup`, `not_created`
  and `gone`. `needs_setup` means the last setup did not finish, or the root
  image was not baked for the applied recipe's setup inputs, or the applied
  recipe cannot be read. Run setup to make it bootable. If the applied recipe
  uses an old schema, rewrite its source, check it with
  `terra dev setup --dry-run`, then apply it with `terra dev setup`. Without
  a terminal, the dry run refuses with the recipe and its hash, and the apply
  takes `--trust-recipe=HASH`. That needs a `terra.yaml` entry for the box; in
  a project without `terra.yaml`, pass the recipe path in place of the name
  (`terra ./dev.yaml setup`).
  Repeat `--state` or join states with commas to match any of them.
- Filters work with every format, including `--json` and `--tsv`. No match
  prints nothing, or `[]` for JSON.
- `-q` (`--quiet`) prints one name per line and cannot be combined with JSON or
  TSV. With `--all`, names can repeat across projects; use JSON or TSV to see
  each project's path.

## Upgrade

Each boot uses the guest kernel and agent bundled with the `terra` that starts
the box. After upgrading Terra, stop and start each running box to move it to
the new release. If the agent protocol changed, attaching with `terra <box>`,
`exec` and `sync` fail against the older running agent until you stop and start
the box. `terra <box> logs --diagnostics` reads the saved guest diagnostics and
remains available. Attaching to a running box does not upgrade it.

Check the [release notes on GitHub](https://github.com/terrarium-sh/terrarium/releases)
for recipe schema or setup input changes that require rebuilding existing boxes.
Guest package updates never change the kernel.

## Stop, storage and removal

- `terra <box> stop` shuts the box down in order, running `workload.pre_stop`.
- `terra <box> rm` removes the box's storage, logs and sockets but keeps its
  applied recipe; `--purge` removes that too. `--force` removes a running box
  after trying a graceful stop. To remove a box of another project, name that
  project: `terra --project ~/old/app dev rm --purge`.
- `terra prune` removes every `gone` box on this machine, with its recipe,
  after asking on the terminal; `--yes` removes them without asking, and is
  required without a terminal. `--project DIR` limits it to the boxes of `DIR`.
  A box whose project sits below the mount point of a drive that is not
  mounted counts as gone too; `terra prune --help` has the exact rule. A box whose state terra cannot read
  is reported on stderr and skipped; the other gone boxes still go, and
  `prune` then exits nonzero.
- `terra <box> storage show` lists the box state, root filesystem and volumes.
  `export` writes a set-up box to a file: its applied recipe, including inline `env:`
  values, and its images (a `lifetime: boot` volume is left out, since the next
  boot replaces it). `import` loads one into a stopped or new box, on this or
  another machine. Every import requires approval, even for an unchanged
  recipe. Without a terminal it refuses and prints the recipe and hash with
  inline `env:` values hidden. Use `--trust-recipe=HASH` after reviewing the
  recipe. Its `workload.mounts` and
  `env_file` resolve against the importing project, so those paths must exist
  there first. Import leaves the box stopped. Run `terra <box>` to start it.
  Import does not ask about setup, which already ran where the box was
  exported; the box's first rebuild on this host asks for approval of its
  setup network, commands and local setup mount targets.
  `terra <box> storage prune` deletes images the recipe no longer names.

Box state lives under `~/.terra/box/t-<project-slug>/<box>/`; the slug is a
stable hash of the project path.

Disk images are sparse: deleting files in the box gives the space back to the
host, while the guest keeps its full configured capacity. This needs a host
filesystem that supports sparse files.

Read the [security model](security.md) before using mounts, public network
access, or files from a guest on the host.
