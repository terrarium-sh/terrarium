//! Bounded virtio-vsock carrier validation and stream state.

use crate::VsockHeader;
use std::collections::{BTreeSet, VecDeque};

use terra_protocol::vsock::{
    self, AGENT_PORT, AGENT_REPLY_BYTES, AGENT_UPSTREAM_BYTES, CONTROL_PORT, CONTROL_REPLY_BYTES,
    CONTROL_UPSTREAM_BYTES, FLOW_REPLY_BYTES, FLOW_UPSTREAM_BYTES, GUEST_CID, HOST_CID,
    MAX_NETWORK_SOCKETS, MAX_PACKET_DATA_BYTES, PUBLICATION_HOST_PORTS, PUBLICATION_PORT, TCP_PORT,
    UDP_PORT,
};

pub const MAX_QUEUED_REPLIES: usize = 128;
pub const MAX_REJECTED_RESETS: usize = 32;

const RESERVED_CONTROL_REPLY_SLOTS: usize = 8;

const TYPE_STREAM: u16 = 1;
const OP_REQUEST: u16 = 1;
const OP_RESPONSE: u16 = 2;
const OP_RST: u16 = 3;
const OP_SHUTDOWN: u16 = 4;
const OP_RW: u16 = 5;
const OP_CREDIT_UPDATE: u16 = 6;
const OP_CREDIT_REQUEST: u16 = 7;
const FLAG_SHUTDOWN_RCV: u32 = 1;
const FLAG_SHUTDOWN_SEND: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent vsock credit and half-close flags"
)]
struct Connection {
    peer_buf_alloc: u32,
    peer_fwd_cnt: u32,
    rx_received: u32,
    rx_fwd_cnt: u32,
    rx_credit_update_fwd_cnt: u32,
    is_receive_credit_requested: bool,
    tx_fwd_cnt: u32,
    is_credit_requested: bool,
    tx_shutdown: bool,
    peer_receive_closed: bool,
    rx_shutdown: bool,
}

impl Connection {
    const fn new(peer_buf_alloc: u32) -> Self {
        Self {
            peer_buf_alloc,
            peer_fwd_cnt: 0,
            rx_received: 0,
            rx_fwd_cnt: 0,
            rx_credit_update_fwd_cnt: 0,
            is_receive_credit_requested: false,
            tx_fwd_cnt: 0,
            is_credit_requested: false,
            tx_shutdown: false,
            peer_receive_closed: false,
            rx_shutdown: false,
        }
    }
}

fn queued_bytes(connection: &Connection) -> u32 {
    connection.rx_received.wrapping_sub(connection.rx_fwd_cnt)
}
fn unacked_bytes(sent: u32, acknowledged: u32) -> u32 {
    sent.wrapping_sub(acknowledged)
}
fn ack_ahead(acknowledged: u32, sent: u32) -> bool {
    acknowledged != sent && acknowledged.wrapping_sub(sent) < (1 << 31)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub connection_number: u64,
    pub header: VsockHeader,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VsockError {
    Backpressure,
    Busy,
    UnknownConnection,
}

pub(crate) struct StreamConnection {
    connection: Option<Connection>,
    is_connecting: bool,
    guest_port: u32,
    host_port: u32,
    rx_alloc: u32,
    max_tx_bytes: usize,
    /// Received bytes that wait for a reader; [`VsockSwitch::rx_direct`] payload never enters.
    upstream: VecDeque<u8>,
    replies: VecDeque<Reply>,
    reply_bytes: usize,
}

impl StreamConnection {
    #[must_use]
    pub fn new(guest_port: u32, host_port: u32, rx_alloc: u32, max_tx_bytes: usize) -> Self {
        Self {
            connection: None,
            is_connecting: false,
            guest_port,
            host_port,
            rx_alloc,
            max_tx_bytes,
            upstream: VecDeque::new(),
            replies: VecDeque::new(),
            reply_bytes: 0,
        }
    }

    fn can_queue_reply(&self, payload_len: usize) -> bool {
        self.replies.len() < MAX_QUEUED_REPLIES
            && self.reply_bytes + payload_len <= self.max_tx_bytes
    }

    fn queue_reply(&mut self, reply: Reply) -> bool {
        if !self.can_queue_reply(reply.payload.len()) {
            return false;
        }
        let credit_update = (reply.header.op == OP_CREDIT_UPDATE).then_some(reply.header.fwd_cnt);
        self.reply_bytes += reply.payload.len();
        self.replies.push_back(reply);
        if let Some(fwd_cnt) = credit_update
            && let Some(connection) = self.connection.as_mut()
        {
            connection.rx_credit_update_fwd_cnt = fwd_cnt;
        }
        true
    }

    fn host_header(host_port: u32, guest_port: u32) -> VsockHeader {
        VsockHeader {
            src_cid: HOST_CID.into(),
            dst_cid: GUEST_CID.into(),
            src_port: host_port,
            dst_port: guest_port,
            len: 0,
            type_: TYPE_STREAM,
            op: 0,
            flags: 0,
            buf_alloc: 0,
            fwd_cnt: 0,
        }
    }

    fn rst(&mut self, guest_port: u32, host_port: u32) -> bool {
        self.queue_reply(Reply {
            connection_number: 0,
            header: VsockHeader {
                op: OP_RST,
                ..Self::host_header(host_port, guest_port)
            },
            payload: Vec::new(),
        })
    }

    fn respond(&mut self, connection: &Connection, op: u16, flags: u32) -> bool {
        if op == OP_CREDIT_UPDATE
            && let Some(reply) = self
                .replies
                .back_mut()
                .filter(|reply| reply.header.op == OP_CREDIT_UPDATE)
        {
            reply.header.fwd_cnt = connection.rx_fwd_cnt;
            if let Some(active_connection) = self.connection.as_mut() {
                active_connection.rx_credit_update_fwd_cnt = connection.rx_fwd_cnt;
            }
            return true;
        }
        self.queue_reply(Reply {
            connection_number: 0,
            header: VsockHeader {
                op,
                flags,
                buf_alloc: self.rx_alloc,
                fwd_cnt: connection.rx_fwd_cnt,
                ..Self::host_header(self.host_port, self.guest_port)
            },
            payload: Vec::new(),
        })
    }

    fn drop_connection(&mut self) {
        self.connection = None;
        self.is_connecting = false;
        self.upstream.clear();
    }

    fn note_peer_credit(&mut self, header: &VsockHeader) -> bool {
        let Some(connection) = self.connection else {
            return false;
        };
        let acknowledged = header.fwd_cnt;
        if ack_ahead(acknowledged, connection.tx_fwd_cnt) {
            self.rst(self.guest_port, self.host_port);
            self.drop_connection();
            return false;
        }
        if acknowledged != connection.peer_fwd_cnt
            && !ack_ahead(acknowledged, connection.peer_fwd_cnt)
        {
            return true;
        }
        let unacked = unacked_bytes(connection.tx_fwd_cnt, acknowledged);
        if unacked > u32::try_from(self.max_tx_bytes).unwrap_or(u32::MAX) {
            return true;
        }
        let prior_available = connection.peer_buf_alloc.saturating_sub(unacked_bytes(
            connection.tx_fwd_cnt,
            connection.peer_fwd_cnt,
        ));
        let available = header.buf_alloc.saturating_sub(unacked);
        let flush_receive_credit = header.buf_alloc < connection.peer_buf_alloc
            && connection.rx_fwd_cnt != connection.rx_credit_update_fwd_cnt;
        let Some(connection) = self.connection.as_mut() else {
            return false;
        };
        connection.peer_buf_alloc = header.buf_alloc;
        connection.peer_fwd_cnt = acknowledged;
        if available > prior_available {
            connection.is_credit_requested = false;
        }
        if flush_receive_credit {
            let snapshot = *connection;
            if !self.respond(&snapshot, OP_CREDIT_UPDATE, 0) {
                self.drop_connection();
                return false;
            }
        }
        true
    }

    fn reject_packet(&mut self, header: &VsockHeader) {
        if header.op != OP_RST {
            self.rst(header.src_port, header.dst_port);
        }
        if self.connection.is_some() || self.is_connecting {
            self.drop_connection();
        }
    }

    fn rx(&mut self, header: &VsockHeader, buffered: &[u8]) {
        if header.type_ != TYPE_STREAM
            || header.src_cid != u64::from(GUEST_CID)
            || header.dst_cid != u64::from(HOST_CID)
            || (header.op == OP_RW) != (header.len > 0)
            || header.len > MAX_PACKET_DATA_BYTES
            || (header.op == OP_SHUTDOWN
                && (header.flags == 0
                    || header.flags & !(FLAG_SHUTDOWN_RCV | FLAG_SHUTDOWN_SEND) != 0))
            || (header.op != OP_SHUTDOWN && header.flags != 0)
        {
            self.reject_packet(header);
            return;
        }
        if self.is_connecting && !matches!(header.op, OP_RESPONSE | OP_RST) {
            self.reject_packet(header);
            return;
        }
        match header.op {
            OP_REQUEST => self.on_request(header),
            OP_RESPONSE => self.on_response(header),
            OP_RST => self.on_rst(),
            OP_SHUTDOWN | OP_RW | OP_CREDIT_UPDATE | OP_CREDIT_REQUEST => {
                self.on_connected(header, buffered);
            }
            _ => self.reject_packet(header),
        }
    }

    /// Handles a packet that needs an established connection; each one carries the peer's credit.
    fn on_connected(&mut self, header: &VsockHeader, buffered: &[u8]) {
        let Some(connection) = self.connection else {
            self.rst(header.src_port, header.dst_port);
            return;
        };
        if header.op == OP_RW && connection.rx_shutdown {
            self.reject_packet(header);
            return;
        }
        if !self.note_peer_credit(header) {
            return;
        }
        match header.op {
            OP_SHUTDOWN => self.on_shutdown(header.flags),
            OP_RW => self.on_data(header, buffered),
            OP_CREDIT_REQUEST => self.on_credit_request(),
            _ => {}
        }
    }

    fn on_request(&mut self, header: &VsockHeader) {
        if header.fwd_cnt != 0 || self.connection.is_some() || self.is_connecting {
            self.reject_packet(header);
            return;
        }
        let connection = Connection::new(header.buf_alloc);
        if self.respond(&connection, OP_RESPONSE, 0) {
            self.connection = Some(connection);
        }
    }

    fn on_response(&mut self, header: &VsockHeader) {
        if !self.is_connecting || header.fwd_cnt != 0 {
            self.reject_packet(header);
            self.is_connecting = false;
            return;
        }
        self.is_connecting = false;
        self.connection = Some(Connection::new(header.buf_alloc));
    }

    fn request(&mut self) -> bool {
        if self.connection.is_some() || self.is_connecting {
            return false;
        }
        let queued = self.queue_reply(Reply {
            connection_number: 0,
            header: VsockHeader {
                op: OP_REQUEST,
                buf_alloc: self.rx_alloc,
                ..Self::host_header(self.host_port, self.guest_port)
            },
            payload: Vec::new(),
        });
        if queued {
            self.is_connecting = true;
        }
        queued
    }

    fn on_rst(&mut self) {
        if self.connection.is_some() || self.is_connecting {
            self.drop_connection();
        }
    }

    fn on_shutdown(&mut self, flags: u32) {
        let Some(connection) = self.connection.as_mut() else {
            return;
        };
        if flags & FLAG_SHUTDOWN_RCV != 0 {
            connection.tx_shutdown = true;
            connection.peer_receive_closed = true;
            self.replies.retain(|reply| reply.header.op != OP_RW);
            self.reply_bytes = 0;
        }
        if flags & FLAG_SHUTDOWN_SEND != 0 {
            connection.rx_shutdown = true;
        }
    }

    fn on_data(&mut self, header: &VsockHeader, buffered: &[u8]) {
        let Some(connection) = self.connection else {
            return;
        };
        if u64::from(queued_bytes(&connection)) + u64::from(header.len) > u64::from(self.rx_alloc) {
            self.rst(header.src_port, header.dst_port);
            self.drop_connection();
            return;
        }
        let Some(connection) = self.connection.as_mut() else {
            return;
        };
        connection.rx_received = connection.rx_received.wrapping_add(header.len);
        self.upstream.extend(buffered);
    }

    fn on_credit_request(&mut self) {
        let Some(connection) = self.connection.as_mut() else {
            return;
        };
        connection.is_receive_credit_requested = queued_bytes(connection) != 0;
        let snapshot = *connection;
        if !self.respond(&snapshot, OP_CREDIT_UPDATE, 0) {
            self.drop_connection();
        }
    }

    fn request_credit(&mut self) -> bool {
        let Some(connection) = self.connection else {
            return false;
        };
        if connection.is_credit_requested {
            return false;
        }
        if self.queue_reply(Reply {
            connection_number: 0,
            header: VsockHeader {
                op: OP_CREDIT_REQUEST,
                buf_alloc: self.rx_alloc,
                fwd_cnt: connection.rx_fwd_cnt,
                ..Self::host_header(self.host_port, self.guest_port)
            },
            payload: Vec::new(),
        }) && let Some(connection) = self.connection.as_mut()
        {
            connection.is_credit_requested = true;
            return true;
        }
        false
    }

    #[must_use]
    fn available_send_credit(&self) -> usize {
        self.connection
            .filter(|connection| !connection.tx_shutdown)
            .map_or(0, |connection| {
                let unacknowledged =
                    unacked_bytes(connection.tx_fwd_cnt, connection.peer_fwd_cnt) as usize;
                (connection.peer_buf_alloc as usize)
                    .saturating_sub(unacknowledged)
                    .min(self.max_tx_bytes.saturating_sub(unacknowledged))
            })
    }

    fn send_capacity(&self) -> usize {
        if self.replies.len() >= MAX_QUEUED_REPLIES - RESERVED_CONTROL_REPLY_SLOTS {
            return 0;
        }
        self.available_send_credit()
            .min(MAX_PACKET_DATA_BYTES as usize)
            .min(self.max_tx_bytes.saturating_sub(self.reply_bytes))
    }

    fn deliver(&mut self, data: Vec<u8>) -> Result<(), VsockError> {
        let header = self.claim_data_packet(data.len() as u64)?;
        if !data.is_empty() {
            self.queue_reply(Reply {
                connection_number: 0,
                header,
                payload: data,
            });
        }
        Ok(())
    }

    fn claim_data_packet(&mut self, payload_len: u64) -> Result<VsockHeader, VsockError> {
        let Some(connection) = self.connection.filter(|connection| !connection.tx_shutdown) else {
            return Err(VsockError::UnknownConnection);
        };
        let len = u32::try_from(payload_len).map_err(|_| VsockError::Backpressure)?;
        if payload_len > self.send_capacity() as u64 {
            if payload_len <= self.max_tx_bytes as u64
                && payload_len > self.available_send_credit() as u64
            {
                self.request_credit();
            }
            return Err(VsockError::Backpressure);
        }
        self.connection = Some(Connection {
            tx_fwd_cnt: connection.tx_fwd_cnt.wrapping_add(len),
            ..connection
        });
        Ok(VsockHeader {
            len,
            op: OP_RW,
            buf_alloc: self.rx_alloc,
            fwd_cnt: connection.rx_fwd_cnt,
            ..Self::host_header(self.host_port, self.guest_port)
        })
    }

    pub fn shutdown(&mut self) -> Result<(), VsockError> {
        let Some(connection) = self.connection else {
            return Err(VsockError::UnknownConnection);
        };
        if connection.tx_shutdown {
            return Ok(());
        }
        if !self.can_queue_reply(0) {
            return Err(VsockError::Backpressure);
        }
        let snapshot = Connection {
            tx_shutdown: true,
            ..connection
        };
        self.connection = Some(snapshot);
        if !self.respond(&snapshot, OP_SHUTDOWN, FLAG_SHUTDOWN_SEND) {
            self.drop_connection();
            return Err(VsockError::Backpressure);
        }
        Ok(())
    }

    #[must_use]
    pub fn guest_send_closed(&self) -> bool {
        self.connection
            .is_some_and(|connection| connection.rx_shutdown)
    }
    fn advance_receive_credit(&mut self, count: usize) {
        let Some(connection) = self.connection.as_mut() else {
            return;
        };
        connection.rx_fwd_cnt = connection
            .rx_fwd_cnt
            .wrapping_add(u32::try_from(count).unwrap_or(u32::MAX));
        let snapshot = *connection;
        if queued_bytes(&snapshot) == 0 {
            connection.is_receive_credit_requested = false;
        }
        if self.host_port != AGENT_PORT
            && !snapshot.is_receive_credit_requested
            && snapshot
                .rx_fwd_cnt
                .wrapping_sub(snapshot.rx_credit_update_fwd_cnt)
                < self.rx_alloc.min(snapshot.peer_buf_alloc) / 2
            && self
                .replies
                .back()
                .is_none_or(|reply| reply.header.op != OP_CREDIT_UPDATE)
        {
            return;
        }
        if !self.respond(&snapshot, OP_CREDIT_UPDATE, 0) {
            self.drop_connection();
        }
    }

    fn take_reply(&mut self, max_bytes: usize) -> Option<Reply> {
        if self
            .replies
            .front()
            .is_none_or(|reply| reply.payload.len() > max_bytes)
        {
            return None;
        }
        let reply = self.replies.pop_front()?;
        self.reply_bytes -= reply.payload.len();
        Some(reply)
    }

    #[cfg(test)]
    pub fn take_replies_up_to(&mut self, max_items: usize, max_bytes: usize) -> Vec<Reply> {
        let mut drained = Vec::new();
        let mut bytes = 0;
        while drained.len() < max_items
            && self
                .replies
                .front()
                .is_some_and(|reply| reply.payload.len() <= max_bytes.saturating_sub(bytes))
        {
            let Some(reply) = self.replies.pop_front() else {
                break;
            };
            bytes += reply.payload.len();
            self.reply_bytes -= reply.payload.len();
            drained.push(reply);
        }
        drained
    }
    fn consume_upstream(&mut self, max_bytes: usize) {
        let unconsumed = self.connection.as_ref().map_or(0, queued_bytes);
        let count = max_bytes.min(unconsumed as usize);
        if count != 0 {
            drop(self.upstream.drain(..count.min(self.upstream.len())));
            self.advance_receive_credit(count);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    Agent,
    Control,
    Tcp,
    Udp,
    Publication,
}

impl Role {
    const fn buffers(self) -> (u32, usize) {
        match self {
            Self::Agent => (AGENT_UPSTREAM_BYTES, AGENT_REPLY_BYTES as usize),
            Self::Control => (CONTROL_UPSTREAM_BYTES, CONTROL_REPLY_BYTES as usize),
            Self::Tcp | Self::Udp | Self::Publication => {
                (FLOW_UPSTREAM_BYTES, FLOW_REPLY_BYTES as usize)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ConnectionId {
    pub role: Role,
    pub guest_port: u32,
    pub host_port: u32,
    pub number: u64,
}

struct Endpoint {
    role: Role,
    stream: StreamConnection,
    connection_number: u64,
    retiring: Option<u64>,
}

impl Endpoint {
    fn new(role: Role, guest_port: u32, host_port: u32, connection_number: u64) -> Self {
        let (rx_alloc, max_tx_bytes) = role.buffers();
        Self {
            role,
            stream: StreamConnection::new(guest_port, host_port, rx_alloc, max_tx_bytes),
            connection_number,
            retiring: None,
        }
    }

    fn identity(&self, connection_number: u64) -> ConnectionId {
        ConnectionId {
            role: self.role,
            guest_port: self.stream.guest_port,
            host_port: self.stream.host_port,
            number: connection_number,
        }
    }

    fn connected(&self) -> Option<ConnectionId> {
        self.stream
            .connection
            .map(|_| self.identity(self.connection_number))
    }

    fn is_live(&self) -> bool {
        self.stream.connection.is_some() || self.stream.is_connecting
    }

    fn retire(&mut self, connection_number: u64) {
        if self.is_live() || self.retiring.is_none() {
            self.retiring = Some(self.connection_number);
            self.connection_number = connection_number;
        }
        self.stream.drop_connection();
        self.stream
            .replies
            .retain(|reply| reply.header.op == OP_RST);
        self.stream.reply_bytes = 0;
    }
}

/// Fixed agent and control endpoints followed by at most [`MAX_NETWORK_SOCKETS`] flows.
pub struct VsockSwitch {
    endpoints: Vec<Endpoint>,
    next_connection_number: u64,
    network_enabled: bool,
    network_socket_capacity: usize,
    has_live_flow_changes: bool,
    next_reply: usize,
    next_flow_reply: usize,
    rejected: VecDeque<Reply>,
}

const FIXED_ENDPOINTS: usize = 2;
/// Agent, control, then every flow as one class.
const REPLY_CLASSES: usize = FIXED_ENDPOINTS + 1;

impl VsockSwitch {
    #[must_use]
    pub fn new() -> Self {
        Self::with_network_socket_capacity(true, MAX_NETWORK_SOCKETS)
    }

    #[must_use]
    #[cfg(any(test, feature = "fuzzing"))]
    pub fn with_network(network_enabled: bool) -> Self {
        Self::with_network_socket_capacity(network_enabled, MAX_NETWORK_SOCKETS)
    }

    #[must_use]
    pub fn with_network_socket_capacity(
        network_enabled: bool,
        network_socket_capacity: usize,
    ) -> Self {
        Self {
            endpoints: vec![
                Endpoint::new(Role::Agent, AGENT_PORT, AGENT_PORT, 1),
                Endpoint::new(Role::Control, CONTROL_PORT, CONTROL_PORT, 2),
            ],
            next_connection_number: 3,
            network_enabled,
            network_socket_capacity: network_socket_capacity.min(MAX_NETWORK_SOCKETS),
            has_live_flow_changes: false,
            next_reply: 0,
            next_flow_reply: 0,
            rejected: VecDeque::new(),
        }
    }

    fn allocate_connection_number(&mut self) -> u64 {
        let connection_number = self.next_connection_number;
        self.next_connection_number = connection_number
            .checked_add(1)
            .unwrap_or_else(|| std::process::abort());
        connection_number
    }

    fn classify(&self, guest_port: u32, host_port: u32) -> Option<Role> {
        match (guest_port, host_port) {
            (AGENT_PORT, AGENT_PORT) => Some(Role::Agent),
            (CONTROL_PORT, CONTROL_PORT) if self.network_enabled => Some(Role::Control),
            (guest_port, TCP_PORT)
                if self.network_enabled && vsock::is_flow_guest_port(guest_port) =>
            {
                Some(Role::Tcp)
            }
            (guest_port, UDP_PORT)
                if self.network_enabled && vsock::is_flow_guest_port(guest_port) =>
            {
                Some(Role::Udp)
            }
            (PUBLICATION_PORT, host_port)
                if self.network_enabled && PUBLICATION_HOST_PORTS.contains(&host_port) =>
            {
                Some(Role::Publication)
            }
            _ => None,
        }
    }

    fn endpoint_index(&self, guest_port: u32, host_port: u32) -> Option<usize> {
        self.endpoints.iter().position(|endpoint| {
            endpoint.stream.guest_port == guest_port && endpoint.stream.host_port == host_port
        })
    }

    fn connection_index(&self, connection: ConnectionId) -> Option<usize> {
        self.endpoint_index(connection.guest_port, connection.host_port)
            .filter(|&index| self.endpoints[index].connected() == Some(connection))
    }

    fn reject(&mut self, header: &VsockHeader) {
        if header.op != OP_RST && self.rejected.len() < MAX_REJECTED_RESETS {
            let connection_number = self
                .endpoint_index(header.src_port, header.dst_port)
                .map_or(0, |index| self.endpoints[index].connection_number);
            self.rejected.push_back(Reply {
                connection_number,
                header: VsockHeader {
                    op: OP_RST,
                    ..StreamConnection::host_header(header.dst_port, header.src_port)
                },
                payload: Vec::new(),
            });
        }
    }

    #[must_use]
    pub fn network_socket_count(&self) -> usize {
        self.endpoints.len() - FIXED_ENDPOINTS
    }

    pub fn rx(&mut self, header: &VsockHeader, bytes: &[u8]) -> Option<ConnectionId> {
        self.receive(header, bytes.len() as u64, bytes)
    }

    /// Receives a packet whose payload its reader takes without this switch buffering it. The
    /// payload counts as received only when the returned connection is still current.
    pub fn rx_direct(&mut self, header: &VsockHeader, payload_len: u64) -> Option<ConnectionId> {
        self.receive(header, payload_len, &[])
    }

    fn receive(
        &mut self,
        header: &VsockHeader,
        payload_len: u64,
        buffered: &[u8],
    ) -> Option<ConnectionId> {
        let Some(role) = self.classify(header.src_port, header.dst_port) else {
            self.reject(header);
            return None;
        };
        let index = if let Some(index) = self.endpoint_index(header.src_port, header.dst_port) {
            index
        } else {
            if !matches!(role, Role::Tcp | Role::Udp)
                || header.op != OP_REQUEST
                || header.type_ != TYPE_STREAM
                || header.src_cid != u64::from(GUEST_CID)
                || header.dst_cid != u64::from(HOST_CID)
                || header.len != 0
                || payload_len != 0
                || header.flags != 0
                || header.fwd_cnt != 0
                || self.network_socket_count() >= self.network_socket_capacity
            {
                self.reject(header);
                return None;
            }
            self.rejected.retain(|reply| {
                reply.header.dst_port != header.src_port || reply.header.src_port != header.dst_port
            });
            let connection_number = self.allocate_connection_number();
            self.endpoints.push(Endpoint::new(
                role,
                header.src_port,
                header.dst_port,
                connection_number,
            ));
            self.endpoints.len() - 1
        };
        if self.endpoints[index].retiring.is_some() {
            self.reject(header);
            return None;
        }
        let touched = self.endpoints[index].identity(self.endpoints[index].connection_number);
        let was_live = self.endpoints[index].is_live();
        let stream = &mut self.endpoints[index].stream;
        if payload_len == u64::from(header.len) {
            stream.rx(header, buffered);
        } else {
            stream.reject_packet(header);
        }
        if was_live && !self.endpoints[index].is_live() {
            self.retire_endpoint(index);
        } else if !was_live && self.endpoints[index].is_live() && index >= FIXED_ENDPOINTS {
            self.has_live_flow_changes = true;
        }
        Some(touched)
    }

    fn retire_endpoint(&mut self, index: usize) {
        self.has_live_flow_changes |= index >= FIXED_ENDPOINTS;
        let connection_number = self.allocate_connection_number();
        self.endpoints[index].retire(connection_number);
    }

    /// Queue a host-initiated request to the guest publication listener.
    pub fn connect_publication(&mut self, host_port: u32) -> Result<ConnectionId, VsockError> {
        if !self.network_enabled
            || !PUBLICATION_HOST_PORTS.contains(&host_port)
            || self.network_socket_count() >= self.network_socket_capacity
        {
            return Err(VsockError::Backpressure);
        }
        if self.endpoint_index(PUBLICATION_PORT, host_port).is_some() {
            return Err(VsockError::Busy);
        }
        let connection_number = self.allocate_connection_number();
        let mut endpoint = Endpoint::new(
            Role::Publication,
            PUBLICATION_PORT,
            host_port,
            connection_number,
        );
        if !endpoint.stream.request() {
            return Err(VsockError::Backpressure);
        }
        let connection = endpoint.identity(connection_number);
        self.endpoints.push(endpoint);
        self.has_live_flow_changes = true;
        Ok(connection)
    }

    #[must_use]
    pub fn is_connecting(&self, connection: ConnectionId) -> bool {
        self.endpoint_index(connection.guest_port, connection.host_port)
            .is_some_and(|index| {
                let endpoint = &self.endpoints[index];
                endpoint.connection_number == connection.number && endpoint.stream.is_connecting
            })
    }

    #[must_use]
    pub fn connection(&self, role: Role) -> Option<ConnectionId> {
        match role {
            Role::Agent => self.connection_for(AGENT_PORT, AGENT_PORT),
            Role::Control => self.connection_for(CONTROL_PORT, CONTROL_PORT),
            Role::Tcp | Role::Udp | Role::Publication => None,
        }
    }

    #[must_use]
    pub fn connection_for(&self, guest_port: u32, host_port: u32) -> Option<ConnectionId> {
        self.endpoint_index(guest_port, host_port)
            .and_then(|index| self.endpoints[index].connected())
    }

    #[must_use]
    pub fn is_current(&self, connection: ConnectionId) -> bool {
        self.connection_index(connection).is_some()
    }

    #[must_use]
    #[cfg(any(test, feature = "fuzzing"))]
    pub fn connections(&self) -> Vec<ConnectionId> {
        self.endpoints
            .iter()
            .filter_map(Endpoint::connected)
            .collect()
    }

    /// The current non-fixed endpoints since the last change, including connecting publications.
    pub fn take_live_flows_if_changed(&mut self) -> Option<BTreeSet<ConnectionId>> {
        std::mem::take(&mut self.has_live_flow_changes).then(|| {
            self.endpoints[FIXED_ENDPOINTS..]
                .iter()
                .filter(|endpoint| endpoint.is_live())
                .map(|endpoint| endpoint.identity(endpoint.connection_number))
                .collect()
        })
    }

    fn connected_stream(&self, connection: ConnectionId) -> Option<&StreamConnection> {
        self.connection_index(connection)
            .map(|index| &self.endpoints[index].stream)
    }

    fn stream_mut(
        &mut self,
        connection: ConnectionId,
    ) -> Result<&mut StreamConnection, VsockError> {
        let index = self
            .connection_index(connection)
            .ok_or(VsockError::UnknownConnection)?;
        Ok(&mut self.endpoints[index].stream)
    }

    /// Return true when the retired connection number and its queued reset have been released.
    pub fn retire_connection(&mut self, connection: ConnectionId) -> bool {
        let Some(index) = self.endpoint_index(connection.guest_port, connection.host_port) else {
            return false;
        };
        let endpoint = &self.endpoints[index];
        if endpoint.role != connection.role
            || endpoint.retiring != Some(connection.number)
            || !endpoint.stream.replies.is_empty()
        {
            return false;
        }
        if index >= FIXED_ENDPOINTS {
            self.endpoints.remove(index);
        } else {
            let connection_number = self.allocate_connection_number();
            let endpoint = &mut self.endpoints[index];
            endpoint.retiring = None;
            endpoint.connection_number = connection_number;
        }
        self.rejected.retain(|reply| {
            reply.header.dst_port != connection.guest_port
                || reply.header.src_port != connection.host_port
        });
        true
    }

    pub fn retirements(&self) -> impl Iterator<Item = ConnectionId> + '_ {
        self.endpoints.iter().filter_map(|endpoint| {
            endpoint
                .retiring
                .map(|connection_number| endpoint.identity(connection_number))
        })
    }

    #[must_use]
    pub fn is_retiring(&self, connection: ConnectionId) -> bool {
        self.endpoint_index(connection.guest_port, connection.host_port)
            .is_some_and(|index| {
                let endpoint = &self.endpoints[index];
                endpoint.role == connection.role && endpoint.retiring == Some(connection.number)
            })
    }

    pub fn reset_connections(&mut self) {
        for index in 0..self.endpoints.len() {
            if self.endpoints[index].is_live() {
                self.retire_endpoint(index);
            }
            self.endpoints[index].stream.replies.clear();
        }
        self.rejected.clear();
    }

    pub(crate) fn reset_network_connections(&mut self) {
        for index in 1..self.endpoints.len() {
            let endpoint = &mut self.endpoints[index];
            if endpoint.is_live() {
                let guest_port = endpoint.stream.guest_port;
                let host_port = endpoint.stream.host_port;
                endpoint.stream.rst(guest_port, host_port);
                self.retire_endpoint(index);
            }
        }
    }

    pub fn disable_network(&mut self) {
        self.network_enabled = false;
        self.reset_network_connections();
    }

    #[must_use]
    #[cfg(test)]
    pub fn input_budget(&self, connection: ConnectionId) -> usize {
        self.connected_stream(connection)
            .map_or(0, |stream| stream.rx_alloc as usize)
    }

    #[must_use]
    pub fn output_budget(&self, connection: ConnectionId) -> usize {
        self.connected_stream(connection)
            .map_or(0, |stream| stream.max_tx_bytes)
    }

    #[must_use]
    pub fn available_send_credit(&self, connection: ConnectionId) -> usize {
        self.connected_stream(connection)
            .map_or(0, StreamConnection::available_send_credit)
    }

    #[must_use]
    pub fn send_capacity(&self, connection: ConnectionId) -> usize {
        self.connected_stream(connection)
            .map_or(0, StreamConnection::send_capacity)
    }

    /// Return true when a fresh credit request was queued.
    pub fn request_credit(&mut self, connection: ConnectionId) -> Result<bool, VsockError> {
        Ok(self.stream_mut(connection)?.request_credit())
    }

    pub fn deliver(&mut self, connection: ConnectionId, bytes: Vec<u8>) -> Result<(), VsockError> {
        if bytes.len() > MAX_PACKET_DATA_BYTES as usize {
            return Err(VsockError::Backpressure);
        }
        self.stream_mut(connection)?.deliver(bytes)
    }

    /// Spends send credit on `payload_len` bytes that skip the reply queue, and returns the header
    /// of the packet that carries them.
    pub fn claim_data_packet(
        &mut self,
        connection: ConnectionId,
        payload_len: u64,
    ) -> Result<VsockHeader, VsockError> {
        self.stream_mut(connection)?.claim_data_packet(payload_len)
    }

    pub fn shutdown(&mut self, connection: ConnectionId) -> Result<(), VsockError> {
        self.stream_mut(connection)?.shutdown()
    }

    pub fn reset_connection(&mut self, connection: ConnectionId) -> Result<(), VsockError> {
        let index = self
            .endpoint_index(connection.guest_port, connection.host_port)
            .filter(|&index| {
                let endpoint = &self.endpoints[index];
                endpoint.connection_number == connection.number && endpoint.is_live()
            })
            .ok_or(VsockError::UnknownConnection)?;
        self.endpoints[index]
            .stream
            .rst(connection.guest_port, connection.host_port);
        self.retire_endpoint(index);
        Ok(())
    }

    #[must_use]
    pub fn guest_receive_closed(&self, connection: ConnectionId) -> bool {
        self.connected_stream(connection).is_some_and(|stream| {
            stream
                .connection
                .is_some_and(|connection| connection.peer_receive_closed)
        })
    }

    #[must_use]
    pub fn guest_send_closed(&self, connection: ConnectionId) -> bool {
        self.connected_stream(connection)
            .is_some_and(StreamConnection::guest_send_closed)
    }

    #[must_use]
    pub fn peek_upstream(&self, connection: ConnectionId, max_bytes: usize) -> Vec<u8> {
        let Some(stream) = self.connected_stream(connection) else {
            return Vec::new();
        };
        let (first, second) = stream.upstream.as_slices();
        let mut bytes = Vec::with_capacity(max_bytes.min(first.len() + second.len()));
        bytes.extend_from_slice(&first[..first.len().min(max_bytes)]);
        bytes.extend_from_slice(&second[..second.len().min(max_bytes.saturating_sub(first.len()))]);
        bytes
    }

    pub fn consume_upstream(
        &mut self,
        connection: ConnectionId,
        max_bytes: usize,
    ) -> Result<(), VsockError> {
        let index = self
            .connection_index(connection)
            .ok_or(VsockError::UnknownConnection)?;
        self.endpoints[index].stream.consume_upstream(max_bytes);
        if self.endpoints[index].stream.connection.is_none() {
            self.retire_endpoint(index);
        }
        Ok(())
    }

    #[must_use]
    pub fn is_reply_current(&self, reply: &Reply) -> bool {
        self.endpoint_index(reply.header.dst_port, reply.header.src_port)
            .map_or(reply.connection_number == 0, |index| {
                let endpoint = &self.endpoints[index];
                endpoint.connection_number == reply.connection_number
                    && (reply.header.op != OP_RW
                        || !endpoint
                            .stream
                            .connection
                            .is_some_and(|connection| connection.peer_receive_closed))
            })
    }

    #[must_use]
    pub fn has_pending_replies_for(&self, connection: ConnectionId) -> bool {
        self.endpoint_index(connection.guest_port, connection.host_port)
            .is_some_and(|index| {
                let endpoint = &self.endpoints[index];
                (endpoint.connection_number == connection.number
                    || endpoint.retiring == Some(connection.number))
                    && !endpoint.stream.replies.is_empty()
            })
    }

    #[must_use]
    pub fn pending_reply_count(&self) -> usize {
        self.endpoints
            .iter()
            .map(|endpoint| endpoint.stream.replies.len())
            .sum::<usize>()
            + self.rejected.len()
    }

    fn take_reply_from(&mut self, index: usize, max_bytes: usize) -> Option<Reply> {
        self.endpoints[index]
            .stream
            .take_reply(max_bytes)
            .map(|reply| Reply {
                connection_number: self.endpoints[index].connection_number,
                ..reply
            })
    }

    fn take_flow_reply(&mut self, max_bytes: usize) -> Option<Reply> {
        let count = self.network_socket_count();
        // ponytail: scans at most MAX_NETWORK_SOCKETS flows; use an active queue if throughput needs it.
        for offset in 0..count {
            let index = FIXED_ENDPOINTS + (self.next_flow_reply + offset) % count;
            if let Some(reply) = self.take_reply_from(index, max_bytes) {
                self.next_flow_reply = (index - FIXED_ENDPOINTS + 1) % count;
                return Some(reply);
            }
        }
        None
    }

    pub fn take_reply(&mut self, max_bytes: usize) -> Option<Reply> {
        for offset in 0..REPLY_CLASSES {
            let class = (self.next_reply + offset) % REPLY_CLASSES;
            let reply = if class < FIXED_ENDPOINTS {
                self.take_reply_from(class, max_bytes)
            } else {
                self.take_flow_reply(max_bytes)
            };
            if let Some(reply) = reply {
                self.next_reply = (class + 1) % REPLY_CLASSES;
                return Some(reply);
            }
        }
        self.rejected.pop_front()
    }

    pub fn take_replies_up_to(&mut self, max_items: usize, max_bytes: usize) -> Vec<Reply> {
        let mut replies = Vec::new();
        let mut remaining = max_bytes;
        while replies.len() < max_items {
            let Some(reply) = self.take_reply(remaining) else {
                break;
            };
            remaining -= reply.payload.len();
            replies.push(reply);
        }
        replies
    }

    pub fn take_replies(&mut self) -> Vec<Reply> {
        self.take_replies_up_to(usize::MAX, usize::MAX)
    }
}

impl Default for VsockSwitch {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "fuzzing")]
fn assert_bounds(switch: &VsockSwitch) {
    assert!(switch.network_socket_count() <= MAX_NETWORK_SOCKETS);
    for endpoint in &switch.endpoints {
        assert!(endpoint.stream.upstream.len() <= endpoint.stream.rx_alloc as usize);
        assert!(endpoint.stream.reply_bytes <= endpoint.stream.max_tx_bytes);
        assert!(endpoint.stream.replies.len() <= MAX_QUEUED_REPLIES);
        if let Some(connection) = endpoint.stream.connection {
            assert!(queued_bytes(&connection) <= endpoint.stream.rx_alloc);
            assert!(endpoint.stream.upstream.len() <= queued_bytes(&connection) as usize);
            assert!(
                unacked_bytes(connection.tx_fwd_cnt, connection.peer_fwd_cnt) as usize
                    <= endpoint.stream.max_tx_bytes
            );
            assert!(
                connection
                    .rx_fwd_cnt
                    .wrapping_sub(connection.rx_credit_update_fwd_cnt)
                    <= endpoint.stream.rx_alloc
            );
        }
    }
    assert!(switch.rejected.len() <= MAX_REJECTED_RESETS);
}

#[cfg(feature = "fuzzing")]
/// # Panics
/// Panics if hostile traffic violates a queue or credit bound.
pub fn fuzz_rx_sequence(mut bytes: &[u8]) {
    let mut switch = VsockSwitch::new();
    for (guest_port, host_port) in [
        (AGENT_PORT, AGENT_PORT),
        (CONTROL_PORT, CONTROL_PORT),
        (TCP_PORT, TCP_PORT),
        (UDP_PORT, UDP_PORT),
    ] {
        switch.rx(
            &VsockHeader {
                src_cid: GUEST_CID.into(),
                dst_cid: HOST_CID.into(),
                src_port: guest_port,
                dst_port: host_port,
                type_: TYPE_STREAM,
                op: OP_REQUEST,
                buf_alloc: AGENT_UPSTREAM_BYTES,
                ..StreamConnection::host_header(host_port, guest_port)
            },
            &[],
        );
    }
    let _ = switch.connect_publication(PUBLICATION_HOST_PORTS.start);
    switch.take_replies();
    for _ in 0..1024 {
        let Some((&operation, rest)) = bytes.split_first() else {
            break;
        };
        if rest.len() < 2 {
            break;
        }
        let len = usize::from(u16::from_le_bytes([rest[0], rest[1]])).min(rest.len() - 2);
        let payload = &rest[2..2 + len];
        bytes = &rest[2 + len..];
        let connections = switch.connections();
        let connection = connections
            .get(usize::from(operation) % connections.len().max(1))
            .copied();
        match operation % 9 {
            0 => {
                if let Some((header, body)) = VsockHeader::parse(payload) {
                    if operation < 128 {
                        switch.rx(&header, body);
                    } else {
                        switch.rx_direct(&header, body.len() as u64);
                    }
                }
            }
            1 => {
                if let Some(connection) = connection {
                    let _ = switch.deliver(connection, payload.to_vec());
                }
            }
            2 => {
                if let Some(connection) = connection {
                    let _ = switch.consume_upstream(connection, len);
                }
            }
            3 => switch.reset_connections(),
            4 => {
                if let Some(connection) = connection {
                    let _ = switch.reset_connection(connection);
                }
            }
            5 => {
                if let Some(connection) = connection {
                    let _ = switch.shutdown(connection);
                }
            }
            6 => {
                switch.take_replies_up_to(32, 64 * 1024);
            }
            7 => {
                for connection in switch.retirements().collect::<Vec<_>>() {
                    switch.retire_connection(connection);
                }
            }
            8 => {
                let _ = switch
                    .connect_publication(PUBLICATION_HOST_PORTS.start + u32::from(operation >> 4));
            }
            _ => unreachable!(),
        }
        assert_bounds(&switch);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::{
        CONTROL_PORT, FLOW_UPSTREAM_BYTES, GUEST_CID, HOST_CID, MAX_QUEUED_REPLIES,
        OP_CREDIT_REQUEST, OP_CREDIT_UPDATE, OP_REQUEST, OP_RW, OP_SHUTDOWN,
        PUBLICATION_HOST_PORTS, StreamConnection, TCP_PORT, TYPE_STREAM, UDP_PORT, VsockError,
        VsockHeader, VsockSwitch, ack_ahead, unacked_bytes,
    };

    #[test]
    fn credit_wrap_uses_modular_distance() {
        assert!(!ack_ahead(0, 0));
        assert!(ack_ahead(0, u32::MAX));
        assert!(!ack_ahead(u32::MAX, 0));
        assert_eq!(unacked_bytes(0, u32::MAX), 1);

        let mut switch = VsockSwitch::new();
        let request = VsockHeader {
            src_cid: GUEST_CID.into(),
            dst_cid: HOST_CID.into(),
            src_port: 12345,
            dst_port: TCP_PORT,
            len: 0,
            type_: TYPE_STREAM,
            op: OP_REQUEST,
            flags: 0,
            buf_alloc: u32::MAX,
            fwd_cnt: 0,
        };
        switch.rx(&request, &[]);
        switch.take_replies();
        let connection = switch.connection_for(12345, TCP_PORT).unwrap();
        let index = switch.connection_index(connection).unwrap();
        let stream = &mut switch.endpoints[index].stream;
        stream.max_tx_bytes = 4;
        let counters = stream.connection.as_mut().unwrap();
        counters.tx_fwd_cnt = u32::MAX - 1;
        counters.peer_fwd_cnt = u32::MAX - 1;
        switch.deliver(connection, b"four".to_vec()).unwrap();
        switch.take_replies();
        assert_eq!(switch.available_send_credit(connection), 0);
        let mut credit = VsockHeader {
            op: super::OP_CREDIT_UPDATE,
            fwd_cnt: 0,
            ..request
        };
        switch.rx(&credit, &[]);
        assert_eq!(switch.available_send_credit(connection), 2);
        switch.deliver(connection, b"ab".to_vec()).unwrap();
        switch.take_replies();
        credit.fwd_cnt = u32::MAX;
        switch.rx(&credit, &[]);
        assert_eq!(switch.available_send_credit(connection), 0);
        assert_eq!(
            switch.deliver(connection, b"x".to_vec()),
            Err(VsockError::Backpressure)
        );
    }

    fn credit_test_stream(host_port: u32) -> (StreamConnection, VsockHeader) {
        let mut stream = StreamConnection::new(12345, host_port, 8, 16);
        let opening = VsockHeader {
            src_cid: GUEST_CID.into(),
            dst_cid: HOST_CID.into(),
            src_port: 12345,
            dst_port: host_port,
            buf_alloc: 16,
            op: OP_REQUEST,
            ..StreamConnection::host_header(host_port, 12345)
        };
        stream.rx(&opening, &[]);
        stream.take_replies_up_to(usize::MAX, usize::MAX);
        (stream, opening)
    }

    #[test]
    fn network_receive_credit_batches_without_delaying_explicit_requests() {
        for host_port in [
            CONTROL_PORT,
            TCP_PORT,
            UDP_PORT,
            PUBLICATION_HOST_PORTS.start,
        ] {
            let (mut stream, opening) = credit_test_stream(host_port);
            stream.rx(
                &VsockHeader {
                    op: OP_RW,
                    len: 8,
                    ..opening
                },
                b"abcdefgh",
            );
            stream.consume_upstream(0);
            stream.consume_upstream(1);
            assert_eq!(stream.replies, VecDeque::new());
            stream.deliver(b"reply".to_vec()).unwrap();
            assert_eq!(stream.connection.unwrap().rx_credit_update_fwd_cnt, 0);
            stream.consume_upstream(2);
            assert_eq!(stream.replies.len(), 1);
            stream.rx(
                &VsockHeader {
                    op: OP_CREDIT_REQUEST,
                    ..opening
                },
                &[],
            );
            let replies = stream.take_replies_up_to(usize::MAX, usize::MAX);
            assert_eq!(
                replies
                    .iter()
                    .map(|reply| reply.header.op)
                    .collect::<Vec<_>>(),
                [OP_RW, OP_CREDIT_UPDATE]
            );
            assert_eq!(
                replies
                    .iter()
                    .map(|reply| reply.header.fwd_cnt)
                    .collect::<Vec<_>>(),
                [1, 3]
            );
            assert_eq!(stream.connection.unwrap().rx_credit_update_fwd_cnt, 3);
            stream.consume_upstream(1);
            assert_eq!(stream.replies[0].header.fwd_cnt, 4);
            assert!(stream.connection.unwrap().is_receive_credit_requested);
            stream.take_replies_up_to(usize::MAX, usize::MAX);
            stream.consume_upstream(3);
            assert_eq!(stream.replies.len(), 1);
            assert_eq!(stream.replies[0].header.fwd_cnt, 7);
            assert!(stream.connection.unwrap().is_receive_credit_requested);
            stream.take_replies_up_to(usize::MAX, usize::MAX);
            stream.consume_upstream(1);
            assert_eq!(stream.replies.len(), 1);
            assert_eq!(stream.replies[0].header.fwd_cnt, 8);
            assert_eq!(stream.connection.unwrap().rx_credit_update_fwd_cnt, 8);
            assert!(!stream.connection.unwrap().is_receive_credit_requested);
        }
    }

    #[test]
    fn early_credit_request_survives_partial_drains_and_counter_wrap() {
        let (mut stream, opening) = credit_test_stream(UDP_PORT);
        stream.rx(
            &VsockHeader {
                op: OP_RW,
                len: 3,
                ..opening
            },
            b"abc",
        );
        let start = u32::MAX - 1;
        let connection = stream.connection.as_mut().unwrap();
        connection.rx_received = start.wrapping_add(3);
        connection.rx_fwd_cnt = start;
        connection.rx_credit_update_fwd_cnt = start;
        stream.rx(
            &VsockHeader {
                op: OP_CREDIT_REQUEST,
                ..opening
            },
            &[],
        );
        assert_eq!(stream.replies[0].header.fwd_cnt, start);
        stream.take_replies_up_to(usize::MAX, usize::MAX);
        stream.consume_upstream(1);
        assert_eq!(stream.replies[0].header.fwd_cnt, u32::MAX);
        assert!(stream.connection.unwrap().is_receive_credit_requested);
        stream.take_replies_up_to(usize::MAX, usize::MAX);
        stream.consume_upstream(2);
        assert_eq!(stream.replies[0].header.fwd_cnt, 1);
        assert!(!stream.connection.unwrap().is_receive_credit_requested);
        stream.take_replies_up_to(usize::MAX, usize::MAX);
        stream.rx(
            &VsockHeader {
                op: OP_RW,
                len: 1,
                ..opening
            },
            b"d",
        );
        stream.consume_upstream(1);
        assert_eq!(stream.replies, VecDeque::new());
        stream.rx(
            &VsockHeader {
                op: OP_CREDIT_REQUEST,
                ..opening
            },
            &[],
        );
        assert_eq!(stream.replies[0].header.fwd_cnt, 2);
        assert!(!stream.connection.unwrap().is_receive_credit_requested);
    }

    #[test]
    fn requested_credit_flush_failure_retires_demand_before_port_reuse() {
        for consume_after_request in [false, true] {
            let (mut stream, opening) = credit_test_stream(UDP_PORT);
            stream.rx(
                &VsockHeader {
                    op: OP_RW,
                    len: 3,
                    ..opening
                },
                b"abc",
            );
            let request = VsockHeader {
                op: OP_CREDIT_REQUEST,
                ..opening
            };
            if consume_after_request {
                stream.rx(&request, &[]);
                stream.take_replies_up_to(usize::MAX, usize::MAX);
            }
            for _ in 0..MAX_QUEUED_REPLIES {
                assert!(stream.rst(opening.src_port, opening.dst_port));
            }
            if consume_after_request {
                stream.consume_upstream(1);
            } else {
                stream.rx(&request, &[]);
            }
            assert!(stream.connection.is_none());
            assert_eq!(stream.upstream, VecDeque::new());
            assert_eq!(stream.replies.len(), MAX_QUEUED_REPLIES);
            stream.take_replies_up_to(usize::MAX, usize::MAX);
            stream.rx(&opening, &[]);
            assert!(!stream.connection.unwrap().is_receive_credit_requested);
        }
    }

    /// A discarded data header cannot count as standalone credit already queued.
    /// The next half-window update restores unidirectional progress without a request.
    #[test]
    fn discarded_piggyback_keeps_unidirectional_receive_credit_progress() {
        let (mut stream, opening) = credit_test_stream(UDP_PORT);
        stream.rx(
            &VsockHeader {
                op: OP_RW,
                len: 8,
                ..opening
            },
            b"abcdefgh",
        );
        stream.consume_upstream(3);
        stream.deliver(b"reply".to_vec()).unwrap();
        assert_eq!(stream.replies[0].header.fwd_cnt, 3);
        stream.rx(
            &VsockHeader {
                op: OP_SHUTDOWN,
                flags: 1,
                ..opening
            },
            &[],
        );
        assert_eq!(stream.replies, VecDeque::new());
        stream.consume_upstream(1);
        assert_eq!(stream.replies[0].header.op, OP_CREDIT_UPDATE);
        assert_eq!(stream.replies[0].header.fwd_cnt, 4);
        stream.take_replies_up_to(usize::MAX, usize::MAX);
        stream.rx(
            &VsockHeader {
                op: OP_RW,
                len: 4,
                ..opening
            },
            b"more",
        );
        assert_eq!(stream.upstream.len(), 8);
        stream.consume_upstream(8);
        assert_eq!(stream.replies[0].header.fwd_cnt, 12);
        assert!(stream.connection.is_some());
    }

    #[test]
    fn batched_receive_credit_wrap_preserves_fifo_order() {
        let (mut stream, opening) = credit_test_stream(TCP_PORT);
        stream.rx(
            &VsockHeader {
                op: OP_RW,
                len: 8,
                ..opening
            },
            b"abcdefgh",
        );
        let start = u32::MAX - 1;
        let connection = stream.connection.as_mut().unwrap();
        connection.rx_received = start.wrapping_add(8);
        connection.rx_fwd_cnt = start;
        connection.rx_credit_update_fwd_cnt = start;
        stream.consume_upstream(4);
        stream.deliver(b"reply".to_vec()).unwrap();
        stream.consume_upstream(4);
        let replies = stream.take_replies_up_to(usize::MAX, usize::MAX);
        assert_eq!(
            replies
                .iter()
                .map(|reply| reply.header.op)
                .collect::<Vec<_>>(),
            [OP_CREDIT_UPDATE, OP_RW, OP_CREDIT_UPDATE]
        );
        assert_eq!(
            replies
                .iter()
                .map(|reply| reply.header.fwd_cnt)
                .collect::<Vec<_>>(),
            [2, 2, 6]
        );
        assert_eq!(stream.connection.unwrap().rx_credit_update_fwd_cnt, 6);
    }

    #[test]
    fn smaller_peer_window_and_dynamic_shrink_flush_deferred_receive_credit() {
        let (mut stream, opening) = credit_test_stream(UDP_PORT);
        stream.rx(
            &VsockHeader {
                op: OP_RW,
                len: 3,
                ..opening
            },
            b"abc",
        );
        stream.consume_upstream(3);
        assert_eq!(stream.upstream, VecDeque::new());
        assert_eq!(stream.replies, VecDeque::new());
        stream.rx(
            &VsockHeader {
                op: OP_CREDIT_UPDATE,
                buf_alloc: 2,
                ..opening
            },
            &[],
        );
        assert_eq!(stream.replies.len(), 1);
        assert_eq!(stream.replies[0].header.fwd_cnt, 3);
        assert_eq!(stream.connection.unwrap().rx_credit_update_fwd_cnt, 3);
        stream.take_replies_up_to(usize::MAX, usize::MAX);
        stream.rx(
            &VsockHeader {
                op: OP_RW,
                len: 2,
                buf_alloc: 2,
                ..opening
            },
            b"de",
        );
        stream.consume_upstream(1);
        assert_eq!(stream.replies[0].header.fwd_cnt, 4);
        assert_eq!(stream.connection.unwrap().peer_buf_alloc, 2);
        assert_eq!(stream.upstream.len(), 1);
    }

    #[test]
    fn failed_window_shrink_credit_flush_retires_the_connection() {
        let (mut stream, opening) = credit_test_stream(TCP_PORT);
        stream.rx(
            &VsockHeader {
                op: OP_RW,
                len: 3,
                ..opening
            },
            b"abc",
        );
        stream.consume_upstream(3);
        for _ in 0..MAX_QUEUED_REPLIES {
            assert!(stream.rst(opening.src_port, opening.dst_port));
        }
        stream.rx(
            &VsockHeader {
                op: OP_CREDIT_UPDATE,
                buf_alloc: 2,
                ..opening
            },
            &[],
        );
        assert!(stream.connection.is_none());
        assert_eq!(stream.upstream, VecDeque::new());
        assert_eq!(stream.replies.len(), MAX_QUEUED_REPLIES);
    }

    #[test]
    fn failed_credit_queue_and_empty_delivery_do_not_advance_advertised_credit() {
        let (mut stream, opening) = credit_test_stream(TCP_PORT);
        stream.rx(
            &VsockHeader {
                op: OP_RW,
                len: 8,
                ..opening
            },
            b"abcdefgh",
        );
        stream.consume_upstream(3);
        stream.deliver(b"".to_vec()).unwrap();
        assert_eq!(stream.replies, VecDeque::new());
        for _ in 0..MAX_QUEUED_REPLIES {
            assert!(stream.rst(opening.src_port, opening.dst_port));
        }
        let snapshot = stream.connection.unwrap();
        assert!(!stream.respond(&snapshot, OP_CREDIT_UPDATE, 0));
        assert_eq!(stream.connection.unwrap().rx_credit_update_fwd_cnt, 0);
        stream.consume_upstream(1);
        assert!(stream.connection.is_none());
        assert_eq!(stream.upstream, VecDeque::new());
        assert_eq!(stream.replies.len(), MAX_QUEUED_REPLIES);
    }

    /// Direct payload spends the same receive window as buffered payload, and a window violation
    /// or a wrong length retires the connection either way.
    #[test]
    fn direct_payload_spends_receive_credit_without_being_buffered() {
        let mut switch = VsockSwitch::new();
        let request = VsockHeader {
            src_cid: GUEST_CID.into(),
            dst_cid: HOST_CID.into(),
            src_port: 12345,
            dst_port: TCP_PORT,
            type_: TYPE_STREAM,
            op: OP_REQUEST,
            buf_alloc: FLOW_UPSTREAM_BYTES,
            ..StreamConnection::host_header(TCP_PORT, 12345)
        };
        let window = VsockHeader {
            op: OP_RW,
            len: FLOW_UPSTREAM_BYTES,
            ..request
        };
        let mut last_connection = None;
        for (excess, declared_len) in [(Some(1), 1), (None, u64::from(FLOW_UPSTREAM_BYTES) - 1)] {
            switch.rx(&request, &[]);
            let connection = switch.connection_for(12345, TCP_PORT).unwrap();
            assert_ne!(last_connection.replace(connection), Some(connection));
            switch.take_replies();
            if let Some(len) = excess {
                switch.rx_direct(&window, window.len.into());
                assert!(switch.is_current(connection));
                assert_eq!(switch.peek_upstream(connection, 1), []);
                switch.consume_upstream(connection, usize::MAX).unwrap();
                assert_eq!(switch.take_replies()[0].header.fwd_cnt, window.len);
                switch.rx_direct(&window, window.len.into());
                switch.rx_direct(&VsockHeader { len, ..window }, declared_len);
            } else {
                switch.rx_direct(&window, declared_len);
            }
            assert!(!switch.is_current(connection));
            switch.take_replies();
            assert!(switch.retire_connection(connection));
        }
    }

    /// A direct packet spends send credit like a queued one and is refused without it.
    #[test]
    fn direct_data_packets_spend_send_credit() {
        let (mut stream, _) = credit_test_stream(TCP_PORT);
        let header = stream.claim_data_packet(16).unwrap();
        assert_eq!((header.op, header.len), (OP_RW, 16));
        assert_eq!(stream.available_send_credit(), 0);
        assert_eq!(stream.replies, VecDeque::new());
        assert_eq!(stream.claim_data_packet(1), Err(VsockError::Backpressure));
        assert_eq!(stream.replies[0].header.op, OP_CREDIT_REQUEST);
    }

    #[test]
    fn upstream_byte_fifo_preserves_fragment_order_and_overflow_isolation() {
        let mut switch = VsockSwitch::new();
        let request = VsockHeader {
            src_cid: GUEST_CID.into(),
            dst_cid: HOST_CID.into(),
            src_port: 12345,
            dst_port: TCP_PORT,
            len: 0,
            type_: TYPE_STREAM,
            op: OP_REQUEST,
            flags: 0,
            buf_alloc: FLOW_UPSTREAM_BYTES,
            fwd_cnt: 0,
        };
        let other = VsockHeader {
            src_port: 12346,
            ..request
        };
        switch.rx(&request, &[]);
        switch.rx(&other, &[]);
        let connection = switch
            .connection_for(request.src_port, request.dst_port)
            .unwrap();
        let unaffected = switch
            .connection_for(other.src_port, other.dst_port)
            .unwrap();
        let index = switch.connection_index(connection).unwrap();
        let capacity = FLOW_UPSTREAM_BYTES as usize;
        switch.take_replies();
        switch.consume_upstream(connection, 0).unwrap();
        switch.consume_upstream(connection, usize::MAX).unwrap();
        assert_eq!(switch.take_replies(), []);
        switch.rx(
            &VsockHeader {
                op: OP_RW,
                len: 5,
                ..other
            },
            b"other",
        );
        let data = VsockHeader {
            op: OP_RW,
            len: FLOW_UPSTREAM_BYTES - 129,
            ..request
        };
        switch.rx(&data, &vec![b'a'; capacity - 129]);
        let tiny = VsockHeader { len: 1, ..data };
        for byte in 0_u8..=128 {
            switch.rx(&tiny, &[byte]);
        }
        assert_eq!(switch.endpoints[index].stream.upstream.len(), capacity);
        let consumed = capacity - 64;
        switch.consume_upstream(connection, consumed).unwrap();
        assert_eq!(
            switch.take_replies()[0].header.fwd_cnt,
            FLOW_UPSTREAM_BYTES - 64
        );
        switch.rx(
            &VsockHeader {
                len: FLOW_UPSTREAM_BYTES - 64,
                ..data
            },
            &vec![b'z'; consumed],
        );
        assert_eq!(
            switch.peek_upstream(connection, usize::MAX),
            (65_u8..=128)
                .chain(std::iter::repeat_n(b'z', consumed))
                .collect::<Vec<_>>()
        );
        switch.rx(&tiny, b"x");
        assert!(
            switch
                .connection_for(request.src_port, request.dst_port)
                .is_none()
        );
        assert_eq!(
            switch.consume_upstream(connection, 1),
            Err(VsockError::UnknownConnection)
        );
        assert_eq!(switch.endpoints[index].stream.upstream, VecDeque::new());
        assert_eq!(
            switch.connection_for(other.src_port, other.dst_port),
            Some(unaffected)
        );
        assert_eq!(switch.peek_upstream(unaffected, usize::MAX), b"other");
    }
}
