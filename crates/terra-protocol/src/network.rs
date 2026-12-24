//! Bounded messages for the network broker, one yamux stream per operation.

use crate::application::TcpOpenOptions;
use crate::socket::Error;
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};

/// The most bytes that one broker message or socket read carries: a vsock packet's largest payload.
pub const MAX_NETWORK_CHUNK_BYTES: usize = crate::vsock::MAX_PACKET_DATA_BYTES as usize;
pub const MAX_NETWORK_NAME_BYTES: usize = 256;
pub const MAX_NETWORK_ADDRESSES: usize = 32;
/// A chunk and whatever announces it: an event, a length or a datagram header.
pub const MAX_NETWORK_FRAME_BYTES: usize = MAX_NETWORK_CHUNK_BYTES + 128;
pub const MAX_UDP_PUBLICATION_PEERS: usize = 16;
pub const UDP_PEER_TTL_SECS: u64 = 60;

pub type ListenerGrant = u32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResourceKind {
    Tcp,
    Udp,
}

/// First client frame on every stream. Once a UDP open is answered, the stream carries the guest's
/// [`application`](crate::application) frames both ways.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Open {
    Tcp {
        peer: SocketAddr,
        options: TcpOpenOptions,
    },
    Accept(ListenerGrant),
    Udp,
    PublishedUdp(ListenerGrant),
    Resolve(
        #[serde(deserialize_with = "crate::bounded::string::<_, MAX_NETWORK_NAME_BYTES>")] String,
    ),
}

impl crate::Message for Open {
    /// The variant tag, the name's length and the longest name.
    const MAX_PAYLOAD_BYTES: usize = 1 + 2 + MAX_NETWORK_NAME_BYTES;
}

/// Broker reply to [`Open::Resolve`], sent as `Result<Resolved, Error>`; every other [`Open`] is
/// answered `Result<(), Error>`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolved(
    #[serde(deserialize_with = "crate::bounded::vec::<_, _, MAX_NETWORK_ADDRESSES>")]
    pub  Vec<IpAddr>,
);

impl crate::Message for Result<Resolved, Error> {
    /// The variant tag, the address count and that many tagged IPv6 addresses.
    const MAX_PAYLOAD_BYTES: usize = 1 + 1 + MAX_NETWORK_ADDRESSES * (1 + 16);
}

impl crate::Message for Result<(), Error> {
    const MAX_PAYLOAD_BYTES: usize = 2;
}

/// Broker frames on a TCP stream, which the broker drops when the socket fails; the client sends
/// chunks of a little-endian `u32` length and that many bytes. A length of 0 ends the upload
/// instead of a FIN, after which yamux could not reset the stream and the broker would keep the
/// socket of a client that is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TcpEvent {
    /// This many raw bytes follow the frame: at least one, at most [`MAX_NETWORK_CHUNK_BYTES`].
    Data(usize),
    Eof,
    /// The write side was shut down after the client's last chunk.
    WriteShutdown,
}

impl crate::Message for TcpEvent {
    /// The variant tag and the longest `usize`.
    const MAX_PAYLOAD_BYTES: usize = 1 + 10;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Message, decode_frame, encode_frame, read_frame};

    fn roundtrips<T: Message + PartialEq>(message: &T) -> bool {
        encode_frame(message)
            .and_then(|frame| read_frame::<T>(&mut frame.as_slice()))
            .is_ok_and(|decoded| decoded.as_ref() == Some(message))
    }

    #[test]
    fn tcp_open_options_round_trip_and_reject_out_of_range_keepalive() {
        use crate::application::{MAX_KEEPALIVE_PROBES, MAX_KEEPALIVE_SECS, TcpKeepalive};
        let peer: SocketAddr = "203.0.113.1:443".parse().unwrap();
        let open = |options| Open::Tcp { peer, options };
        assert!(roundtrips(&open(TcpOpenOptions::default())));
        assert!(roundtrips(&open(TcpOpenOptions {
            inline_urgent: true,
            keepalive: TcpKeepalive::new(MAX_KEEPALIVE_SECS, 1, MAX_KEEPALIVE_PROBES),
        })));
        for (idle_secs, interval_secs, probe_count) in [
            (0, 1, 1),
            (1, 0, 1),
            (1, 1, 0),
            (MAX_KEEPALIVE_SECS + 1, 1, 1),
            (1, MAX_KEEPALIVE_SECS + 1, 1),
            (1, 1, MAX_KEEPALIVE_PROBES + 1),
        ] {
            let payload = postcard::to_allocvec(&RawKeepaliveForTest {
                idle_secs,
                interval_secs,
                probe_count,
            })
            .unwrap();
            assert!(postcard::from_bytes::<TcpKeepalive>(&payload).is_err());
        }
    }

    #[test]
    fn network_frames_bound_collections() {
        for open in [
            Open::PublishedUdp(1),
            Open::Resolve("a".repeat(MAX_NETWORK_NAME_BYTES)),
        ] {
            assert!(roundtrips(&open));
        }
        assert!(!roundtrips(&Open::Resolve(
            "a".repeat(MAX_NETWORK_NAME_BYTES + 1)
        )));
        let resolved =
            |address: &str, count| Ok::<_, Error>(Resolved(vec![address.parse().unwrap(); count]));
        assert!(roundtrips(&resolved("2001:db8::1", MAX_NETWORK_ADDRESSES)));
        assert!(!roundtrips(&resolved("1.1.1.1", MAX_NETWORK_ADDRESSES + 1)));
        assert!(roundtrips(&Ok::<(), Error>(())));
        assert!(roundtrips(&Err::<(), _>(Error::Protocol)));
    }

    #[derive(Serialize)]
    struct RawKeepaliveForTest {
        idle_secs: u16,
        interval_secs: u16,
        probe_count: u16,
    }

    #[test]
    fn a_tcp_event_decodes_only_once_its_whole_frame_arrived() {
        for event in [
            TcpEvent::Data(1),
            TcpEvent::Data(usize::MAX),
            TcpEvent::Eof,
            TcpEvent::WriteShutdown,
        ] {
            let mut frame = encode_frame(&event).unwrap();
            for end in 0..frame.len() {
                assert_eq!(decode_frame::<TcpEvent>(&frame[..end]).unwrap(), None);
            }
            frame.push(7);
            assert_eq!(decode_frame(&frame).unwrap(), Some(event));
        }
        assert!(decode_frame::<TcpEvent>(&u32::MAX.to_le_bytes()).is_err());
    }
}
