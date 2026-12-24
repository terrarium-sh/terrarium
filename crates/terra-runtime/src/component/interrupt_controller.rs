//! Native boundary for the isolated IOAPIC component.

use crate::box_runtime::store::{StoreHost, StoreState};
use crate::box_runtime::{BoxRuntime, DeviceWorker};
use crate::machine::Architecture;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use tokio::sync::{mpsc as queue, watch};
use wasmtime::component::Component;

#[allow(clippy::same_length_and_capacity)]
mod bindings {
    wasmtime::component::bindgen!({
        world: "interrupt-controller", path: "../../components/interrupt-controller/wit",
        additional_derives: [PartialEq, Eq],
        exports: { default: async },
    });
}

use bindings::exports::terra::interrupt_controller::controller;
pub use controller::X86Interrupt;

const RESPONSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const COMMAND_CAPACITY: usize = 256;
/// Queue slots that pulses leave free, since a refused register access would stop the box.
const RESERVED_FOR_ACCESSES: usize = COMMAND_CAPACITY / 2;

struct ControllerHost;

impl StoreHost for ControllerHost {}

fn inject_x86_interrupt(
    interrupt: X86Interrupt,
    vcpus: u8,
    inject: impl Fn(X86Interrupt) -> wasmtime::Result<()>,
) -> wasmtime::Result<()> {
    wasmtime::ensure!(
        interrupt.vector >= 32,
        "IOAPIC interrupt vector is reserved"
    );
    wasmtime::ensure!(
        interrupt.destination == u8::MAX || interrupt.destination < vcpus,
        "IOAPIC interrupt destination outside vCPU grant"
    );
    inject(interrupt)
}

struct Access {
    offset: u8,
    width: u8,
    write: bool,
    value: u32,
    response: mpsc::SyncSender<wasmtime::Result<u32>>,
}

enum Command {
    Pulse(u8),
    Access(Access),
}

type CompletionSender = watch::Sender<Option<Result<(), String>>>;

#[derive(Clone)]
pub struct IoApicHandle {
    sender: Arc<Mutex<Option<queue::Sender<Command>>>>,
    completion: watch::Receiver<Option<Result<(), String>>>,
}

impl IoApicHandle {
    fn new() -> (Self, queue::Receiver<Command>, CompletionSender) {
        let (sender, receiver) = queue::channel(COMMAND_CAPACITY);
        let (finished, completion) = watch::channel(None);
        (
            Self {
                sender: Arc::new(Mutex::new(Some(sender))),
                completion,
            },
            receiver,
            finished,
        )
    }

    fn sender(&self) -> MutexGuard<'_, Option<queue::Sender<Command>>> {
        self.sender.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Drops a pulse the busy queue has no room for, as the IOAPIC does on a masked pin: the device
    /// repeats it until the guest answers.
    pub fn pulse(&self, irq: u32) -> wasmtime::Result<()> {
        let pin = u8::try_from(irq)?;
        match self.sender().as_ref() {
            Some(sender) if sender.capacity() > RESERVED_FOR_ACCESSES => sender
                .try_send(Command::Pulse(pin))
                .map_err(|error| wasmtime::Error::msg(format!("interrupt queue: {error}"))),
            _ => Ok(()),
        }
    }

    pub fn access(&self, offset: u8, width: u8, write: bool, value: u32) -> wasmtime::Result<u32> {
        let (response, receiver) = mpsc::sync_channel(1);
        self.sender()
            .as_ref()
            .ok_or_else(|| wasmtime::Error::msg("interrupt queue closed"))?
            .try_send(Command::Access(Access {
                offset,
                width,
                write,
                value,
                response,
            }))
            .map_err(|error| wasmtime::Error::msg(format!("interrupt queue: {error}")))?;
        receiver
            .recv_timeout(RESPONSE_TIMEOUT)
            .map_err(|error| wasmtime::Error::msg(format!("IOAPIC response: {error}")))?
    }

    pub async fn close(&self) -> wasmtime::Result<()> {
        self.sender().take();
        let mut completion = self.completion.clone();
        tokio::time::timeout(RESPONSE_TIMEOUT, async {
            completion
                .wait_for(Option::is_some)
                .await
                .map_err(|_| wasmtime::Error::msg("interrupt worker stopped without completion"))?
                .clone()
                .ok_or_else(|| wasmtime::Error::msg("interrupt completion missing"))?
                .map_err(wasmtime::Error::msg)
        })
        .await
        .map_err(|_| wasmtime::Error::msg("interrupt shutdown timed out"))?
    }
}

async fn complete_worker(
    operation: impl Future<Output = wasmtime::Result<()>>,
    completion: CompletionSender,
) -> wasmtime::Result<()> {
    let result = operation.await;
    completion.send_replace(Some(
        result
            .as_ref()
            .copied()
            .map_err(|error| format!("{error:#}")),
    ));
    result
}

async fn instantiate(
    root: &mut BoxRuntime,
    component: &Component,
) -> wasmtime::Result<(DeviceWorker<ControllerHost>, controller::Guest)> {
    let mut worker = root.new_child(ControllerHost);
    let linker =
        wasmtime::component::Linker::<StoreState<ControllerHost>>::new(worker.store.engine());
    let instance =
        bindings::InterruptController::instantiate_async(&mut worker.store, component, &linker)
            .await?;
    let controller = instance.terra_interrupt_controller_controller().clone();
    Ok((worker, controller))
}

async fn call_bounded<T>(
    operation: impl Future<Output = wasmtime::Result<T>>,
) -> wasmtime::Result<T> {
    tokio::time::timeout(RESPONSE_TIMEOUT, operation)
        .await
        .map_err(|_| wasmtime::Error::msg("interrupt controller call timed out"))?
}

impl BoxRuntime {
    /// Returns the machine's vCPU count.
    fn claim_x86_controller(&self) -> wasmtime::Result<u8> {
        let config = self
            .store
            .data()
            .platform
            .machine_config()
            .ok_or_else(|| wasmtime::Error::msg("VM has no machine configuration"))?;
        wasmtime::ensure!(
            config.architecture() == Architecture::X86,
            "software interrupt controller requires x86"
        );
        wasmtime::ensure!(
            !self.store.data().platform.is_machine_running(),
            "interrupt controller must be configured before vCPUs start"
        );
        wasmtime::ensure!(
            !self.interrupt_controller_configured,
            "interrupt controller already configured"
        );
        Ok(config.vcpus())
    }

    pub async fn grant_ioapic(
        &mut self,
        component: &Component,
        inject: impl Fn(X86Interrupt) -> wasmtime::Result<()> + Send + Sync + 'static,
    ) -> wasmtime::Result<IoApicHandle> {
        let vcpus = self.claim_x86_controller()?;
        let (mut worker, controller) = call_bounded(instantiate(self, component)).await?;
        let (handle, mut receiver, completion) = IoApicHandle::new();
        let pulse = controller.func_pulse();
        let access = controller.func_access();
        worker.register_loop(Box::new(move |accessor| {
            Box::pin(complete_worker(
                async move {
                    while let Some(command) = receiver.recv().await {
                        match command {
                            Command::Pulse(pin) => {
                                let (interrupt,) =
                                    call_bounded(pulse.call_concurrent(accessor, (pin,))).await?;
                                if let Some(interrupt) = interrupt {
                                    inject_x86_interrupt(interrupt, vcpus, &inject)?;
                                }
                            }
                            Command::Access(Access {
                                offset,
                                width,
                                write,
                                value,
                                response,
                            }) => {
                                let result = call_bounded(
                                    access.call_concurrent(accessor, (offset, width, write, value)),
                                )
                                .await;
                                match result {
                                    Ok((value,)) => {
                                        let _ = response.send(Ok(value));
                                    }
                                    Err(error) => {
                                        let message = error.to_string();
                                        let _ = response.send(Err(error));
                                        return Err(wasmtime::Error::msg(message));
                                    }
                                }
                            }
                        }
                    }
                    Ok(())
                },
                completion,
            ))
        }))?;
        self.attach_worker(worker.prepare(self.shutdown_receiver()))?;
        self.interrupt_controller_configured = true;
        Ok(handle)
    }
}

#[cfg(kani)]
mod proofs;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn busy_sibling_store_yields_to_controller_progress_and_cancellation() {
        use std::future::{Future as _, poll_fn};
        use std::task::Poll;
        use std::time::Duration;

        let engine = crate::engine::device_engine().unwrap();
        let mut root = BoxRuntime::new(&engine, crate::box_runtime::BoxHost::new()).unwrap();
        let component = crate::test_fixtures::trusted_artifacts()
            .interrupt_controller
            .deserialize(&engine)
            .unwrap();
        let (mut interrupts, controller) = instantiate(&mut root, &component).await.unwrap();
        let mut sibling = root.new_child(ControllerHost);
        let spin =
            wasmtime::Module::new(&engine, "(module (func (export \"run\") (loop br 0)))").unwrap();
        let spin = wasmtime::Instance::new_async(&mut sibling.store, &spin, &[])
            .await
            .unwrap()
            .get_typed_func::<(), ()>(&mut sibling.store, "run")
            .unwrap();
        let busy = spin.call_async(&mut sibling.store, ());
        tokio::pin!(busy);
        poll_fn(|context| {
            assert!(busy.as_mut().poll(context).is_pending());
            Poll::Ready(())
        })
        .await;
        let pulse = controller.func_pulse();
        let progress = async {
            tokio::select! {
                result = &mut busy => panic!("sibling spin ended unexpectedly: {result:?}"),
                result = pulse.call_async(&mut interrupts.store, (3,)) => result,
            }
        };
        let (interrupt,) = tokio::time::timeout(Duration::from_secs(1), progress)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(interrupt, None, "the guest has not routed the pin");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), busy)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn explicit_close_drains_and_ignores_late_pulses_but_rejects_cpu_accesses() {
        use futures_util::FutureExt;

        let (ioapic, mut receiver, completion) = IoApicHandle::new();
        let retained = ioapic.clone();
        for _ in 0..COMMAND_CAPACITY {
            ioapic.pulse(3).unwrap();
        }
        assert_eq!(
            ioapic.sender().as_ref().unwrap().capacity(),
            RESERVED_FOR_ACCESSES
        );
        {
            let closing = ioapic.close();
            tokio::pin!(closing);
            assert!(closing.as_mut().now_or_never().is_none());
        }
        assert!(retained.access(0, 4, false, 0).is_err(), "closed queue");
        retained.pulse(3).unwrap();
        complete_worker(
            async move {
                let mut pulses = 0;
                while let Some(Command::Pulse(3)) = receiver.recv().await {
                    pulses += 1;
                }
                assert_eq!(pulses, COMMAND_CAPACITY - RESERVED_FOR_ACCESSES);
                Ok(())
            },
            completion,
        )
        .await
        .unwrap();
        retained.close().await.unwrap();
        ioapic.close().await.unwrap();
    }

    #[tokio::test]
    async fn interrupt_close_reports_worker_failure_and_abandonment() {
        let (ioapic, _receiver, completion) = IoApicHandle::new();
        let error = complete_worker(async { wasmtime::bail!("injection failed") }, completion)
            .await
            .unwrap_err();
        assert_eq!(
            ioapic.close().await.unwrap_err().to_string(),
            error.to_string()
        );
        let (ioapic, _receiver, completion) = IoApicHandle::new();
        drop(completion);
        assert!(
            ioapic
                .close()
                .await
                .unwrap_err()
                .to_string()
                .contains("without completion")
        );
    }

    #[test]
    fn pulses_report_unexpected_worker_shutdown() {
        let (ioapic, receiver, _completion) = IoApicHandle::new();
        drop(receiver);
        assert!(ioapic.pulse(3).is_err());
    }
}
