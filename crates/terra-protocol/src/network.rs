//! Bounded messages for the network broker, one yamux stream per operation.

use crate::application::TcpOpenOptions;
use crate::socket::Error;
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};

/// One switch delivery's largest payload, so a TCP chunk fits one delivery.
pub const MAX_NETWORK_CHUNK_BYTES: usize = crate::vsock::MAX_PACKET_DATA_BYTES as usize;
pub const MAX_NETWORK_NAME_BYTES: usize = 256;
pub const MAX_NETWORK_ADDRESSES: usize = 32;
pub const MAX_NETWORK_PAYLOAD_BYTES: usize = MAX_NETWORK_CHUNK_BYTES + 128;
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
    const MAX_PAYLOAD_BYTES: usize = MAX_NETWORK_PAYLOAD_BYTES;
}

/// Broker reply to [`Open::Resolve`], sent as `Result<Resolved, Error>`; every other [`Open`] is
/// answered `Result<(), Error>`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolved(
    #[serde(deserialize_with = "crate::bounded::vec::<_, _, MAX_NETWORK_ADDRESSES>")]
    pub  Vec<IpAddr>,
);

impl crate::Message for Result<Resolved, Error> {
    const MAX_PAYLOAD_BYTES: usize = MAX_NETWORK_PAYLOAD_BYTES;
}

impl crate::Message for Result<(), Error> {
    const MAX_PAYLOAD_BYTES: usize = 2;
}

/// Broker frames on a TCP stream; the client's upload is raw bytes ending in FIN.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TcpEvent {
    Data(
        #[serde(
            serialize_with = "serde_bytes::serialize",
            deserialize_with = "crate::bounded::bytes::<_, MAX_NETWORK_CHUNK_BYTES>"
        )]
        Vec<u8>,
    ),
    Eof,
    /// Result of shutting down the write side after the client's FIN.
    WriteShutdown(Result<(), Error>),
    Failed(Error),
}

impl crate::Message for TcpEvent {
    const MAX_PAYLOAD_BYTES: usize = MAX_NETWORK_PAYLOAD_BYTES;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frames::frame_bytes;
    use crate::{Message, encode_frame, read_frame};

    fn roundtrips<T: Message + PartialEq>(message: &T) -> bool {
        read_frame::<T>(&mut encode_frame(message).unwrap().as_slice())
            .ok()
            .flatten()
            .is_some_and(|decoded| decoded == *message)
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
        assert!(roundtrips(&TcpEvent::Data(vec![
            0;
            MAX_NETWORK_CHUNK_BYTES
        ])));
        assert!(!roundtrips(&TcpEvent::Data(vec![
            0;
            MAX_NETWORK_CHUNK_BYTES
                + 1
        ])));
        assert!(roundtrips(&Ok::<_, Error>(Resolved(vec![
            "1.1.1.1".parse().unwrap();
            MAX_NETWORK_ADDRESSES
        ]))));
        assert!(!roundtrips(&Ok::<_, Error>(Resolved(vec![
            "1.1.1.1"
                .parse()
                .unwrap();
            MAX_NETWORK_ADDRESSES
                + 1
        ]))));
        assert!(roundtrips(&Ok::<(), Error>(())));
        assert!(roundtrips(&Err::<(), _>(Error::Protocol)));
        let mut malicious = encode_frame(&TcpEvent::Data(vec![])).unwrap();
        malicious.pop();
        malicious.extend_from_slice(&[0xff, 0xff, 0xff, 0xff, 0x0f]);
        let length = u32::try_from(malicious.len() - 4).unwrap();
        malicious[..4].copy_from_slice(&length.to_le_bytes());
        assert!(read_frame::<TcpEvent>(&mut malicious.as_slice()).is_err());
    }

    #[derive(Serialize)]
    struct RawKeepaliveForTest {
        idle_secs: u16,
        interval_secs: u16,
        probe_count: u16,
    }

    #[test]
    fn read_events_fit_one_frame() {
        let event = TcpEvent::Data(vec![0x42; MAX_NETWORK_CHUNK_BYTES]);
        assert!(encode_frame(&event).unwrap().len() <= MAX_NETWORK_PAYLOAD_BYTES);
        assert!(roundtrips(&event));
    }

    #[test]
    fn bulk_byte_fields_preserve_the_network_wire_format() {
        for length in [0, 1, 127, 128, 4096] {
            let bytes: Vec<u8> = (0..=255).cycle().take(length).collect();
            let event = TcpEvent::Data(bytes.clone());
            assert_eq!(encode_frame(&event).unwrap(), frame_bytes(&(0_u32, &bytes)));
            assert!(roundtrips(&event));
        }
        assert_eq!(
            encode_frame(&TcpEvent::WriteShutdown(Ok(()))).unwrap(),
            frame_bytes(&(2_u32, 0_u32))
        );
    }
}
