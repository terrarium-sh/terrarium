# Component authority

Each Wasm component can call only the host functions its world imports and
its native linker provides.

## How the list is checked

[`check-component-authority.py`](../scripts/checks/check-component-authority.py)
reads the imports from each built production component and compares them with
[`component-authority.json`](../scripts/checks/component-authority.json). The
inventory includes resource destructors and interfaces that contain only
types. `make verify` fails when a component or its imports differ from the
inventory. Review each new import's scope before updating the inventory and
this guide. The `component_grants` tests also check that the boot and
interrupt controller components link with an empty linker.

The agent targets `wasm32-wasip3` so Yamux can use the standard monotonic clock.
The other components target `wasm32-unknown-unknown`.

## Imports

| Component | Imports | Scope and validation |
| --- | --- | --- |
| Interrupt controller (Windows x86 only) | None | Native code calls its exports and validates every interrupt vector and destination it returns. |
| VMM | VM and vCPU resources, lifecycle events | Resources are scoped to the prepared machine. |
| Boot | None | Native code passes machine and kernel information to the `stage` export and validates every segment and write before copying into guest RAM. |
| Block | Guest RAM, interrupt, disk capacity and read/write/discard/sync operations | One fixed-size disk and its interrupt line. The host checks every disk range. |
| Share | Guest RAM, interrupt, Terra share host interface (`descriptor` and `opened` resources), monotonic clock `now` and `wait-for` | One directory from the recipe, with host descriptors from a VM-wide pool. The clock supports caching, pruning, and retry delays. |
| Memory | Guest RAM, interrupt, discard | Reclaims validated ranges of its own VM's RAM. |
| Vsock frontend | Guest RAM, interrupt, agent pipe, broker TCP/UDP/DNS methods, published ports, monotonic clock `wait-for` | One vsock device and its network streams. The broker authorizes every connection. |
| Agent | Agent endpoint, authorized service streams, clocks, WASI CLI | Empty environment, closed stdin, and stdout and stderr routed to sinks. |

## How grants are wired

Every linker starts from `wasmtime::component::Linker::new` and registers only
the imports for that role. Each store has its own Wasm memory and resource
table.

- **Guest RAM.** The VM and its devices share one native mapping. Components
  identify guest memory by range. The shared validator admits at most 64
  ranges per call, and 64 KiB copied to or from a component or 256 KiB moved
  past it. The validator resolves every range to mapped RAM before any bytes
  move. `memory.read` and `memory.write` copy
  headers, descriptors, ring entries, and control messages. `memory.read-u16`
  orders ring index and flag reads after the device's previous writes and
  before its subsequent reads.
- **Payloads.** The host moves disk, file, socket, and agent bytes directly
  between guest RAM and the granted file, socket, or pipe. The vsock frontend
  buffers data the guest sends before a socket has a host peer. A device reset
  waits for in-flight guest RAM transfers before the guest can reuse those
  buffers.
- **Interrupts.** The host tracks pending interrupts, pulses the device lines,
  and serves the guest's interrupt status and acknowledge registers. A
  component can only raise or clear its own device's interrupt.
- **Share.** The share host interface accepts `descriptor` and `opened`
  resources from the component's own resource table. The host resolves each
  name from the granted root one path component at a time without following
  symlinks. Each call checks the object type and open permissions. Dropping an
  `opened` resource schedules the close on a blocking worker.
- **Network.** The frontend handles device interrupts, packet parsing, and
  control frames and calls the broker directly. The broker runs without access
  to guest RAM. TCP opens carry typed options for `inline-urgent` and
  keepalive. See
  [network transport](../README.dev.md#network-transport).
- **Agent.** A bounded pipe carries bytes between the frontend and the agent's
  store. The host validates each boot plan and appends the current host
  time and a fresh random seed before handing the plan to the agent.
  Diagnostics wait for room in the bounded host log queue.
- **Native code.** The host routes MMIO over each device's request and reply
  stream and checks mappings, access widths, replies, and deadlines. The CLI
  and the broker run network policy using `terra-policy`.

See the linkers in [the share module](../crates/terra-runtime/src/component/share.rs)
and [the vsock module](../crates/terra-runtime/src/component/vsock.rs), and the
[component grant tests](../crates/terra-runtime/tests/integration/component_grants.rs).

## Scope of a guest RAM grant

A faulty or malicious component can access its own Wasm memory and call its
registered imports. A guest RAM grant covers the whole VM, so a device with
that grant can still corrupt its own guest. See the other host isolation layers
in the [security model](security.md#layers-on-the-host).
