---
name: terra-box
description: Write, check and test Terrarium recipes and project manifests. Use when asked to isolate an agent, project, tool or service in a Terra box, or to create or update a recipe.
---

# Build a Terra box

A box is a lightweight virtual machine (VM) that Terra builds from a YAML
recipe. By default, the guest has no shared host directories or external
network access. Grant only the access the workload needs. Check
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

2. **Choose how to reference the recipe.** If the project has a `terra.yaml`
   manifest, add or update the box entry and use its name.
   Without a manifest, use the recipe path for `setup` and `reconfigure`, as in
   `terra ./box.yaml setup --dry-run`. Use the box name (`box` here) for
   other commands.

3. **Choose the command and review the recipe.** For an existing box,
   compare the proposal with `terra <box> show`, then stop the box.

   - **Existing box.** Try `terra <box> reconfigure` first. It keeps the
     root and volumes. If the edit requires setup, Terra names the field
     and leaves the box unchanged.
   - **New box or rebuild.** Run `terra <box> setup --dry-run` to check the
     recipe and setup mounts. **Every setup replaces the root and empties
     `lifetime: setup` volumes.** Check that the user wants a rebuild.

4. **Apply the reviewed change.** Without a terminal, both commands refuse
   changes that need approval and print the review hash. Check the host
   paths, symlink redirects and hidden inline `env` values in the source.
   Pass `--trust-recipe=HASH` with that hash to the chosen command, omitting
   `--dry-run` for setup. The hash excludes the contents of referenced
   files. If `reconfigure` already succeeded, continue to testing.

5. **Test the box.** Start it with `terra <box> -d` and run a representative
   check with `terra <box> exec -- CMD`. Allow time for `workload.on_start`
   to finish if the check depends on it. Inspect `terra <box> logs` for
   `egress: blocked` lines. If a required destination is missing, stop the
   box, add it to `workload.network.allow` and `reconfigure`, or to
   `setup.network.allow` and run `setup`, reviewing as above.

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
  unrelated projects. A workload mount's host path or mode changes with
  `reconfigure`; other mount changes need `setup`. Also run `setup` after
  changing files in a setup mount or redirecting its source symlink.
- **Recipe approval.** Keep recipes and `terra.yaml` outside writable mounts
  so the guest cannot edit them. For example, put them in a sibling project
  directory, mount `../app:/work:rw` and run Terra from that directory or
  with `--project DIR`. Bare `--trust-recipe` approves whatever Terra reads.
  Use it only when the trusted recipe cannot change after review.
- **Secrets.** Use `env_file` outside every writable mount. Keep secrets
  out of committed recipes. The guest can read every value it receives.
- **Privileges.** The workload, daemons and `exec` default to `terri`
  (UID 1000, home `/home/terri`). Setup and lifecycle commands run as guest
  root. Grant `workload.sudo` or use `exec --root` only when required.
- **Services.** Use `workload.daemons` for background commands that should
  restart on failure. A service published through `ports` must listen on
  all guest interfaces (for example, `0.0.0.0`). A listener bound only to
  `127.0.0.1` is unreachable from the host.
- **Network access.** Prefer `allowlist` with specific host and port pairs.
  `*.example.com` excludes `example.com`. Use `unrestricted-public` only if
  the user accepts outbound access to public addresses.

### Common package sources

Allow only the destinations needed in each phase. Check the host log for
blocked requests.

- npm: `registry.npmjs.org:443`
- PyPI: `pypi.org:443`, `files.pythonhosted.org:443`
- crates.io: `index.crates.io:443`, `static.crates.io:443`
- Go modules: `proxy.golang.org:443`, `sum.golang.org:443`
- GitHub over HTTPS: `github.com:443`, `codeload.github.com:443`, and
  `*.githubusercontent.com:443` for raw files and release downloads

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

For a new box without a terminal, the first dry run exits with a review
request. Review the recipe and replace `HASH` before continuing.

```sh
terra py setup --dry-run
terra py setup --trust-recipe=HASH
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
