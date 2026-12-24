# Device transport library

`terra-device-transport` is a Rust library for virtio-MMIO register state,
split-ring descriptors, queue entries, completions, doorbells, and the calls to
the guest-memory and interrupt imports. Block, filesystem, memory and vsock
device components reuse these mechanics; the agent shares the doorbell.
The block, filesystem and memory devices also share one [request queue](src/requests.rs),
which answers each guest request with its own future. Such a device stays off
once its running driver resets it, which Linux does only to shut down.

Keeping this code in a library lets the transport rules be tested independently
and shared without merging device implementations. The library holds the one set
of bindings for the imports every device shares, but grants nothing: each
consuming component's WIT world and native linker define its authority, and a
component that calls neither import, such as the agent, does not get them. See [lib.rs](src/lib.rs), the
[component interfaces](../wit/README.md), and the
[authority inventory](../../docs/component-authority.md).
