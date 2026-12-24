//! Native MMIO routing and device lifecycle requests.

pub(crate) mod bindings;
pub(crate) mod bridge;
mod device;

use crate::component::interrupts::{DeviceInterrupt, InterruptLines};
use crate::component::recorded_failure;
use crate::machine::DeviceKind;
pub use device::MmioDevice;

use crate::box_runtime::BoxRuntime;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use wasmtime::component::{StreamReader, TypedFunc};

pub use bindings::types::{DeviceError, Operation, Reply, Request};
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Error {
    InvalidSlot,
    Unmapped,
    BadWidth,
    Overflow,
    Closed,
    Device,
}
pub type Serve = TypedFunc<(StreamReader<Request>,), (StreamReader<Reply>,)>;
#[derive(Debug)]
struct RoutedReply {
    slot: u32,
    reply: Reply,
}

pub(crate) struct DeviceChannel {
    pub requests: crate::component::relay::Sink<Request>,
    pub replies: crate::component::relay::Stream<Reply>,
    pub sequence: u64,
}

const DEVICE_SPAN: u64 = 0x1000;
/// The virtio-mmio `QueueNotify` register: the guest's queue kick, whose outcome it never reads.
pub const QUEUE_NOTIFY: u64 = 0x050;
/// Requests or replies in flight between the MMIO bridge and one device store.
pub const RELAY_CAPACITY: std::num::NonZeroUsize =
    std::num::NonZeroUsize::new(64).expect("nonzero relay capacity");
/// Room for the one access each vCPU waits for and the one close of each device.
const QUEUE_CAPACITY: usize = terra_limits::MAX_VCPUS as usize + terra_limits::MAX_DEVICES;
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
const RESPONSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

enum Command {
    Access(u64, u8, u64, bool),
    Close(u32),
}

pub(crate) type Queue = tokio::sync::mpsc::Sender<Pending>;

fn create_queue() -> (Queue, tokio::sync::mpsc::Receiver<Pending>) {
    tokio::sync::mpsc::channel(QUEUE_CAPACITY)
}

#[derive(Debug)]
pub(crate) enum QueueError {
    Router(Error),
    Failure(wasmtime::Error),
}

impl QueueError {
    pub(crate) fn into_error(self) -> wasmtime::Error {
        match self {
            Self::Router(error) => router_error(error),
            Self::Failure(error) => error,
        }
    }
}

impl std::fmt::Display for QueueError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Router(error) => write!(formatter, "MMIO router: {error:?}"),
            Self::Failure(error) => error.fmt(formatter),
        }
    }
}

pub(crate) struct Pending {
    command: Command,
    reply: ReplyOwner,
}

pub(crate) struct DeviceRegistration {
    pub(super) kind: DeviceKind,
    pub(crate) slot: u32,
    base: u64,
    size: u64,
    closed: AtomicBool,
    pub(crate) interrupt: DeviceInterrupt,
}

fn owns_access(device: &DeviceRegistration, address: u64, width: u8) -> bool {
    !device.closed.load(Ordering::Acquire)
        && address
            .checked_sub(device.base)
            .and_then(|offset| offset.checked_add(u64::from(width)))
            .is_some_and(|end| end <= device.size)
}

pub(crate) struct DevicePlan {
    pub(crate) device: Arc<DeviceRegistration>,
    pub(crate) setup: crate::box_runtime::setup::Setup,
}

pub(crate) type DeviceRegistry = Arc<OnceLock<Box<[Arc<DeviceRegistration>]>>>;

pub(crate) struct MmioInstance {
    pub(crate) receiver: tokio::sync::mpsc::Receiver<Pending>,
    pub(crate) channels: Vec<Option<DeviceChannel>>,
    pub(crate) sender: Queue,
    pub(crate) admission: Arc<Mutex<Option<String>>>,
    pub(crate) devices: DeviceRegistry,
    pub(crate) device_plan: Vec<DevicePlan>,
    interrupts: Option<InterruptLines>,
    pub(crate) failure: Arc<Mutex<Option<String>>>,
}

impl MmioInstance {
    pub(crate) fn client(&self) -> Client {
        Client {
            sender: self.sender.clone(),
            admission: Arc::clone(&self.admission),
            failure: Arc::clone(&self.failure),
            devices: Arc::clone(&self.devices),
        }
    }
    pub(crate) fn has_component(&self, kind: DeviceKind) -> bool {
        self.device_plan.iter().any(|plan| plan.device.kind == kind)
    }
}

#[derive(Clone)]
pub(crate) struct Client {
    sender: Queue,
    admission: Arc<Mutex<Option<String>>>,
    failure: Arc<Mutex<Option<String>>>,
    devices: DeviceRegistry,
}

/// A queue kick the vCPU did not wait for; [`Client::settle`] collects its outcome.
pub(crate) struct PostedWrite(mpsc::Receiver<Result<RoutedReply, QueueError>>);

impl Client {
    /// Answers the registers of the guest's interrupt handler without a trip to the device;
    /// `Ok(None)` means `address` is another register.
    pub(crate) fn access_interrupt(
        &self,
        address: u64,
        width: u8,
        value: u64,
        write: bool,
    ) -> wasmtime::Result<Option<u64>> {
        let Some(value) = self
            .find_register(address, width)
            .and_then(|(device, offset)| {
                device
                    .interrupt
                    .access_register(offset, width, value, write)
            })
        else {
            return Ok(None);
        };
        match recorded_failure(&self.failure) {
            Some(failure) => Err(wasmtime::Error::msg(failure)),
            None => Ok(Some(value)),
        }
    }

    /// Blocks the calling vCPU thread, so a device register access skips the VMM component.
    pub(crate) fn access_from_vcpu(
        &self,
        address: u64,
        width: u8,
        value: u64,
        write: bool,
    ) -> wasmtime::Result<u64> {
        if let Some(failure) = recorded_failure(&self.failure) {
            return Err(wasmtime::Error::msg(failure));
        }
        let response = enqueue(
            &self.sender,
            &self.admission,
            Command::Access(address, width, value, write),
        )?;
        self.await_value(&response)
    }

    /// Queues a queue kick without waiting for the device; `Ok(None)` means `address` is not a
    /// kick and must be accessed with [`Client::access_from_vcpu`].
    pub(crate) fn post_queue_notify(
        &self,
        address: u64,
        width: u8,
        value: u64,
    ) -> wasmtime::Result<Option<PostedWrite>> {
        if width != 4
            || self
                .find_register(address, width)
                .is_none_or(|(_, offset)| offset != QUEUE_NOTIFY)
        {
            return Ok(None);
        }
        if let Some(failure) = recorded_failure(&self.failure) {
            return Err(wasmtime::Error::msg(failure));
        }
        enqueue(
            &self.sender,
            &self.admission,
            Command::Access(address, width, value, true),
        )
        .map(|response| Some(PostedWrite(response)))
    }

    pub(crate) fn settle(&self, posted: &PostedWrite) -> wasmtime::Result<()> {
        self.await_value(&posted.0).map(|_| ())
    }

    /// The device that owns an access and the accessed offset within it.
    fn find_register(&self, address: u64, width: u8) -> Option<(&DeviceRegistration, u64)> {
        let device = self
            .devices
            .get()?
            .iter()
            .find(|device| owns_access(device, address, width))?;
        Some((device, address - device.base))
    }

    /// An access no device owns reads as zero and drops its write.
    fn await_value(
        &self,
        response: &mpsc::Receiver<Result<RoutedReply, QueueError>>,
    ) -> wasmtime::Result<u64> {
        match wait_for_reply(&self.failure, response) {
            Ok(routed) => Ok(routed.reply.value),
            Err(QueueError::Router(_)) => Ok(0),
            Err(QueueError::Failure(error)) => Err(error),
        }
    }
}

impl BoxRuntime {
    pub fn initialize_mmio(&mut self) -> wasmtime::Result<()> {
        wasmtime::ensure!(self.mmio.is_none(), "MMIO already initialized");
        let (sender, receiver) = create_queue();
        self.mmio = Some(MmioInstance {
            receiver,
            channels: Vec::new(),
            sender,
            admission: Arc::new(Mutex::new(None)),
            devices: Arc::new(OnceLock::new()),
            device_plan: Vec::new(),
            interrupts: None,
            failure: Arc::new(Mutex::new(None)),
        });
        Ok(())
    }

    /// Devices granted from here on interrupt the guest through `pulse`, which gets their IRQ.
    pub fn connect_interrupts(
        &mut self,
        pulse: impl Fn(u32) -> wasmtime::Result<()> + Send + Sync + 'static,
    ) -> wasmtime::Result<()> {
        let instance = self
            .mmio
            .as_mut()
            .ok_or_else(|| wasmtime::Error::msg("MMIO service missing"))?;
        wasmtime::ensure!(
            instance.interrupts.is_none(),
            "interrupts already connected"
        );
        instance.interrupts = Some(InterruptLines::new(pulse));
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn initialize_test_mmio(root: &mut BoxRuntime) -> wasmtime::Result<()> {
    root.initialize_mmio()?;
    root.connect_interrupts(|_| Ok(()))
}

fn submit(
    sender: &Queue,
    admission: &Arc<Mutex<Option<String>>>,
    failure: &Mutex<Option<String>>,
    command: Command,
    closing: Option<device::CloseGuard>,
) -> wasmtime::Result<RoutedReply> {
    if let Some(failure) = recorded_failure(failure) {
        return Err(wasmtime::Error::msg(failure));
    }
    let (reply, response) = mpsc::sync_channel(1);
    enqueue_reply(
        sender,
        admission,
        command,
        ReplySender::Sync(reply),
        closing,
    )?;
    wait_for_reply(failure, &response).map_err(QueueError::into_error)
}

fn wait_for_reply(
    failure: &Mutex<Option<String>>,
    response: &mpsc::Receiver<Result<RoutedReply, QueueError>>,
) -> Result<RoutedReply, QueueError> {
    let outcome = response.recv_timeout(RESPONSE_TIMEOUT);
    resolve_reply(failure, outcome.map_err(|error| error.to_string()))
}

/// `outcome` is `Err` when no reply came. A failure recorded for the whole box explains a failed
/// request better than the request's own error.
fn resolve_reply(
    failure: &Mutex<Option<String>>,
    outcome: Result<Result<RoutedReply, QueueError>, String>,
) -> Result<RoutedReply, QueueError> {
    let fail = |reason| QueueError::Failure(wasmtime::Error::msg(reason));
    outcome
        .map_err(|error| fail(format!("MMIO response: {error}")))?
        .map_err(|error| recorded_failure(failure).map_or(error, fail))
}

fn enqueue(
    sender: &Queue,
    admission: &Arc<Mutex<Option<String>>>,
    command: Command,
) -> wasmtime::Result<mpsc::Receiver<Result<RoutedReply, QueueError>>> {
    let (reply, response) = mpsc::sync_channel(1);
    enqueue_reply(sender, admission, command, ReplySender::Sync(reply), None)?;
    Ok(response)
}

enum ReplySender {
    Sync(mpsc::SyncSender<Result<RoutedReply, QueueError>>),
    Async(tokio::sync::oneshot::Sender<Result<RoutedReply, QueueError>>),
}

struct ReplyOwner {
    sender: Option<ReplySender>,
    closing: Option<device::CloseGuard>,
    admission: Arc<Mutex<Option<String>>>,
}

impl ReplyOwner {
    fn send(mut self, result: Result<RoutedReply, QueueError>) {
        self.complete(result);
    }

    fn complete(&mut self, result: Result<RoutedReply, QueueError>) {
        drop(self.closing.take());
        match self.sender.take() {
            Some(ReplySender::Sync(sender)) => {
                let _ = sender.send(result);
            }
            Some(ReplySender::Async(sender)) => {
                let _ = sender.send(result);
            }
            None => {}
        }
    }
}

impl Drop for ReplyOwner {
    fn drop(&mut self) {
        if self.sender.is_some() {
            let reason = recorded_failure(&self.admission)
                .unwrap_or_else(|| "MMIO bridge stopped".to_owned());
            self.complete(Err(QueueError::Failure(wasmtime::Error::msg(reason))));
        }
    }
}

fn enqueue_reply(
    sender: &Queue,
    admission: &Arc<Mutex<Option<String>>>,
    command: Command,
    reply: ReplySender,
    closing: Option<device::CloseGuard>,
) -> wasmtime::Result<()> {
    let pending = Pending {
        command,
        reply: ReplyOwner {
            sender: Some(reply),
            closing,
            admission: Arc::clone(admission),
        },
    };
    let stopped = admission
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if stopped.is_some() {
        drop(stopped);
        return Err(wasmtime::Error::msg("MMIO bridge stopping"));
    }
    let result = sender.try_send(pending);
    drop(stopped);
    result.map_err(|error| wasmtime::Error::msg(format!("MMIO bridge unavailable: {error}")))
}

async fn submit_async(
    sender: &Queue,
    admission: &Arc<Mutex<Option<String>>>,
    failure: &Mutex<Option<String>>,
    command: Command,
    closing: Option<device::CloseGuard>,
) -> Result<RoutedReply, QueueError> {
    if let Some(failure) = recorded_failure(failure) {
        return Err(QueueError::Failure(wasmtime::Error::msg(failure)));
    }
    let (reply, response) = tokio::sync::oneshot::channel();
    enqueue_reply(
        sender,
        admission,
        command,
        ReplySender::Async(reply),
        closing,
    )
    .map_err(QueueError::Failure)?;
    let outcome = match tokio::time::timeout(RESPONSE_TIMEOUT, response).await {
        Ok(received) => received.map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    };
    resolve_reply(failure, outcome)
}

pub(crate) fn router_error(error: Error) -> wasmtime::Error {
    wasmtime::Error::msg(format!("MMIO router: {error:?}"))
}
