# Vsock frontend component

`terra-vsock-frontend-component` runs the virtio-vsock device in a Wasm store
and calls the restricted native network broker. The frontend uses shared Rust
libraries to validate MMIO, split rings, packets, connection identities,
credits, and aggregate budgets. See [device-transport](../device-transport/src/lib.rs)
and [vsock-device](../vsock-device/src/lib.rs).

Guest CID 3 connects to host CID 2 on port 6000 for the agent, port 6001 for
network control, port 6002 for each TCP socket, and port 6003 for each UDP socket.
TCP and UDP complete a bounded opening handshake before carrying raw TCP
bytes or framed UDP datagrams and asynchronous errors. The agent's userspace
control connection carries readiness and DNS. For each accepted published TCP
connection, the frontend opens a stream to the guest listener on port 6004.
Each published UDP listener family owns at most one publication stream carrying
datagram frames. The broker permits replies only to recent inbound peers.
After a UDP publication stream closes or resets, the listener retires its
flow and grant. The next host datagram opens a fresh stream and peer grant.

Each UDP socket owns one unconnected broker socket. Each destination requires
broker authorization. A denied send leaves the socket available for another
destination. The frontend relays datagram frames as opaque payloads. The
broker handles host-service address translation, peer authorization, and
expiry for TCP and UDP.

The frontend imports bounded guest RAM, its interrupt, the restricted broker,
the monotonic clock's `wait-for` function, and the fixed stream to the agent store.
Local-only mode denies network endpoints. Broker loss retires and disables
network connections while the agent remains available. A device reset
disconnects every connection.

The device reserves agent and control budgets separately from the socket limit
shared by TCP, UDP, and publication. Control allows 16 concurrent DNS queries.
Async broker operations and readiness resume bounded work. The host moves
open-stream payloads directly between guest RAM and the agent pipe or broker
flow. Wasm receives only headers, control messages, and data the guest sends
before its stream has a host peer. TCP and UDP opening, control startup, and
publication headers have a 30-second deadline.

See [frontend.wit](wit/frontend.wit), [the network transport](../../README.dev.md#network-transport),
and [the authority inventory](../../docs/component-authority.md).
