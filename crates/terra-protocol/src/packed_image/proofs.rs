//! `PackedImage::read_at` over images of up to two chunks of up to two bytes, built the way
//! `parse` leaves them. Kani checks every index and every arithmetic step; the LZ4 decoder is a
//! model that asserts it gets a block inside the payload and a chunk-sized output.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

impl PackedImage<'static> {
    /// An image of `image_bytes` with no blocks, for proofs of callers that stub `read_at`.
    #[must_use]
    pub fn without_blocks(image_bytes: u64) -> Self {
        PackedImage {
            image_bytes,
            chunk_bytes: 1,
            blocks: Vec::new(),
            payload: &[],
            cached_index: None,
            cached_bytes: Vec::new(),
        }
    }
}

const MAX_CHUNK_BYTES: usize = 2;
const MAX_CHUNKS: usize = 2;
const PAYLOAD: [u8; 4] = [0; 4];
const LONGEST_READ: usize = 3;

static CHUNK_BYTES: AtomicUsize = AtomicUsize::new(0);
static DECODES: AtomicUsize = AtomicUsize::new(0);

fn decode_block_model(block: &[u8], out: &mut [u8]) -> io::Result<()> {
    assert!(
        block.len() <= PAYLOAD.len(),
        "a decode gets a block inside the payload"
    );
    assert!(
        !out.is_empty() && out.len() <= CHUNK_BYTES.load(Ordering::Relaxed),
        "a decode fills at most one chunk"
    );
    DECODES.fetch_add(1, Ordering::Relaxed);
    if kani::any() {
        Ok(())
    } else {
        Err(invalid_data_error("model"))
    }
}

/// An image as `parse` builds it: one block per chunk, each inside the payload, and a last chunk
/// that is at least one byte.
fn parsed_image() -> PackedImage<'static> {
    let chunk_bytes = kani::any_where(|bytes: &usize| (1..=MAX_CHUNK_BYTES).contains(bytes));
    let chunks = kani::any_where(|chunks: &usize| (1..=MAX_CHUNKS).contains(chunks));
    let image_bytes = kani::any_where(|bytes: &u64| {
        *bytes > ((chunks - 1) * chunk_bytes) as u64 && *bytes <= (chunks * chunk_bytes) as u64
    });
    CHUNK_BYTES.store(chunk_bytes, Ordering::Relaxed);
    let mut blocks = Vec::new();
    for _ in 0..chunks {
        let start = kani::any();
        let end = kani::any();
        kani::assume(start <= end && end <= PAYLOAD.len());
        blocks.push(start..end);
    }
    PackedImage {
        image_bytes,
        chunk_bytes,
        blocks,
        payload: &PAYLOAD,
        cached_index: None,
        cached_bytes: Vec::new(),
    }
}

/// Reads at any offset and length index only inside the chunk table, the payload, the cache and
/// the caller's buffer, and decode only for ranges inside the image. A first read of one byte
/// leaves a chunk cached, so the second read can also hit the cache.
#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(decode_block, decode_block_model)]
fn read_at_indexes_only_inside_the_image() {
    let mut image = parsed_image();
    read_and_check(&mut image, 1);
    read_and_check(&mut image, LONGEST_READ);
}

/// `decode_block` with the real LZ4 decoder, for every block of up to three bytes and every chunk
/// of one or two bytes: it succeeds exactly when the block decodes to the chunk's whole length,
/// and it never panics, even on a corrupt block.
#[kani::proof]
#[kani::unwind(6)]
fn a_block_is_accepted_only_when_it_decodes_to_its_chunk() {
    let bytes: [u8; 3] = kani::any();
    let block = &bytes[..kani::any_where(|len: &usize| *len <= 3)];
    let mut expected_out = [0; MAX_CHUNK_BYTES];
    let mut out = [0; MAX_CHUNK_BYTES];
    let out_len = kani::any_where(|len: &usize| (1..=MAX_CHUNK_BYTES).contains(len));
    let decoded = lz4_flex::block::decompress_into(block, &mut expected_out[..out_len]).ok();
    let result = decode_block(block, &mut out[..out_len]);
    assert!(result.is_ok() == (decoded == Some(out_len)));
    kani::cover!(result.is_ok(), "a block that fills its chunk is accepted");
    kani::cover!(
        decoded.is_some_and(|decoded| decoded < out_len),
        "a short block is refused"
    );
    kani::cover!(decoded.is_none(), "a corrupt block is refused");
    // Skip `io::Error`'s drop glue in CBMC.
    core::mem::forget(result);
}

fn read_and_check(image: &mut PackedImage<'_>, longest: usize) {
    let offset = kani::any();
    let mut bytes = [0; LONGEST_READ];
    let len = kani::any_where(|len: &usize| *len <= longest);
    let decodes_before = DECODES.load(Ordering::Relaxed);
    let result = image.read_at(offset, &mut bytes[..len]);
    let is_inside = u128::from(offset) + len as u128 <= u128::from(image.image_bytes());
    if !is_inside {
        assert!(result.is_err() && DECODES.load(Ordering::Relaxed) == decodes_before);
    }
    kani::cover!(result.is_ok() && len > 0, "a read decodes and succeeds");
    kani::cover!(
        result.is_ok() && len > 0 && image.cached_index.is_some(),
        "a read leaves a chunk cached"
    );
    kani::cover!(
        result.is_ok() && len > 0 && DECODES.load(Ordering::Relaxed) == decodes_before,
        "a read is served from the cache"
    );
    kani::cover!(!is_inside, "a read past the image is refused");
}
