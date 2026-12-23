//! One guest UDP socket per vsock stream. The broker reads and writes its datagram frames.

use super::{broker_error, finish_flow, open_socket, relay_flow};
use crate::terra::network::broker;
use terra_vsock_device::ConnectionId;

pub(super) async fn serve(connection: ConnectionId) {
    let opening = async { broker::open_udp().await.map_err(broker_error) };
    if let Some(socket) = open_socket(connection, opening).await {
        relay_flow(connection, socket).await;
    }
    finish_flow(connection);
}
