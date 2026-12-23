use crate::{network, relay, switch, terra};
use terra::vsock_frontend::agent;
use terra_protocol::socket::Error as SocketError;
use terra_vsock_device::Role;

pub(crate) fn service(relay: &mut Option<network::Flow>) -> bool {
    let current = switch().connection(Role::Agent);
    if let Some(previous) = relay {
        if Some(previous.connection) != current {
            drop(previous.task.take());
        }
        if !network::is_flow_drained(previous) {
            return false;
        }
        let is_current = switch().is_current(previous.connection);
        let connection = previous.connection;
        *relay = None;
        if is_current {
            network::reset_flow(connection);
            return true;
        }
    }
    let Some(connection) = current else {
        return false;
    };
    // Attaching before the guest sees its connection accepted leaves no payload behind.
    let attached = agent::connect(connection.number)
        .map_err(|()| SocketError::Cancelled)
        .and_then(|stream| relay::Attached::new(connection, stream));
    let Ok(attached) = attached else {
        network::reset_flow(connection);
        return true;
    };
    *relay = Some(network::spawn_flow(connection, attached.relay()));
    true
}
