# Agent component

`terra-agent-component` connects authorized local clients and lifecycle controls
to the guest's fixed agent stream. It forwards the boot plan and stop signal and
multiplexes client streams with Yamux. The vsock frontend carries the fixed
agent stream and handles guest networking in its own Wasm store.

The agent imports the fixed stream, authorized local-client streams, lifecycle
controls, and clocks. The host validates the boot plan and appends the current
host time and a fresh random seed. Session and filesystem operations pass
through host-authorized client streams. See [the worker](src/worker.rs),
[the byte-stream adapter](src/byte_stream.rs), [agent.wit](wit/agent.wit), and the native
[agent host adapter](../../crates/terra-runtime/src/component/agent/host.rs).
