# Device transport library

`terra-device-transport` handles virtio-MMIO registers, split-ring descriptors,
queue entries, completions, doorbells, and calls to the guest RAM and
interrupt imports. The block, filesystem, memory, and vsock devices use it.
The agent uses its doorbell.

The block, filesystem, and memory devices use a common queue that gives each
guest request its own future. A device using this queue stops accepting
requests once its running driver resets it. Linux uses this reset at shutdown. See
[requests.rs](src/requests.rs).

The library keeps the transport independently testable and defines the import
bindings shared by devices. Each component's WIT world and native linker
determine its capabilities. See [lib.rs](src/lib.rs), the
[component interfaces](../wit/README.md), and the
[authority inventory](../../docs/component-authority.md).
