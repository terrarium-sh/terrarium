//! Carries one UDP socket's datagram frames between the broker and the host side of a guest stream.

use super::host::{Denial, DenialDiagnostics};
use crate::component::vsock::CONNECTION_NUMBER;
use crate::component::vsock::streams::{STREAM_BUFFER_BYTES, StreamEndpoint, StreamError};
use terra_network::{Error, UdpFlow};
use terra_protocol::application::{HostFrame, StreamDecoder};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, ReadHalf, WriteHalf};
use tokio_util::sync::CancellationToken;

/// Relays until the broker ends the flow, which is a failure unless the guest closed first.
/// `delivered` is cancelled once the broker has sent every guest datagram.
pub(crate) async fn relay(
    flow: UdpFlow,
    mut endpoint: StreamEndpoint,
    delivered: CancellationToken,
    denials: DenialDiagnostics,
) {
    let (from_broker, to_broker) = tokio::io::split(flow);
    tokio::select! {
        () = endpoint.wait_disconnected(CONNECTION_NUMBER) => return,
        _ = receive_for_guest(from_broker, endpoint.clone(), &denials) => {}
        Err(_) = send_guest_frames(to_broker, endpoint.clone()) => {}
    }
    if endpoint.try_read(CONNECTION_NUMBER, 1) == Err(StreamError::Closed) {
        endpoint.close(CONNECTION_NUMBER);
        delivered.cancel();
    } else {
        endpoint.disconnect(CONNECTION_NUMBER);
    }
}

async fn send_guest_frames(
    mut broker: WriteHalf<UdpFlow>,
    mut endpoint: StreamEndpoint,
) -> std::io::Result<()> {
    while let Ok(bytes) = endpoint.read(CONNECTION_NUMBER, STREAM_BUFFER_BYTES).await {
        broker.write_all(&bytes).await?;
    }
    broker.shutdown().await
}

/// Keeps reading after the guest stopped, so that the broker can finish.
async fn receive_for_guest(
    mut broker: ReadHalf<UdpFlow>,
    mut endpoint: StreamEndpoint,
    denials: &DenialDiagnostics,
) -> std::io::Result<()> {
    let mut frames = StreamDecoder::default();
    let mut is_guest_reading = true;
    loop {
        while let Some((frame, encoded)) =
            frames.next_encoded_frame().map_err(std::io::Error::other)?
        {
            if let HostFrame::UdpError {
                peer,
                error: Error::AccessDenied,
            } = frame
            {
                denials.report(&peer.to_string(), Denial::Access);
            }
            is_guest_reading =
                is_guest_reading && endpoint.write_all(CONNECTION_NUMBER, encoded).await.is_ok();
        }
        match broker.read(frames.read_buffer()).await? {
            0 => return Ok(()),
            count => frames.commit(count),
        }
    }
}
