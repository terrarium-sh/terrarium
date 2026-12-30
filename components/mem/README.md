# Memory device component

`terra-mem-component` implements virtio-balloon. It services balloon queues
and asks the host to discard eligible guest RAM pages from the ranges reported
by the guest.

Its WIT imports provide bounded guest RAM copies, the device's interrupt,
and page discard. See [transport.rs](src/transport.rs),
[lib.rs](src/lib.rs), [mem.wit](wit/mem.wit), and the native
[memory host adapter](../../crates/terra-runtime/src/component/mem/host.rs).
