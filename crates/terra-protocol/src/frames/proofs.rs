use super::{Message, frame_payload_len};
use crate::FileReply;

/// The refusal's text is not what is proved.
fn oversized_frame_model(_: usize, _: usize) -> std::io::Error {
    std::io::ErrorKind::InvalidData.into()
}

/// A frame's declared payload length is accepted only up to its message's limit, and then as
/// declared, so a reader allocates at most that limit for any prefix a peer sends.
#[kani::proof]
#[kani::stub(super::oversized_frame, oversized_frame_model)]
#[kani::unwind(2)]
fn a_declared_length_is_accepted_only_within_the_message_limit() {
    let prefix: [u8; 4] = kani::any();
    let declared = u32::from_le_bytes(prefix) as usize;
    let accepted = frame_payload_len::<FileReply>(prefix);
    assert!(accepted.is_ok() == (declared <= FileReply::MAX_PAYLOAD_BYTES));
    if let Ok(length) = accepted {
        assert!(length == declared);
    }
    kani::cover!(declared == FileReply::MAX_PAYLOAD_BYTES && accepted.is_ok());
    kani::cover!(declared == FileReply::MAX_PAYLOAD_BYTES + 1 && accepted.is_err());
}
