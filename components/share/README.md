# Share component

`terra-share-component` implements virtio-fs in WebAssembly. It parses FUSE
requests from guest queues on the MMIO device and calls the host through
`terra:share@0.1.0`.

The host provides bounded access to guest RAM and the device interrupt.
Filesystem operations use `descriptor` and `opened` resources scoped to a
single mounted directory. To recover an evicted handle, the host reopens the
object from its parent and name, checking each step. The pool caps open host
handles across the VM's shares.
See [ShareHost](../../crates/terra-runtime/src/component/share/host.rs) and
[SharePool](../../crates/terra-platform/src/filesystem/share_pool.rs).

The guest kernel keeps a `FUSE_TERRA_RECEIVE_PRUNE` request pending. The
component responds with nodes for the guest to drop to keep the node table
bounded. The guest caches names and attributes for one second before checking
the host again. The host transfers file contents directly between the file and
guest RAM.

See [the transport](src/transport.rs) for request handling,
[wire.rs](src/wire.rs) for the wire format, and [share.wit](wit/share.wit) for
the host interface.

## Remounting a share

When Linux removes the last mount of a share, `virtio_fs_conn_destroy`
drains the virtio-fs queues. By the time the next mount sends `INIT`,
all requests from the previous mount have finished.

A modified guest can send `INIT` while a request is still running. The same
node ID might then refer to a different file. When the request finishes,
the component checks `MountIdentity` before updating the node or handle
table.

The share's root directory and permissions stay the same across mounts, so
`INIT` can proceed without waiting for host I/O. For example, if `INIT`
arrives during a `CREATE`, the host can still finish creating the file.
The guest then gets `ENODEV` because the component can't add the old
request's handle to the new mount.
