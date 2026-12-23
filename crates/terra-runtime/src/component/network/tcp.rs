//! Carries one broker TCP flow over the host side of a guest stream.

use crate::component::vsock::CONNECTION_NUMBER;
use crate::component::vsock::streams::{STREAM_BUFFER_BYTES, StreamEndpoint, StreamError};
use futures_util::future::try_join;
use terra_network::{Error, TcpDownload, TcpFlow, TcpUpload};
use tokio_util::sync::CancellationToken;

const _: () = assert!(terra_protocol::vsock::FLOW_UPSTREAM_BYTES as usize <= STREAM_BUFFER_BYTES);

/// Relays until both directions ended, or resets the flow once either side fails. `delivered` is
/// cancelled when the network peer has every guest byte.
pub(crate) async fn relay(flow: TcpFlow, endpoint: StreamEndpoint, delivered: CancellationToken) {
    let (upload, download) = flow.split();
    let relayed = tokio::select! {
        biased;
        () = endpoint.wait_disconnected(CONNECTION_NUMBER) => Err(Error::Closed),
        relayed = try_join(
            send_guest_bytes(upload, endpoint.clone(), delivered),
            receive_for_guest(download, endpoint.clone()),
        ) => relayed,
    };
    if relayed.is_err() {
        endpoint.disconnect(CONNECTION_NUMBER);
    }
}

async fn send_guest_bytes(
    mut upload: TcpUpload,
    mut endpoint: StreamEndpoint,
    delivered: CancellationToken,
) -> Result<(), Error> {
    loop {
        let queued = tokio::select! {
            queued = endpoint.read(CONNECTION_NUMBER, STREAM_BUFFER_BYTES) => queued,
            error = upload.wait_failed() => return Err(error),
        };
        match queued {
            Ok(bytes) => upload.write(&bytes).await?,
            Err(StreamError::Closed) => break,
            Err(StreamError::Stale | StreamError::Full) => return Err(Error::Closed),
        }
    }
    upload.finish().await?;
    delivered.cancel();
    Ok(())
}

/// Ends early, without an error, once the guest stopped reading.
async fn receive_for_guest(
    mut download: TcpDownload,
    mut endpoint: StreamEndpoint,
) -> Result<(), Error> {
    while let Some(bytes) = download.next().await {
        if endpoint
            .write_all(CONNECTION_NUMBER, &bytes?)
            .await
            .is_err()
        {
            break;
        }
    }
    endpoint.close(CONNECTION_NUMBER);
    Ok(())
}
