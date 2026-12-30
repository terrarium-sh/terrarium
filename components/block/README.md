# Block device component

`terra-block-component` implements virtio-blk in WebAssembly. It parses requests
from guest queues and sends reads, writes, flushes, and discards to the disk
granted to that device instance. The component uses explicit host imports to
access bounded guest RAM and raise its interrupt. The host transfers disk
payloads directly between the disk and guest RAM.

The native host adapter supplies the disk grant and device context.
See [device-transport](../device-transport/src/lib.rs) for shared MMIO and
split-ring logic, [lib.rs](src/lib.rs) for the device implementation,
[host.wit](wit/host.wit) for the interface, and
[BlockHost](../../crates/terra-runtime/src/component/block/host.rs) for the adapter.
