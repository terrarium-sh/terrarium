//! Agent role component bindings.

wasmtime::component::bindgen!({
    world: "role",
    path: "../../components/agent/wit",
    exports: { default: async },
    imports: {
        default: trappable,
        "terra:agent/host-service.[method]client.connect": store | trappable,
        "terra:agent/host-service.listener": store | trappable,
        "terra:agent/host-service.plan": store | trappable,
        "terra:agent/host-service.stop": store | trappable,
    },
});

pub(crate) use Role as AgentBindings;
pub use exports::terra::agent::api::Event as AgentEvent;
pub(crate) use terra as wit;
