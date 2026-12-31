//! End-to-end tests: a real client and broker over a Unix socket pair, with real local sockets.

use super::dns::resolve_addresses;
use super::peer::to_guest_peer;
use super::tcp::DROPPED_STREAM_STALL_LIMIT;
use super::udp::{UDP_PEER_TTL, UdpPeers, UdpResource, receive_datagrams, send_run};
use super::*;
use crate::config::{GATEWAY_ADDRESSES, PublishedListener};
use crate::{Client, TcpFlow};
use futures_util::FutureExt;
use socket2::SockRef;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::time::Duration;
use terra_policy::config::{Network, StaticDnsRecord};
use terra_protocol::application::{
    GuestFrame, HostFrame, MAX_DATAGRAM_SEGMENTS, MAX_FRAME_BYTES, MAX_NETWORK_DATAGRAM_BYTES,
    StreamDecoder, TcpKeepalive, TcpOpenOptions, UDP_FRAME_OVERHEAD_BYTES, UdpRun,
};
use terra_protocol::network::TcpEvent;
use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::net::UdpSocket;

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), future)
        .await
        .expect("test stalled")
}

fn config() -> Config {
    Config {
        policy: Network {
            allow: vec!["HOST_LOOPBACK".into(), "localhost".into()],
            hosts: vec![StaticDnsRecord {
                name: "static.test".into(),
                addr: "1.1.1.1".into(),
            }],
            ..Network::default()
        },
        listeners: vec![],
    }
}

fn start(config: &Config) -> (Client, tokio::task::JoinHandle<io::Result<()>>) {
    start_broker(Broker::bind(config).unwrap())
}

fn start_broker(broker: Broker) -> (Client, tokio::task::JoinHandle<io::Result<()>>) {
    #[cfg(unix)]
    let (worker, endpoint) = {
        let (worker, endpoint) = std::os::unix::net::UnixStream::pair().unwrap();
        worker.set_nonblocking(true).unwrap();
        endpoint.set_nonblocking(true).unwrap();
        (
            tokio::net::UnixStream::from_std(worker).unwrap(),
            tokio::net::UnixStream::from_std(endpoint).unwrap(),
        )
    };
    #[cfg(not(unix))]
    let (worker, endpoint) = tokio::io::duplex(1 << 20);
    (Client::new(worker), tokio::spawn(broker.serve(endpoint)))
}

fn start_with_one_resource() -> (Client, tokio::task::JoinHandle<io::Result<()>>) {
    let mut broker = Broker::bind(&config()).unwrap();
    broker.max_resources = 1;
    start_broker(broker)
}

/// Starts a broker that publishes the returned address as TCP grant 1.
async fn start_publishing_tcp() -> (Client, tokio::task::JoinHandle<io::Result<()>>, SocketAddr) {
    let reserved = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = reserved.local_addr().unwrap();
    drop(reserved);
    let mut setup = config();
    setup.listeners = vec![PublishedListener {
        grant: 1,
        address,
        transport: ResourceKind::Tcp,
    }];
    let (client, session) = start(&setup);
    (client, session, address)
}

async fn finish_session(client: Client, broker: tokio::task::JoinHandle<io::Result<()>>) {
    drop(client);
    broker.await.unwrap().unwrap();
}

/// A channel whose peer closed it with data still unread, which resets the next read.
struct ResetChannel;

impl tokio::io::AsyncRead for ResetChannel {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        _: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::task::Poll::Ready(Err(io::ErrorKind::ConnectionReset.into()))
    }
}

impl tokio::io::AsyncWrite for ResetChannel {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        std::task::Poll::Ready(Ok(bytes.len()))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// A VM that exits mid-transfer is a normal end; a broker error would hide the VM's own status.
#[tokio::test]
async fn a_channel_reset_while_reading_ends_the_session_normally() {
    bounded(async {
        let broker = Broker::bind(&config()).unwrap();
        broker.serve(ResetChannel).await.unwrap();
    })
    .await;
}

struct Tcp {
    upload: WriteHalf<TcpFlow>,
    download: ReadHalf<TcpFlow>,
    remote: TcpStream,
}

async fn connect_tcp(client: &Client, inline_urgent: bool) -> (Tcp, TcpListener) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let (flow, accepted) = tokio::join!(
        client.open_tcp(
            address,
            TcpOpenOptions {
                inline_urgent,
                keepalive: None
            }
        ),
        listener.accept()
    );
    let (download, upload) = tokio::io::split(flow.unwrap());
    let tcp = Tcp {
        upload,
        download,
        remote: accepted.unwrap().0,
    };
    (tcp, listener)
}

/// `None` once the broker dropped the stream.
async fn next_event(download: &mut ReadHalf<TcpFlow>) -> Option<TcpEvent> {
    terra_protocol::read_frame_async(download).await.unwrap()
}

async fn read_download(download: &mut ReadHalf<TcpFlow>, length: usize) -> Vec<u8> {
    let mut received = Vec::new();
    while received.len() < length {
        let Some(TcpEvent::Data(count)) = next_event(download).await else {
            panic!("expected data after {} bytes", received.len());
        };
        let start = received.len();
        received.resize(start + count, 0);
        download.read_exact(&mut received[start..]).await.unwrap();
    }
    received
}

async fn send_chunk(upload: &mut WriteHalf<TcpFlow>, bytes: &[u8]) -> io::Result<()> {
    upload.write_u32_le(bytes.len().try_into().unwrap()).await?;
    upload.write_all(bytes).await
}

async fn finish_upload(tcp: &mut Tcp) {
    send_chunk(&mut tcp.upload, &[]).await.unwrap();
    assert_eq!(
        next_event(&mut tcp.download).await,
        Some(TcpEvent::WriteShutdown)
    );
}

fn reset(remote: TcpStream) {
    SockRef::from(&remote)
        .set_linger(Some(Duration::ZERO))
        .unwrap();
    drop(remote);
}

#[tokio::test]
async fn ipv6_publication_conflicts_preserve_required_ipv4_listeners() {
    bounded(async {
        for transport in [ResourceKind::Tcp, ResourceKind::Udp] {
            let reserved_tcp;
            let reserved_udp;
            let address = match transport {
                ResourceKind::Tcp => {
                    reserved_tcp = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).await.unwrap();
                    reserved_tcp.local_addr().unwrap()
                }
                ResourceKind::Udp => {
                    reserved_udp = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).await.unwrap();
                    reserved_udp.local_addr().unwrap()
                }
            };
            let mut setup = config();
            setup.listeners = vec![
                PublishedListener {
                    grant: 1,
                    address: (Ipv4Addr::LOCALHOST, address.port()).into(),
                    transport,
                },
                PublishedListener {
                    grant: 2,
                    address,
                    transport,
                },
            ];
            let broker = Broker::bind(&setup).unwrap();
            match transport {
                ResourceKind::Tcp => {
                    assert!(broker.listeners.contains_key(&1));
                    assert!(!broker.listeners.contains_key(&2));
                }
                ResourceKind::Udp => {
                    assert!(broker.udp_listeners.contains_key(&1));
                    assert!(!broker.udp_listeners.contains_key(&2));
                }
            }
            let (client, session) = start_broker(broker);
            match transport {
                ResourceKind::Tcp => {
                    assert_eq!(client.accept(2).await.err(), Some(Error::AccessDenied));
                }
                ResourceKind::Udp => {
                    assert_eq!(
                        client.open_published_udp(2).await.err(),
                        Some(Error::AccessDenied)
                    );
                }
            }
            finish_session(client, session).await;
            setup.listeners.remove(0);
            assert!(Broker::bind(&setup).is_err());
        }
    })
    .await;
}

#[tokio::test]
async fn tcp_upload_and_download_preserve_order() {
    bounded(async {
        let (client, session) = start(&config());
        let (mut tcp, _listener) = connect_tcp(&client, false).await;
        let upload: Vec<u8> = (0..=255).cycle().take(1 << 20).collect();
        let download: Vec<u8> = (0..=255).rev().cycle().take(1 << 20).collect();
        let (mut remote_read, mut remote_write) = tcp.remote.split();
        let expected_upload = upload.clone();
        let ((), (), received) = tokio::join!(
            async {
                for chunk in upload.chunks(10_000) {
                    send_chunk(&mut tcp.upload, chunk).await.unwrap();
                }
            },
            async { remote_write.write_all(&download).await.unwrap() },
            async {
                let mut bytes = vec![0; expected_upload.len()];
                remote_read.read_exact(&mut bytes).await.unwrap();
                assert_eq!(bytes, expected_upload);
                read_download(&mut tcp.download, download.len()).await
            }
        );
        assert_eq!(received, download);
        drop((tcp.upload, tcp.download));
        finish_session(client, session).await;
    })
    .await;
}

#[tokio::test]
async fn client_half_close_reaches_the_peer_while_the_download_continues() {
    bounded(async {
        let (client, session) = start(&config());
        let (mut tcp, _listener) = connect_tcp(&client, false).await;
        send_chunk(&mut tcp.upload, b"one").await.unwrap();
        send_chunk(&mut tcp.upload, b"two").await.unwrap();
        finish_upload(&mut tcp).await;
        let mut received = Vec::new();
        tcp.remote.read_to_end(&mut received).await.unwrap();
        assert_eq!(received, b"onetwo");
        tcp.remote.write_all(b"after").await.unwrap();
        assert_eq!(read_download(&mut tcp.download, 5).await, b"after");
        tcp.remote.shutdown().await.unwrap();
        assert_eq!(next_event(&mut tcp.download).await, Some(TcpEvent::Eof));
        drop(tcp.download);
        finish_session(client, session).await;
    })
    .await;
}

#[tokio::test]
async fn peer_fin_ends_the_download_while_the_upload_continues() {
    bounded(async {
        let (client, session) = start(&config());
        let (mut tcp, _listener) = connect_tcp(&client, false).await;
        tcp.remote.write_all(b"last").await.unwrap();
        tcp.remote.shutdown().await.unwrap();
        assert_eq!(read_download(&mut tcp.download, 4).await, b"last");
        assert_eq!(next_event(&mut tcp.download).await, Some(TcpEvent::Eof));
        send_chunk(&mut tcp.upload, b"still").await.unwrap();
        let mut received = [0; 5];
        tcp.remote.read_exact(&mut received).await.unwrap();
        assert_eq!(&received, b"still");
        finish_upload(&mut tcp).await;
        assert_eq!(tcp.remote.read(&mut received).await.unwrap(), 0);
        finish_session(client, session).await;
    })
    .await;
}

/// An unread payload makes a reset after FIN observable to the broker on every host OS.
#[tokio::test]
async fn a_reset_after_fin_ends_a_busy_or_idle_upload() {
    for is_uploading in [true, false] {
        bounded(async {
            let (client, session) = start(&config());
            let (mut tcp, _listener) = connect_tcp(&client, false).await;
            tcp.remote.shutdown().await.unwrap();
            assert_eq!(next_event(&mut tcp.download).await, Some(TcpEvent::Eof));
            send_chunk(&mut tcp.upload, b"RX").await.unwrap();
            let mut received = [0];
            tcp.remote.read_exact(&mut received).await.unwrap();
            assert_eq!(received, [b'R']);
            tcp.remote.peek(&mut received).await.unwrap();
            assert_eq!(received, [b'X']);
            reset(tcp.remote);
            if is_uploading {
                let _ = send_chunk(&mut tcp.upload, b"y").await;
            }
            assert_eq!(next_event(&mut tcp.download).await, None);
            finish_session(client, session).await;
        })
        .await;
    }
}

#[tokio::test]
async fn orderly_close_does_not_fail_the_flow() {
    bounded(async {
        let (client, session) = start(&config());
        let (mut tcp, _listener) = connect_tcp(&client, false).await;
        tcp.remote.shutdown().await.unwrap();
        assert_eq!(next_event(&mut tcp.download).await, Some(TcpEvent::Eof));
        tokio::time::sleep(Duration::from_millis(200)).await;
        send_chunk(&mut tcp.upload, b"x").await.unwrap();
        finish_upload(&mut tcp).await;
        let mut received = Vec::new();
        tcp.remote.read_to_end(&mut received).await.unwrap();
        assert_eq!(received, b"x");
        finish_session(client, session).await;
    })
    .await;
}

#[tokio::test]
async fn a_reset_ends_the_download_without_eof() {
    bounded(async {
        let (client, session) = start(&config());
        let (mut tcp, _listener) = connect_tcp(&client, false).await;
        reset(tcp.remote);
        assert_eq!(next_event(&mut tcp.download).await, None);
        finish_session(client, session).await;
    })
    .await;
}

#[tokio::test]
async fn requested_inline_urgent_data_stays_in_the_tcp_byte_stream() {
    bounded(async {
        let (client, session) = start(&config());
        let (mut tcp, _listener) = connect_tcp(&client, true).await;
        tcp.remote.write_all(b"ab").await.unwrap();
        SockRef::from(&tcp.remote).send_out_of_band(b"!").unwrap();
        tcp.remote.write_all(b"cd").await.unwrap();
        assert_eq!(read_download(&mut tcp.download, 5).await, b"ab!cd");
        drop((tcp.upload, tcp.download));
        finish_session(client, session).await;
    })
    .await;
}

/// A clean end would make the truncated upload look complete.
#[tokio::test]
async fn an_unfinished_upload_ends_in_a_reset_for_the_peer() {
    for is_session_ending in [false, true] {
        bounded(async {
            let (client, session) = start(&config());
            let (mut tcp, _listener) = connect_tcp(&client, false).await;
            send_chunk(&mut tcp.upload, b"part").await.unwrap();
            let mut received = [0; 4];
            tcp.remote.read_exact(&mut received).await.unwrap();
            if is_session_ending {
                client.disconnect();
            } else {
                drop((tcp.upload, tcp.download));
            }
            let end = tcp.remote.read(&mut received).await;
            assert_eq!(end.unwrap_err().kind(), io::ErrorKind::ConnectionReset);
            finish_session(client, session).await;
        })
        .await;
    }
}

/// The guest kernel resets a connection 8 seconds after its program closed it, and a slow peer may
/// still be reading then.
#[tokio::test]
async fn a_finished_upload_reaches_a_slow_peer_after_its_flow_is_dropped() {
    bounded(async {
        let (client, session) = start(&config());
        let (mut tcp, _listener) = connect_tcp(&client, false).await;
        // A growing buffer could take the whole upload, and then the broker would never stall.
        SockRef::from(&tcp.remote)
            .set_recv_buffer_size(64 << 10)
            .unwrap();
        let bytes: Vec<u8> = (0..251).cycle().take(2 << 20).collect();
        let mut received = Vec::new();
        {
            let mut sending = std::pin::pin!(async {
                send_chunk(&mut tcp.upload, &bytes).await?;
                send_chunk(&mut tcp.upload, &[]).await
            });
            // Reading only while the upload is stuck leaves every buffer full at its end.
            let stall = Duration::from_millis(20);
            while tokio::time::timeout(stall, &mut sending).await.is_err() {
                let mut part = vec![0; 64 << 10];
                tcp.remote.read_exact(&mut part).await.unwrap();
                received.extend(part);
            }
        }
        drop((tcp.upload, tcp.download));
        tokio::time::sleep(Duration::from_millis(1500)).await;
        tcp.remote.read_to_end(&mut received).await.unwrap();
        assert!(received == bytes, "{} bytes arrived", received.len());
        finish_session(client, session).await;
    })
    .await;
}

/// A client that never reads stalls the peer after the socket buffers and yamux window fill.
#[tokio::test]
async fn a_non_reading_client_back_pressures_the_peer() {
    bounded(async {
        let (client, session) = start(&config());
        let (mut tcp, _listener) = connect_tcp(&client, false).await;
        SockRef::from(&tcp.remote)
            .set_send_buffer_size(64 << 10)
            .unwrap();
        let mut sent = 0;
        while let Ok(written) =
            tokio::time::timeout(Duration::from_millis(500), tcp.remote.write(&[7; 16 << 10])).await
        {
            sent += written.unwrap();
        }
        assert!(sent > 0 && sent < 3 << 20, "peer sent {sent} bytes");
        assert_eq!(read_download(&mut tcp.download, sent).await.len(), sent);
        drop((tcp.upload, tcp.download));
        finish_session(client, session).await;
    })
    .await;
}

#[tokio::test]
async fn policy_denials_and_invalid_peers_fail_before_any_connect() {
    bounded(async {
        let (client, session) = start(&config());
        for (peer, error) in [
            ("192.0.2.1:443", Error::AccessDenied),
            ("127.0.0.1:0", Error::InvalidArgument),
            ("[::ffff:127.0.0.1]:80", Error::InvalidArgument),
        ] {
            assert_eq!(
                client
                    .open_tcp(peer.parse().unwrap(), TcpOpenOptions::default())
                    .await
                    .err(),
                Some(error)
            );
        }
        assert_eq!(client.accept(1).await.err(), Some(Error::AccessDenied));
        assert_eq!(
            client.open_published_udp(1).await.err(),
            Some(Error::AccessDenied)
        );
        assert_eq!(
            client.resolve("denied.test".into()).await,
            Err(Error::AccessDenied)
        );
        assert_eq!(
            client.resolve("static.test".into()).await,
            Ok(vec!["1.1.1.1".parse().unwrap()])
        );
        assert!(client.is_available());
        finish_session(client, session).await;
    })
    .await;
}

/// The guest names host loopback by its gateway address, and only a granted port reaches it, even
/// when the recipe allows every address.
#[tokio::test]
async fn gateway_peers_reach_only_granted_host_loopback_ports() {
    bounded(async {
        let loopbacks: [IpAddr; 2] = [Ipv4Addr::LOCALHOST.into(), Ipv6Addr::LOCALHOST.into()];
        for (loopback, gateway) in loopbacks.into_iter().zip(GATEWAY_ADDRESSES) {
            let granted = TcpListener::bind((loopback, 0)).await.unwrap();
            let ungranted = TcpListener::bind((loopback, 0)).await.unwrap();
            let port = granted.local_addr().unwrap().port();
            let mut config = config();
            config.policy.allow = vec![
                format!("HOST_LOOPBACK:{port}"),
                "0.0.0.0/0".into(),
                "::/0".into(),
            ];
            let (client, session) = start(&config);
            let (flow, accepted) = tokio::join!(
                client.open_tcp((gateway, port).into(), TcpOpenOptions::default()),
                granted.accept()
            );
            flow.unwrap();
            accepted.unwrap();
            let refused = (gateway, ungranted.local_addr().unwrap().port()).into();
            assert_eq!(
                client
                    .open_tcp(refused, TcpOpenOptions::default())
                    .await
                    .err(),
                Some(Error::AccessDenied)
            );
            let mut guest = GuestSocket::new(client.open_udp().await.unwrap());
            guest.send(refused, &[1]).await;
            assert_eq!(guest.next_frame().await, denied(refused));
            drop(guest);
            finish_session(client, session).await;
        }
    })
    .await;
}

#[tokio::test]
async fn open_flows_are_limited_and_released_when_dropped() {
    bounded(async {
        let (client, session) = start_with_one_resource();
        let first = client.open_udp().await.unwrap();
        assert_eq!(client.open_udp().await.err(), Some(Error::LimitExceeded));
        drop(first);
        wait_released(&client).await;
        finish_session(client, session).await;
    })
    .await;
}

/// Waits until the broker released its only resource.
async fn wait_released(client: &Client) {
    while let Err(error) = client.open_udp().await {
        assert_eq!(error, Error::LimitExceeded);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The peer of a guest that stopped downloading may send forever or stay silent, and the broker
/// must close its socket either way.
#[tokio::test]
async fn a_flow_dropped_after_its_upload_finished_releases_its_socket() {
    for is_peer_sending in [true, false] {
        bounded(async {
            let (client, session) = start_with_one_resource();
            let (mut tcp, _listener) = connect_tcp(&client, false).await;
            finish_upload(&mut tcp).await;
            let (mut remote_read, mut remote_write) = tcp.remote.into_split();
            let flooding = async {
                while is_peer_sending && remote_write.write_all(&[1; 1000]).await.is_ok() {}
            };
            let dropping = async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                drop((tcp.upload, tcp.download));
                wait_released(&client).await;
            };
            tokio::join!(flooding, dropping);
            let _ = remote_read.read_to_end(&mut Vec::new()).await;
            finish_session(client, session).await;
        })
        .await;
    }
}

/// The peer stopped reading, so the broker waits on the socket and not on the stream.
#[tokio::test]
async fn a_flow_dropped_during_a_stalled_upload_releases_its_socket() {
    let (client, session) = start_with_one_resource();
    let (mut tcp, _listener) = connect_tcp(&client, false).await;
    let stall = Duration::from_millis(500);
    while let Ok(sent) =
        tokio::time::timeout(stall, send_chunk(&mut tcp.upload, &[1; 16 << 10])).await
    {
        sent.unwrap();
    }
    drop((tcp.upload, tcp.download));
    // The broker must see the drop before its next look, or it waits for one more limit.
    tokio::time::sleep(Duration::from_millis(100)).await;
    tokio::time::pause();
    tokio::time::advance(DROPPED_STREAM_STALL_LIMIT).await;
    tokio::time::resume();
    bounded(async {
        wait_released(&client).await;
        let end = tcp.remote.read_to_end(&mut Vec::new()).await;
        assert_eq!(end.unwrap_err().kind(), io::ErrorKind::ConnectionReset);
        finish_session(client, session).await;
    })
    .await;
}

/// The failed write takes the socket's error, after which a read of it looks like a clean end.
#[tokio::test]
async fn a_reset_during_both_directions_never_ends_the_download_cleanly() {
    for _ in 0..20 {
        bounded(async {
            let (client, session) = start(&config());
            let (mut tcp, _listener) = connect_tcp(&client, false).await;
            let stall = Duration::from_millis(50);
            while let Ok(sent) =
                tokio::time::timeout(stall, tcp.remote.write_all(&[1; 16 << 10])).await
            {
                sent.unwrap();
            }
            while let Ok(sent) =
                tokio::time::timeout(stall, send_chunk(&mut tcp.upload, &[2; 16 << 10])).await
            {
                sent.unwrap();
            }
            reset(tcp.remote);
            // The break may cut a frame or its data.
            while let Ok(Some(event)) = terra_protocol::read_frame_async(&mut tcp.download).await {
                let TcpEvent::Data(count) = event else {
                    panic!("{event:?} after a reset");
                };
                let mut data = vec![0; count];
                if tcp.download.read_exact(&mut data).await.is_err() {
                    break;
                }
            }
            drop((tcp.upload, tcp.download));
            finish_session(client, session).await;
        })
        .await;
    }
}

#[tokio::test]
/// A second accept on the same grant waits for the first instead of failing, so a client that
/// reopens a grant it just dropped never loses it; connections still go to one accept at a time.
async fn accepting_requires_a_loopback_peer_and_queues_accepts_per_grant() {
    bounded(async {
        let (client, session, address) = start_publishing_tcp().await;
        let waiting = tokio::spawn({
            let client = client.clone();
            async move { client.accept(1).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let queued = tokio::spawn({
            let client = client.clone();
            async move { client.accept(1).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished() && !queued.is_finished());
        let mut connected = TcpStream::connect(address).await.unwrap();
        let flow = waiting.await.unwrap().unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!queued.is_finished());
        let mut second = TcpStream::connect(address).await.unwrap();
        let (mut queued_download, _queued_upload) =
            tokio::io::split(queued.await.unwrap().unwrap());
        second.write_all(b"2").await.unwrap();
        assert_eq!(read_download(&mut queued_download, 1).await, b"2");
        let (mut download, mut upload) = tokio::io::split(flow);
        connected.write_all(b"in").await.unwrap();
        assert_eq!(read_download(&mut download, 2).await, b"in");
        send_chunk(&mut upload, b"out").await.unwrap();
        let mut received = [0; 3];
        connected.read_exact(&mut received).await.unwrap();
        assert_eq!(&received, b"out");
        drop((upload, download));
        finish_session(client, session).await;
    })
    .await;
}

#[tokio::test]
async fn cancelling_an_accept_releases_the_grant() {
    // A connection that arrives before the broker sees the reset is taken by the cancelled accept.
    bounded(async {
        let (client, session, address) = start_publishing_tcp().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(100), client.accept(1))
                .await
                .is_err()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        let holding = tokio::spawn({
            let client = client.clone();
            async move { client.accept(1).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(100), client.accept(1))
                .await
                .is_err(),
            "a queued accept is given up"
        );
        holding.abort();
        let _ = holding.await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let (accepted, connected) = tokio::join!(client.accept(1), TcpStream::connect(address));
        accepted.unwrap();
        connected.unwrap();
        finish_session(client, session).await;
    })
    .await;
}

/// A client that resets while queued fails its own accept on Windows (`WSAECONNRESET`) and its
/// socket options on macOS (`EINVAL`). The published port must keep accepting the next client;
/// Linux hands out the reset connection instead, so every accept must succeed.
#[tokio::test]
async fn a_client_reset_before_accept_leaves_the_port_open() {
    bounded(async {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let reset = std::net::TcpStream::connect(address).unwrap();
        SockRef::from(&reset)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        drop(reset);
        let kept = TcpStream::connect(address).await.unwrap();
        let expected = kept.local_addr().unwrap();
        for _ in 0..2 {
            if tcp::accept(&listener).await.unwrap().peer_addr().ok() == Some(expected) {
                return;
            }
        }
        panic!("the client after the reset one was never accepted");
    })
    .await;
}

#[tokio::test]
async fn dns_answers_while_many_tcp_flows_are_busy() {
    bounded(async {
        let (client, session) = start(&config());
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut flows = Vec::new();
        let mut remotes = Vec::new();
        for _ in 0..64 {
            let (flow, accepted) = tokio::join!(
                client.open_tcp(address, TcpOpenOptions::default()),
                listener.accept()
            );
            let mut remote = accepted.unwrap().0;
            remote.write_all(&vec![1; 64 << 10]).await.unwrap();
            flows.push(flow.unwrap());
            remotes.push(remote);
        }
        for flow in &mut flows {
            flow.write_u32_le(4096).await.unwrap();
            flow.write_all(&[2; 4096]).await.unwrap();
        }
        assert_eq!(
            client.resolve("static.test".into()).await,
            Ok(vec!["1.1.1.1".parse().unwrap()])
        );
        client.open_udp().await.unwrap();
        drop((flows, remotes));
        finish_session(client, session).await;
    })
    .await;
}

#[tokio::test]
async fn resolver_admission_is_released_after_a_timeout() {
    struct Slow;
    impl ToSocketAddrs for Slow {
        type Iter = std::vec::IntoIter<SocketAddr>;

        fn to_socket_addrs(&self) -> io::Result<Self::Iter> {
            std::thread::sleep(Duration::from_millis(2300));
            Ok(Vec::new().into_iter())
        }
    }
    bounded(async {
        let resolvers = Arc::new(Semaphore::new(1));
        let permit = resolvers.clone().try_acquire_owned().unwrap();
        assert_eq!(
            resolve_addresses(Slow, permit, crate::SocketSource::Native).await,
            Err(Error::TimedOut)
        );
        assert!(resolvers.clone().try_acquire_owned().is_err());
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(resolvers.try_acquire_owned().is_ok());
    })
    .await;
}

/// The guest's end of a UDP stream.
struct GuestSocket<S> {
    stream: S,
    frames: StreamDecoder,
}

impl<S: AsyncRead + AsyncWrite + Unpin> GuestSocket<S> {
    fn new(stream: S) -> Self {
        Self {
            stream,
            frames: StreamDecoder::default(),
        }
    }

    async fn send_run(&mut self, peer: SocketAddr, segment: u16, bytes: Vec<u8>) {
        let run = UdpRun {
            peer,
            segment,
            bytes,
        };
        let frame = GuestFrame::UdpSend(run).encode().unwrap();
        self.stream.write_all(&frame).await.unwrap();
    }

    async fn send(&mut self, peer: SocketAddr, bytes: &[u8]) {
        self.send_run(peer, 0, bytes.to_vec()).await;
    }

    async fn next_frame(&mut self) -> HostFrame {
        loop {
            if let Some(frame) = self.frames.next_frame::<HostFrame<&[u8]>>().unwrap() {
                return frame.into_owned();
            }
            let count = self.stream.read(self.frames.read_buffer()).await.unwrap();
            assert_ne!(count, 0, "the broker ended the flow");
            self.frames.commit(count);
        }
    }

    /// The datagrams of the next frame.
    async fn receive(&mut self) -> Vec<(SocketAddr, Vec<u8>)> {
        match self.next_frame().await {
            HostFrame::UdpDatagram(run) if run.segment == 0 => vec![(run.peer, run.bytes)],
            HostFrame::UdpDatagram(run) => {
                let datagrams = run.bytes.chunks(run.segment.into());
                let datagrams: Vec<_> = datagrams.map(|bytes| (run.peer, bytes.to_vec())).collect();
                assert!(datagrams.len() <= MAX_DATAGRAM_SEGMENTS);
                // Larger frames can deadlock on guest credit: see `MAX_GUEST_RUN_BYTES`.
                assert!(run.bytes.len() + UDP_FRAME_OVERHEAD_BYTES <= MAX_FRAME_BYTES / 4);
                datagrams
            }
            other => panic!("expected datagrams, got {other:?}"),
        }
    }

    async fn receive_count(&mut self, count: usize) -> Vec<(SocketAddr, Vec<u8>)> {
        let mut received = Vec::new();
        while received.len() < count {
            received.extend(self.receive().await);
        }
        received
    }
}

fn denied(peer: SocketAddr) -> HostFrame {
    HostFrame::UdpError {
        peer,
        error: Error::AccessDenied,
    }
}

/// Datagrams keep their order both ways, and only the denied one is answered. The guest names host
/// loopback by its gateway address and sees replies from there.
#[tokio::test]
async fn udp_preserves_order_and_answers_only_failed_sends() {
    bounded(async {
        for address in ["127.0.0.1:0", "[::1]:0"] {
            let socket = UdpSocket::bind(address).await.unwrap();
            let guest_peer = to_guest_peer(socket.local_addr().unwrap());
            assert!(crate::config::GATEWAY_ADDRESSES.contains(&guest_peer.ip()));
            let (client, session) = start(&config());
            let mut guest = GuestSocket::new(client.open_udp().await.unwrap());
            let blocked = "192.0.2.1:9".parse().unwrap();
            let mapped = "[::ffff:127.0.0.1]:9".parse().unwrap();
            guest.send(guest_peer, &[0]).await;
            guest.send(blocked, &[1]).await;
            guest.send(mapped, &[1]).await;
            guest.send(guest_peer, &[2]).await;
            let mut bytes = [0; 8];
            let (_, sender) = socket.recv_from(&mut bytes).await.unwrap();
            assert_eq!(bytes[0], 0);
            socket.recv_from(&mut bytes).await.unwrap();
            assert_eq!(bytes[0], 2);
            let expected: Vec<_> = (0..72).map(|index| (guest_peer, vec![index])).collect();
            for (_, bytes) in &expected {
                socket.send_to(bytes, sender).await.unwrap();
            }
            assert_eq!(guest.next_frame().await, denied(blocked));
            let error = Error::InvalidArgument;
            let invalid = HostFrame::UdpError {
                peer: mapped,
                error,
            };
            assert_eq!(guest.next_frame().await, invalid);
            assert_eq!(guest.receive_count(expected.len()).await, expected);
            drop(guest);
            finish_session(client, session).await;
        }
    })
    .await;
}

/// A guest that sends and closes at once loses nothing, and the broker then ends the flow.
#[tokio::test]
async fn udp_sends_everything_queued_before_the_guest_closed() {
    bounded(async {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        let (client, session) = start(&config());
        let mut guest = GuestSocket::new(client.open_udp().await.unwrap());
        for index in 0..20 {
            guest.send(address, &[index; 1000]).await;
        }
        guest.stream.shutdown().await.unwrap();
        assert_eq!(guest.stream.read(&mut [0; 1]).await.unwrap(), 0);
        let mut bytes = [0; 1001];
        for index in 0..20 {
            let (length, _) = socket.recv_from(&mut bytes).await.unwrap();
            assert_eq!(bytes[..length], [index; 1000]);
        }
        drop(guest);
        finish_session(client, session).await;
    })
    .await;
}

/// Closing does not wake a reply that waits for space, so the broker would keep the socket of a
/// guest that closed with its replies unread.
#[tokio::test(start_paused = true)]
async fn udp_a_guest_that_closes_with_unread_replies_frees_its_socket() {
    const PIPE_BYTES: usize = 128;
    let udp = UdpResource {
        ipv4: None,
        ipv6: None,
        peers: UdpPeers::new(1),
        is_published: false,
    };
    let (guest, host) = tokio::io::duplex(PIPE_BYTES);
    let serving = tokio::spawn(async move { super::udp::serve(host, &udp, &test_policy()).await });
    let mut guest = GuestSocket::new(guest);
    let mut sent = 0;
    // The broker takes no more datagrams once an error report waits.
    let peer = "192.0.2.1:9".parse().unwrap();
    while tokio::time::timeout(Duration::from_secs(1), guest.send(peer, &[1]))
        .await
        .is_ok()
    {
        sent += 1;
    }
    assert!(sent > 0);
    guest.stream.shutdown().await.unwrap();
    bounded(serving).await.unwrap();
}

/// The guest writes these bytes, so anything but a datagram frame ends its own flow only.
#[tokio::test]
async fn udp_malformed_guest_frames_end_only_their_flow() {
    bounded(async {
        let (client, session) = start(&config());
        let open = GuestFrame::<Vec<u8>>::TcpOpen {
            peer: "127.0.0.1:9".parse().unwrap(),
            options: TcpOpenOptions::default(),
        };
        for bytes in [vec![0xff; 40], open.encode().unwrap()] {
            let mut flow = client.open_udp().await.unwrap();
            flow.write_all(&bytes).await.unwrap();
            assert_eq!(flow.read(&mut [0; 1]).await.unwrap(), 0);
        }
        assert!(client.is_available());
        finish_session(client, session).await;
    })
    .await;
}

#[tokio::test]
async fn udp_preserves_messages_and_drops_truncated_or_unsolicited_datagrams() {
    bounded(async {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let guest_peer = to_guest_peer(socket.local_addr().unwrap());
        let stranger = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (client, session) = start(&config());
        let mut guest = GuestSocket::new(client.open_udp().await.unwrap());
        guest.send(guest_peer, &[]).await;
        let mut bytes = [0; 8];
        let (length, peer) = socket.recv_from(&mut bytes).await.unwrap();
        assert_eq!(length, 0);
        socket.send_to(&[], peer).await.unwrap();
        assert_eq!(guest.receive().await, [(guest_peer, vec![])]);
        stranger.send_to(b"unsolicited", peer).await.unwrap();
        for size in [
            MAX_NETWORK_DATAGRAM_BYTES + 1,
            MAX_NETWORK_DATAGRAM_BYTES + 2,
        ] {
            socket.send_to(&vec![0; size], peer).await.unwrap();
        }
        socket.send_to(b"ok", peer).await.unwrap();
        assert_eq!(guest.receive().await, [(guest_peer, b"ok".to_vec())]);
        drop(guest);
        finish_session(client, session).await;
    })
    .await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn udp_publication_grants_one_owner_and_only_received_peers() {
    bounded(async {
        for address in [
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
        ] {
            let reserved = std::net::UdpSocket::bind(address).unwrap();
            let published_address = reserved.local_addr().unwrap();
            drop(reserved);
            let reserved_tcp = std::net::TcpListener::bind(address).unwrap();
            let tcp_address = reserved_tcp.local_addr().unwrap();
            drop(reserved_tcp);
            let mut setup = config();
            setup.policy.allow.clear();
            setup.listeners = vec![
                PublishedListener {
                    grant: 1,
                    address: published_address,
                    transport: ResourceKind::Udp,
                },
                PublishedListener {
                    grant: 2,
                    address: tcp_address,
                    transport: ResourceKind::Tcp,
                },
            ];
            let (client, session) = start(&setup);
            for grant in [0, 2, 3] {
                assert_eq!(
                    client.open_published_udp(grant).await.err(),
                    Some(Error::AccessDenied)
                );
            }
            assert_eq!(client.accept(1).await.err(), Some(Error::AccessDenied));
            let mut guest = GuestSocket::new(client.open_published_udp(1).await.unwrap());
            let waiting_owner = tokio::spawn({
                let client = client.clone();
                async move { client.open_published_udp(1).await }
            });
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(
                !waiting_owner.is_finished(),
                "a second owner waits for the first"
            );
            let peer = UdpSocket::bind(address).await.unwrap();
            let peer_address = peer.local_addr().unwrap();
            let stranger = UdpSocket::bind(address).await.unwrap();
            stranger
                .send_to(&vec![0; MAX_NETWORK_DATAGRAM_BYTES + 2], published_address)
                .await
                .unwrap();
            guest.send(peer_address, b"unsolicited").await;
            assert_eq!(guest.next_frame().await, denied(peer_address));
            for bytes in [Vec::new(), vec![0x37; MAX_NETWORK_DATAGRAM_BYTES]] {
                peer.send_to(&bytes, published_address).await.unwrap();
                assert_eq!(guest.receive().await, [(peer_address, bytes.clone())]);
                guest.send(peer_address, &bytes).await;
                let mut response = vec![0; MAX_NETWORK_DATAGRAM_BYTES + 1];
                let (length, sender) = peer.recv_from(&mut response).await.unwrap();
                assert_eq!(sender, published_address);
                assert_eq!(&response[..length], &bytes);
            }
            let stranger_address = stranger.local_addr().unwrap();
            guest.send(stranger_address, &[1]).await;
            assert_eq!(guest.next_frame().await, denied(stranger_address));
            drop(guest);
            let mut replacement = GuestSocket::new(waiting_owner.await.unwrap().unwrap());
            replacement.send(peer_address, &[1]).await;
            assert_eq!(replacement.next_frame().await, denied(peer_address));
            drop(replacement);
            finish_session(client, session).await;
            assert!(std::net::UdpSocket::bind(published_address).is_ok());
        }
    })
    .await;
}

fn bound_resource(is_published: bool) -> UdpResource {
    UdpResource {
        ipv4: Some(
            super::udp::bind_udp_socket((Ipv4Addr::LOCALHOST, 0).into())
                .and_then(super::udp::adopt_udp)
                .unwrap(),
        ),
        ipv6: None,
        peers: UdpPeers::new(if is_published {
            terra_protocol::network::MAX_UDP_PUBLICATION_PEERS
        } else {
            crate::MAX_UDP_OUTBOUND_PEERS
        }),
        is_published,
    }
}

fn datagram(peer: SocketAddr) -> UdpRun<&'static [u8]> {
    UdpRun {
        peer,
        segment: 0,
        bytes: &[1],
    }
}

/// Serves `udp` to a guest over an in-memory pipe.
fn serve_guest(udp: UdpResource) -> GuestSocket<tokio::io::DuplexStream> {
    let (guest, host) = tokio::io::duplex(1 << 20);
    tokio::spawn(async move { super::udp::serve(host, &udp, &test_policy()).await });
    GuestSocket::new(guest)
}

fn test_policy() -> Arc<BoxPolicy> {
    Arc::new(BoxPolicy::new(&config().policy, crate::config::GATEWAY_ADDRESSES).unwrap())
}

#[tokio::test]
async fn udp_peer_filter_refreshes_recent_peers_and_expires_them() {
    tokio::time::pause();
    let udp = UdpResource {
        ipv4: None,
        ipv6: None,
        peers: UdpPeers::new(terra_protocol::network::MAX_UDP_PUBLICATION_PEERS),
        is_published: true,
    };
    let policy = test_policy();
    let first = SocketAddr::from((Ipv4Addr::LOCALHOST, 1));
    let second = SocketAddr::from((Ipv4Addr::LOCALHOST, 2));
    let nearly_expired = UDP_PEER_TTL.checked_sub(Duration::from_secs(1)).unwrap();
    assert!(!udp.authorize_send(&policy, first));
    for port in 1..=u16::try_from(terra_protocol::network::MAX_UDP_PUBLICATION_PEERS).unwrap() {
        udp.remember_peer(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
    }
    tokio::time::advance(nearly_expired).await;
    assert!(udp.knows_peer(first));
    assert!(udp.authorize_send(&policy, first));
    udp.remember_peer(first);
    let newest = SocketAddr::from((Ipv4Addr::LOCALHOST, 100));
    udp.remember_peer(newest);
    assert!(udp.knows_peer(first));
    assert!(!udp.knows_peer(second));
    assert_eq!(
        udp.peers.lock().unwrap().remembered.len(),
        terra_protocol::network::MAX_UDP_PUBLICATION_PEERS
    );
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(udp.knows_peer(first));
    assert!(udp.knows_peer(newest));
    assert_eq!(udp.peers.lock().unwrap().remembered.len(), 2);
    tokio::time::advance(nearly_expired).await;
    assert!(!udp.knows_peer(first));
    assert!(!udp.authorize_send(&policy, first));
    assert!(!udp.knows_peer(newest));
    assert!(udp.peers.lock().unwrap().remembered.is_empty());
}

/// An outbound socket keeps replies flowing from as many peers as one shared
/// QUIC endpoint talks to; only the least recent peer past that is forgotten.
#[tokio::test]
async fn udp_outbound_sockets_track_more_peers_than_publications() {
    let udp = bound_resource(false);
    let peer = |port: usize| SocketAddr::from((Ipv4Addr::LOCALHOST, u16::try_from(port).unwrap()));
    for port in 1..=crate::MAX_UDP_OUTBOUND_PEERS {
        udp.remember_peer(peer(port));
    }
    assert!(udp.knows_peer(peer(1)));
    udp.remember_peer(peer(crate::MAX_UDP_OUTBOUND_PEERS + 1));
    assert!(!udp.knows_peer(peer(1)));
    assert!(udp.knows_peer(peer(2)));
    assert_eq!(
        udp.peers.lock().unwrap().remembered.len(),
        crate::MAX_UDP_OUTBOUND_PEERS
    );
}

#[tokio::test]
async fn udp_send_rechecks_peer_expiry_after_waiting_for_socket_readiness() {
    let peer_socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let peer = peer_socket.local_addr().unwrap();
    let udp = bound_resource(true);
    tokio::time::pause();
    udp.remember_peer(peer);
    let policy = test_policy();
    let mut send = Box::pin(send_run(&udp, &policy, datagram(peer)));
    assert!(send.as_mut().now_or_never().is_none());
    tokio::time::advance(UDP_PEER_TTL).await;
    assert_eq!(send.await, Err(Error::AccessDenied));
    assert_eq!(
        peer_socket.try_recv(&mut [0; 1]).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

#[tokio::test]
async fn udp_publication_replies_do_not_extend_peer_expiry() {
    let peer_socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let peer = peer_socket.local_addr().unwrap();
    let udp = bound_resource(true);
    tokio::time::pause();
    udp.remember_peer(peer);
    tokio::time::advance(UDP_PEER_TTL.checked_sub(Duration::from_secs(1)).unwrap()).await;
    let policy = test_policy();
    assert_eq!(send_run(&udp, &policy, datagram(peer)).await, Ok(()));
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(
        send_run(&udp, &policy, datagram(peer)).await,
        Err(Error::AccessDenied)
    );
}

#[tokio::test]
async fn udp_policy_expiry_is_rechecked_by_peer_authorization() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NOW: AtomicU64 = AtomicU64::new(0);

    let mut network = config().policy;
    network.allow = vec!["api.test:443".into()];
    let policy = BoxPolicy::with_clock(&network, crate::config::GATEWAY_ADDRESSES, || {
        NOW.load(Ordering::Relaxed)
    })
    .unwrap();
    let udp = bound_resource(false);
    let peer = "1.1.1.1:443".parse().unwrap();
    policy.accept_resolved("api.test", &["1.1.1.1".parse().unwrap()]);
    assert!(udp.authorize_send(&policy, peer));
    NOW.store(59_999_999_999, Ordering::Relaxed);
    assert!(
        udp.authorize_send(&policy, peer),
        "the cached grant holds until expiry"
    );
    NOW.store(60_000_000_000, Ordering::Relaxed);
    assert!(
        !udp.authorize_send(&policy, peer),
        "the cached grant lapses with the policy's"
    );
}

/// Datagrams arrive whole and in order across peer and size changes.
#[tokio::test]
async fn udp_receive_delivers_peer_and_size_changes_in_order() {
    let udp = bound_resource(false);
    let destination = udp.ipv4.as_ref().unwrap().local_addr().unwrap();
    let first = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let second = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    udp.remember_peer(first.local_addr().unwrap());
    udp.remember_peer(second.local_addr().unwrap());
    let mut sent = Vec::new();
    for (sender, size) in [
        (&first, 100),
        (&first, 100),
        (&first, 100),
        (&first, 40),
        (&first, 100),
        (&second, 100),
        (&second, 100),
        (&first, 200),
    ] {
        let payload = vec![7; size];
        sender.send_to(&payload, destination).unwrap();
        sent.push((to_guest_peer(sender.local_addr().unwrap()), payload));
    }
    let received = bounded(serve_guest(udp).receive_count(sent.len())).await;
    assert_eq!(received, sent);
}

/// The broker probes only when the guest chose keepalive before connect, and then with exactly
/// the guest's timings; inbound published connections never carry any.
#[tokio::test]
async fn outbound_tcp_keepalive_follows_the_guest_request() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let peer = listener.local_addr().unwrap();
    let requested = TcpKeepalive::new(61, 17, 9).unwrap();
    let with_keepalive = tcp::connect(
        &SocketSource::Native,
        peer,
        TcpOpenOptions {
            inline_urgent: false,
            keepalive: Some(requested),
        },
    )
    .await
    .unwrap();
    let without_keepalive = tcp::connect(&SocketSource::Native, peer, TcpOpenOptions::default())
        .await
        .unwrap();
    let inbound = tcp::accept(&listener).await.unwrap();
    assert!(SockRef::from(&with_keepalive).keepalive().unwrap());
    #[cfg(target_os = "linux")]
    {
        let socket = SockRef::from(&with_keepalive);
        assert_eq!(
            socket.tcp_keepalive_time().unwrap(),
            Duration::from_secs(requested.idle_secs().into())
        );
        assert_eq!(
            socket.tcp_keepalive_interval().unwrap(),
            Duration::from_secs(requested.interval_secs().into())
        );
        assert_eq!(
            socket.tcp_keepalive_retries().unwrap(),
            u32::from(requested.probe_count())
        );
    }
    assert!(!SockRef::from(&without_keepalive).keepalive().unwrap());
    assert!(!SockRef::from(&inbound).keepalive().unwrap());
    for stream in [&with_keepalive, &without_keepalive, &inbound] {
        assert!(stream.nodelay().unwrap());
    }
}

/// A segmented run reaches the host as its separate datagrams, whatever offload the socket uses.
#[tokio::test]
async fn udp_segmented_send_arrives_as_separate_datagrams() {
    bounded(async {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        let (client, session) = start(&config());
        let mut guest = GuestSocket::new(client.open_udp().await.unwrap());
        for (segment, length) in [
            (1000_u16, 2500_u16),
            (1000, 64_000),
            (4096, 65_504),
            (1, 64),
        ] {
            let bytes: Vec<u8> = (0..usize::from(length))
                .map(|offset| u8::try_from(offset / usize::from(segment) % 251).unwrap())
                .collect();
            guest.send_run(address, segment, bytes.clone()).await;
            let mut received = vec![0; MAX_NETWORK_DATAGRAM_BYTES + 1];
            for expected in bytes.chunks(usize::from(segment)) {
                let (received_length, _) = socket.recv_from(&mut received).await.unwrap();
                assert_eq!(&received[..received_length], expected);
            }
            assert!(socket.try_recv_from(&mut received).is_err());
        }
        let blocked = "192.0.2.1:9".parse().unwrap();
        guest.send_run(blocked, 1000, vec![0; 2000]).await;
        assert_eq!(guest.next_frame().await, denied(blocked));
        drop(guest);
        finish_session(client, session).await;
    })
    .await;
}

/// Newer Linux kernels coalesce more datagrams into one read than a guest frame carries.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn udp_receive_splits_a_run_that_does_not_fit_one_frame() {
    let udp = bound_resource(false);
    let destination = udp.ipv4.as_ref().unwrap().local_addr().unwrap();
    let sender = socket2::Socket::from(std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
    let peer = sender.local_addr().unwrap().as_socket().unwrap();
    udp.remember_peer(peer);
    let mut guest = serve_guest(udp);
    for (segment, count) in [
        (1200, 40),
        (100, MAX_DATAGRAM_SEGMENTS),
        (100, 2 * MAX_DATAGRAM_SEGMENTS),
    ] {
        let option = i32::try_from(segment).unwrap();
        super::udp::set_socket_option(&sender, libc::SOL_UDP, libc::UDP_SEGMENT, option).unwrap();
        let bytes: Vec<u8> = (0..251).cycle().take(count * segment - 1).collect();
        if sender.send_to(&bytes, &destination.into()).is_err() {
            assert!(
                count > MAX_DATAGRAM_SEGMENTS,
                "kernels before 6.9 stop at 64"
            );
            continue;
        }
        let expected = bytes
            .chunks(segment)
            .map(|bytes| (to_guest_peer(peer), bytes.to_vec()));
        let received = bounded(guest.receive_count(count)).await;
        assert_eq!(received, expected.collect::<Vec<_>>());
    }
}

/// Few enough oversized datagrams to fit the socket receive buffer beside the accepted one.
const QUEUED_REJECTIONS: usize = 33;

/// Rejected traffic yields even with readable sockets, while accepted datagrams keep their order.
#[tokio::test]
async fn udp_receive_rejections_yield_before_and_after_first_datagram() {
    for (has_prefix, is_oversized) in [(false, false), (true, false), (false, true)] {
        let udp = bound_resource(false);
        let socket = udp.ipv4.clone().unwrap();
        let socket = &socket.socket;
        let sender = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let stranger = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let peer = sender.local_addr().unwrap();
        udp.remember_peer(peer);
        let destination = socket.local_addr().unwrap();
        let mut expected = Vec::new();
        if has_prefix {
            sender.send_to(b"first", destination).unwrap();
            socket.peek_from(&mut [0; 5]).await.unwrap();
            expected.push((to_guest_peer(peer), b"first".to_vec()));
        }
        for _ in 0..QUEUED_REJECTIONS {
            if is_oversized {
                sender
                    .send_to(&[0; MAX_NETWORK_DATAGRAM_BYTES + 1], destination)
                    .unwrap();
            } else {
                stranger.send_to(b"rejected", destination).unwrap();
            }
        }
        socket.readable().await.unwrap();
        let policy = test_policy();
        let (guest, host) = tokio::io::duplex(1 << 20);
        let (_requests, replies) = tokio::io::split(host);
        let replies = tokio::sync::Mutex::new(replies);
        let mut guest = GuestSocket::new(guest);
        let mut receive = Box::pin(receive_datagrams(&replies, &udp, &policy));
        assert!(receive.as_mut().now_or_never().is_none());
        let mut rejected = [0; MAX_NETWORK_DATAGRAM_BYTES + 1];
        let (length, rejected_peer) =
            tokio::time::timeout(Duration::from_secs(1), socket.peek_from(&mut rejected))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(
            rejected_peer,
            if is_oversized {
                peer
            } else {
                stranger.local_addr().unwrap()
            }
        );
        assert_eq!(
            length,
            if is_oversized {
                MAX_NETWORK_DATAGRAM_BYTES + 1
            } else {
                b"rejected".len()
            }
        );
        sender.send_to(b"last", destination).unwrap();
        expected.push((to_guest_peer(peer), b"last".to_vec()));
        let received = tokio::select! {
            _ = receive => panic!("a dropped datagram ended the flow"),
            received = bounded(guest.receive_count(expected.len())) => received,
        };
        assert_eq!(received, expected);
    }
}

#[tokio::test]
async fn a_client_that_leaves_ends_the_session_and_frees_published_sockets() {
    bounded(async {
        let (client, session) = start(&config());
        let (tcp, _listener) = connect_tcp(&client, false).await;
        drop(tcp.remote);
        let waiting = tokio::spawn({
            let client = client.clone();
            async move { client.accept(1).await.err() }
        });
        client.disconnect();
        assert_eq!(waiting.await.unwrap(), Some(Error::Closed));
        drop((tcp.upload, tcp.download));
        assert!(!client.is_available());
        drop(client);
        assert!(session.await.unwrap().is_ok());
    })
    .await;
}

/// Broker sockets leave fragmentation to the OS, so a guest datagram above a link's MTU is not
/// refused locally the way QUIC path-MTU probing sockets refuse it.
#[cfg(unix)]
#[tokio::test]
async fn broker_udp_sockets_leave_fragmentation_to_the_os() {
    let socket = super::udp::bind_udp_socket("0.0.0.0:0".parse().unwrap())
        .and_then(super::udp::adopt_udp)
        .unwrap();
    let result = socket.socket.send_to(&[0; 3000], "192.0.2.1:9").await;
    assert_ne!(
        result.as_ref().err().and_then(std::io::Error::raw_os_error),
        Some(libc::EMSGSIZE),
        "{result:?}"
    );
}

/// A broker refuses handed-over listeners whose count, address or transport differs from their
/// grants, so a supervisor mistake cannot publish an unapproved port.
#[tokio::test]
async fn broker_refuses_listeners_that_do_not_match_their_grants() {
    // Windows excludes different port ranges per protocol, so a port one protocol's allocator
    // picks may be excluded for the other; probing ports spread over the range escapes any block.
    let (address, datagram) = (0..256u16)
        .find_map(|attempt| {
            let port = 49152 + attempt.wrapping_mul(4099) % 16384;
            let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
            drop(std::net::TcpListener::bind(address).ok()?);
            Some((address, bind_udp_socket(address).ok()?))
        })
        .expect("a loopback port free for both TCP and UDP");
    let mut setup = config();
    setup.listeners = vec![PublishedListener {
        grant: 1,
        address,
        transport: ResourceKind::Tcp,
    }];
    let listeners = bind_listeners(&mut setup).unwrap();
    assert!(Broker::new(&setup, Vec::new(), SocketSource::Native).is_err());
    let elsewhere = tcp::bind_tcp_listener_socket((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
    assert!(Broker::new(&setup, vec![elsewhere], SocketSource::Native).is_err());
    assert!(Broker::new(&setup, vec![datagram], SocketSource::Native).is_err());
    assert!(Broker::new(&setup, listeners, SocketSource::Native).is_ok());
}
