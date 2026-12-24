use crate::bindings::wasi::clocks::monotonic_clock;
use crate::{relay::Attached, switch, terra, transport, wake_worker};
use futures_util::{
    FutureExt as _,
    future::{AbortHandle, Abortable, Either, poll_fn, select},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    num::NonZeroU16,
    sync::{LazyLock, Mutex},
    task::{Poll, Waker},
};
use terra::network::broker::{self, IpAddress as HostIpAddress, SocketAddress};
use terra::network::byte_stream::GuestStream;
use terra::network::types::PublishedPort;
use terra_device_transport::DeviceError;
use terra_protocol::Message;
use terra_protocol::application::{HostFrame, OPEN_TIMEOUT_SECS};
use terra_protocol::socket::Error as SocketError;
use terra_vsock_device::{ConnectionId, Role, VsockSwitch};

mod control;
mod publish;
mod tcp;

/// Whether a reply for `connection` has yet to reach the guest.
pub(crate) fn has_unsent_reply(connection: ConnectionId) -> bool {
    // The transport locks its state before the switch, so the switch is released first.
    let is_queued = switch().has_pending_replies_for(connection);
    is_queued || transport::has_pending_reply_for(connection)
}

pub(crate) struct Task(AbortHandle);

impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Default)]
struct State {
    /// `None` without a network.
    published_ports: Option<Vec<publish::PublishedPort>>,
    control: Option<(ConnectionId, Task)>,
    is_control_ready: bool,
    flow_tasks: BTreeMap<ConnectionId, Task>,
    draining: BTreeSet<ConnectionId>,
    listeners: Vec<Task>,
    broker_watcher: Option<Task>,
    waiters: BTreeMap<ConnectionId, Vec<Waker>>,
    publication_waiters: Vec<Waker>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));

fn lock_network() -> std::sync::MutexGuard<'static, State> {
    STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn register_waiter(waiters: &mut Vec<Waker>, waker: &Waker) {
    if !waiters.iter().any(|waiting| waiting.will_wake(waker)) {
        waiters.push(waker.clone());
    }
}

fn wait(state: &mut State, connection: ConnectionId, waker: &Waker) {
    register_waiter(state.waiters.entry(connection).or_default(), waker);
}

fn wait_for_publication(state: &mut State, waker: &Waker) {
    register_waiter(&mut state.publication_waiters, waker);
}

pub(crate) fn notify_connection(connection: ConnectionId) {
    let waiters = lock_network()
        .waiters
        .remove(&connection)
        .unwrap_or_default();
    for waker in waiters {
        waker.wake();
    }
}

pub(crate) fn notify_admission() {
    let waiters = std::mem::take(&mut lock_network().publication_waiters);
    for waker in waiters {
        waker.wake();
    }
}

pub(crate) fn spawn_task(future: impl std::future::Future<Output = ()> + 'static) -> Task {
    let (abort, registration) = AbortHandle::new_pair();
    spawn_abortable(future, registration);
    Task(abort)
}

fn spawn_abortable(
    future: impl std::future::Future<Output = ()> + 'static,
    registration: futures_util::future::AbortRegistration,
) {
    wit_bindgen::spawn_local(async move {
        let _ = Abortable::new(future, registration).await;
    });
}

pub fn configure(ports: Vec<PublishedPort>) -> Result<(), DeviceError> {
    let published_ports = parse_published_ports(ports)?;
    reset();
    lock_network().published_ports = Some(published_ports);
    wake_worker();
    Ok(())
}

fn parse_published_ports(
    ports: Vec<PublishedPort>,
) -> Result<Vec<publish::PublishedPort>, DeviceError> {
    if ports.len() > terra_protocol::MAX_PUBLISHED_PORTS {
        return Err(DeviceError::BadLen);
    }
    let mut published_ports = Vec::<publish::PublishedPort>::new();
    for port in ports {
        let (Some(host_port), Some(guest_port)) = (
            NonZeroU16::new(port.host_port),
            NonZeroU16::new(port.guest_port),
        ) else {
            return Err(DeviceError::BadLen);
        };
        if published_ports
            .iter()
            .any(|other| other.host_port == host_port && other.transport == port.transport)
        {
            return Err(DeviceError::BadLen);
        }
        published_ports.push(publish::PublishedPort {
            host_port,
            guest_port,
            transport: port.transport,
        });
    }
    Ok(published_ports)
}

pub fn reset() {
    let mut state = lock_network();
    let published_ports = state.published_ports.take();
    let broker_watcher = state.broker_watcher.take();
    let waiters = std::mem::take(&mut state.waiters);
    let publication_waiters = std::mem::take(&mut state.publication_waiters);
    let retired = std::mem::replace(
        &mut *state,
        State {
            published_ports,
            broker_watcher,
            ..State::default()
        },
    );
    drop(state);
    drop(retired);
    for waker in waiters.into_values().flatten().chain(publication_waiters) {
        waker.wake();
    }
}

pub fn close() {
    reset();
    let mut state = lock_network();
    let retired = (state.published_ports.take(), state.broker_watcher.take());
    drop(state);
    drop(retired);
}

/// Retire every network connection and refuse new ones while agent control continues.
fn disable_networking() {
    switch().disable_network();
    close();
    transport::schedule_receive_queue();
}

pub(crate) fn reset_flow(connection: ConnectionId) {
    let _ = switch().reset_connection(connection);
    transport::schedule_receive_queue();
}

fn finish_flow(connection: ConnectionId) {
    let mut state = lock_network();
    if state.flow_tasks.contains_key(&connection) && state.draining.insert(connection) {
        drop(state);
        wake_worker();
    }
}

pub(crate) fn shutdown_flow(connection: ConnectionId) {
    let _ = switch().shutdown(connection);
    transport::schedule_receive_queue();
}

/// Waits for at least `minimum_bytes` of upstream data; fewer (possibly none) are returned only
/// once the guest has closed its sending side.
pub(crate) async fn wait_upstream(
    connection: ConnectionId,
    minimum_bytes: usize,
    max_bytes: usize,
) -> Result<Vec<u8>, ()> {
    wait_until(connection, |device| {
        if !device.is_current(connection) {
            return Some(Err(()));
        }
        let bytes = device.peek_upstream(connection, max_bytes);
        (bytes.len() >= minimum_bytes || device.guest_send_closed(connection)).then_some(Ok(bytes))
    })
    .await
}

pub(crate) fn consume_upstream(connection: ConnectionId, count: usize) -> Result<(), ()> {
    switch()
        .consume_upstream(connection, count)
        .map_err(|_| ())?;
    transport::schedule_receive_queue();
    Ok(())
}

pub(crate) async fn wait_capacity(
    connection: ConnectionId,
    minimum_bytes: usize,
) -> Result<usize, ()> {
    poll_fn(|context| {
        let mut state = lock_network();
        let mut device = switch();
        if !device.is_current(connection) {
            return Poll::Ready(Err(()));
        }
        if device.guest_receive_closed(connection) {
            return Poll::Ready(Ok(0));
        }
        let capacity = device.send_capacity(connection);
        if capacity >= minimum_bytes {
            return Poll::Ready(Ok(capacity));
        }
        let requested = device.request_credit(connection).unwrap_or(false);
        wait(&mut state, connection, context.waker());
        drop(device);
        drop(state);
        if requested {
            transport::schedule_receive_queue();
        }
        Poll::Pending
    })
    .await
}

/// Resolves with the first value `outcome` returns; it runs again whenever `connection` changed.
pub(crate) async fn wait_until<T>(
    connection: ConnectionId,
    mut outcome: impl FnMut(&VsockSwitch) -> Option<T>,
) -> T {
    poll_fn(|context| {
        let mut state = lock_network();
        if let Some(outcome) = outcome(&switch()) {
            return Poll::Ready(outcome);
        }
        wait(&mut state, connection, context.waker());
        Poll::Pending
    })
    .await
}

pub(crate) async fn wait_receive_closed(connection: ConnectionId) {
    wait_until(connection, |device| {
        (!device.is_current(connection) || device.guest_receive_closed(connection)).then_some(())
    })
    .await;
}

pub(crate) async fn wait_send_closed(connection: ConnectionId) -> Result<(), ()> {
    wait_until(connection, |device| {
        if !device.is_current(connection) {
            return Some(Err(()));
        }
        device.guest_send_closed(connection).then_some(Ok(()))
    })
    .await
}

fn deliver_chunk(connection: ConnectionId, bytes: Vec<u8>) -> Result<(), SocketError> {
    switch()
        .deliver(connection, bytes)
        .map_err(|_| SocketError::Cancelled)?;
    transport::schedule_receive_queue();
    Ok(())
}

pub(crate) async fn deliver_bytes(
    connection: ConnectionId,
    mut bytes: Vec<u8>,
) -> Result<(), SocketError> {
    while !bytes.is_empty() {
        let capacity = wait_capacity(connection, 1)
            .await
            .map_err(|()| SocketError::Cancelled)?;
        if capacity == 0 {
            return Err(SocketError::Closed);
        }
        let remainder = bytes.split_off(capacity.min(bytes.len()));
        let chunk = std::mem::replace(&mut bytes, remainder);
        deliver_chunk(connection, chunk)?;
    }
    Ok(())
}

fn message_bytes<T: Message>(message: &T) -> Result<Vec<u8>, SocketError> {
    terra_protocol::encode_frame(message).map_err(|_| SocketError::Protocol)
}

async fn deliver_opening(connection: ConnectionId, bytes: Vec<u8>) -> Result<(), SocketError> {
    if wait_capacity(connection, bytes.len())
        .await
        .map_err(|()| SocketError::Cancelled)?
        == 0
    {
        return Err(SocketError::Closed);
    }
    deliver_chunk(connection, bytes)
}

/// Opens the flow's socket before the opening deadline, replies with the outcome, and relays it
/// unless the flow was shut down or rejected instead.
async fn serve_socket(
    connection: ConnectionId,
    open: impl std::future::Future<Output = Result<GuestStream, SocketError>>,
) {
    let opening = async {
        let outcome = open.await;
        let reply = HostFrame::Opened(outcome.as_ref().map(|_| ()).map_err(|error| *error));
        let reply = reply.encode().map_err(|_| SocketError::Protocol)?;
        deliver_opening(connection, reply).await?;
        outcome
    };
    match run_before_deadline(OPEN_TIMEOUT_SECS, opening).await {
        Ok(Ok(socket)) => relay_flow(connection, socket).await,
        Ok(Err(_)) => shutdown_flow(connection),
        Err(error) => reject_opening(connection, &HostFrame::Opened(Err(error))),
    }
    finish_flow(connection);
}

async fn relay_flow(connection: ConnectionId, socket: GuestStream) {
    match Attached::new(connection, socket) {
        Ok(attached) => attached.relay().await,
        Err(()) => reset_flow(connection),
    }
}

fn reject_opening(connection: ConnectionId, reply: &HostFrame) {
    let delivered = reply
        .encode()
        .is_ok_and(|bytes| switch().deliver(connection, bytes).is_ok());
    if delivered {
        shutdown_flow(connection);
    } else {
        reset_flow(connection);
    }
}

/// Read the next message from the guest's queued bytes, consuming none until it has all arrived;
/// `Ok(None)` means the guest closed its sending side at a message boundary.
async fn read_message<T: Message>(connection: ConnectionId) -> Result<Option<T>, SocketError> {
    let prefix = wait_upstream(connection, 4, 4)
        .await
        .map_err(|()| SocketError::Cancelled)?;
    if prefix.is_empty() {
        return Ok(None);
    }
    let prefix = <[u8; 4]>::try_from(prefix).map_err(|_| SocketError::Protocol)?;
    let frame_len =
        4 + terra_protocol::frame_payload_len::<T>(prefix).map_err(|_| SocketError::Protocol)?;
    let frame = wait_upstream(connection, frame_len, frame_len)
        .await
        .map_err(|()| SocketError::Cancelled)?;
    if frame.len() != frame_len {
        return Err(SocketError::Protocol);
    }
    let message =
        terra_protocol::decode_frame_payload(&frame[4..]).map_err(|_| SocketError::Protocol)?;
    consume_upstream(connection, frame_len).map_err(|()| SocketError::Cancelled)?;
    Ok(Some(message))
}

async fn run_before_deadline<T>(
    seconds: u64,
    future: impl std::future::Future<Output = T>,
) -> Result<T, SocketError> {
    let timer = monotonic_clock::wait_for(seconds * 1_000_000_000);
    match select(future.boxed_local(), timer.boxed_local()).await {
        Either::Left((result, _)) => Ok(result),
        Either::Right(_) => Err(SocketError::TimedOut),
    }
}

/// The broker refuses IPv4-mapped addresses, so a guest's mapped destination goes as IPv4.
fn host_socket_address(peer: SocketAddr) -> SocketAddress {
    SocketAddress {
        address: match peer.ip().to_canonical() {
            IpAddr::V4(address) => HostIpAddress::Ipv4(address.octets().into()),
            IpAddr::V6(address) => HostIpAddress::Ipv6(address.segments().into()),
        },
        port: peer.port(),
    }
}

fn host_ip_address(address: HostIpAddress) -> IpAddr {
    match address {
        HostIpAddress::Ipv4((a, b, c, d)) => IpAddr::V4(Ipv4Addr::new(a, b, c, d)),
        HostIpAddress::Ipv6(segments) => IpAddr::V6(Ipv6Addr::from(<[u16; 8]>::from(segments))),
    }
}

fn broker_error(error: broker::Error) -> SocketError {
    match error {
        broker::Error::AccessDenied => SocketError::AccessDenied,
        broker::Error::InvalidArgument => SocketError::InvalidArgument,
        broker::Error::InvalidState => SocketError::InvalidState,
        broker::Error::LimitExceeded => SocketError::LimitExceeded,
        broker::Error::ConnectionRefused => SocketError::ConnectionRefused,
        broker::Error::ConnectionReset => SocketError::ConnectionReset,
        broker::Error::TimedOut => SocketError::TimedOut,
        broker::Error::NameUnresolvable => SocketError::NameUnresolvable,
        broker::Error::ResolverBusy => SocketError::ResolverBusy,
        broker::Error::Closed => SocketError::Closed,
        broker::Error::Io => SocketError::Io,
    }
}

fn synchronize_control() -> bool {
    let current = switch().connection(Role::Control);
    let previous = lock_network()
        .control
        .as_ref()
        .map(|(connection, _)| *connection);
    if previous == current {
        return false;
    }
    if previous.is_some() {
        disable_networking();
        return true;
    }
    if let Some(connection) = current
        && lock_network().published_ports.is_some()
    {
        let task = spawn_task(control::serve(connection));
        lock_network().control = Some((connection, task));
    }
    true
}

fn mark_control_ready() {
    let mut state = lock_network();
    if state.is_control_ready {
        return;
    }
    state.is_control_ready = true;
    let Some(published_ports) = state.published_ports.clone() else {
        return;
    };
    drop(state);
    let listeners = publish::start_listeners(&published_ports);
    lock_network().listeners = listeners;
}

pub fn service() -> bool {
    {
        let mut state = lock_network();
        if state.published_ports.is_some() && state.broker_watcher.is_none() {
            state.broker_watcher = Some(spawn_task(async {
                broker::closed().await;
                disable_networking();
            }));
        }
    }
    let mut progressed = synchronize_control();
    progressed |= synchronize_flow_tasks();
    progressed |= drain_flow_tasks();
    progressed
}

fn synchronize_flow_tasks() -> bool {
    let mut state = lock_network();
    let Some(mut connections) = switch().take_live_flows_if_changed() else {
        return false;
    };
    let retired: Vec<_> = state
        .flow_tasks
        .extract_if(.., |connection, _| !connections.remove(connection))
        .collect();
    for (connection, _) in &retired {
        state.draining.remove(connection);
    }
    let mut refused = Vec::new();
    let mut progressed = !retired.is_empty();
    for connection in connections {
        let task = match connection.role {
            Role::Tcp if state.published_ports.is_some() => spawn_task(tcp::serve(connection)),
            // One guest UDP socket per vsock stream; the broker reads and writes its datagrams.
            Role::Udp if state.published_ports.is_some() => {
                spawn_task(serve_socket(connection, async {
                    broker::open_udp().await.map_err(broker_error)
                }))
            }
            Role::Tcp | Role::Udp => {
                refused.push(connection);
                continue;
            }
            Role::Publication | Role::Agent | Role::Control => continue,
        };
        state.flow_tasks.insert(connection, task);
        progressed = true;
    }
    drop(state);
    drop(retired);
    for connection in refused {
        reset_flow(connection);
        progressed = true;
    }
    progressed
}

fn drain_flow_tasks() -> bool {
    // The transport locks its state before notifying network waiters.
    let draining: Vec<_> = lock_network().draining.iter().copied().collect();
    let mut progressed = false;
    for connection in draining {
        if has_unsent_reply(connection) {
            continue;
        }
        let task = {
            let mut state = lock_network();
            state.draining.remove(&connection);
            state.flow_tasks.remove(&connection)
        };
        if task.is_some() {
            reset_flow(connection);
            progressed = true;
        }
    }
    progressed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn notifying_one_connection_preserves_other_connections_and_publication_waiters() {
        use std::sync::{Arc, atomic::AtomicUsize};
        use std::task::Wake;

        struct WakeCount(AtomicUsize);
        impl Wake for WakeCount {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let _guard = crate::SWITCH_TEST.lock().unwrap();
        let first = ConnectionId {
            role: Role::Tcp,
            guest_port: u32::MAX - 1,
            host_port: terra_protocol::vsock::TCP_PORT,
            number: u64::MAX - 1,
        };
        let second = ConnectionId {
            guest_port: u32::MAX,
            ..first
        };
        let wakes: [_; 3] = std::array::from_fn(|_| Arc::new(WakeCount(AtomicUsize::new(0))));
        {
            let mut state = lock_network();
            wait(&mut state, first, &Waker::from(wakes[0].clone()));
            wait(&mut state, second, &Waker::from(wakes[1].clone()));
            wait_for_publication(&mut state, &Waker::from(wakes[2].clone()));
        }
        notify_connection(first);
        assert_eq!(wakes[0].0.load(Ordering::Relaxed), 1);
        assert_eq!(wakes[1].0.load(Ordering::Relaxed), 0);
        assert_eq!(wakes[2].0.load(Ordering::Relaxed), 0);
        notify_connection(second);
        notify_admission();
        assert_eq!(wakes[1].0.load(Ordering::Relaxed), 1);
        assert_eq!(wakes[2].0.load(Ordering::Relaxed), 1);
    }

    /// Resetting while the relay still runs, or before its replies left, would cut the agent's
    /// output short.
    #[test]
    fn agent_connection_is_reset_only_after_its_relay_and_replies_are_gone() {
        use crate::relay::{Attached, Endpoint};
        use terra_protocol::vsock::{AGENT_PORT, GUEST_CID, HOST_CID};

        struct Idle;
        impl Endpoint for Idle {
            fn write_from_guest(
                &self,
                _: terra_device_transport::GuestBytes<'_>,
            ) -> Result<(), ()> {
                Ok(())
            }
            fn read_into_guest(
                &self,
                _: terra_device_transport::GuestBytes<'_>,
            ) -> Result<u64, ()> {
                Ok(0)
            }
        }
        let _guard = crate::SWITCH_TEST.lock().unwrap();
        *switch() = VsockSwitch::new();
        switch().rx(
            &terra_vsock_device::VsockHeader {
                src_cid: GUEST_CID.into(),
                dst_cid: HOST_CID.into(),
                src_port: AGENT_PORT,
                dst_port: AGENT_PORT,
                len: 0,
                type_: 1,
                op: 1,
                flags: 0,
                buf_alloc: 1,
                fwd_cnt: 0,
            },
            &[],
        );
        let connection = switch().connection(Role::Agent).unwrap();
        let attached = Attached::new(connection, Idle).unwrap();
        let mut flow = Some((connection, Task(AbortHandle::new_pair().0)));
        switch().take_replies();
        assert!(!crate::agent::service(&mut flow));
        drop(attached);
        switch().shutdown(connection).unwrap();
        assert!(!crate::agent::service(&mut flow));
        assert!(switch().is_current(connection));
        switch().take_replies();
        assert!(crate::agent::service(&mut flow));
        assert!(flow.is_none() && !switch().is_current(connection));
    }

    /// TCP and UDP may publish the same host port.
    #[test]
    fn published_ports_are_nonzero_and_unique_per_transport() {
        use crate::terra::network::types::Transport;
        let port = |host_port, guest_port, transport| PublishedPort {
            host_port,
            guest_port,
            transport,
        };
        let udp = port(5353, 53, Transport::Udp);
        let tcp = port(5353, 53, Transport::Tcp);
        let is_valid = |ports: &[PublishedPort]| parse_published_ports(ports.to_vec()).is_ok();
        assert!(is_valid(&[]));
        assert!(is_valid(&[udp, tcp]));
        assert!(!is_valid(&[udp, tcp, udp]));
        assert!(!is_valid(&[port(0, 53, Transport::Tcp)]));
        assert!(!is_valid(&[port(5354, 0, Transport::Tcp)]));
    }

    #[test]
    fn mapped_destinations_reach_the_broker_as_ipv4() {
        let address = host_socket_address("[::ffff:203.0.113.1]:443".parse().unwrap());
        assert!(matches!(
            address.address,
            HostIpAddress::Ipv4((203, 0, 113, 1))
        ));
        assert_eq!(address.port, 443);
    }
}
