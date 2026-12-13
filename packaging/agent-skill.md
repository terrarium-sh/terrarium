---
name: terra-box
description: Turn a user's requirements into a Terrarium box - a terra recipe plus terra.yaml - then check it, set it up and smoke-test it. Use when asked to sandbox, isolate or containerize a project, coding agent, tool or service with terra or Terrarium, or to write, fix or extend a terra recipe.
---

# Build a terra box

A box is a lightweight VM that `terra` builds from a YAML recipe. It starts with
no host files and no network; the recipe grants each. Write the smallest recipe
that meets the requirements, check it with `terra`, then set it up. `terra
--help` describes the installed version; where it disagrees with this guide,
it wins.

## Workflow

1. **Gather requirements.** Read the project first (README, lockfiles,
   Dockerfile, CI config, `.env.example`) and ask the user only what it cannot
   answer. Never grant more access to save a question.

   | Requirement | Recipe field |
   | --- | --- |
   | What runs: a shell, an agent CLI, a server, a one-shot command | `workload`, `workload.daemons` |
   | Tools and packages | `setup.run`, and their registries in `setup.network.allow` |
   | Host folders used while preparing the box | `setup.mounts`, `:ro` |
   | Host folders, and whether the box may write them | `workload.mounts`, `:ro` |
   | State that persists but stays off the host | `volumes` |
   | Hosts, APIs and host services it calls | `workload.network.allow`, `workload.network.hosts` |
   | Services the user opens from the host | `workload.network.ports` |
   | Secrets and API keys | `env_file`, not under a `:rw` mount |
   | CPU, memory, disk | `hw` |
   | Root for named commands at runtime | `workload.sudo` |

2. **Write the recipe** with the reference below, and a `terra.yaml` naming it
   unless the user wants a single recipe set up by path (`terra ./box.yaml setup`).
3. **Check it:** `terra <box> setup --dry-run` exits non-zero with the reason
   when terra would refuse the recipe. Without a terminal, as you run it, a new
   or changed recipe is refused with the recipe and its hash. Review the
   recipe, including any hidden `env:` values in the source and manifest. Then
   `terra <box> setup --dry-run --trust-recipe=HASH` checks the rest.
   For an existing box, `terra <box> show` prints the applied recipe and its
   hash. Use the dry run to review pending manifest changes.
   For a recipe set up by path, pass the path in place of `<box>` here and in
   step 4 (`terra ./box.yaml setup --dry-run`).
4. **Set it up:** `terra <box> setup --trust-recipe=HASH` applies the reviewed
   recipe, builds the disk and runs `setup.run`, printing its
   output. If the recipe changed since, it refuses with the new page and hash.
   The contents of the files the recipe names are not part of the hash.
5. **Smoke-test:** `terra <box> -d` starts it in the background; `terra <box>
   exec -- CMD` runs a check inside, such as a version or a test. `-d`
   returns before `on_start` finishes, so retry a check that depends on it.
   `terra <box> logs` lists blocked destinations as `egress: blocked` lines.
   Allow only the ones the workload needs, then `terra <box> stop` and set up
   again.
6. **Hand over:** tell the user what the box can read, write and reach, and how
   to use it: `terra <box>` attaches, `Ctrl-\` detaches, `terra <box> stop`
   stops and `terra <box> rm` deletes it (`--force` while it runs).

## Rules

- The guest is Alpine Linux: BusyBox `sh`, musl, `apk add --no-cache` with
  Alpine package names (`build-base`, `python3`, `py3-pip`, `nodejs`, `npm`,
  `git`, `openssh-client`), which need `cdn.alpinelinux.org:443`. glibc-only
  binaries need the `gcompat` package.
- `setup.run` installs system packages and global tools. For project files,
  list the directory in `setup.mounts`; use `:ro` for inputs setup
  only reads. Every mount ends in `:ro` or `:rw`; each list applies only in its
  own phase. After changing files setup consumes or retargeting a setup mount
  source symlink, run `setup --rebuild`.
- A server the user opens from the host belongs in `workload.daemons`, restarted when
  it fails, and must listen on `0.0.0.0`, as in
  `cd /work && npm install && exec npm run dev -- --host 0.0.0.0`. Through
  `ports`, a `127.0.0.1` listener is unreachable.
- The workload, daemons and `exec` run as `terri` (UID 1000, home
  `/home/terri`). Root is for setup, lifecycle commands, `workload.sudo` and
  `exec --root`.
- Size `hw` for the work. The 512 MiB default root filesystem holds little
  beyond Alpine; toolchains want `rootfs_mib: 4096` and `mem_mib: 2048` or more.
- Mount the narrowest folder, `:ro` unless the box must write it (`./src:/work:ro`, or `:rw`).
  Never mount `~`, `~/.ssh`, cloud credentials or unrelated projects.
- Setup asks before applying a new or changed recipe; without a terminal it
  refuses and prints the recipe and a hash of it. Pass that hash back with
  `--trust-recipe=HASH` after reading the recipe. A writable mount over the
  project lets the guest edit the recipe and `terra.yaml`; an edit the page
  would show is refused again with a new hash. Use bare `--trust-recipe`,
  which applies whatever recipe is there, only for a recipe you trust that
  cannot have changed since you reviewed it. For untrusted workloads, keep the
  recipe outside every writable mount: put it and `terra.yaml` in a sibling
  folder, mount `../app:/work:rw`, and run terra there or with `--project DIR`.
- Prefer `allowlist` with `host:443` entries; `*.example.com` does not cover
  `example.com`. Use `unrestricted-public` only when the user accepts open
  egress.
- Secrets go in the file `env_file` names, never in the recipe, which is
  usually committed. Setup refuses an `env_file` under a `:rw` mount. Every
  value the guest receives is readable inside it.
- Without a terminal, start boxes with `-d` and run commands with `exec`;
  attaching needs the user's terminal.

Common registries, to start from; the egress log has the final say:

- npm: `registry.npmjs.org:443`
- PyPI: `pypi.org:443`, `files.pythonhosted.org:443`
- crates.io: `index.crates.io:443`, `static.crates.io:443`
- Go modules: `proxy.golang.org:443`, `sum.golang.org:443`
- GitHub over HTTPS: `github.com:443`, `codeload.github.com:443`, and
  `*.githubusercontent.com:443` for raw files and release downloads

## Example

"Run this repository's Python tests in a box. Dependencies come from PyPI;
nothing else should be reachable."

`py.yaml`:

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
    - .:/work:rw
  network:
    allow:
      - pypi.org:443
      - files.pythonhosted.org:443
```

`terra.yaml`:

```yaml
boxes:
  py: ./py.yaml
```

```sh
terra py setup --dry-run            # exits 1 with the recipe and its hash
terra py setup --trust-recipe=HASH  # that hash, after reading the recipe
terra py -d
terra py exec -- sh -c 'python3 -m venv ~/venv && ~/venv/bin/pip install -r requirements.txt pytest && ~/venv/bin/pytest'
terra py logs | grep 'egress: blocked'
```

The mount is writable because tests write caches into `/work`; tell the user
that the box can therefore edit `py.yaml` and `terra.yaml`.

<!-- include docs/recipe.md -->

<!-- include docs/manifest.md -->
