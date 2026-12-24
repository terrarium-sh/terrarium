//! Native device handles for host-issued MMIO and lifecycle requests.

use super::{
    Arc, Command, DEVICE_SPAN, DevicePlan, DeviceRegistration, Mutex, Ordering, Queue, QueueError,
    submit_async,
};
use crate::box_runtime::BoxRuntime;
use crate::machine::{Architecture, DeviceKind};
use std::sync::atomic::AtomicBool;

#[derive(Copy, Clone, Eq, PartialEq)]
enum DeviceState {
    Open,
    Closing,
    Closed,
}

#[derive(Clone)]
pub struct MmioDevice {
    device: Arc<DeviceRegistration>,
    sender: Queue,
    state: Arc<Mutex<DeviceState>>,
    admission: Arc<Mutex<Option<String>>>,
    failure: Arc<Mutex<Option<String>>>,
}

impl MmioDevice {
    pub(crate) fn grant_worker(
        root: &mut BoxRuntime,
        kind: DeviceKind,
        setup: crate::box_runtime::setup::Setup,
    ) -> wasmtime::Result<Self> {
        root.mmio
            .as_ref()
            .ok_or_else(|| wasmtime::Error::msg("MMIO service missing"))?;
        wasmtime::ensure!(
            root.component_count() < crate::box_runtime::MAX_BOX_COMPONENTS,
            "box has too many components"
        );
        let config = root.store.data().platform.machine_config().cloned();
        let instance = root
            .mmio
            .as_mut()
            .ok_or_else(|| wasmtime::Error::msg("MMIO service missing"))?;
        let interrupts = instance
            .interrupts
            .as_mut()
            .ok_or_else(|| wasmtime::Error::msg("device interrupts not connected"))?;
        let slot = u32::try_from(instance.device_plan.len())?;
        let (base, size, irq) = if let Some(config) = config {
            let ordinal = instance
                .device_plan
                .iter()
                .filter(|plan| plan.device.kind == kind)
                .count();
            let device = crate::machine::find_device(config.devices(), kind, ordinal)?;
            let span = match config.architecture() {
                Architecture::X86 => terra_limits::X86_MMIO_STRIDE,
                Architecture::Arm => terra_limits::ARM_VIRTIO_MMIO_STRIDE,
            };
            (device.mmio_base, span, device.irq)
        } else {
            (u64::from(slot) * DEVICE_SPAN, DEVICE_SPAN, slot)
        };
        let device = Arc::new(DeviceRegistration {
            kind,
            slot,
            base,
            size,
            closed: AtomicBool::new(false),
            interrupt: interrupts.connect(irq),
        });
        let channel = Self {
            device: Arc::clone(&device),
            sender: instance.sender.clone(),
            state: Arc::new(Mutex::new(DeviceState::Open)),
            admission: Arc::clone(&instance.admission),
            failure: Arc::clone(&instance.failure),
        };
        instance.device_plan.push(DevicePlan { device, setup });
        Ok(channel)
    }

    pub(crate) fn revoke_worker(&self, root: &mut BoxRuntime) -> wasmtime::Result<()> {
        let instance = root
            .mmio
            .as_mut()
            .ok_or_else(|| wasmtime::Error::msg("MMIO service missing"))?;
        wasmtime::ensure!(
            instance
                .device_plan
                .last()
                .is_some_and(|plan| Arc::ptr_eq(&plan.device, &self.device)),
            "device is not the latest box grant"
        );
        instance.device_plan.pop();
        Ok(())
    }

    /// Returns `None` for a device that is closed already.
    fn begin_close(&self) -> wasmtime::Result<Option<CloseGuard>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match *state {
            DeviceState::Open => *state = DeviceState::Closing,
            DeviceState::Closed => return Ok(None),
            DeviceState::Closing => return Err(wasmtime::Error::msg("MMIO device unavailable")),
        }
        Ok(Some(CloseGuard {
            state: Arc::clone(&self.state),
            device: Arc::clone(&self.device),
        }))
    }

    pub async fn close_async(&self) -> wasmtime::Result<()> {
        let Some(closing) = self.begin_close()? else {
            return Ok(());
        };
        submit_async(
            &self.sender,
            &self.admission,
            &self.failure,
            Command::Close(self.device.slot),
            Some(closing),
        )
        .await
        .map(|_| ())
        .map_err(QueueError::into_error)
    }
}

/// Marks the device closed once its close was answered or given up.
pub(super) struct CloseGuard {
    state: Arc<Mutex<DeviceState>>,
    device: Arc<DeviceRegistration>,
}

impl Drop for CloseGuard {
    fn drop(&mut self) {
        *self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = DeviceState::Closed;
        self.device.closed.store(true, Ordering::Release);
    }
}

#[cfg(any(test, feature = "test-support"))]
mod test_support;

#[cfg(test)]
mod tests {
    use super::super::{InterruptLines, Pending};
    use super::*;

    fn test_device() -> (MmioDevice, tokio::sync::mpsc::Receiver<Pending>) {
        let (sender, commands) = super::super::create_queue();
        let device = MmioDevice {
            device: Arc::new(DeviceRegistration {
                kind: DeviceKind::Block,
                slot: 0,
                base: 0,
                size: DEVICE_SPAN,
                closed: AtomicBool::new(false),
                interrupt: InterruptLines::new(|_| Ok(())).connect(0),
            }),
            sender,
            state: Arc::new(Mutex::new(DeviceState::Open)),
            admission: Arc::new(Mutex::new(None)),
            failure: Arc::new(Mutex::new(None)),
        };
        (device, commands)
    }

    #[test]
    fn abandoned_sync_waiters_leave_the_close_to_the_request() {
        use super::super::{Reply, ReplySender, RoutedReply, enqueue_reply};

        for resolution in [Some(true), Some(false), None] {
            let (device, mut commands) = test_device();
            let closing = device.begin_close().unwrap().unwrap();
            let (reply, response) = std::sync::mpsc::sync_channel(1);
            enqueue_reply(
                &device.sender,
                &device.admission,
                Command::Close(0),
                ReplySender::Sync(reply),
                Some(closing),
            )
            .unwrap();
            drop(response);
            assert!(device.close().is_err());
            assert!(device.read(0, 4).is_err());
            let pending = commands.try_recv().unwrap();
            match resolution {
                Some(true) => pending.reply.send(Ok(RoutedReply {
                    slot: 0,
                    reply: Reply {
                        sequence: 0,
                        value: 0,
                        error: None,
                    },
                })),
                Some(false) => {
                    pending
                        .reply
                        .send(Err(QueueError::Failure(wasmtime::Error::msg(
                            "close failed",
                        ))));
                }
                None => drop(pending),
            }
            assert!(*device.state.lock().unwrap() == DeviceState::Closed);
        }
    }

    #[test]
    fn a_rejected_close_closes_the_device() {
        let (device, _commands) = test_device();
        *device.admission.lock().unwrap() = Some("stopped".to_owned());
        assert!(device.close().is_err());
        assert!(*device.state.lock().unwrap() == DeviceState::Closed);
        device.close().unwrap();
    }

    #[tokio::test]
    async fn cancelled_close_stays_in_flight_until_the_bridge_resolves_it() {
        let (device, mut commands) = test_device();
        let pending = {
            let close = device.close_async();
            tokio::pin!(close);
            tokio::select! {
                result = &mut close => panic!("close completed before reply: {result:?}"),
                pending = commands.recv() => pending.unwrap(),
            }
        };
        assert!(*device.state.lock().unwrap() == DeviceState::Closing);
        assert!(device.close().is_err());
        assert!(device.read(0, 4).is_err());
        drop(pending);
        assert!(*device.state.lock().unwrap() == DeviceState::Closed);
        device.close_async().await.unwrap();
    }

    #[tokio::test]
    async fn failed_or_cancelled_setup_cannot_produce_a_ready_runtime() {
        for cancel in [false, true] {
            let engine = crate::engine::device_engine().unwrap();
            let mut runtime =
                BoxRuntime::new(&engine, crate::box_runtime::store::BoxHost::new()).unwrap();
            crate::component::mmio::tests::initialize_test_mmio(&mut runtime).unwrap();
            let registry = Arc::downgrade(&runtime.mmio.as_ref().unwrap().devices);
            let cancelled = tokio_util::sync::CancellationToken::new();
            let owner = cancelled.clone().drop_guard();
            let (entered, started) = tokio::sync::oneshot::channel();
            let setup: crate::box_runtime::setup::Setup = Box::new(move |_, _| {
                Box::pin(async move {
                    let _owner = owner;
                    let _ = entered.send(());
                    if cancel {
                        std::future::pending::<()>().await;
                    }
                    wasmtime::bail!("injected setup failure")
                })
            });
            MmioDevice::grant_worker(&mut runtime, DeviceKind::Block, setup).unwrap();
            {
                let preparation = runtime.prepare();
                tokio::pin!(preparation);
                if cancel {
                    tokio::select! {
                        result = &mut preparation => panic!("setup completed: {}", result.is_ok()),
                        result = tokio::time::timeout(std::time::Duration::from_secs(5), started) => {
                            result.unwrap().unwrap();
                        }
                    }
                } else {
                    assert!(preparation.await.is_err());
                }
            }
            assert!(cancelled.is_cancelled());
            assert!(registry.upgrade().is_none());
        }
    }

    #[tokio::test]
    async fn device_grants_count_manually_attached_workers_towards_box_capacity() {
        let engine = crate::engine::device_engine().unwrap();
        let mut runtime =
            BoxRuntime::new(&engine, crate::box_runtime::store::BoxHost::new()).unwrap();
        crate::component::mmio::tests::initialize_test_mmio(&mut runtime).unwrap();
        for _ in 0..crate::box_runtime::MAX_BOX_COMPONENTS {
            let worker = runtime.new_child(crate::box_runtime::store::RootHost::new());
            runtime.attach_child(worker).unwrap();
        }
        let setup: crate::box_runtime::setup::Setup =
            Box::new(|_, _| Box::pin(async { panic!("over-capacity setup must not run") }));
        let error = MmioDevice::grant_worker(&mut runtime, DeviceKind::Block, setup)
            .err()
            .unwrap();
        assert_eq!(error.to_string(), "box has too many components");
    }

    #[tokio::test]
    async fn granting_a_worker_requires_an_initialized_mmio_service() {
        let engine = crate::engine::device_engine().expect("engine");
        let mut runtime =
            BoxRuntime::new(&engine, crate::box_runtime::store::BoxHost::new()).expect("runtime");
        let setup: crate::box_runtime::setup::Setup =
            Box::new(|_, _| Box::pin(async { unreachable!() }));

        let error = MmioDevice::grant_worker(&mut runtime, DeviceKind::Block, setup)
            .err()
            .expect("MMIO service is required");

        assert!(error.to_string().contains("MMIO service missing"));
    }
}
