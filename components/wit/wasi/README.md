# WASI interface provenance

These interfaces come from [WebAssembly/WASI v0.3.1 at
`59e48bfe3fae9bf2480eb15abd8f55999eb3b395`](https://github.com/WebAssembly/WASI/tree/59e48bfe3fae9bf2480eb15abd8f55999eb3b395/proposals).

Each package combines the upstream `wit/*.wit` files in filename order, keeps
one package declaration, and trims trailing whitespace. It preserves the
upstream definitions and version annotations. The repository records the
upstream license in `packaging/licenses/WASI-W3C.txt`.

The component integration tests check compatibility between the pinned runtime
and bindings. The Component toolchain section of `README.dev.md` lists the pins.
