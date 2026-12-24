# Component authority

Each Wasm component can call only the host functions it is given. This page
lists what each component imports and why.

## How the list is checked

[`check-component-authority.py`](../scripts/checks/check-component-authority.py)
reads the imports from each built production component and compares them with
[`component-authority.json`](../scripts/checks/component-authority.json). The
list is exact, down to resource destructors and empty type interfaces. A new
import or component fails `make verify` until the list and its reason are
reviewed. The `component_imports` test also proves that boot and the interrupt
controller link with an empty linker.

Components target `wasm32-unknown-unknown`. The agent targets `wasm32-wasip3`
so upstream Yamux can use the standard monotonic clock.

## Imports

| Component | Imports | Why, and what bounds it |
| --- | --- | --- |
| Interrupt controller (Windows x86 only) | None | Gets its operations through exports. Native code validates every vector and destination it returns. |
| VMM | VM and vCPU resources, lifecycle events | Resources are scoped to the prepared machine. |
| Boot | None | Gets the machine configuration and kernel through exports. Native code validates every segment and write before copying into guest RAM. |
| Block | Guest RAM, interrupt, disk read/write/discard/sync | One fixed-size disk and its interrupt line; every disk range is checked. |
| Share | Guest RAM, interrupt, Terra share host interface (`descriptor` and `opened` resources), monotonic clock `now` and `wait-for` | One recipe-selected directory grant; its host descriptors come from one VM-wide pool. The clock times the cache, prune and retry timers. No WASI filesystem interface is linked. |
| Memory | Guest RAM, interrupt, discard | Reclaims checked ranges of its own VM's RAM only. |
| Vsock frontend | Guest RAM, interrupt, the agent pipe, broker TCP/UDP/DNS methods, connections to published ports, `wait-for` | Runs the one vsock device and its network streams. The broker still authorizes every connection. No agent, filesystem or VM imports. |
| Agent | The agent endpoint, authorized service streams, clocks, WASI CLI | No guest RAM, interrupt, broker or filesystem imports. Its environment is empty, stdin is closed and output goes to sinks. |

## How grants are wired

Every linker starts from `wasmtime::component::Linker::new` and adds only that
role's imports. Shared helpers register common capabilities without giving a
component the union of all of them. Each store keeps its own Wasm memory and
resource handles.

- **Guest RAM.** The VM and its devices share one native mapping. Every import
  that moves guest bytes names them as guest ranges and never gets a host
  pointer. One check covers all of them: it admits at most 64 ranges per call,
  and 64 KiB copied to or from a component or 256 KiB moved past it, and
  resolves every range to mapped RAM before a byte moves.
  `memory.read` and `memory.write` copy headers, descriptors and control
  messages, and `memory.read-u16` reads a ring index in order with the device's
  own writes.
- **Payloads.** Disk, file, socket and agent bytes bypass the device
  components: the host moves them between the named ranges and the component's
  own grant. Only what a guest sends on a socket before its stream has a host
  peer waits inside the vsock frontend. A device reset waits for its running
  host I/O, so none of it touches RAM the guest has taken back.
- **Interrupts.** The host keeps each device's pending interrupt, pulses its line
  and answers the guest's status and acknowledge registers. A component can only
  raise or clear its own device's interrupt.
- **Share.** The share host interface registers explicit `descriptor` and
  `opened` resources one operation at a time. A store can pass only resources
  its own table holds, and every one of them descends from its grant's root by
  checked, no-follow name steps; each call checks the object's kind and the
  open's rights. Dropping an opened resource queues the host close off the
  worker. No guest supplies a raw file descriptor, share selector, path flag or
  follow option.
- **Network.** The frontend owns device interrupts, packet parsing and control
  frames, and calls the broker directly. The network process never receives
  guest RAM. TCP opens carry typed options (`inline-urgent`, keepalive); there
  is no generic socket-option call. See
  [network transport](../README.dev.md#network-transport).
- **Agent.** A fixed, bounded pipe carries agent bytes from the frontend to the
  agent's own store. The host validates each boot plan and stamps its clock and
  random seed before the agent gets it. Diagnostics wait for room in the
  bounded host log queue.
- **Native, not Wasm.** MMIO routing has no Wasm store: native code connects
  each device's request/reply stream and checks mappings, access widths,
  replies and deadlines. Network policy runs as native `terra-policy` code in
  the CLI and broker.

The native linkers and their negative tests sit with the capability they grant:
`component/share.rs`, `component/vsock.rs`, and
`tests/integration/component_imports.rs` and `component_grants.rs`.

## What this does not stop

A faulty or malicious component is limited to its own Wasm memory and the calls
it was granted; the [security model](security.md#layers-on-the-host) covers the
rest. A guest-RAM grant covers all of that VM's RAM, not just the device's
queues, so a device can still corrupt its own guest.
