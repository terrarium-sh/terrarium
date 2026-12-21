pub mod agent;
pub(crate) mod bindings;
pub mod block;
pub(crate) mod clocks;
pub mod context;
pub mod interrupt_controller;
pub mod mem;
pub mod mmio;
pub mod network;
pub mod relay;
pub mod share;
pub mod vmm;
pub mod vsock;

pub use terra_platform::filesystem::AccessMode;

pub(crate) fn recorded_failure(failure: &std::sync::Mutex<Option<String>>) -> Option<String> {
    failure
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

pub type InterruptCallback = std::sync::Arc<dyn Fn(bool) -> wasmtime::Result<()> + Send + Sync>;

mod device_loop;

pub use mmio::MmioDevice;

#[cfg(test)]
pub(crate) use tests::StandaloneDevice;

#[cfg(test)]
mod tests {
    use super::MmioDevice;

    #[derive(Clone)]
    pub(crate) struct StandaloneDevice {
        pub(super) device: MmioDevice,
        pub(super) _runtime: std::sync::Arc<crate::box_runtime::BoxRuntimeHandle>,
    }

    impl std::ops::Deref for StandaloneDevice {
        type Target = MmioDevice;
        fn deref(&self) -> &Self::Target {
            &self.device
        }
    }
}
