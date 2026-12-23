//! The host side of each byte stream between guest RAM and a host peer.

use super::VsockHost;
use super::bindings::terra::network::byte_stream;
use super::streams::StreamEndpoint;
use crate::component::bindings::memory::GuestRange;
use crate::component::network::{DenialDiagnostics, tcp, udp};
use std::sync::Arc;
use terra_network::{TcpFlow, UdpFlow};
use tokio_util::sync::CancellationToken;
use wasmtime::component::{Accessor, HasSelf, Resource};
use wasmtime_wasi::WasiView as _;

/// The only connection that a flow's pipe ever carries.
pub(crate) const CONNECTION_NUMBER: u64 = 1;

/// Dropping it ends the stream and every wait on it.
pub struct GuestStream(Arc<GuestSide>);

struct GuestSide {
    endpoint: StreamEndpoint,
    connection_number: u64,
    /// Cancelled once nothing is left to wait for after the guest's last byte was queued.
    delivered: CancellationToken,
}

impl GuestStream {
    pub(crate) fn tcp(flow: TcpFlow) -> Self {
        Self::relayed(|peer, delivered| tcp::relay(flow, peer, delivered))
    }

    pub(crate) fn udp(flow: UdpFlow, denials: DenialDiagnostics) -> Self {
        Self::relayed(|peer, delivered| udp::relay(flow, peer, delivered, denials))
    }

    fn relayed<R: Future<Output = ()> + Send + 'static>(
        relay: impl FnOnce(StreamEndpoint, CancellationToken) -> R,
    ) -> Self {
        let (mut endpoint, peer) = StreamEndpoint::pair();
        let connected = endpoint.connect(CONNECTION_NUMBER);
        debug_assert!(connected.is_ok(), "a new pipe takes its first connection");
        let delivered = CancellationToken::new();
        tokio::spawn(relay(peer, delivered.clone()));
        Self(Arc::new(GuestSide {
            endpoint,
            connection_number: CONNECTION_NUMBER,
            delivered,
        }))
    }

    /// The host's agent component, on the numbered connection.
    pub(super) fn agent(endpoint: StreamEndpoint, connection_number: u64) -> Self {
        let delivered = CancellationToken::new();
        delivered.cancel();
        Self(Arc::new(GuestSide {
            endpoint,
            connection_number,
            delivered,
        }))
    }
}

impl Drop for GuestStream {
    fn drop(&mut self) {
        self.0.endpoint.disconnect(self.0.connection_number);
    }
}

impl GuestSide {
    async fn finish_write(&self) -> Result<(), ()> {
        self.endpoint.close(self.connection_number);
        tokio::select! {
            biased;
            () = self.delivered.cancelled() => Ok(()),
            () = self.endpoint.wait_disconnected(self.connection_number) => Err(()),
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
        side.endpoint
            .write_from_guest(side.connection_number, &sources)
            .map_err(drop)
    }

    fn read_into_guest(
        &mut self,
        stream: Resource<GuestStream>,
        targets: Vec<GuestRange>,
    ) -> Result<u64, ()> {
        let side = self.side(&stream)?;
        let targets = self.context.guest_ram().resolve_runs(&targets).ok_or(())?;
        side.endpoint
            .read_into_guest(side.connection_number, &targets)
            .map(|count| count as u64)
            .map_err(drop)
    }

    fn close_read(&mut self, stream: Resource<GuestStream>) {
        if let Ok(side) = self.side(&stream) {
            side.endpoint.stop_input(side.connection_number);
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
        let written = side.endpoint.wait_written(side.connection_number).await;
        written.map_err(drop)
    }

    async fn finish_write(
        accessor: &Accessor<T, Self>,
        stream: Resource<GuestStream>,
    ) -> Result<(), ()> {
        waiting_side(accessor, &stream)?.finish_write().await
    }

    async fn wait_readable(
        accessor: &Accessor<T, Self>,
        stream: Resource<GuestStream>,
    ) -> Result<bool, ()> {
        let side = waiting_side(accessor, &stream)?;
        let readable = side.endpoint.wait_readable(side.connection_number).await;
        readable.map_err(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::network::broker_linker::tests::{bounded, broker_client};
    use crate::component::vsock::streams::{STREAM_BUFFER_BYTES, StreamError};
    use crate::memory::GuestRam;
    use std::time::Duration;
    use terra_network::Client;
    use terra_protocol::application::{GuestFrame, TcpOpenOptions, UdpRun};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{TcpListener, TcpStream, UdpSocket};

    const RAM_BYTES: u64 = 64 * 1024;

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

    async fn wait_written(side: &GuestSide) -> Result<usize, StreamError> {
        let written = side.endpoint.wait_written(side.connection_number).await?;
        Ok(usize::try_from(written).unwrap())
    }

    async fn wait_readable(side: &GuestSide) -> Result<bool, StreamError> {
        side.endpoint.wait_readable(side.connection_number).await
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
                        unconfirmed -= wait_written(side).await.unwrap();
                    }
                    ram.memory().write(0, chunk).unwrap();
                    let first = chunk.len().min(1001) as u64;
                    let halves = [range(0, first), range(first, chunk.len() as u64 - first)];
                    let sources = ram.resolve_runs(&halves).unwrap();
                    side.endpoint
                        .write_from_guest(side.connection_number, &sources)
                        .unwrap();
                    unconfirmed += chunk.len();
                }
                side.finish_write().await.unwrap();
                while unconfirmed != 0 {
                    unconfirmed -= wait_written(side).await.unwrap();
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
            assert_eq!(
                side.endpoint
                    .write_from_guest(side.connection_number, &sources),
                Err(StreamError::Closed)
            );
            client.disconnect();
        })
        .await;
    }

    async fn receive_all(side: &GuestSide) -> Result<Vec<u8>, StreamError> {
        let ram = GuestRam::new(RAM_BYTES).unwrap();
        let targets = [range(5000, 997), range(100, 3)];
        let mut received = Vec::new();
        while wait_readable(side).await? {
            let count = side
                .endpoint
                .read_into_guest(side.connection_number, &ram.resolve_runs(&targets).unwrap())?;
            let mut bytes = ram.memory().read(5000, 997).unwrap();
            bytes.extend(ram.memory().read(100, 3).unwrap());
            received.extend_from_slice(&bytes[..count]);
        }
        Ok(received)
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
            let (received, ()) = tokio::join!(receive_all(&stream.0), sending);
            assert!(received.unwrap() == bytes);
            assert_eq!(wait_readable(&stream.0).await, Ok(false));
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
            assert_eq!(receive_all(&stream.0).await, Err(StreamError::Stale));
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
            assert_eq!(wait_readable(side).await, Ok(true));
            tokio::time::sleep(Duration::from_millis(200)).await;
            side.endpoint.stop_input(side.connection_number);
            side.finish_write().await.unwrap();
            assert_eq!(wait_readable(side).await, Ok(false));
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
                    match side
                        .endpoint
                        .write_from_guest(side.connection_number, &guest)
                    {
                        Err(StreamError::Full) => drop(wait_written(&side).await?),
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
        side.endpoint
            .write_from_guest(side.connection_number, &ram.resolve_runs(&sources).unwrap())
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
            assert_eq!(wait_readable(side).await, Ok(false));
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
            assert_eq!(wait_readable(side).await, Err(StreamError::Stale));
            assert!(side.finish_write().await.is_err());
            assert!(client.is_available());
            client.disconnect();
        })
        .await;
    }
}
