use crate::network::{self, Task};
use crate::{relay, switch, terra};
use terra::vsock_frontend::agent;
use terra_vsock_device::{ConnectionId, Role};

/// Relays the agent's one connection; `flow` holds the task of the connection last attached.
pub(crate) fn service(flow: &mut Option<(ConnectionId, Task)>) -> bool {
    let current = switch().connection(Role::Agent);
    if let Some((previous, _)) = flow {
        let previous = *previous;
        if current == Some(previous) {
            // The relay's endpoint lives as long as its task still moves payload.
            if relay::endpoint(previous).is_some() || network::has_unsent_reply(previous) {
                return false;
            }
            *flow = None;
            network::reset_flow(previous);
            return true;
        }
        *flow = None;
    }
    let Some(connection) = current else {
        return false;
    };
    // Attaching before the guest sees its connection accepted leaves no payload behind.
    let attached = agent::connect(connection.number)
        .and_then(|stream| relay::Attached::new(connection, stream));
    let Ok(attached) = attached else {
        network::reset_flow(connection);
        return true;
    };
    *flow = Some((connection, network::spawn_task(attached.relay())));
    true
}
