//! Shared device host interfaces.

wasmtime::component::bindgen!({
    world: "host-interfaces",
    path: "../../components/wit/terra",
    imports: { "terra:host/interrupt": trappable },
});

pub use terra::host::{interrupt, memory};
