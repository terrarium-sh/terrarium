//! Share component bindings.

/// The store entries behind the `descriptor` and `opened` resources; `with` takes only paths.
pub type DescriptorEntry = std::sync::Arc<terra_platform::filesystem::share_pool::Descriptor>;
pub type OpenedEntry = std::sync::Arc<terra_platform::filesystem::share_pool::Opened>;

wasmtime::component::bindgen!({
    world: "device",
    path: "../../components/share/wit",
    exports: { default: async },
    imports: {
        "terra:share/host.read-directory": store | trappable,
    },
    with: {
        "terra:host/memory@0.1.0": crate::component::bindings::memory,
        "terra:host/interrupt@0.1.0": crate::component::bindings::interrupt,
        "terra:mmio/types@0.1.0": crate::component::mmio::bindings::canonical::types,
        "terra:share/host.descriptor": DescriptorEntry,
        "terra:share/host.opened": OpenedEntry,
    },
});

pub(crate) use Device as ShareComponent;
pub(crate) use terra as wit;
