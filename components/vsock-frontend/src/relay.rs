//! Payload transfer between guest descriptors and the host stream of each connection. The host
//! copies the bytes, so they never enter this component's memory.

use crate::terra::network::byte_stream::GuestStream;
use crate::{network, switch, transport, wake_worker};
use futures_util::future::{Either, select, try_join};
use std::{
    collections::{BTreeMap, VecDeque},
    pin::pin,
    sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError},
};
use terra_device_transport::GuestBytes;
use terra_protocol::socket::Error as SocketError;
use terra_vsock_device::{ConnectionId, Role, VsockHeader};

/// The host side of one connection's payload.
pub(crate) trait Endpoint: Send + Sync {
    /// Takes all of `sources`; an error fails the connection.
    fn write_from_guest(&self, sources: GuestBytes<'_>) -> Result<(), SocketError>;
    /// Fills `targets` from the front with waiting output and returns how many bytes there were.
    fn read_into_guest(&self, targets: GuestBytes<'_>) -> Result<u64, SocketError>;
}

impl Endpoint for GuestStream {
    fn write_from_guest(&self, sources: GuestBytes<'_>) -> Result<(), SocketError> {
        self.write_from_guest(&sources.ranges()).map_err(io_error)
    }

    fn read_into_guest(&self, targets: GuestBytes<'_>) -> Result<u64, SocketError> {
        self.read_into_guest(&targets.ranges()).map_err(io_error)
    }
}

fn io_error((): ()) -> SocketError {
    SocketError::Io
}

#[derive(Default)]
struct Flows {
    endpoints: BTreeMap<ConnectionId, Arc<dyn Endpoint>>,
    /// Connections whose output waits for guest buffers, in service order.
    offered: VecDeque<ConnectionId>,
}

impl Flows {
    /// The agent waits for at most one flow, however many have output.
    fn offer(&mut self, connection: ConnectionId) {
        if !self.offered.contains(&connection) {
            let position = match connection.role {
                Role::Agent => self.offered.len().min(1),
                Role::Control | Role::Tcp | Role::Udp | Role::Publication => self.offered.len(),
            };
            self.offered.insert(position, connection);
        }
    }

    fn take_offered(&mut self) -> Option<(ConnectionId, Arc<dyn Endpoint>)> {
        let connection = self.offered.pop_front()?;
        Some((connection, self.endpoints.get(&connection)?.clone()))
    }
}

static FLOWS: LazyLock<Mutex<Flows>> = LazyLock::new(Mutex::default);

fn flows() -> MutexGuard<'static, Flows> {
    FLOWS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The endpoint that takes `connection`'s payload directly.
pub(crate) fn endpoint(connection: ConnectionId) -> Option<Arc<dyn Endpoint>> {
    flows().endpoints.get(&connection).cloned()
}

/// Copies waiting output into `targets` and returns the header of the packet that carries it. An
/// error uses up `targets` without a packet; `None` means that no output waits.
pub(crate) fn next_packet(targets: GuestBytes<'_>) -> Option<Result<VsockHeader, SocketError>> {
    if targets.is_empty() {
        let has_output = !flows().offered.is_empty();
        return has_output.then_some(Err(SocketError::InvalidArgument));
    }
    loop {
        let (connection, endpoint) = flows().take_offered()?;
        let budget = targets.len().min(switch().send_capacity(connection) as u64);
        let read = match budget {
            0 => Ok(0),
            _ => endpoint.read_into_guest(targets.split_at(budget).0),
        };
        if budget != 0 && read == Ok(budget) {
            flows().offer(connection);
        } else {
            network::notify_connection(connection);
        }
        match read {
            Ok(0) => {}
            Ok(count) => {
                let header = switch().claim_data_packet(connection, count);
                return Some(header.map_err(|_| SocketError::Cancelled));
            }
            Err(error) => return Some(Err(error)),
        }
    }
}

/// Routes a connection's payload to `endpoint` until dropped.
pub(crate) struct Attached<E> {
    connection: ConnectionId,
    endpoint: Arc<E>,
}

impl<E> Drop for Attached<E> {
    fn drop(&mut self) {
        let mut flows = flows();
        flows.offered.retain(|offered| *offered != self.connection);
        let endpoint = flows.endpoints.remove(&self.connection);
        drop(flows);
        drop(endpoint);
        wake_worker();
    }
}

impl<E: Endpoint + 'static> Attached<E> {
    /// Refused once the guest has sent payload, which the endpoint would miss.
    pub(crate) fn new(connection: ConnectionId, endpoint: E) -> Result<Self, SocketError> {
        if !switch().peek_upstream(connection, 1).is_empty() {
            return Err(SocketError::Protocol);
        }
        let endpoint = Arc::new(endpoint);
        flows().endpoints.insert(connection, endpoint.clone());
        Ok(Self {
            connection,
            endpoint,
        })
    }

    /// Offers waiting output to the guest until none is left or the send credit ran out.
    async fn offer_output(&self) -> Result<(), SocketError> {
        let capacity = network::wait_capacity(self.connection, 1)
            .await
            .map_err(|()| SocketError::Cancelled)?;
        if capacity == 0 {
            return Ok(());
        }
        flows().offer(self.connection);
        transport::schedule_receive_queue();
        network::wait_until(self.connection, |_| {
            (!flows().offered.contains(&self.connection)).then_some(())
        })
        .await;
        Ok(())
    }
}

impl Attached<GuestStream> {
    /// Relays until both directions have ended; a failure resets the flow.
    pub(crate) async fn relay(self) {
        if try_join(self.upload(), self.download()).await.is_err() {
            network::reset_flow(self.connection);
        }
    }

    async fn upload(&self) -> Result<(), SocketError> {
        while let Some(written) = self.next_written().await? {
            let written = usize::try_from(written).unwrap_or(usize::MAX);
            network::consume_upstream(self.connection, written)
                .map_err(|()| SocketError::Cancelled)?;
        }
        self.endpoint.finish_write().await.map_err(io_error)
    }

    /// `None` once the guest stopped sending.
    async fn next_written(&self) -> Result<Option<u64>, SocketError> {
        let guest_closed = pin!(network::wait_send_closed(self.connection));
        match select(guest_closed, pin!(self.endpoint.wait_written())).await {
            Either::Left((closed, _)) => closed.map(|()| None),
            Either::Right((written, _)) => written.map(Some).map_err(io_error),
        }
    }

    async fn download(&self) -> Result<(), SocketError> {
        while let Some(is_readable) = self.next_readable().await? {
            if !is_readable {
                network::shutdown_flow(self.connection);
                return Ok(());
            }
            self.offer_output().await?;
        }
        self.endpoint.close_read();
        Ok(())
    }

    /// `None` once the guest stopped receiving.
    async fn next_readable(&self) -> Result<Option<bool>, SocketError> {
        let guest_closed = pin!(network::wait_receive_closed(self.connection));
        match select(guest_closed, pin!(self.endpoint.wait_readable())).await {
            Either::Left(_) => Ok(None),
            Either::Right((is_readable, _)) => is_readable.map(Some).map_err(io_error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use terra_device_transport::SplitRingDescriptor;
    use terra_protocol::vsock::{AGENT_PORT, FLOW_UPSTREAM_BYTES, GUEST_CID, HOST_CID, TCP_PORT};
    use terra_vsock_device::VsockSwitch;

    /// Output that is only counted; `u64::MAX` fails every read.
    struct Counted(AtomicU64);

    impl Endpoint for Arc<Counted> {
        fn write_from_guest(&self, _: GuestBytes<'_>) -> Result<(), SocketError> {
            Ok(())
        }

        fn read_into_guest(&self, targets: GuestBytes<'_>) -> Result<u64, SocketError> {
            let left = self.0.load(Ordering::Relaxed);
            if left == u64::MAX {
                return Err(SocketError::InvalidArgument);
            }
            let count = left.min(targets.len());
            self.0.store(left - count, Ordering::Relaxed);
            Ok(count)
        }
    }

    fn request(guest_port: u32, host_port: u32) -> VsockHeader {
        VsockHeader {
            src_cid: GUEST_CID.into(),
            dst_cid: HOST_CID.into(),
            src_port: guest_port,
            dst_port: host_port,
            len: 0,
            type_: 1,
            op: 1,
            flags: 0,
            buf_alloc: FLOW_UPSTREAM_BYTES,
            fwd_cnt: 0,
        }
    }

    fn connect(guest_port: u32, host_port: u32) -> ConnectionId {
        switch().rx(&request(guest_port, host_port), &[]);
        let connection = switch().connection_for(guest_port, host_port).unwrap();
        switch().take_replies();
        connection
    }

    fn attach(connection: ConnectionId, output: u64) -> (Attached<Arc<Counted>>, Arc<Counted>) {
        let counted = Arc::new(Counted(output.into()));
        let attached = Attached::new(connection, counted.clone()).unwrap();
        flows().offer(connection);
        (attached, counted)
    }

    fn buffer(len: u32) -> [SplitRingDescriptor; 1] {
        [SplitRingDescriptor {
            addr: 0,
            len,
            flags: 0,
            next: 0,
        }]
    }

    fn next_len(len: u32) -> Option<(u32, u32)> {
        next_packet(GuestBytes::new(&buffer(len))).map(|header| {
            let header = header.unwrap();
            (header.dst_port, header.len)
        })
    }

    /// Every flow with output gets its turn, the agent at least every other one, and a flow that
    /// ran out leaves the rotation.
    #[test]
    fn output_rotates_flows_and_reserves_every_other_turn_for_the_agent() {
        let _guard = crate::SWITCH_TEST.lock().unwrap();
        *switch() = VsockSwitch::new();
        let _first = attach(connect(50_001, TCP_PORT), 250);
        let _second = attach(connect(50_002, TCP_PORT), 100);
        let _agent = attach(connect(AGENT_PORT, AGENT_PORT), 300);
        let served: Vec<_> = std::iter::from_fn(|| next_len(100)).collect();
        assert_eq!(
            served,
            [
                (50_001, 100),
                (AGENT_PORT, 100),
                (50_002, 100),
                (AGENT_PORT, 100),
                (50_001, 100),
                (AGENT_PORT, 100),
                (50_001, 50),
            ]
        );
    }

    /// Output stops at the guest's receive window without losing any, and the flow leaves the
    /// rotation until its task offers it again.
    #[test]
    fn output_stops_at_the_send_credit() {
        let _guard = crate::SWITCH_TEST.lock().unwrap();
        *switch() = VsockSwitch::new();
        let window = FLOW_UPSTREAM_BYTES;
        let connection = connect(50_001, TCP_PORT);
        let (_attached, output) = attach(connection, u64::from(window) + 7);
        assert_eq!(next_len(window - 10), Some((50_001, window - 10)));
        assert_eq!(next_len(window), Some((50_001, 10)));
        assert_eq!(next_len(window), None);
        assert_eq!(output.0.load(Ordering::Relaxed), 7);
        assert_eq!(flows().offered, []);
        switch().rx(
            &VsockHeader {
                op: 6,
                fwd_cnt: window,
                ..request(50_001, TCP_PORT)
            },
            &[],
        );
        flows().offer(connection);
        assert_eq!(next_len(window), Some((50_001, 7)));
    }

    /// A buffer without room for payload or outside guest memory is used up, never retried.
    #[test]
    fn unusable_guest_buffers_are_reported() {
        let _guard = crate::SWITCH_TEST.lock().unwrap();
        *switch() = VsockSwitch::new();
        assert!(next_packet(GuestBytes::new(&[])).is_none());
        let connection = connect(50_001, TCP_PORT);
        let (attached, output) = attach(connection, 5);
        assert!(matches!(next_packet(GuestBytes::new(&[])), Some(Err(_))));
        output.0.store(u64::MAX, Ordering::Relaxed);
        assert!(matches!(
            next_packet(GuestBytes::new(&buffer(10))),
            Some(Err(_))
        ));
        drop(attached);
        assert!(endpoint(connection).is_none());
        assert!(next_packet(GuestBytes::new(&buffer(10))).is_none());
    }

    /// Payload that arrived before the endpoint would be skipped.
    #[test]
    fn attaching_after_payload_arrived_is_refused() {
        let _guard = crate::SWITCH_TEST.lock().unwrap();
        *switch() = VsockSwitch::new();
        let connection = connect(50_001, TCP_PORT);
        switch().rx(
            &VsockHeader {
                op: 5,
                len: 1,
                ..request(50_001, TCP_PORT)
            },
            b"x",
        );
        let counted = Arc::new(Counted(0.into()));
        assert!(Attached::new(connection, counted).is_err());
        assert!(endpoint(connection).is_none());
    }
}
