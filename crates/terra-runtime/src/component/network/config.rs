//! Trusted publication grants.

use terra_protocol::network::ResourceKind;

use super::bindings::{PublishedPort, Transport};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortMapping {
    pub host: u16,
    pub guest: u16,
    pub transport: ResourceKind,
}

impl PortMapping {
    #[must_use]
    pub const fn new(host: u16, guest: u16) -> Self {
        Self {
            host,
            guest,
            transport: ResourceKind::Tcp,
        }
    }
}

impl From<PortMapping> for PublishedPort {
    fn from(mapping: PortMapping) -> Self {
        Self {
            host_port: mapping.host,
            guest_port: mapping.guest,
            transport: match mapping.transport {
                ResourceKind::Tcp => Transport::Tcp,
                ResourceKind::Udp => Transport::Udp,
            },
        }
    }
}
