# Vsock frontend component

`terra-vsock-frontend-component` handles the stock virtio-vsock device and
restricted network broker in one Wasm store. Its ordinary Rust libraries
[device-transport](../device-transport/src/lib.rs) and
[vsock-device](../vsock-device/src/lib.rs) validate MMIO, split rings, packets,
connection identities, credits, and aggregate budgets.

Guest CID 3 connects to host CID 2: agent port 6000, control port 6001, one
stream per TCP socket on port 6002, and one stream per UDP socket on port 6003.
TCP and UDP complete a bounded opening handshake before carrying raw TCP
bytes or framed UDP datagrams and asynchronous errors. The agent's userspace
control connection carries readiness and DNS. Accepted published TCP
connections open frontend-initiated streams to the guest listener on port 6004.
Each published UDP listener family owns at most one publication stream carrying
datagram frames; the broker permits replies only to recent inbound peers.
After a stream closes or resets, the listener retires its old flow and grant;
the next host datagram opens a fresh stream and peer grant without periodic retry.
The frontend calls the broker operations directly.

Each UDP socket owns one unconnected broker socket. Each destination requires
broker authorization; a denied send preserves the socket for another
destination. The frontend relays datagram frames without reading them. For TCP and
UDP, host-service address translation, peer authorization and expiry belong to
the broker.

The agent stays in a separate store behind one fixed stream. The frontend
imports bounded guest memory, its interrupt, the restricted broker, the
monotonic clock, and the agent stream. It receives no agent filesystem or
session services. Local-only mode denies network endpoints. Broker loss
retires and disables network connections while the agent remains available;
a physical device reset disconnects every connection.

The device reserves agent and control budgets separately from the socket limit
that TCP, UDP and publications share; the network transport lists that limit and
each stream's payload budgets. Control allows 16 concurrent DNS queries. Async
broker operations and readiness resume bounded work. The host moves the payload
of an open stream between guest RAM and the agent pipe or broker flow. Only
headers, control messages, and what the guest sends before its stream has a host
peer enter Wasm. TCP/UDP opening, control startup, and publication headers have
a 30-second deadline.

See [frontend.wit](wit/frontend.wit), [the network transport](../../README.dev.md#network-transport),
and [the authority inventory](../../docs/component-authority.md).
