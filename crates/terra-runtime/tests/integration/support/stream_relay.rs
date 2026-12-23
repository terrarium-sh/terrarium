use std::pin::Pin;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::task::{Context, Poll};

use futures_util::FutureExt as _;
use tokio::sync::oneshot;
use wasmtime::StoreContextMut;
use wasmtime::component::{Destination, StreamProducer, StreamResult, VecBuffer};

/// Sets its flag when dropped, so a test sees when a stream released its source.
struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

pub struct DelayedBytes {
    receiver: Option<oneshot::Receiver<Vec<u8>>>,
    _dropped: DropFlag,
}

/// Yields the bytes once `receiver` delivers them, then ends; `dropped` is set when the stream is dropped.
pub fn delayed_bytes(
    receiver: oneshot::Receiver<Vec<u8>>,
    dropped: Arc<AtomicBool>,
) -> DelayedBytes {
    DelayedBytes {
        receiver: Some(receiver),
        _dropped: DropFlag(dropped),
    }
}

impl<D> StreamProducer<D> for DelayedBytes {
    type Item = u8;
    type Buffer = VecBuffer<u8>;

    fn poll_produce<'a>(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        _: StoreContextMut<'a, D>,
        mut destination: Destination<'a, u8, Self::Buffer>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let received = self
            .receiver
            .as_mut()
            .map(|receiver| receiver.poll_unpin(context));
        Poll::Ready(Ok(match received {
            Some(Poll::Pending) if finish => StreamResult::Cancelled,
            Some(Poll::Pending) => return Poll::Pending,
            Some(Poll::Ready(Ok(bytes))) => {
                self.receiver = None;
                destination.set_buffer(bytes.into());
                StreamResult::Completed
            }
            Some(Poll::Ready(Err(_))) | None => StreamResult::Dropped,
        }))
    }
}
