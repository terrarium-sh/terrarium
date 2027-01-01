//! Share component bindings.

/// The store entry behind the `opened` resource; `with` takes only paths.
pub type OpenedEntry = std::sync::Arc<terra_platform::filesystem::share::Opened>;

wasmtime::component::bindgen!({
    world: "device",
    path: "../../components/share/wit",
    exports: { default: async },
    with: {
        "terra:host/memory@0.1.0": crate::component::bindings::memory,
        "terra:host/interrupt@0.1.0": crate::component::bindings::interrupt,
        "terra:mmio/types@0.1.0": crate::component::mmio::bindings::canonical::types,
        "terra:share/host.opened": OpenedEntry,
    },
});

pub(crate) use Device as ShareComponent;
pub(crate) use terra as wit;
