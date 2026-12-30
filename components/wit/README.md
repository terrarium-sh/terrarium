# Shared component interfaces

The shared WIT packages define host capabilities and block operations in
`terra/`, device MMIO streams in `mmio/`, VM lifecycle and vCPU resources in
`vmm/`, guest byte streams and restricted broker methods in `network/`, and
the agent's end of the fixed pipe in `vsock/`. See the [upstream sources
for the pinned WASI packages](wasi/README.md).

Component WIT directories use relative symbolic links to these sources. Edit
the shared definitions here. Each component world selects its imports and
exports explicitly.

`terra:mmio/device.serve` carries device reads, writes, and close. Device
interfaces define their own configuration and operations and share
`terra:mmio/types.device-error`.

## Capability boundary

A component can call only the interfaces that its world imports and its native
linker implements.

| Component | Component-specific host capabilities |
| --- | --- |
| block | Bounded guest RAM, its interrupt, its disk grant |
| share | Bounded guest RAM, its interrupt, Terra share host interface (`descriptor` and `opened` resources) for one mounted directory, monotonic clock for cache, prune, and retry timers |
| mem | Bounded guest RAM, its interrupt, bounded page discard |
| vsock-frontend | Bounded guest RAM, its interrupt, fixed agent pipe, policy-controlled TCP/UDP and DNS, published ports, monotonic clock `wait-for` |
| agent | Fixed agent stream, authorized local-client streams, boot plan, stop signal, and clocks |
| boot | None. The host supplies machine and kernel information through an export. |
| vmm | VM and vCPU resources, lifecycle events, and shutdown |
| interrupt-controller | None. The host calls controller exports. |

The vsock frontend enforces opening deadlines. The native broker manages peer
and DNS expiry. The agent uses timers and system time to synchronize the guest
clock. The host validates the boot plan and adds the host time and random seed.

The agent targets `wasm32-wasip3` so Yamux can use the standard monotonic clock.
Other components target `wasm32-unknown-unknown` to keep the Rust standard library
from adding WASI imports. The native linker explicitly supplies the agent's
WASI imports. Components import clocks when protocol timers or guest clock
synchronization require them.

`check-component-authority.py` checks the imports of each built component.
`component_grants` probes the native linkers to verify the resource grants in
the table. See the [component authority inventory](../../docs/component-authority.md)
for each imported function and resource scope.

The vsock frontend and agent use separate stores. The frontend calls the
restricted broker directly for network requests. Its fixed pipe carries only
agent bytes.

`make verify-wit` checks that the links resolve inside this directory. Component
builds run this check before parsing and compiling the interfaces.

On Windows, enable Developer Mode or use an account with symlink privileges.
Clone with `git -c core.symlinks=true clone <repository>` to pass the link check.
Windows CI sets `core.symlinks` before checkout.
