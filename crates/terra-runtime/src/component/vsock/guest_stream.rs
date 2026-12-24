//! The host side of each byte stream between guest RAM and a host peer.

use super::VsockHost;
use super::bindings::terra::network::byte_stream;
use super::streams::{StreamEndpoint, StreamError};
use crate::component::bindings::memory::GuestRange;
use crate::component::network::DenialDiagnostics;
use crate::component::network::stream::BrokerStream;
use std::sync::Arc;
use std::sync::atomic::AtomicU8;
use terra_network::{TcpFlow, UdpFlow};
use wasmtime::component::{Accessor, HasSelf, Resource};
use wasmtime_wasi::WasiView as _;

/// Dropping it ends the stream and every wait on it.
pub struct GuestStream(Arc<GuestSide>);

#[allow(
    clippy::large_enum_variant,
    reason = "every value is behind an Arc, and nearly all are the large variant"
)]
enum GuestSide {
    /// The host's agent component, on the numbered connection of its pipe.
    Agent(StreamEndpoint, u64),
    Broker(BrokerStream),
}

impl GuestStream {
    pub(crate) fn tcp(flow: TcpFlow) -> Self {
        Self(Arc::new(GuestSide::Broker(BrokerStream::tcp(flow))))
    }

    pub(crate) fn udp(flow: UdpFlow, denials: DenialDiagnostics) -> Self {
        Self(Arc::new(GuestSide::Broker(BrokerStream::udp(
            flow, denials,
        ))))
    }

    pub(super) fn agent(endpoint: StreamEndpoint, connection_number: u64) -> Self {
        Self(Arc::new(GuestSide::Agent(endpoint, connection_number)))
    }
}

impl Drop for GuestStream {
    fn drop(&mut self) {
        match &*self.0 {
            GuestSide::Agent(pipe, number) => pipe.disconnect(*number),
            GuestSide::Broker(stream) => stream.disconnect(),
        }
    }
}

impl GuestSide {
    fn write_from_guest(&self, sources: &[&[AtomicU8]]) -> Result<(), StreamError> {
        match self {
            Self::Agent(pipe, number) => pipe.write_from_guest(*number, sources),
            Self::Broker(stream) => stream.write_from_guest(sources),
        }
    }

    fn read_into_guest(&self, targets: &[&[AtomicU8]]) -> Result<usize, StreamError> {
        match self {
            Self::Agent(pipe, number) => pipe.read_into_guest(*number, targets),
            Self::Broker(stream) => stream.read_into_guest(targets),
        }
    }

    fn close_read(&self) {
        match self {
            Self::Agent(pipe, number) => pipe.stop_input(*number),
            Self::Broker(stream) => stream.close_read(),
        }
    }

    async fn wait_written(&self) -> Result<u64, StreamError> {
        match self {
            Self::Agent(pipe, number) => pipe.wait_written(*number).await,
            Self::Broker(stream) => stream.wait_written().await,
        }
    }

    async fn finish_write(&self) -> Result<(), StreamError> {
        match self {
            Self::Agent(pipe, number) => {
                pipe.close(*number);
                Ok(())
            }
            Self::Broker(stream) => stream.finish_write().await,
        }
    }

    async fn wait_readable(&self) -> Result<bool, StreamError> {
        match self {
            Self::Agent(pipe, number) => pipe.wait_readable(*number).await,
            Self::Broker(stream) => stream.wait_readable().await,
        }
    }
}

impl VsockHost {
    fn side(&mut self, stream: &Resource<GuestStream>) -> Result<Arc<GuestSide>, ()> {
        let stream = self.ctx().table.get(stream).map_err(drop)?;
        Ok(Arc::clone(&stream.0))
    }
}

impl byte_stream::Host for VsockHost {}

/// The component learns only that a stream failed, so the reason ends here.
impl byte_stream::HostGuestStream for VsockHost {
    fn write_from_guest(
        &mut self,
        stream: Resource<GuestStream>,
        sources: Vec<GuestRange>,
    ) -> Result<(), ()> {
        let side = self.side(&stream)?;
        let sources = self.context.guest_ram().resolve_runs(&sources).ok_or(())?;
        side.write_from_guest(&sources).map_err(drop)
    }

    fn read_into_guest(
        &mut self,
        stream: Resource<GuestStream>,
        targets: Vec<GuestRange>,
    ) -> Result<u64, ()> {
        let side = self.side(&stream)?;
        let targets = self.context.guest_ram().resolve_runs(&targets).ok_or(())?;
        side.read_into_guest(&targets)
            .map(|count| count as u64)
            .map_err(drop)
    }

    fn close_read(&mut self, stream: Resource<GuestStream>) {
        if let Ok(side) = self.side(&stream) {
            side.close_read();
        }
    }

    fn drop(&mut self, stream: Resource<GuestStream>) -> wasmtime::Result<()> {
        self.ctx().table.delete(stream)?;
        Ok(())
    }
}

/// The guest's side of the stream, held without the store while a wait is pending.
fn waiting_side<T: Send + 'static>(
    accessor: &Accessor<T, HasSelf<VsockHost>>,
    stream: &Resource<GuestStream>,
) -> Result<Arc<GuestSide>, ()> {
    accessor.with(|mut access| access.get().side(stream))
}

impl<T: Send + 'static> byte_stream::HostGuestStreamWithStore<T> for HasSelf<VsockHost> {
    async fn wait_written(
        accessor: &Accessor<T, Self>,
        stream: Resource<GuestStream>,
    ) -> Result<u64, ()> {
        let side = waiting_side(accessor, &stream)?;
        side.wait_written().await.map_err(drop)
    }

    async fn finish_write(
        accessor: &Accessor<T, Self>,
        stream: Resource<GuestStream>,
    ) -> Result<(), ()> {
        let side = waiting_side(accessor, &stream)?;
        side.finish_write().await.map_err(drop)
    }

    async fn wait_readable(
        accessor: &Accessor<T, Self>,
        stream: Resource<GuestStream>,
    ) -> Result<bool, ()> {
        let side = waiting_side(accessor, &stream)?;
        side.wait_readable().await.map_err(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::network::broker_linker::tests::{bounded, broker_client};
    use crate::component::network::host::tests::emitted_denials;
    use crate::component::vsock::streams::{STREAM_BUFFER_BYTES, StreamError};
    use crate::memory::GuestRam;
    use std::future::poll_fn;
    use std::time::Duration;
    use terra_network::{Client, Error};
    use terra_protocol::application::{
        GuestFrame, HostFrame, StreamDecoder, TcpOpenOptions, UdpRun,
    };
    use terra_protocol::network::{Open, TcpEvent};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{TcpListener, TcpStream, UdpSocket};
    use tokio_util::compat::{FuturesAsyncReadCompatExt as _, TokioAsyncReadCompatExt as _};

    const RAM_BYTES: u64 = 64 * 1024;

    async fn written(side: &GuestSide) -> usize {
        usize::try_from(side.wait_written().await.unwrap()).unwrap()
    }

    async fn connected_tcp() -> (GuestStream, TcpStream, Client) {
        let client = broker_client(vec![]);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (flow, accepted) = tokio::join!(
            client.open_tcp(address, TcpOpenOptions::default()),
            listener.accept()
        );
        (GuestStream::tcp(flow.unwrap()), accepted.unwrap().0, client)
    }

    fn range(offset: u64, len: u64) -> GuestRange {
        GuestRange { offset, len }
    }

    #[tokio::test]
    async fn upload_preserves_order_and_completes_after_finish() {
        bounded(async {
            let (stream, mut remote, client) = connected_tcp().await;
            let side = &stream.0;
            let ram = GuestRam::new(RAM_BYTES).unwrap();
            let bytes: Vec<u8> = (0..251).cycle().take(3 * STREAM_BUFFER_BYTES + 5).collect();
            let sending = async {
                let mut unconfirmed = 0;
                for chunk in bytes.chunks(40_000) {
                    while STREAM_BUFFER_BYTES - unconfirmed < chunk.len() {
                        unconfirmed -= written(side).await;
                    }
                    ram.memory().write(0, chunk).unwrap();
                    let first = chunk.len().min(1001) as u64;
                    let halves = [range(0, first), range(first, chunk.len() as u64 - first)];
                    let sources = ram.resolve_runs(&halves).unwrap();
                    side.write_from_guest(&sources).unwrap();
                    unconfirmed += chunk.len();
                }
                side.finish_write().await.unwrap();
                while unconfirmed != 0 {
                    unconfirmed -= written(side).await;
                }
            };
            let mut received = Vec::new();
            let ((), read) = tokio::join!(sending, remote.read_to_end(&mut received));
            read.unwrap();
            assert!(received == bytes);
            client.disconnect();
        })
        .await;
    }

    #[tokio::test]
    async fn a_finished_upload_refuses_more_guest_bytes() {
        bounded(async {
            let (stream, _remote, client) = connected_tcp().await;
            let side = &stream.0;
            let ram = GuestRam::new(RAM_BYTES).unwrap();
            side.finish_write().await.unwrap();
            let sources = ram.resolve_runs(&[range(0, RAM_BYTES)]).unwrap();
            assert_eq!(side.write_from_guest(&sources), Err(StreamError::Closed));
            client.disconnect();
        })
        .await;
    }

    /// What the guest received, and how the download ended.
    async fn receive_all(side: &GuestSide) -> (Vec<u8>, Result<(), StreamError>) {
        let ram = GuestRam::new(RAM_BYTES).unwrap();
        let targets = [range(5000, 997), range(100, 3)];
        let mut received = Vec::new();
        let receiving = async {
            while side.wait_readable().await? {
                let count = side.read_into_guest(&ram.resolve_runs(&targets).unwrap())?;
                let mut bytes = ram.memory().read(5000, 997).unwrap();
                bytes.extend(ram.memory().read(100, 3).unwrap());
                received.extend_from_slice(&bytes[..count]);
            }
            Ok(())
        };
        let end = receiving.await;
        (received, end)
    }

    #[tokio::test]
    async fn download_delivers_every_byte_then_ends_on_peer_fin() {
        bounded(async {
            let (stream, mut remote, client) = connected_tcp().await;
            let bytes: Vec<u8> = (0..253).cycle().take(200_003).collect();
            let sending = async {
                remote.write_all(&bytes).await.unwrap();
                remote.shutdown().await.unwrap();
            };
            let ((received, end), ()) = tokio::join!(receive_all(&stream.0), sending);
            assert!(received == bytes);
            assert_eq!(end, Ok(()));
            assert_eq!(stream.0.wait_readable().await, Ok(false));
            client.disconnect();
        })
        .await;
    }

    #[tokio::test]
    async fn a_reset_fails_the_download() {
        bounded(async {
            let (stream, remote, client) = connected_tcp().await;
            remote.set_zero_linger().unwrap();
            drop(remote);
            let received = receive_all(&stream.0).await;
            assert_eq!(received, (vec![], Err(StreamError::Stale)));
            client.disconnect();
        })
        .await;
    }

    #[tokio::test]
    async fn a_break_mid_download_delivers_what_arrived_then_fails() {
        bounded(async {
            let (stream, mut remote, client) = connected_tcp().await;
            let side = &stream.0;
            remote.write_all(&[7; 5000]).await.unwrap();
            assert_eq!(side.wait_readable().await, Ok(true));
            remote.set_zero_linger().unwrap();
            drop(remote);
            let (received, end) = receive_all(side).await;
            assert!(received == [7; 5000]);
            assert_eq!(end, Err(StreamError::Stale));
            assert_eq!(side.finish_write().await, Err(StreamError::Stale));
            client.disconnect();
        })
        .await;
    }

    /// A TCP stream whose peer sent up to `length` bytes and broke while the guest read nothing.
    async fn broken_with_unread_download(length: usize) -> (GuestStream, Client) {
        let (stream, mut remote, client) = connected_tcp().await;
        let bytes = vec![1; length];
        let sending = tokio::time::timeout(Duration::from_millis(200), remote.write_all(&bytes));
        assert_eq!(sending.await.is_err(), length > 10);
        assert_eq!(stream.0.wait_readable().await, Ok(true));
        remote.set_zero_linger().unwrap();
        drop(remote);
        tokio::time::sleep(Duration::from_millis(100)).await;
        (stream, client)
    }

    /// The unread download hides the broker's report, so the upload has to notice by itself.
    #[tokio::test]
    async fn a_break_while_the_guest_is_not_reading_fails_the_upload() {
        bounded(async {
            let (stream, client) = broken_with_unread_download(10).await;
            assert_eq!(stream.0.finish_write().await, Err(StreamError::Stale));
            assert_eq!(stream.0.wait_readable().await, Err(StreamError::Stale));
            client.disconnect();
        })
        .await;
    }

    /// Nothing polls the yamux stream behind an unread download, so only the failed write can end
    /// the wait.
    #[tokio::test]
    async fn a_failed_write_ends_a_wait_behind_an_unread_download() {
        bounded(async {
            let (stream, client) = broken_with_unread_download(10).await;
            let mut waiting = std::pin::pin!(stream.0.wait_written());
            assert!(futures_util::poll!(&mut waiting).is_pending());
            let ram = GuestRam::new(RAM_BYTES).unwrap();
            let runs = ram.resolve_runs(&[range(0, 1)]).unwrap();
            assert_eq!(stream.0.write_from_guest(&runs), Err(StreamError::Stale));
            assert_eq!(waiting.await, Err(StreamError::Stale));
            client.disconnect();
        })
        .await;
    }

    #[tokio::test]
    async fn a_break_behind_a_full_download_fails_both_directions_once_the_guest_reads() {
        bounded(async {
            let (stream, client) = broken_with_unread_download(32 << 20).await;
            let (finished, (received, end)) =
                tokio::join!(stream.0.finish_write(), receive_all(&stream.0));
            assert_eq!(finished, Err(StreamError::Stale));
            assert_eq!(end, Err(StreamError::Stale));
            assert!(received.len() >= terra_protocol::mux::MAX_STREAM_WINDOW_BYTES);
            client.disconnect();
        })
        .await;
    }

    #[tokio::test]
    async fn a_download_continues_after_the_guest_finished_its_upload() {
        bounded(async {
            let (stream, mut remote, client) = connected_tcp().await;
            let side = &stream.0;
            send_guest_bytes(side, b"request");
            side.finish_write().await.unwrap();
            let mut received = Vec::new();
            remote.read_to_end(&mut received).await.unwrap();
            assert_eq!(received, b"request");
            let reply = vec![3; 100_000];
            let replying = async {
                remote.write_all(&reply).await.unwrap();
                remote.shutdown().await.unwrap();
            };
            let ((received, end), ()) = tokio::join!(receive_all(side), replying);
            assert!(received == reply);
            assert_eq!(end, Ok(()));
            client.disconnect();
        })
        .await;
    }

    #[tokio::test]
    async fn an_upload_continues_after_the_peer_finished_the_download() {
        bounded(async {
            let (stream, mut remote, client) = connected_tcp().await;
            let side = &stream.0;
            remote.shutdown().await.unwrap();
            assert_eq!(receive_all(side).await, (vec![], Ok(())));
            side.write_from_guest(&[]).unwrap();
            send_guest_bytes(side, b"late");
            let mut received = Vec::new();
            let (finished, read) =
                tokio::join!(side.finish_write(), remote.read_to_end(&mut received));
            finished.unwrap();
            read.unwrap();
            assert_eq!(received, b"late");
            client.disconnect();
        })
        .await;
    }

    /// With the channel to the broker full, a guest write is refused at once instead of waiting,
    /// and every byte that was taken arrives.
    #[tokio::test]
    async fn a_full_channel_refuses_guest_bytes_and_loses_none() {
        bounded(async {
            let (stream, mut remote, client) = connected_tcp().await;
            let side = &stream.0;
            let ram = GuestRam::new(RAM_BYTES).unwrap();
            let mut taken = Vec::new();
            let is_stalled = loop {
                let chunk: Vec<u8> = (0..251)
                    .cycle()
                    .skip(taken.len() % 251)
                    .take(9000)
                    .collect();
                ram.memory().write(0, &chunk).unwrap();
                let sources = [range(0, 9000)];
                match side.write_from_guest(&ram.resolve_runs(&sources).unwrap()) {
                    Ok(()) => taken.extend(chunk),
                    refused => {
                        assert_eq!(refused, Err(StreamError::Full));
                        let written = side.wait_written();
                        if tokio::time::timeout(Duration::from_millis(300), written)
                            .await
                            .is_err()
                        {
                            break true;
                        }
                    }
                }
            };
            assert!(is_stalled && taken.len() > terra_protocol::mux::MAX_STREAM_WINDOW_BYTES);
            let mut received = Vec::new();
            let (finished, read) =
                tokio::join!(side.finish_write(), remote.read_to_end(&mut received));
            finished.unwrap();
            read.unwrap();
            assert!(received == taken);
            client.disconnect();
        })
        .await;
    }

    /// A TCP stream whose broker end the test drives by hand.
    async fn scripted_tcp() -> (GuestStream, TcpFlow, Client) {
        let (worker, endpoint) = tokio::io::duplex(1 << 20);
        let mut connection = yamux::Connection::new(
            endpoint.compat(),
            terra_network::broker_yamux_config(),
            yamux::Mode::Server,
        );
        let (accepted, mut streams) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(Ok(stream)) = poll_fn(|cx| connection.poll_next_inbound(cx)).await {
                let _ = accepted.send(stream);
            }
        });
        let client = Client::new(worker);
        let answering = async {
            let mut broker = streams.recv().await.unwrap().compat();
            terra_protocol::read_frame_async::<Open>(&mut broker)
                .await
                .unwrap();
            terra_protocol::write_frame_async(&mut broker, &Ok::<(), Error>(()))
                .await
                .unwrap();
            broker
        };
        let peer = "192.0.2.1:9".parse().unwrap();
        let (flow, broker) =
            tokio::join!(client.open_tcp(peer, TcpOpenOptions::default()), answering);
        (GuestStream::tcp(flow.unwrap()), broker, client)
    }

    /// The length in front of each tiny chunk also waits in the host, so it must hold back the
    /// guest, or the queue would grow without a limit.
    #[tokio::test]
    async fn tiny_writes_to_a_stalled_broker_fill_the_queue() {
        bounded(async {
            let (stream, mut broker, client) = scripted_tcp().await;
            let ram = GuestRam::new(RAM_BYTES).unwrap();
            let mut accepted = 0;
            loop {
                let runs = ram.resolve_runs(&[range(0, 1)]).unwrap();
                match stream.0.write_from_guest(&runs) {
                    Ok(()) => accepted += 1,
                    refused => {
                        assert_eq!(refused, Err(StreamError::Full));
                        let written = written(&stream.0);
                        if tokio::time::timeout(Duration::from_millis(300), written)
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
            let sent_chunks = terra_protocol::mux::MAX_STREAM_WINDOW_BYTES / 5;
            assert!(accepted <= sent_chunks + STREAM_BUFFER_BYTES, "{accepted}");
            let reading = async {
                for _ in 0..accepted {
                    assert_eq!(broker.read_u32_le().await.unwrap(), 1);
                    broker.read_u8().await.unwrap();
                }
                read_upload_end(&mut broker).await;
            };
            tokio::select! {
                _ = stream.0.finish_write() => panic!("finished without the broker's word"),
                () = reading => {}
            }
            client.disconnect();
        })
        .await;
    }

    async fn read_upload_end(broker: &mut TcpFlow) {
        assert_eq!(broker.read_u32_le().await.unwrap(), 0);
    }

    fn event_bytes(event: TcpEvent, data: &[u8]) -> Vec<u8> {
        let mut bytes = terra_protocol::encode_frame(&event).unwrap();
        bytes.extend_from_slice(data);
        bytes
    }

    /// Each write reaches the stream as its own packet, so every event and its data are cut
    /// between all of their bytes.
    #[tokio::test]
    async fn tcp_events_cut_between_any_bytes_deliver_only_the_data() {
        bounded(async {
            let (stream, mut broker, client) = scripted_tcp().await;
            let side = &stream.0;
            let whole = [
                event_bytes(TcpEvent::Data(3), b"abc"),
                event_bytes(TcpEvent::Data(200), &[9; 200]),
                event_bytes(TcpEvent::Eof, &[]),
            ]
            .concat();
            let answering = async {
                for byte in &whole {
                    broker.write_all(&[*byte]).await.unwrap();
                }
                read_upload_end(&mut broker).await;
                let shut_down = event_bytes(TcpEvent::WriteShutdown(Ok(())), &[]);
                broker.write_all(&shut_down).await.unwrap();
            };
            let receiving = async {
                let received = receive_all(side).await;
                assert_eq!(received, ([&b"abc"[..], &[9; 200]].concat(), Ok(())));
                side.finish_write().await.unwrap();
            };
            tokio::join!(answering, receiving);
            client.disconnect();
        })
        .await;
    }

    fn data(announced: usize, data: &[u8]) -> Vec<u8> {
        event_bytes(TcpEvent::Data(announced), data)
    }

    /// yamux ends a broken stream like a finished one, so only the broker's events tell them apart.
    #[tokio::test]
    async fn a_tcp_stream_without_its_closing_events_is_broken() {
        let eof = event_bytes(TcpEvent::Eof, &[]);
        for script in [vec![], data(4, b"ab"), data(2, b"ab"), eof.clone()] {
            bounded(async {
                let (stream, mut broker, client) = scripted_tcp().await;
                broker.write_all(&script).await.unwrap();
                drop(broker);
                let (received, end) = receive_all(&stream.0).await;
                assert!(script.ends_with(&received), "{script:?}: {received:?}");
                // The break may show before or after the guest saw the reported end.
                assert!(end.is_err() || script == eof, "{script:?}");
                let finished = stream.0.finish_write().await;
                assert_eq!(finished, Err(StreamError::Stale), "{script:?}");
                client.disconnect();
            })
            .await;
        }
        for event in [TcpEvent::WriteShutdown(Err(Error::Io)), TcpEvent::Eof] {
            bounded(async {
                let (stream, mut broker, client) = scripted_tcp().await;
                let answering = async {
                    read_upload_end(&mut broker).await;
                    broker.write_all(&event_bytes(event, &[])).await.unwrap();
                    drop(broker);
                };
                let (finished, ()) = tokio::join!(stream.0.finish_write(), answering);
                assert_eq!(finished, Err(StreamError::Stale), "{event:?}");
                client.disconnect();
            })
            .await;
        }
    }

    /// The broker keeps its end open, so nothing but the event itself can fail the stream.
    #[tokio::test]
    async fn an_event_that_is_malformed_or_out_of_order_fails_the_stream() {
        let eof = || event_bytes(TcpEvent::Eof, &[]);
        for script in [
            event_bytes(TcpEvent::Failed(Error::ConnectionReset), &[]),
            event_bytes(TcpEvent::WriteShutdown(Ok(())), &[]),
            data(0, &[]),
            data(terra_protocol::network::MAX_NETWORK_CHUNK_BYTES + 1, b"a"),
            data(usize::MAX, b"a"),
            [eof(), eof()].concat(),
            [eof(), data(1, b"a")].concat(),
            u32::MAX.to_le_bytes().to_vec(),
            vec![1, 0, 0, 0, 0xee],
        ] {
            bounded(async {
                let (stream, mut broker, client) = scripted_tcp().await;
                broker.write_all(&script).await.unwrap();
                let received = receive_all(&stream.0).await;
                assert_eq!(received, (vec![], Err(StreamError::Stale)), "{script:?}");
                client.disconnect();
            })
            .await;
        }
    }

    /// The guest's read takes the last data and the broker's next events at once.
    #[tokio::test]
    async fn a_failure_right_behind_data_and_eof_is_no_clean_end() {
        bounded(async {
            let (stream, mut broker, client) = scripted_tcp().await;
            let failed = TcpEvent::Failed(Error::ConnectionReset);
            for packet in [
                data(3, b"abc"),
                event_bytes(TcpEvent::Eof, &[]),
                event_bytes(failed, &[]),
            ] {
                broker.write_all(&packet).await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            let received = receive_all(&stream.0).await;
            assert_eq!(received, (b"abc".to_vec(), Err(StreamError::Stale)));
            client.disconnect();
        })
        .await;
    }

    #[tokio::test]
    async fn a_break_after_a_delivered_upload_still_fails_the_download() {
        bounded(async {
            let (stream, mut broker, client) = scripted_tcp().await;
            let side = &stream.0;
            let answering = async {
                read_upload_end(&mut broker).await;
                let shut_down = event_bytes(TcpEvent::WriteShutdown(Ok(())), &[]);
                broker.write_all(&shut_down).await.unwrap();
            };
            let (finished, ()) = tokio::join!(side.finish_write(), answering);
            finished.unwrap();
            drop(broker);
            assert_eq!(side.wait_readable().await, Err(StreamError::Stale));
            client.disconnect();
        })
        .await;
    }

    /// The broker stops reading a flow whose download is full, so an upload could never finish
    /// while the guest keeps an unread download open.
    #[tokio::test]
    async fn closing_an_unread_download_lets_the_upload_finish() {
        bounded(async {
            let (stream, remote, client) = connected_tcp().await;
            let side = &stream.0;
            let (mut reading, mut writing) = remote.into_split();
            let flooding = tokio::spawn(async move {
                let _ = writing.write_all(&vec![1; 32 << 20]).await;
            });
            assert_eq!(side.wait_readable().await, Ok(true));
            tokio::time::sleep(Duration::from_millis(200)).await;
            side.close_read();
            side.finish_write().await.unwrap();
            assert_eq!(side.wait_readable().await, Ok(false));
            let mut received = Vec::new();
            reading.read_to_end(&mut received).await.unwrap();
            flooding.abort();
            client.disconnect();
        })
        .await;
    }

    #[tokio::test]
    async fn dropping_the_stream_cancels_a_blocked_upload_and_ends_the_connection() {
        bounded(async {
            let (stream, mut remote, client) = connected_tcp().await;
            let side = Arc::clone(&stream.0);
            let ram = GuestRam::new(RAM_BYTES).unwrap();
            let filling = async {
                loop {
                    let guest = ram.resolve_runs(&[range(0, RAM_BYTES)]).unwrap();
                    match side.write_from_guest(&guest) {
                        Err(StreamError::Full) => drop(side.wait_written().await?),
                        queued => queued?,
                    }
                }
            };
            tokio::pin!(filling);
            let stalled: Result<Result<(), StreamError>, _> =
                tokio::time::timeout(Duration::from_millis(300), &mut filling).await;
            assert!(stalled.is_err(), "the unread peer blocks the upload");
            drop(stream);
            assert_eq!(filling.await, Err(StreamError::Stale));
            let mut sink = Vec::new();
            let _ = remote.read_to_end(&mut sink).await;
            client.disconnect();
        })
        .await;
    }

    async fn opened_udp() -> (GuestStream, UdpSocket, Client) {
        let client = broker_client(vec![]);
        let flow = client.open_udp().await.unwrap();
        let stream = GuestStream::udp(flow, DenialDiagnostics::default());
        (
            stream,
            UdpSocket::bind("127.0.0.1:0").await.unwrap(),
            client,
        )
    }

    fn send_guest_bytes(side: &GuestSide, bytes: &[u8]) {
        let ram = GuestRam::new(RAM_BYTES).unwrap();
        ram.memory().write(0, bytes).unwrap();
        let sources = [range(0, bytes.len() as u64)];
        side.write_from_guest(&ram.resolve_runs(&sources).unwrap())
            .unwrap();
    }

    /// A guest that sends and closes at once loses nothing: the write finishes only after the
    /// broker sent every datagram.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_finished_udp_stream_has_sent_every_datagram() {
        bounded(async {
            let (stream, socket, client) = opened_udp().await;
            let socket = socket.into_std().unwrap();
            let side = &stream.0;
            for index in 0..20 {
                let datagram = GuestFrame::UdpSend(UdpRun {
                    peer: socket.local_addr().unwrap(),
                    segment: 0,
                    bytes: vec![index; 1000],
                });
                send_guest_bytes(side, &datagram.encode().unwrap());
            }
            side.finish_write().await.unwrap();
            for index in 0..20 {
                let mut bytes = [0; 1001];
                let (length, _) = socket.recv_from(&mut bytes).unwrap();
                assert_eq!(bytes[..length], [index; 1000]);
            }
            assert_eq!(side.wait_readable().await, Ok(false));
            client.disconnect();
        })
        .await;
    }

    #[tokio::test]
    async fn a_udp_stream_the_broker_ends_first_is_lost() {
        bounded(async {
            let (stream, _socket, client) = opened_udp().await;
            let side = &stream.0;
            send_guest_bytes(side, &[0xff; 40]);
            assert_eq!(side.wait_readable().await, Err(StreamError::Stale));
            assert!(side.finish_write().await.is_err());
            assert!(client.is_available());
            client.disconnect();
        })
        .await;
    }

    fn datagrams(peer: std::net::SocketAddr, bytes: Vec<u8>, segment: u16) -> Vec<u8> {
        let run = UdpRun {
            peer,
            segment,
            bytes,
        };
        GuestFrame::UdpSend(run).encode().unwrap()
    }

    /// Current-thread, so the broker reads nothing while the test does not wait.
    #[tokio::test]
    async fn udp_writes_past_the_buffer_are_refused_without_blocking() {
        bounded(async {
            let (stream, socket, client) = opened_udp().await;
            let side = &stream.0;
            let ram = GuestRam::new(RAM_BYTES).unwrap();
            let frame = datagrams(socket.local_addr().unwrap(), vec![1; 16 << 10], 1024);
            ram.memory().write(0, &frame).unwrap();
            let sources = [range(0, frame.len() as u64)];
            let sources = ram.resolve_runs(&sources).unwrap();
            let refusal = (0..1000).find_map(|_| side.write_from_guest(&sources).err());
            assert_eq!(refusal, Some(StreamError::Full));
            while side.write_from_guest(&sources) == Err(StreamError::Full) {
                assert_ne!(written(side).await, 0);
            }
            client.disconnect();
        })
        .await;
    }

    /// The replies exceed yamux's 256 KiB receive window, so reading them must return credit.
    #[tokio::test]
    async fn udp_datagrams_cross_both_ways_in_order_until_the_guest_finishes() {
        bounded(async {
            let (stream, socket, client) = opened_udp().await;
            let side = &stream.0;
            let peer = socket.local_addr().unwrap();
            let sent: Vec<Vec<u8>> = (0..100).map(|index| vec![index; 4000]).collect();
            assert!(sent.len() * 4000 > terra_protocol::mux::MAX_STREAM_WINDOW_BYTES);
            let echoing = async {
                let mut bytes = [0; 4001];
                for datagram in &sent {
                    send_guest_bytes(side, &datagrams(peer, datagram.clone(), 0));
                    let (length, from) = socket.recv_from(&mut bytes).await.unwrap();
                    socket.send_to(&bytes[..length], from).await.unwrap();
                }
            };
            let receiving = async {
                let ram = GuestRam::new(RAM_BYTES).unwrap();
                let targets = [range(5000, 997), range(100, 3)];
                let mut frames = StreamDecoder::default();
                let mut received = Vec::new();
                while received.len() < sent.len() * 4000 {
                    assert!(side.wait_readable().await.unwrap());
                    let count = side
                        .read_into_guest(&ram.resolve_runs(&targets).unwrap())
                        .unwrap();
                    let mut bytes = ram.memory().read(5000, 997).unwrap();
                    bytes.extend(ram.memory().read(100, 3).unwrap());
                    let mut bytes = &bytes[..count];
                    while !bytes.is_empty() {
                        let buffer = frames.read_buffer();
                        let length = buffer.len().min(bytes.len());
                        buffer[..length].copy_from_slice(&bytes[..length]);
                        frames.commit(length);
                        bytes = &bytes[length..];
                        while let Some(frame) = frames.next_frame::<HostFrame<&[u8]>>().unwrap() {
                            let HostFrame::UdpDatagram(run) = frame else {
                                panic!("unexpected frame: {frame:?}");
                            };
                            received.extend_from_slice(run.bytes);
                        }
                    }
                }
                received
            };
            let ((), received) = tokio::join!(echoing, receiving);
            assert!(received == sent.concat());
            side.finish_write().await.unwrap();
            assert_eq!(side.wait_readable().await, Ok(false));
            client.disconnect();
        })
        .await;
    }

    #[tokio::test]
    async fn closing_an_unread_udp_download_lets_the_upload_finish() {
        bounded(async {
            let (stream, socket, client) = opened_udp().await;
            let side = &stream.0;
            let peer = socket.local_addr().unwrap();
            send_guest_bytes(side, &datagrams(peer, vec![1], 0));
            let (_, from) = socket.recv_from(&mut [0; 1]).await.unwrap();
            let flooding = tokio::spawn(async move {
                loop {
                    let _ = socket.send_to(&[2; 4000], from).await;
                    tokio::time::sleep(Duration::from_micros(100)).await;
                }
            });
            assert_eq!(side.wait_readable().await, Ok(true));
            tokio::time::sleep(Duration::from_millis(200)).await;
            side.close_read();
            assert_eq!(side.wait_readable().await, Ok(false));
            side.finish_write().await.unwrap();
            flooding.abort();
            client.disconnect();
        })
        .await;
    }

    #[tokio::test]
    async fn a_finished_udp_stream_refuses_more_guest_bytes() {
        bounded(async {
            let (stream, _socket, client) = opened_udp().await;
            let side = &stream.0;
            let ram = GuestRam::new(RAM_BYTES).unwrap();
            let sources = [range(0, 8)];
            let sources = ram.resolve_runs(&sources).unwrap();
            side.finish_write().await.unwrap();
            assert_eq!(side.write_from_guest(&sources), Err(StreamError::Closed));
            client.disconnect();
        })
        .await;
    }

    #[tokio::test]
    async fn dropping_a_udp_stream_ends_pending_waits() {
        bounded(async {
            let (stream, _socket, client) = opened_udp().await;
            let side = Arc::clone(&stream.0);
            let mut readable = std::pin::pin!(side.wait_readable());
            let mut sent = std::pin::pin!(side.wait_written());
            assert!(futures_util::poll!(&mut readable).is_pending());
            assert!(futures_util::poll!(&mut sent).is_pending());
            drop(stream);
            assert_eq!(readable.await, Err(StreamError::Stale));
            assert_eq!(sent.await, Err(StreamError::Stale));
            client.disconnect();
        })
        .await;
    }

    /// The broker's reset arrives while no wait polls the stream, so only the check before the
    /// close can tell it from a finished upload.
    #[tokio::test]
    async fn a_udp_stream_reset_unnoticed_is_not_delivered() {
        bounded(async {
            let (stream, _socket, client) = opened_udp().await;
            let side = &stream.0;
            send_guest_bytes(side, &[0xff; 40]);
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(side.finish_write().await, Err(StreamError::Stale));
            client.disconnect();
        })
        .await;
    }

    #[tokio::test]
    async fn a_denied_datagram_is_reported_even_when_the_guest_stopped_receiving() {
        bounded(async {
            let client = broker_client(vec![]);
            let denials = DenialDiagnostics::default();
            let stream = GuestStream::udp(client.open_udp().await.unwrap(), denials.clone());
            let side = &stream.0;
            side.close_read();
            let blocked = "192.0.2.1:9".parse().unwrap();
            send_guest_bytes(side, &datagrams(blocked, vec![1], 0));
            assert_eq!(written(side).await, 33);
            let reported = async {
                while emitted_denials(&denials) == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            tokio::select! {
                () = reported => {}
                sent = side.wait_written() => panic!("nothing more was written: {sent:?}"),
            }
            assert_eq!(emitted_denials(&denials), 1);
            side.finish_write().await.unwrap();
            client.disconnect();
        })
        .await;
    }

    /// A UDP stream with one reply received from the broker and not yet read by the guest.
    async fn udp_with_held_reply() -> (GuestStream, Client) {
        let (stream, socket, client) = opened_udp().await;
        let side = &stream.0;
        send_guest_bytes(side, &datagrams(socket.local_addr().unwrap(), vec![1], 0));
        assert_ne!(written(side).await, 0);
        let (_, from) = socket.recv_from(&mut [0; 1]).await.unwrap();
        socket.send_to(&[2], from).await.unwrap();
        assert_eq!(side.wait_readable().await, Ok(true));
        (stream, client)
    }

    /// No wait polls the stream for packets while one is held, so only the reading that reaches
    /// the broker's end can wake the upload that waits for it.
    #[tokio::test]
    async fn reading_the_last_reply_completes_a_waiting_finish() {
        bounded(async {
            let (stream, client) = udp_with_held_reply().await;
            let side = &stream.0;
            let mut finishing = std::pin::pin!(side.finish_write());
            assert!(futures_util::poll!(&mut finishing).is_pending());
            tokio::time::sleep(Duration::from_millis(200)).await;
            let ram = GuestRam::new(RAM_BYTES).unwrap();
            let targets = [range(0, RAM_BYTES)];
            let count = side.read_into_guest(&ram.resolve_runs(&targets).unwrap());
            assert_ne!(count, Ok(0));
            assert_eq!(finishing.await, Ok(()));
            client.disconnect();
        })
        .await;
    }

    #[tokio::test]
    async fn dropping_a_udp_stream_with_an_unread_reply_ends_a_pending_wait() {
        bounded(async {
            let (stream, client) = udp_with_held_reply().await;
            let side = Arc::clone(&stream.0);
            let mut sent = std::pin::pin!(side.wait_written());
            assert!(futures_util::poll!(&mut sent).is_pending());
            drop(stream);
            assert_eq!(sent.await, Err(StreamError::Stale));
            client.disconnect();
        })
        .await;
    }

    #[tokio::test]
    async fn udp_waits_resolve_on_a_later_write_and_close_read() {
        bounded(async {
            let (stream, socket, client) = opened_udp().await;
            let side = &stream.0;
            let mut sent = std::pin::pin!(side.wait_written());
            assert!(futures_util::poll!(&mut sent).is_pending());
            send_guest_bytes(side, &datagrams(socket.local_addr().unwrap(), vec![1], 0));
            assert_eq!(sent.await, Ok(33));
            let mut readable = std::pin::pin!(side.wait_readable());
            assert!(futures_util::poll!(&mut readable).is_pending());
            side.close_read();
            assert_eq!(readable.await, Ok(false));
            client.disconnect();
        })
        .await;
    }
}
