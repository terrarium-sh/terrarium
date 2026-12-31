# Component authority

Terra runs the virtual machine monitor (VMM) and virtual devices as Wasm
components in the VM worker. A component can call a host function only if its
WebAssembly Interface Types (WIT) world imports it and the native linker
provides it.

## How the list is checked

[`check-component-authority.py`](../scripts/checks/check-component-authority.py)
compares the imports of each built production component with the
[reviewed inventory](../scripts/checks/component-authority.json). The inventory
includes resource destructors and interfaces containing only types. `make verify`
fails if the component list or imports differ. Review the scope of each new
import before updating the inventory and this guide. The `component_grants`
tests check that the boot and interrupt controller components link with an
empty linker and test which linkers grant individual capabilities.

The agent builds for `wasm32-wasip3` so Yamux can use the standard monotonic
clock. The other components build for `wasm32-unknown-unknown`.

## Imports

| Component | Imports | Scope and validation |
| --- | --- | --- |
| Interrupt controller (Windows x86-64) | None | Native code calls its exports and validates the interrupt vectors and destinations it returns. |
| VMM | VM and vCPU resources, lifecycle events and shutdown | The resources belong to the VM the host prepared for this box. |
| Boot | None | Native code passes machine and kernel information to `stage`, then validates the returned layout before writing to guest RAM. |
| Block | Guest RAM, interrupt, disk capacity, reads, writes, discard, and sync | One fixed-size disk and its device interrupt. The host checks every requested disk range. |
| Share | Guest RAM, interrupt, share operations on `descriptor` and `opened` resources, monotonic clock `now` and `wait-for` | One directory from the recipe, with host descriptors from a VM-wide pool. The clock supports caching, pruning, and retry delays. |
| Memory | Guest RAM, interrupt, memory discard | Reclaims validated ranges in the device's own VM. |
| Vsock frontend | Guest RAM, interrupt, agent pipe, broker TCP, UDP, and DNS operations, published ports, monotonic clock `wait-for` | One vsock device and its network streams. The broker checks outbound destinations and published port grants. |
| Agent | Agent endpoint, authorized service streams, clocks, WASI CLI | The agent relays this box's sessions and diagnostics. WASI gets an empty environment and argument list, closed stdin, and sinks for stdout and stderr. |

## How grants are wired

A role's linker registers its host interfaces. The component's store keeps
its linear memory and resource table separate from other stores.

- **Guest RAM.** The VM and devices with memory grants share the same native
  backing for guest RAM. Components specify the guest address and length of
  each range. The validator admits at most 64 ranges per call, and 64 KiB
  copied to or from a component or 256 KiB moved past it. It resolves every
  range to mapped RAM before moving bytes. `memory.read` and `memory.write`
  copy headers, descriptors, ring entries, and control messages.
  `memory.read-u16` orders ring index and flag reads after the device's
  previous writes and before its subsequent reads.
- **Payloads.** Host code moves bulk data between guest RAM and the granted
  disk, file, network stream, or agent pipe. These transfers bypass Wasm
  memory. The vsock frontend can buffer data the guest sends before the
  socket has a host peer. A device reset waits for in-flight guest RAM
  transfers before the guest can reuse their buffers.
- **Interrupts.** The host tracks pending interrupts, pulses device interrupt
  lines, and handles the guest's interrupt status and acknowledge registers.
  A component can raise or clear only its own device's interrupt.
- **Share.** The host accepts `descriptor` and `opened` resources from the
  share component's resource table. It resolves one path component at a time
  from the granted directory handle without following host symlinks. Native
  host code checks file types and access mode for each operation that needs
  them. Dropping an `opened` resource schedules the file close on a blocking
  worker.
- **Network.** The frontend handles device interrupts, packet parsing, and
  control frames and calls the broker directly. The broker holds the host
  sockets and receives data and opaque resource handles over IPC. Guest RAM
  stays mapped in the VM worker. TCP open requests carry typed options for
  `inline-urgent` and keepalive. See
  [network transport](../README.dev.md#network-transport).
- **Agent.** A bounded pipe connects the frontend to the agent store. The host
  appends the current host time and a fresh random seed to the boot plan it
  passes to the agent. Diagnostics wait for room in the bounded host log queue.
- **Native routing.** The host sends memory-mapped I/O (MMIO) requests and
  replies over the device's stream. It checks mappings, access widths,
  replies, and deadlines. The CLI and the broker share the `terra-policy`
  network policy implementation.

See the [share linker](../crates/terra-runtime/src/component/share.rs),
[vsock linker](../crates/terra-runtime/src/component/vsock.rs), and
[component grant tests](../crates/terra-runtime/tests/integration/component_grants.rs).

## Scope of a guest RAM grant

A faulty or malicious component can access its own linear memory and call its
registered imports. A guest RAM grant covers all mapped RAM in its VM, so a
device with that grant can read or corrupt data anywhere in its guest's RAM.
See the [security model](security.md#layers-on-the-host) for the other layers
of host isolation.
