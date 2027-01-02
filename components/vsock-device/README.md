# Vsock device library

`terra-vsock-device` validates virtio-vsock packet headers and manages
connection state, bounded queues, and credits for one device. The guest uses
CID 3 and the host uses CID 2. The frontend initiates publication streams, and
the guest initiates the other streams.

| Endpoint | Guest port | Host port | Receive window | Reply/credit bound |
| --- | --- | --- | --- | --- |
| Agent | 6000 | 6000 | 64 KiB | 256 KiB |
| Control | 6001 | 6001 | 32 KiB | 128 KiB |
| TCP | Nonzero, excluding 6000/6001/6004 | 6002 | 64 KiB per flow | 80 KiB per flow |
| UDP | Nonzero, excluding 6000/6001/6004 | 6003 | 64 KiB per flow | 80 KiB per flow |
| Publication (frontend initiated) | 6004 | `0x100000..0x200000` | 64 KiB per flow | 80 KiB per flow |

TCP, UDP, and publication flows use at most 1024 sockets in total. A retiring
flow holds its slot until the frontend releases its binding and queued reset.
Flow input windows total at most 64 MiB, and the bytes that guests have not
acknowledged at most 80 MiB. Agent and control have separate reserves.
TCP publication uses one stream per accepted host connection. UDP publication
uses one per listener family.

The caller handles direct packet payloads and the library accounts for their
receive window and send credit. Other input waits in a FIFO bounded by the
receive window. Reply queues hold at most 128 items per connection, and the
device queues at most 32 empty resets for rejected tuples. Queue and header
metadata and caller-owned buffers sit outside these payload limits.

A `ConnectionId` binds endpoint kind, guest port, and a fresh connection
number. Host operations reject stale connection numbers. Reply scheduling
rotates among agent, control, and flow classes, and among connections within
the flow class. Half-close preserves accepted input, and host FIN follows queued
output. Network failure retires network connections. A device reset retires
every connection.

The vsock frontend runs the library in its Wasm store and handles descriptor
access and broker resources. The broker authorizes network access. See
[packet.rs](src/packet.rs), [switch.rs](src/switch.rs), [tests.rs](src/tests.rs),
and [the network transport](../../README.dev.md#network-transport).
