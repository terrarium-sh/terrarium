use super::{
    Allocation, Backing, MemoryError, WORD_BYTES, access_width, fields, offset_in_region, read_from,
};

/// Each guest RAM region is its own allocation, and a copy resolves into a region exactly when
/// that region holds the whole range, at the offset that keeps every byte of the
/// copy inside the region's allocation.
#[kani::proof]
#[kani::unwind(2)]
fn a_copy_resolves_into_a_region_exactly_when_the_region_holds_it() {
    let (base, size, addr, len): (u64, usize, u64, u64) =
        (kani::any(), kani::any(), kani::any(), kani::any());
    let holds = u128::from(base) <= u128::from(addr)
        && u128::from(addr) + u128::from(len) <= u128::from(base) + size as u128;
    let offset = offset_in_region(base, size, addr, len);
    assert_eq!(offset.is_some(), holds);
    if let Some(offset) = offset {
        assert!(u128::from(base) + offset as u128 == u128::from(addr));
        assert!(offset as u128 + u128::from(len) <= size as u128);
    }
    kani::cover!(offset.is_some() && len > 0);
    kani::cover!(offset.is_some() && len == 0);
    kani::cover!(offset.is_none() && addr >= base);
    kani::cover!(offset.is_none() && addr < base);
    kani::cover!(
        addr >= base && (addr - base).checked_add(len).is_none(),
        "offset plus length overflows"
    );
}

/// Host bytes behind each allocation in the copy proofs: two words, so a copy can take an
/// unaligned head, a whole word and a tail.
const ALLOCATION_BYTES: usize = 2 * super::WORD_BYTES;

/// Host bytes on a word boundary, as every host allocation starts.
#[derive(Clone, Copy, kani::Arbitrary)]
#[repr(align(8))]
struct Host([u8; ALLOCATION_BYTES]);

/// A backing of two allocations over `first` and `second`, each at any guest address. It is
/// never dropped, so no OS call frees the proof's buffers.
fn backing(first: &mut Host, second: &mut Host) -> &'static Backing {
    let allocation = |host: &mut Host| Allocation {
        address: core::ptr::NonNull::from(&mut host.0).cast(),
        size: ALLOCATION_BYTES,
        guest_base: kani::any(),
    };
    Box::leak(Box::new(Backing::from_allocations(vec![
        allocation(first),
        allocation(second),
    ])))
}

/// A copy that holds an unaligned head before a whole aligned word.
fn mixes_bytes_and_words(holder: Option<(usize, usize)>, len: usize) -> bool {
    holder.is_some_and(|(_, offset)| {
        let head = (WORD_BYTES - offset % WORD_BYTES) % WORD_BYTES;
        head != 0 && len >= head + WORD_BYTES
    })
}

/// A copy of exactly one naturally aligned field of `width` bytes.
fn is_one_aligned_field(holder: Option<(usize, usize)>, len: usize, width: usize) -> bool {
    len == width && holder.is_some_and(|(_, offset)| offset % width == 0)
}

/// The first allocation that holds all of `addr..addr + len`, and `addr`'s offset into it.
fn holding_allocation(backing: &Backing, addr: u64, len: u64) -> Option<(usize, usize)> {
    backing
        .allocations
        .iter()
        .enumerate()
        .find_map(|(index, allocation)| {
            let base = u128::from(allocation.guest_base);
            let is_held = base <= u128::from(addr)
                && u128::from(addr) + u128::from(len) <= base + allocation.size as u128;
            is_held.then(|| (index, (u128::from(addr) - base) as usize))
        })
}

/// A guest-RAM read succeeds exactly when one allocation holds the whole range, and then copies
/// exactly that allocation's bytes from the range's offset; Kani's pointer checks prove the
/// unsafe byte and word loads stay inside it. The discard path gets the same host address.
#[kani::proof]
#[kani::unwind(9)]
fn reads_copy_exactly_the_bytes_of_the_allocation_that_holds_them() {
    let (mut first, mut second): (Host, Host) = (kani::any(), kani::any());
    let sources = [first.0, second.0];
    let backing = backing(&mut first, &mut second);
    let addr: u64 = kani::any();
    let len: usize = kani::any_where(|len: &usize| *len <= ALLOCATION_BYTES + 1);
    let holder = holding_allocation(&backing, addr, len as u64);
    let mut bytes = [core::mem::MaybeUninit::uninit(); ALLOCATION_BYTES + 1];
    let result = backing
        .resolve_region(addr, len as u64)
        .ok_or(MemoryError::Unmapped)
        .and_then(|(index, offset)| backing.resolved_bytes(index, offset, len))
        .map(|guest| {
            // SAFETY: `resolved_bytes` confines `0..len` to one allocation.
            #[allow(unsafe_code)]
            unsafe {
                read_from(guest, &mut bytes[..len]);
            }
        });
    assert!(result.is_ok() == holder.is_some());
    assert!(backing.resolve_region(addr, len as u64).is_some() == holder.is_some());
    let host = backing.host_address_within_region(addr, len as u64);
    match holder {
        Some((index, offset)) => {
            // One symbolic byte stands for every copied byte.
            let byte: usize = kani::any();
            if byte < len {
                // SAFETY: `read_from` initialized `bytes[..len]`.
                #[allow(unsafe_code)]
                let copied = unsafe { bytes[byte].assume_init() };
                assert!(copied == sources[index][offset + byte]);
            }
            assert!(
                host == Some(
                    backing.allocations[index]
                        .address
                        .as_ptr()
                        .wrapping_add(offset)
                )
            );
        }
        None => {
            assert!(host.is_none());
        }
    }
    kani::cover!(result.is_ok() && len > 0, "a read inside one allocation");
    kani::cover!(
        result.is_ok() && len == 0,
        "an empty read inside one allocation"
    );
    kani::cover!(
        result.is_ok() && mixes_bytes_and_words(holder, len),
        "a read of bytes and a word"
    );
    kani::cover!(result.is_err() && len > 0, "a read refused");
    kani::cover!(
        is_one_aligned_field(holder, len, 2),
        "a lone aligned 2-byte read"
    );
    kani::cover!(
        is_one_aligned_field(holder, len, 4),
        "a lone aligned 4-byte read"
    );
}

/// A guest-RAM write succeeds exactly when one allocation holds the whole range, and then changes
/// exactly the range's bytes in that allocation and nothing else; a refused write changes
/// nothing. Kani's pointer checks prove the unsafe byte and word stores stay inside the allocation.
#[kani::proof]
#[kani::unwind(7)]
fn writes_change_exactly_the_bytes_of_the_allocation_that_holds_them() {
    let (mut first, mut second): (Host, Host) = (kani::any(), kani::any());
    let originals = [first.0, second.0];
    let backing = backing(&mut first, &mut second);
    let addr: u64 = kani::any();
    let input: [u8; ALLOCATION_BYTES + 1] = kani::any();
    let len: usize = kani::any_where(|len: &usize| *len <= ALLOCATION_BYTES + 1);
    let holder = holding_allocation(&backing, addr, len as u64);
    let result = backing
        .resolve_region(addr, len as u64)
        .ok_or(MemoryError::Unmapped)
        .and_then(|(index, offset)| backing.write_resolved(index, offset, &input[..len]));
    assert!(result.is_ok() == holder.is_some());
    let after = [first.0, second.0];
    // One symbolic byte of either allocation stands for every host byte.
    let (index, byte): (usize, usize) = (kani::any(), kani::any());
    if index < 2 && byte < ALLOCATION_BYTES {
        let expected = match holder {
            Some((holder, offset)) if holder == index && byte >= offset && byte < offset + len => {
                input[byte - offset]
            }
            _ => originals[index][byte],
        };
        assert!(after[index][byte] == expected);
    }
    kani::cover!(result.is_ok() && len > 0, "a write inside one allocation");
    kani::cover!(
        result.is_ok() && len == 0,
        "an empty write inside one allocation"
    );
    kani::cover!(
        result.is_ok() && mixes_bytes_and_words(holder, len),
        "a write of bytes and a word"
    );
    kani::cover!(result.is_err() && len > 0, "a write refused");
    kani::cover!(
        is_one_aligned_field(holder, len, 2),
        "a lone aligned 2-byte write"
    );
    kani::cover!(
        is_one_aligned_field(holder, len, 4),
        "a lone aligned 4-byte write"
    );
}

/// A copy handed an allocation and offset this backing did not resolve, as a range resolved on
/// another guest memory would carry, is refused as unmapped unless that allocation holds the
/// whole range, and a refused copy reads and writes nothing.
#[kani::proof]
#[kani::unwind(3)]
fn copies_no_allocation_holds_are_refused_and_touch_nothing() {
    let (mut first, mut second): (Host, Host) = (kani::any(), kani::any());
    let originals = [first.0, second.0];
    let backing = backing(&mut first, &mut second);
    let (index, offset): (usize, usize) = (kani::any(), kani::any());
    let len = kani::any_where(|len: &usize| *len <= ALLOCATION_BYTES + 1);
    let is_held = index < backing.allocations.len()
        && offset
            .checked_add(len)
            .is_some_and(|end| end <= ALLOCATION_BYTES);
    kani::assume(!is_held);
    let kept = kani::any::<u8>();
    let mut bytes = vec![kept];
    let read = backing.read_resolved_append(index, offset, len, &mut bytes);
    assert!(read == Err(MemoryError::Unmapped) && bytes.len() == 1 && bytes[0] == kept);
    let input = [0_u8; ALLOCATION_BYTES + 1];
    let written = backing.write_resolved(index, offset, &input[..len]);
    assert!(written == Err(MemoryError::Unmapped));
    // One symbolic byte of either allocation stands for every host byte.
    let (allocation, byte): (usize, usize) = (kani::any(), kani::any());
    if allocation < 2 && byte < ALLOCATION_BYTES {
        assert!([first.0, second.0][allocation][byte] == originals[allocation][byte]);
    }
    kani::cover!(index >= 2, "no such allocation");
    kani::cover!(
        index < 2 && offset.checked_add(len).is_none(),
        "the range end overflows"
    );
    kani::cover!(
        index < 2 && offset < ALLOCATION_BYTES && len > 0,
        "a range past the allocation's end"
    );
}

/// A copy moves each guest field in the widest naturally aligned access that fits: a power of two
/// up to a word that divides the address and fits what is left, and no wider one does. So every
/// aligned 2-, 4- or 8-byte field a copy covers moves in one access and cannot tear.
#[kani::proof]
#[kani::unwind(5)]
fn access_width_is_the_widest_aligned_access_that_fits() {
    let (address, remaining): (usize, usize) = (kani::any(), kani::any());
    let width = access_width(address, remaining);
    assert!(width.is_power_of_two() && width <= WORD_BYTES);
    assert!(address.is_multiple_of(width));
    assert!(width <= remaining.max(1));
    let wider = 2 * width;
    assert!(wider > WORD_BYTES || !address.is_multiple_of(wider) || wider > remaining);
    for expected in [1, 2, 4, 8] {
        kani::cover!(width == expected && remaining > 0);
    }
}

/// `read_append` keeps the bytes the vector already holds and appends exactly the copied guest
/// bytes; a refused read leaves the vector's length and contents as they were. One small
/// allocation keeps the solver's heap model in budget; the copy proofs above cover the rest.
#[kani::proof]
#[kani::unwind(7)]
fn read_append_keeps_the_vector_and_appends_the_copy() {
    const SOURCE_BYTES: usize = 4;
    let mut source: [u8; SOURCE_BYTES] = kani::any();
    let original = source;
    let guest_base: u64 = kani::any();
    let backing = Backing::from_allocations(vec![Allocation {
        address: core::ptr::NonNull::from(&mut source).cast(),
        size: SOURCE_BYTES,
        guest_base,
    }]);
    let addr: u64 = kani::any();
    let len = kani::any_where(|len: &usize| *len <= SOURCE_BYTES + 1);
    let kept: u8 = kani::any();
    let mut bytes = Vec::with_capacity(1 + SOURCE_BYTES + 1);
    bytes.push(kept);
    let holder = holding_allocation(&backing, addr, len as u64);
    let result = backing
        .resolve_region(addr, len as u64)
        .ok_or(MemoryError::Unmapped)
        .and_then(|(index, offset)| backing.read_resolved_append(index, offset, len, &mut bytes));
    assert!(result.is_ok() == holder.is_some());
    assert!(bytes[0] == kept);
    match holder {
        Some((_, offset)) => {
            assert!(bytes.len() == 1 + len);
            // One symbolic byte stands for every appended byte.
            let byte: usize = kani::any();
            if byte < len {
                assert!(bytes[1 + byte] == original[offset + byte]);
            }
        }
        None => {
            assert!(bytes.len() == 1);
        }
    }
    kani::cover!(result.is_ok() && len > 0, "an append");
    kani::cover!(result.is_ok() && len == 0, "an empty append");
    kani::cover!(result.is_err() && len > 0, "a refused append");
    core::mem::forget(backing);
}

/// The head and tail of a copy run through `fields`, which covers its range with consecutive
/// fields, each the widest naturally aligned access that fits the rest of the range.
#[kani::proof]
#[kani::unwind(10)]
fn fields_cover_the_range_with_the_widest_aligned_accesses() {
    let address: usize = kani::any();
    let end = kani::any_where(|end: &usize| *end <= WORD_BYTES);
    let start = kani::any_where(|start: &usize| *start <= end);
    let mut next = start;
    for (index, width) in fields(core::ptr::without_provenance(address), start..end) {
        let field = address.wrapping_add(index);
        assert!(index == next && index + width <= end);
        assert!(width.is_power_of_two() && width <= WORD_BYTES && field.is_multiple_of(width));
        let wider = 2 * width;
        assert!(wider > WORD_BYTES || !field.is_multiple_of(wider) || index + wider > end);
        kani::cover!(width == 2 && end - start == 2, "one 2-byte field");
        kani::cover!(
            width == 4 && start == 0 && end == WORD_BYTES,
            "a word as two 4-byte fields"
        );
        next = index + width;
    }
    assert!(next == end);
}
