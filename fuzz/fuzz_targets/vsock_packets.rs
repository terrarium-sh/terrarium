#![no_main]

use libfuzzer_sys::fuzz_target;
use terra_protocol::vsock::{
    AGENT_PORT, AGENT_UPSTREAM_BYTES, CONTROL_PORT, GUEST_CID, HOST_CID, MAX_NETWORK_SOCKETS,
    MAX_QUEUED_REPLY_BYTES, PUBLICATION_HOST_PORTS, PUBLICATION_PORT, TCP_PORT, UDP_PORT,
};
use terra_vsock_device::{
    MAX_QUEUED_REPLIES, MAX_REJECTED_RESETS, VSOCK_HEADER_BYTES, VsockHeader, VsockSwitch,
};

/// Guest request for one endpoint class: agent, control, TCP, or UDP.
fn request(class: u8) -> VsockHeader {
    let (src_port, dst_port) = match class % 4 {
        0 => (AGENT_PORT, AGENT_PORT),
        1 => (CONTROL_PORT, CONTROL_PORT),
        2 => (7000, TCP_PORT),
        _ => (7000, UDP_PORT),
    };
    VsockHeader {
        src_cid: GUEST_CID.into(),
        dst_cid: HOST_CID.into(),
        src_port,
        dst_port,
        len: 0,
        type_: 1,
        op: 1,
        flags: 0,
        buf_alloc: AGENT_UPSTREAM_BYTES,
        fwd_cnt: 0,
    }
}

fuzz_target!(|bytes: &[u8]| {
    let selector = bytes.first().copied().unwrap_or(0);
    terra_vsock_frontend_component::fuzz_tx_descriptors(bytes, 0, 16);
    terra_vsock_frontend_component::fuzz_tx_descriptors(bytes, u16::from(selector), 256);
    if let Some((header, _)) = VsockHeader::parse(bytes) {
        assert_eq!(header.encode().as_slice(), &bytes[..VSOCK_HEADER_BYTES]);
    }
    let mut switch = VsockSwitch::with_network(bytes.last().is_none_or(|byte| byte & 1 == 0));
    for class in 0..4 {
        switch.rx(&request(class), &[]);
    }
    let _ = switch.connect_publication(PUBLICATION_HOST_PORTS.start);
    for chunk in bytes.chunks(128) {
        let selector = chunk.first().copied().unwrap_or(0);
        if let Some((header, payload)) = VsockHeader::parse(chunk) {
            if chunk.last().is_some_and(|last| last & 1 == 0) {
                switch.rx(&header, payload);
            } else {
                switch.rx_direct(&header, payload.len() as u64);
            }
        }
        let mut opening = request(selector);
        if selector % 4 >= 2 {
            opening.src_port +=
                u32::from(selector) + (u32::from(chunk.get(1).copied().unwrap_or(0)) << 8);
        }
        let connections = switch.connections();
        let target = usize::from(chunk.last().copied().unwrap_or(0)) % connections.len().max(1);
        if let Some(&connection) = connections.get(target) {
            let packet = VsockHeader {
                src_port: connection.guest_port,
                dst_port: connection.host_port,
                ..opening
            };
            assert!(switch.available_send_credit(connection) <= switch.output_budget(connection));
            match (selector >> 1) % 10 {
                0 => {
                    let _ = switch.deliver(connection, chunk.to_vec());
                }
                1 => {
                    let _ = switch.consume_upstream(connection, usize::from(selector));
                }
                2 => {
                    let _ = switch.request_credit(connection);
                }
                3 => {
                    let _ = switch.shutdown(connection);
                }
                4 => {
                    let _ = switch.reset_connection(connection);
                    assert!(switch.deliver(connection, chunk.to_vec()).is_err());
                }
                5 => {
                    let mut header = packet;
                    header.op = 6;
                    header.buf_alloc = chunk
                        .get(1..5)
                        .and_then(|value| value.try_into().ok())
                        .map_or(0, u32::from_le_bytes);
                    header.fwd_cnt = chunk
                        .get(5..9)
                        .and_then(|value| value.try_into().ok())
                        .map_or(0, u32::from_le_bytes);
                    switch.rx(&header, &[]);
                }
                6 => {
                    let mut header = packet;
                    header.op = 5;
                    header.len = u32::try_from(chunk.len()).unwrap_or(u32::MAX);
                    switch.rx(&header, chunk);
                }
                7 => {
                    let mut header = packet;
                    header.op = 5;
                    header.len = u32::from(selector);
                    switch.rx_direct(&header, chunk.len() as u64);
                }
                8 => {
                    let capacity = switch.send_capacity(connection);
                    let len = chunk.len() * usize::from(selector);
                    if switch.claim_data_packet(connection, len as u64).is_ok() {
                        assert!(len <= capacity);
                    }
                }
                _ => switch.reset_connections(),
            }
        }
        let host_port =
            PUBLICATION_HOST_PORTS.start + u32::from(chunk.get(2).copied().unwrap_or(0));
        if switch.connect_publication(host_port).is_ok() && selector & 1 == 0 {
            let accepted = VsockHeader {
                src_port: PUBLICATION_PORT,
                dst_port: host_port,
                op: 2,
                ..request(0)
            };
            switch.rx(&accepted, &[]);
            assert!(switch.connection_for(PUBLICATION_PORT, host_port).is_some());
        }
        switch.assert_bounds();
        assert!(
            switch.pending_reply_count()
                <= (2 + MAX_NETWORK_SOCKETS) * MAX_QUEUED_REPLIES + MAX_REJECTED_RESETS
        );
        let replies = switch.take_replies_up_to(3, usize::from(selector));
        assert!(
            replies
                .iter()
                .map(|reply| reply.payload.len())
                .sum::<usize>()
                <= usize::from(selector)
        );
        for connection in switch.retirements().collect::<Vec<_>>() {
            let _ = switch.retire_connection(connection);
        }
        switch.rx(&opening, &[]);
        switch.assert_bounds();
    }
    let replies = switch.take_replies();
    assert!(
        replies
            .iter()
            .map(|reply| reply.payload.len())
            .sum::<usize>()
            <= MAX_QUEUED_REPLY_BYTES
    );
});
