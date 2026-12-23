//! Peer address validation and policy authorization.

use crate::Error;
use crate::config::GATEWAY_ADDRESSES;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

const LOOPBACK_ADDRESSES: [IpAddr; 2] = [
    IpAddr::V4(Ipv4Addr::LOCALHOST),
    IpAddr::V6(Ipv6Addr::LOCALHOST),
];

/// The host peer a guest names: it reaches host loopback under [`GATEWAY_ADDRESSES`].
pub(super) fn to_host_peer(guest_peer: SocketAddr) -> SocketAddr {
    translate(guest_peer, GATEWAY_ADDRESSES, LOOPBACK_ADDRESSES)
}

pub(super) fn to_guest_peer(host_peer: SocketAddr) -> SocketAddr {
    translate(host_peer, LOOPBACK_ADDRESSES, GATEWAY_ADDRESSES)
}

fn translate(peer: SocketAddr, from: [IpAddr; 2], to: [IpAddr; 2]) -> SocketAddr {
    let translated = from.iter().zip(to).find(|(from, _)| **from == peer.ip());
    translated.map_or(peer, |(_, to)| SocketAddr::new(to, peer.port()))
}

/// Mapped `::ffff:a.b.c.d`, compatible `::a.b.c.d` and translated `::ffff:0:a.b.c.d` forms: a host
/// that routes one to its IPv4 address would bypass the policy's checks of that address.
fn embeds_ipv4(address: Ipv6Addr) -> bool {
    let prefix = &address.segments()[..6];
    address.to_ipv4_mapped().is_some()
        || prefix == [0, 0, 0, 0, 0xffff, 0]
        || (prefix == [0; 6] && !address.is_unspecified() && !address.is_loopback())
}

pub(super) fn validate_peer(address: SocketAddr) -> Result<(), Error> {
    if address.port() == 0
        || address.ip().is_unspecified()
        || matches!(address.ip(), IpAddr::V6(ip) if embeds_ipv4(ip))
        || matches!(address, SocketAddr::V6(address) if address.scope_id() != 0 || address.flowinfo() != 0)
    {
        return Err(Error::InvalidArgument);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nothing before the broker refuses these forms. Accepting them would let a VM process reach
    /// `[::<host IP>]` past the host-address check, which matches exact addresses.
    #[test]
    fn peers_embedding_ipv4_are_refused() {
        for peer in [
            "[::ffff:192.0.2.1]:22",
            "[::192.0.2.1]:22",
            "[::ffff:0:192.0.2.1]:22",
        ] {
            assert_eq!(
                validate_peer(peer.parse().unwrap()),
                Err(Error::InvalidArgument),
                "{peer}"
            );
        }
        for peer in ["[::1]:22", "[2001:db8::1]:22", "[64:ff9b::192.0.2.1]:22"] {
            assert_eq!(validate_peer(peer.parse().unwrap()), Ok(()), "{peer}");
        }
    }
}
