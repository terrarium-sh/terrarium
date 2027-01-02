---
name: terra-box
description: Write, check and test Terrarium recipes and project manifests. Use when asked to isolate an agent, project, tool or service in a Terra box, or to create or update a recipe.
---

# Build a Terra box

A box is a lightweight Linux virtual machine built from a YAML recipe.
By default, the guest has no shared host directories or external network
access. Grant access separately for setup and for the workload. Check
`terra --help` for the installed version's options.

## Workflow

1. **Identify the requirements.** Read the README, lockfiles, Dockerfile,
   CI configuration and `.env.example`. Ask about missing requirements
   before granting additional access.

   | Requirement | Recipe field |
   | --- | --- |
   | Main command and background services | `workload.run`, `workload.daemons` |
   | Tools and package registries for setup | `setup.run`, `setup.network.allow` |
   | Host directories needed during setup | `setup.mounts` |
   | Host directories needed at runtime | `workload.mounts` |
   | Private guest storage | `volumes` |
   | Outbound connections and local DNS records | `workload.network.allow`, `workload.network.hosts` |
   | Guest services accessible from the host | `workload.network.ports` |
   | Secrets and API keys | `env_file` |
   | CPU, memory and root filesystem size | `hw` |
   | Commands the workload can run as guest root | `workload.sudo` |

2. **Name the recipe.** If the project has a `terra.yaml` manifest, add or
   update the box entry with the recipe's exact path. Without a manifest,
   use the lowercase box name and `.yaml` extension. Pass the box name to
   Terra commands.

3. **Review the change.** You can do this while the box runs.

   - **Existing box.** Run `terra <box> show --diff --json`. Check `changes`
     and `action`. Use `reconfigure` when indicated to keep the root
     filesystem and volumes. An action of `none` means no recipe edit needs
     applying. Check host paths separately. The diff omits symlink targets
     and hides inline `env` values. Plain `show` prints the applied values,
     so read the proposed ones in the recipe and manifest.
   - **New box or rebuild.** Run `terra <box> setup --dry-run` to check the
     proposed recipe, resolved paths and setup mounts. **Every setup
     replaces the root filesystem and empties `lifetime: setup` volumes.**
     Check that the user wants a rebuild.

4. **Apply the reviewed change.** Stop a running box first. Check the resolved
   host paths and symlink targets in the review. Check any hidden inline
   `env` values and manifest overrides in the source. For unattended runs,
   use the flags from the dry run or the hashes in the JSON diff. Pass
   `--trust-recipe=HASH` with `recipe_hash`. When the diff includes
   `manifest_hash`, also pass `--trust-manifest=HASH` with that value.
   The hashes cover the exact bytes of the recipe before expansion and
   the whole manifest. A trusted setup rebuilds without prompting even
   if the hashes are unchanged.

5. **Test the box.** Start it with `terra <box> -d` and run a representative
   check with `terra <box> exec -- CMD`. Allow time for `workload.on_start`
   to finish if the check depends on it. Inspect `terra <box> logs` for
   `egress: blocked` lines. If the task needs a blocked destination, update
   the affected phase and review the change. Editing `workload.network.allow`
   permits `reconfigure`. Editing `setup.network.allow` requires a rebuild.

6. **Report the result.** Explain what the box can read, write and reach.
   Include the test result and the commands to attach (`terra <box>`),
   detach (`Ctrl-\`), stop (`terra <box> stop`) and delete the box's storage
   (`terra <box> rm`). Mention that `rm` keeps the applied recipe.

## Recipe guidelines

- **Guest software.** The guest uses Alpine Linux, BusyBox `sh` and musl.
  Install tools in `setup.run` with `apk add --no-cache` and allow
  `cdn.alpinelinux.org:443` during setup. Common packages include
  `build-base`, `python3`, `py3-pip`, `nodejs`, `npm`, `git` and
  `openssh-client`. Check glibc-only binaries for compatibility with `gcompat`.
- **Sizing.** The default 512 MiB root filesystem leaves little room for
  toolchains. Start with `rootfs_mib: 4096` and `mem_mib: 2048` for builds,
  then adjust to the workload.
- **Mounts.** Share the narrowest directory for each phase. End every mount
  with `:ro` (for example, `./src:/work:ro`) or `:rw` if writes are essential.
  Never mount the entire home directory, SSH keys, cloud credentials or
  unrelated projects. Use `reconfigure` to change a workload mount's host
  path or access mode. Other mount edits require `setup`. Rebuild if setup
  must read new files or a new symlink target in a setup mount.
- **Recipe approval.** Keep recipes and `terra.yaml` outside writable mounts
  so the guest cannot edit them. For example, put them in a sibling project
  directory, mount `../app:/work:rw` and run Terra from that directory or
  with `--project DIR`. Bare `--trust-recipe` and `--trust-manifest` each
  approve the corresponding file Terra reads. Use them only when those files
  are under your control.
- **Secrets.** Keep `env_file` outside shared directories. Keep secrets out
  of committed recipes. Both setup and the workload receive the values.
- **Privileges.** The workload, daemons and `exec` default to `terri`
  (UID 1000, home `/home/terri`). Setup and lifecycle commands run as guest
  root. Grant `workload.sudo` or use `exec --root` only when required.
- **Services.** Use `workload.daemons` for background commands that should
  restart on failure. A service published through `ports` must listen on
  all guest interfaces (for example, `0.0.0.0`). A listener bound only to
  `127.0.0.1` is unreachable from the host.
- **Timeouts.** Pass explicit units to `--timeout`, `-t` and `--agent-timeout`,
  such as `30s`, `5m` or `500ms`.
- **Network access.** Prefer `allowlist` with specific host and port pairs.
  `*.example.com` excludes `example.com`. Use `unrestricted-public` only if
  the user accepts outbound access to public addresses.

### Common package sources

Allow only the destinations needed in each phase. Check the host log for
blocked requests.

| Source | Common destinations |
| --- | --- |
| npm | `registry.npmjs.org:443` |
| PyPI | `pypi.org:443`, `files.pythonhosted.org:443` |
| crates.io | `index.crates.io:443`, `static.crates.io:443` |
| Go modules | `proxy.golang.org:443`, `sum.golang.org:443` |
| GitHub over HTTPS | `github.com:443`, `codeload.github.com:443`, `*.githubusercontent.com:443` for raw files and release downloads |

## Example

Run a project's Python tests with read-only access to the source directory.
Allow Alpine packages during setup and PyPI downloads at runtime.

### `py.yaml`

```yaml
hw:
  mem_mib: 2048
  rootfs_mib: 4096
setup:
  network:
    allow: [cdn.alpinelinux.org:443]
  run: [apk add --no-cache python3 py3-pip]
workload:
  workdir: /work
  mounts:
    - .:/work:ro
  network:
    allow:
      - pypi.org:443
      - files.pythonhosted.org:443
```

### `terra.yaml`

```yaml
boxes:
  py: ./py.yaml
```

### Review and test

The dry run prints the proposed recipe and both trust flags with hashes
before the first setup. Without a terminal, check any hidden inline `env`
values or manifest overrides in the source. Use the reviewed hashes when
applying.

```sh
terra py setup --dry-run
terra py setup --trust-recipe=RECIPE_HASH --trust-manifest=MANIFEST_HASH
terra py -d
terra py exec -- sh -ec '
  python3 -m venv ~/venv
  ~/venv/bin/pip install -r requirements.txt pytest
  ~/venv/bin/python -B -m pytest -p no:cacheprovider
'
terra py logs
terra py stop
```

The virtual environment lives in the guest's home directory. The test command
disables Python bytecode and pytest cache writes to the source directory.

<!-- include docs/recipe.md -->

<!-- include docs/manifest.md -->
