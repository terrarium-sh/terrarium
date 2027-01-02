# Share component

`terra-share-component` implements virtio-fs in WebAssembly. It parses FUSE
requests from guest queues on the MMIO device and calls the host through
`terra:share@0.1.0`.

The component owns the protocol state: node IDs, lookup counts, names, open
files and directories, and directory listings. The host keeps one open root
directory per share and the files and directories the guest has open, which
are the `opened` resources. Those count against one descriptor budget for the
whole VM. A lookup returns an object's metadata and identity and keeps nothing
open. The host transfers file contents directly between the file and guest RAM.
See [ShareHost](../../crates/terra-runtime/src/component/share/host.rs) and
[the share operations](../../crates/terra-platform/src/filesystem/share/operations.rs).

See [the transport](src/transport.rs) for request handling,
[wire.rs](src/wire.rs) for the wire format, and [share.wit](wit/share.wit) for
the host interface.

## Names and identities

Each node records its parent and the name it was last seen under. A request
builds the path from those records, below the nearest directory the guest has
open or else below the share root. The host resolves the path for that call only
and never leaves the share. It then checks that it found
the expected object. If not, the answer is `ESTALE` and nothing changes, so a
file that took another's place on the host is never truncated or modified.

- A rename updates one record, and the nodes below a renamed directory follow.
  A request that raced with a rename gets one more attempt.
- A file's hard links share one node, found by the file's identity. The node
  keeps the last name it was seen under. overlayfs can give a new link an
  identity of its own, and then a second node.
- An unlinked file is reachable only through its open handles. Removing the
  last name retires the identity, so a new file that gets the same inode number
  gets a new node. On Linux, the identity of a file or directory includes its
  creation time. On a filesystem without its own block device (overlayfs,
  Btrfs, ZFS, NFS) it is the inode number alone, as overlayfs changes that time
  when it copies an object up for its first change.
- Requests on an open file or directory use its handle, whatever its name is
  now. What is below an open directory stays reachable when the host moves it.
- A path may hold 8 KiB. A request that would give something a longer name below
  the root fails with `ENAMETOOLONG`. Renaming a directory can still push what is
  below it past the limit; that is then reachable only through an open directory.
- On a host filesystem that gives a file a new inode number while it is unused
  (vfat, exFAT, some FUSE filesystems) or when it first changes (overlayfs, for
  a file with several links), a request can find its node stale. Linux
  then looks the name up again, but a process whose working directory went stale
  must `cd` again.

## Caching and limits

Names and attributes stay valid in the guest for one second, and so does the
answer that a name is missing. Linux keeps an unused name that is still valid,
and every cached name holds a node here. Past three quarters of the node table,
new names are therefore sent with no lifetime, and the guest drops them after
their last use. The device frees a node when the guest forgets it and no open
handle or child node needs it. If that happens during an open, the request
returns `ENOENT` when it tries to register the handle.

A listing sends each name with its attributes (`READDIRPLUS`), so the guest need
not look it up. The guest may never use those names, so listings add nodes only
until half of the table is used. After that, a name without a node comes without
attributes, and the guest looks it up when it needs it.

Linux sends `FORGET` on the high-priority queue, which the device serves while
other requests wait. It also accepts `BATCH_FORGET` with up to 4,096 entries.
A short, bounded retry at capacity gives pending forgets time to arrive. Table
and descriptor limits apply even if the guest keeps every reference.

## Remounting a share

When Linux removes the last mount of a share, `virtio_fs_conn_destroy`
drains the high-priority queue and sends `DESTROY`. The device drops the
old mount's node and open-handle tables. The root capability lives for the
life of the device. A driver reset can retire the device without sending
`DESTROY`. Only open writers remain for the shutdown flush. In-flight
requests keep their own references until they finish.

A modified guest can send `INIT` while a request is still running. The same
node ID might then refer to a different file. When the request finishes,
the component checks `MountIdentity` before updating the node or handle
table.

The share's root directory and permissions stay the same across mounts, so
`INIT` can proceed without waiting for host I/O. For example, if `INIT`
arrives during a `CREATE`, the host can still finish creating the file.
The guest then gets `ENODEV` because the component can't add the old
request's handle to the new mount.
