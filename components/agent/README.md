# Agent component

`terra-agent-component` runs in WebAssembly on the host. It talks to the [guest
agent](../../crates/terra-agent), which runs as PID 1 inside the VM. The
component forwards the boot plan and stop signal, keeps the guest clock in sync
and multiplexes authorized client streams over one vsock connection using
Yamux. The vsock frontend handles this connection and guest networking in its
own Wasm store.

The component imports the fixed stream, authorized local-client streams,
lifecycle controls, and clocks. The host builds the boot plan, limits its size
and appends the current host time and a fresh random seed. Session and
filesystem operations pass through host-authorized client streams. See [the
worker](src/worker.rs), [the byte-stream adapter](src/byte_stream.rs),
[agent.wit](wit/agent.wit), and the native [agent host
adapter](../../crates/terra-runtime/src/component/agent/host.rs).
