//! The bound on the bytes a stream queues for its peer.
use super::{STREAM_BUFFER_BYTES, admitted_bytes};

/// For any queue and any offer, the admitted bytes are offered ones that keep the queue within the
/// stream buffer, and all of them when they fit.
#[kani::proof]
#[kani::unwind(2)]
fn a_queue_never_takes_more_than_the_stream_buffer() {
    let (queued, offered): (usize, usize) = kani::any();
    let admitted = admitted_bytes(queued, offered);
    assert!(admitted <= offered);
    let room = STREAM_BUFFER_BYTES.saturating_sub(queued);
    assert!(admitted <= room);
    assert!(admitted == offered || admitted == room);
    kani::cover!(offered != 0 && admitted == offered, "all of it fits");
    kani::cover!(admitted != 0 && admitted < offered, "part of it fits");
    kani::cover!(
        queued > STREAM_BUFFER_BYTES && admitted == 0,
        "an overfull queue"
    );
}
