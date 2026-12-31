# <img src="web/static/favicon.svg" alt="" width="40" height="40" align="top"> Terrarium

**Give your agent room to work. Decide what it can touch.**

Terrarium runs agents and their tools in lightweight virtual machines called
**boxes**. Each box has its own Linux kernel and filesystem.
A YAML recipe defines what to install, which host directories to share and
which network destinations the box can reach. Use the `terra` CLI to set up
and run the box.

[![CI](https://github.com/terrarium-sh/terrarium/actions/workflows/build.yml/badge.svg)](https://github.com/terrarium-sh/terrarium/actions)
[![Latest release](https://img.shields.io/github/v/release/terrarium-sh/terrarium)](https://github.com/terrarium-sh/terrarium/releases/latest)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

> [!IMPORTANT]
> **Every setup builds a fresh root filesystem.** To keep your files when
> [applying recipe edits](docs/recipe.md#applying-changes), use `reconfigure`.

![Terminal demo: set up a box from dev.yaml, enter it, reach an allowed host, get blocked on another, detach.](docs/demo.gif)

## What you can do with it

- [Give an agent its own workspace](docs/usage.md#a-terrarium-for-agents).
  For example, a research agent can read a folder of papers, query selected
  APIs and save summaries in a separate output folder.
- Keep an agent running across host restarts with
  [systemd](packaging/README.md#running-terra-under-systemd). The box keeps
  its tools and files between boots.
- [Run a coding agent](docs/usage.md#a-development-vm-for-coding-tools)
  with access to a single project directory. [Try the quickstart](#quickstart).
- Try unfamiliar installers, builds and scripts in a box without sharing
  host files. Publish a service on the host's loopback interface to test it
  locally.
- [Prepare a box for an air-gapped machine](docs/usage.md#air-gapped-machines).
  Install tools on a connected host, then export the box and import it offline.

## Install

Terrarium supports Linux (x86-64 and ARM64), macOS on Apple silicon and
Windows (x86-64 and ARM64). Linux requires access to `/dev/kvm`. On Windows,
enable Windows Hypervisor Platform. See the
[platform requirements](packaging/README.md#native-host-builds).

**Linux and macOS**

```sh
curl -fsSL https://raw.githubusercontent.com/terrarium-sh/terrarium/main/install.sh | sudo sh
```

This installs to `/usr/local/bin`. To install without root, or to verify the
release with your GitHub CLI login, choose a directory on your `PATH`.

```sh
curl -fsSL https://raw.githubusercontent.com/terrarium-sh/terrarium/main/install.sh | TERRA_INSTALL_DIR="$HOME/.local/bin" sh
```

**Windows (PowerShell)**

```powershell
irm https://raw.githubusercontent.com/terrarium-sh/terrarium/main/install.ps1 | iex
```

On Windows, open a new terminal after installing. Other ways to install are in
the [usage guide](docs/usage.md#installation-options).

## Quickstart

This example creates a Node.js box named `dev` without a
[project manifest](docs/manifest.md).

**1. Write a recipe.** Save `dev.yaml` next to your project directory.
This example uses `app/`. Replace `./app` with your directory name or run
`mkdir app` to start with an empty workspace.

```yaml
vars:
  npm: registry.npmjs.org:443
hw:
  cpus: 2
  mem_mib: 2048
  rootfs_mib: 4096
setup:
  network:
    allow: [cdn.alpinelinux.org:443, "${{ npm }}"]
  run:
    - apk add --no-cache nodejs npm git
workload:
  workdir: /work
  mounts:
    - ./app:/work:rw
  network:
    allow: ["${{ npm }}"]
  # run: exec npm start   # what the box runs; defaults to a shell
```

The box gets 2 vCPUs, 2 GiB of RAM and a 4 GiB root filesystem. Setup
installs Node.js, npm and Git from Alpine. The [`npm` variable](docs/recipe.md#variables)
allows both phases to reach the npm registry. The workload opens a shell in
`/work` and can reach only that registry.

> [!IMPORTANT]
> The box can edit files in `app/`. Keep `dev.yaml` outside that directory
> so the box can't change its own recipe. Use `:ro` for read-only access.
> See [recipe trust](docs/security.md#where-recipes-live).

**2. Set up the box and open a shell.** Run these commands from the directory
that contains `dev.yaml`.

```sh
terra dev setup          # review the recipe and build the box
terra                    # open a shell in the box at /work
```

**3. Leave and come back.** Press `Ctrl-\` to detach. The box keeps running.

| Command | What it does |
| --- | --- |
| `terra` | Reattach to the running shell |
| `terra exec -- node --version` | Check the Node.js version in the running box |
| `terra show` | Inspect the applied recipe, even after editing `dev.yaml` |
| `terra stop` | Stop the box and keep its files |
| `terra rm` | Delete the box's storage and keep the applied recipe |

**4. Apply an edit.** After changing `dev.yaml`, run `terra dev show --diff`
while the box is still running. Terra lists the edits and tells you which
command can apply them. For a change such as adding a network destination,
run `terra dev stop`, then `terra dev reconfigure` to keep your files.

Run `terra dev setup` only when you're ready to replace the root and empty
any `lifetime: setup` volumes.

See the [recipe reference](docs/recipe.md) for all options and
[terrarium_examples](https://github.com/terrarium-sh/terrarium_examples)
for more recipes.

## Why Terrarium

- **Explicit access.** By default, a box has no host mounts or external network
  access. You choose which directories it can read or write and which hostnames,
  IP addresses, ranges and ports it can reach.
- **Hardware virtualization.** Every box runs its own kernel, and guest root
  privileges apply inside the box.
- **Process isolation.** The code that handles the box's device requests
  runs in separate WebAssembly sandboxes. The host also confines the VM
  process and network broker using Bubblewrap and seccomp on Linux, Seatbelt
  on macOS, or Less-Privileged AppContainers on Windows.
- **One executable.** `terra` bundles the guest kernel, Alpine base system and
  VM components for your host architecture.
- **Persistent storage.** The root filesystem and box volumes persist across
  restarts by default.

To learn what Terrarium protects against and where it stops, read the
[security model](docs/security.md).

## Learn more

| To learn about | Read |
| --- | --- |
| Commands, file transfers and storage | [Usage guide](docs/usage.md) |
| Configuring a box | [Recipe reference](docs/recipe.md) |
| Managing multiple boxes with `terra.yaml` | [Project manifest](docs/manifest.md) |
| Asking an agent to set up a box | [Agent skill](docs/usage.md#let-an-agent-build-the-box) |
| Trust boundaries and limitations | [Security model](docs/security.md) |
| Worker processes and OS restrictions | [Host sandboxing](docs/sandboxing.md) and [sandbox policy](docs/sandbox-policy.md) |
| Platform requirements, systemd and man pages | [Packaging](packaging/README.md) |
| Building, testing and releasing Terra | [Development](README.dev.md) |
| Reporting a vulnerability privately | [Security policy](SECURITY.md) |

Apache-2.0. See [LICENSE](LICENSE) and [NOTICE](NOTICE).
