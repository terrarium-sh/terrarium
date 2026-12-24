# Share component

`terra-share-component` is the WebAssembly virtio-fs device. It parses FUSE
requests from guest queues and serves filesystem operations over the MMIO device interface through `terra:share@0.1.0`.

The native [ShareHost](../../crates/terra-runtime/src/component/share/host.rs)
exposes the Terra `descriptor` and `opened` resources for this store's single
mounted grant. A descriptor names a host object by its parent and name and is
reopened, one checked step at a time, whenever no host descriptor holds it;
[the pool](../../crates/terra-platform/src/filesystem/share_pool.rs) keeps those
host descriptors within one VM-wide budget. The store receives bounded guest
RAM and its interrupt; it receives no WASI filesystem
imports or preopens.

The guest kernel parks a `FUSE_TERRA_RECEIVE_PRUNE` request; the component answers it
with the nodes the guest should drop so the node table stays bounded. Host edits
reach the guest only through its one-second name and attribute cache.
File contents move between guest RAM and the host file without entering Wasm.

The protocol, grants and wire format are described in
[the transport](src/transport.rs), [wire format](src/wire.rs), and
[share.wit](wit/share.wit).
