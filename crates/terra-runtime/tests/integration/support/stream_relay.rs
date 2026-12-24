use std::pin::Pin;
use std::task::{Context, Poll};

use futures_util::FutureExt as _;
use tokio::sync::oneshot;
use wasmtime::StoreContextMut;
use wasmtime::component::{Destination, StreamProducer, StreamResult, VecBuffer};

pub struct DelayedBytes {
    receiver: Option<oneshot::Receiver<Vec<u8>>>,
}

/// Yields the bytes once `receiver` delivers them, then ends.
pub fn delayed_bytes(receiver: oneshot::Receiver<Vec<u8>>) -> DelayedBytes {
    DelayedBytes {
        receiver: Some(receiver),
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
