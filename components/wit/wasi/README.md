# WASI interface provenance

These interfaces come from [WebAssembly/WASI v0.3.3 at
`b21c0a17b777e13af68e2a34dd4e3b4ec4523b3e`](https://github.com/WebAssembly/WASI/tree/b21c0a17b777e13af68e2a34dd4e3b4ec4523b3e/proposals).

Each package combines the upstream `wit/*.wit` files in filename order, keeps
one package declaration, and trims trailing whitespace. It preserves the
upstream definitions and version annotations. The repository records the
upstream license in `packaging/licenses/WASI-W3C.txt`.

The component integration tests check compatibility between the pinned runtime
and bindings. The Component toolchain section of `README.dev.md` lists the pins.
