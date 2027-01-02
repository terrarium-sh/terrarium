# <img src="web/static/favicon.svg" alt="" width="40" height="40" align="top"> Terrarium

**Give your agent room to work. Decide what it can touch.**

Terrarium runs agents and their tools in lightweight Linux virtual machines
called **boxes**. Each box has its own kernel and root filesystem. In a YAML
**recipe**, you choose what to install, which host directories to share and
where the box can connect. Use the `terra` command to build and run the box.

[![CI](https://github.com/terrarium-sh/terrarium/actions/workflows/build.yml/badge.svg)](https://github.com/terrarium-sh/terrarium/actions)
[![Latest release](https://img.shields.io/github/v/release/terrarium-sh/terrarium)](https://github.com/terrarium-sh/terrarium/releases/latest)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

![Terminal demo: set up a box from dev.yaml, enter it, reach an allowed host, get blocked on another, detach.](docs/demo.gif)

## What you can do with it

- [Give an agent its own workspace](docs/usage.md#a-terrarium-for-agents).
  For example, a research agent can read a folder of papers, query selected
  APIs and save summaries in a separate output folder.
- [Start a box automatically with systemd](packaging/README.md#running-terra-under-systemd)
  when the host boots. The box keeps its installed tools and files between boots.
- [Run a coding agent](docs/usage.md#a-development-vm-for-coding-tools)
  with access to a single project directory. [Try the quickstart](#quickstart).
- Try unfamiliar installers, builds and scripts in a box without sharing
  host files. Publish a service on the host's loopback interface to test it
  locally.
- [Prepare a box for an air-gapped machine](docs/usage.md#air-gapped-machines).
  Install tools on a connected host, then export the box and import it offline.

## Install

Terrarium runs on Linux and Windows on x86-64 or ARM64, and on macOS 15 or
later on Apple silicon. On Linux, your user needs read and write access to
`/dev/kvm`. On Windows, enable Windows Hypervisor Platform. See the
[platform requirements](packaging/README.md#platform-requirements).

**Linux and macOS**

```sh
curl -fsSL https://raw.githubusercontent.com/terrarium-sh/terrarium/main/install.sh | sudo sh
```

This installs to `/usr/local/bin`. If the GitHub CLI (`gh`) is installed, the
installer also uses it to verify the release, which needs a `gh` login for the
user running the installer. To use your own login, or to install without root,
choose a directory on your `PATH`.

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

This example creates a Node.js box named `dev`. It shares a single directory
with the host and limits outbound traffic to the package registries it needs.

**1. Write a recipe.** In a new directory, run `mkdir app` and save the
following as `dev.yaml` alongside `app/`. To use an existing project, save
`dev.yaml` in its parent directory and replace `./app` with the project path.

```yaml
hw:
  cpus: 2
  mem_mib: 2048
  rootfs_mib: 4096
setup:
  network:
    allow: [cdn.alpinelinux.org:443]
  run:
    - apk add --no-cache nodejs npm git
workload:
  workdir: /work
  mounts:
    - ./app:/work:rw
  network:
    allow: [registry.npmjs.org:443]
```

The box gets 2 vCPUs, 2 GiB of RAM and a 4 GiB root filesystem. During
**setup**, Terra installs Node.js, npm and Git from Alpine. On subsequent
boots, the **workload** starts in `/work`. It defaults to an interactive
shell and can connect only to the npm registry.

> [!IMPORTANT]
> The box can edit files in `app/`. Keep `dev.yaml` outside that directory
> so the box can't change its own recipe. Use `:ro` for read-only access.
> See [recipe trust](docs/security.md#where-recipes-live).

**2. Set up the box and open a shell.** Run these commands from the directory
that contains `dev.yaml`.

```sh
terra dev setup          # Review the recipe and build the box
terra dev                # Start the box and attach to its shell
```

In the guest shell, run `node --version` to check the installation. Files
you create in `/work` appear in `app/` on the host.

**3. Detach and reconnect.** Press `Ctrl-\` to return to the host shell.
The box keeps running. When the project has only one box, you can omit
its name from these commands.

| Command | What it does |
| --- | --- |
| `terra` | Reattach to the running shell |
| `terra exec -- node --version` | Run a command alongside the shared shell |
| `terra show` | Inspect the applied recipe, even after editing `dev.yaml` |
| `terra stop` | Stop the box and keep its files |

**4. Apply an edit.** Try changing `cpus: 2` to `cpus: 1` in `dev.yaml`.
Run `show --diff` while the box is running to see whether you can
[apply the change in place](docs/recipe.md#applying-changes). For this edit,
stop the box and use `reconfigure`.

```sh
terra dev show --diff
terra dev stop
terra dev reconfigure
terra dev
```

The box now has one vCPU and still has the tools you installed. Changing
the packages in `setup.run` requires a fresh `setup`, which **replaces the
root filesystem** and empties any `lifetime: setup` volumes.

See the [recipe reference](docs/recipe.md) for all options and
[terrarium_examples](https://github.com/terrarium-sh/terrarium_examples)
for more recipes.

## Why Terrarium

- **Explicit access.** By default, a box has no host mounts or external network
  access. You choose which directories it can read or write and which hostnames,
  IP addresses, ranges and ports it can reach.
- **Hardware virtualization.** Each box runs its own Linux kernel using
  KVM on Linux, Hypervisor.framework on macOS or Windows Hypervisor Platform.
- **Device isolation.** Each virtual device runs in its own WebAssembly
  sandbox inside the VM worker.
- **Process isolation.** The host confines the VM worker and network broker
  separately using Bubblewrap and seccomp on Linux, Seatbelt on macOS, or
  Less-Privileged AppContainers on Windows.
- **One executable.** `terra` bundles the guest kernel, Alpine base system and
  VM components for your host architecture.
- **Persistent storage.** By default, the root filesystem and volumes keep
  their contents when you stop and restart a box.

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
