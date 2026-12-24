use core::sync::atomic::{AtomicU8, AtomicU16, AtomicUsize, Ordering};

use super::{Allocation, Backing, copy_to_guest, load_u64s, offset_in_region, store_u64s};

const WORD_BYTES: usize = size_of::<u64>();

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
const ALLOCATION_BYTES: usize = 2 * WORD_BYTES;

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

/// A guest range resolves exactly when one allocation holds it whole, and then to the host bytes
/// at the range's offset into that allocation. The discard path gets the same host address.
#[kani::proof]
#[kani::unwind(3)]
fn a_range_resolves_to_the_bytes_of_the_allocation_that_holds_it() {
    let (mut first, mut second): (Host, Host) = (kani::any(), kani::any());
    let backing = backing(&mut first, &mut second);
    let (addr, len): (u64, u64) = (kani::any(), kani::any());
    let guest = backing.resolve(addr, len);
    let host = backing.host_address_within_region(addr, len);
    match holding_allocation(backing, addr, len) {
        Some((index, offset)) => {
            let expected = backing.allocations[index]
                .address
                .as_ptr()
                .wrapping_add(offset);
            assert!(host == Some(expected));
            assert!(guest.is_some_and(|guest| {
                guest.as_ptr().cast() == expected.cast_const() && guest.len() as u64 == len
            }));
        }
        None => assert!(guest.is_none() && host.is_none()),
    }
    kani::cover!(guest.is_some() && len > 0, "a range inside one allocation");
    kani::cover!(guest.is_some() && len == 0, "an empty range");
    kani::cover!(guest.is_none() && len > 0, "a refused range");
}

fn guest_view(host: &mut Host) -> &[AtomicU8; ALLOCATION_BYTES] {
    // SAFETY: `host` holds that many initialized bytes, which are valid atomics, and is
    // borrowed for as long as the view lives.
    #[allow(unsafe_code)]
    unsafe {
        &*core::ptr::from_mut(host).cast()
    }
}

/// The bounds of any slice of a [`Host`].
fn any_bounds() -> (usize, usize) {
    let end = kani::any_where(|end: &usize| *end <= ALLOCATION_BYTES);
    (kani::any_where(|start: &usize| *start <= end), end)
}

/// A load copies every byte of its guest slice in place, whatever the slice's alignment. Kani's
/// pointer checks prove that the unsafe wide accesses stay inside the slice.
#[kani::proof]
#[kani::unwind(9)]
fn a_load_copies_every_byte_of_its_slice() {
    let mut host: Host = kani::any();
    let source = host.0;
    let (start, end) = any_bounds();
    let mut bytes = [0; ALLOCATION_BYTES];
    load_u64s(
        &guest_view(&mut host)[start..end],
        &mut bytes[..end - start],
    );
    // One symbolic byte stands for every copied byte.
    let index: usize = kani::any();
    if index < end - start {
        assert!(bytes[index] == source[start + index]);
    }
    kani::cover!(
        start == 1 && end == ALLOCATION_BYTES - 1,
        "a head, a word and a tail"
    );
}

/// A store changes every byte of its guest slice and no other, whatever the slice's alignment.
#[kani::proof]
#[kani::unwind(9)]
fn a_store_changes_exactly_its_slice() {
    let mut host: Host = kani::any();
    let before = host.0;
    let source: [u8; ALLOCATION_BYTES] = kani::any();
    let (start, end) = any_bounds();
    store_u64s(&guest_view(&mut host)[start..end], &source[..end - start]);
    // One symbolic byte stands for every guest byte.
    let index = kani::any_where(|index: &usize| *index < ALLOCATION_BYTES);
    let expected = if (start..end).contains(&index) {
        source[index - start]
    } else {
        before[index]
    };
    assert!(host.0[index] == expected);
    kani::cover!(
        start == 1 && end == ALLOCATION_BYTES - 1,
        "a head, a word and a tail"
    );
}

/// Host address and width of the guest field that no narrower access may touch.
static FIELD_START: AtomicUsize = AtomicUsize::new(0);
static FIELD_BYTES: AtomicUsize = AtomicUsize::new(0);

fn narrower_load(guest: &[AtomicU8], _: &mut [u8]) {
    assert_misses_the_field(guest);
}

fn narrower_store(guest: &[AtomicU8], _: &[u8]) {
    assert_misses_the_field(guest);
}

fn assert_misses_the_field(guest: &[AtomicU8]) {
    let (field, width) = (
        FIELD_START.load(Ordering::Relaxed),
        FIELD_BYTES.load(Ordering::Relaxed),
    );
    let start = guest.as_ptr().addr();
    let end = start + guest.len();
    assert!(field + width <= start || end <= field);
    assert!(
        start.is_multiple_of(width) || end.is_multiple_of(width),
        "the wide accesses run between multiples of a narrower width"
    );
}

/// Copies any guest slice that holds the watched field, any naturally aligned `width` bytes.
fn copy_around_a_watched_field(width: usize, copy: impl FnOnce(&[AtomicU8])) {
    let mut host = Host([0; ALLOCATION_BYTES]);
    let guest = guest_view(&mut host);
    let (start, end) = any_bounds();
    let field = kani::any_where(|field: &usize| {
        *field >= start && *field <= ALLOCATION_BYTES && field.is_multiple_of(width)
    });
    kani::assume(field + width <= end);
    FIELD_START.store(guest.as_ptr().addr() + field, Ordering::Relaxed);
    FIELD_BYTES.store(width, Ordering::Relaxed);
    copy(&guest[start..end]);
    kani::cover!(start % 8 == 0 && end - start == width, "the field alone");
    kani::cover!(start == 1 && field == 8, "a field behind an unaligned head");
    kani::cover!(
        end == ALLOCATION_BYTES - 1,
        "a field before an unaligned tail"
    );
}

/// A copy moves every naturally aligned 2-, 4- or 8-byte field of the guest's in one access at
/// least that wide, so a field the guest reads or writes in one access never tears.
macro_rules! no_field_tears {
    ($($load:ident, $store:ident: $width:literal bytes, not by $narrow_load:ident, $narrow_store:ident;)+) => {$(
        #[kani::proof]
        #[kani::unwind(10)]
        #[kani::stub(super::$narrow_load, narrower_load)]
        fn $load() {
            copy_around_a_watched_field($width, |guest| {
                load_u64s(guest, &mut [0; ALLOCATION_BYTES][..guest.len()]);
            });
        }

        #[kani::proof]
        #[kani::unwind(10)]
        #[kani::stub(super::$narrow_store, narrower_store)]
        fn $store() {
            copy_around_a_watched_field($width, |guest| {
                store_u64s(guest, &[0; ALLOCATION_BYTES][..guest.len()]);
            });
        }
    )+};
}

no_field_tears! {
    loads_tear_no_aligned_u16, stores_tear_no_aligned_u16: 2 bytes, not by load_bytes, store_bytes;
    loads_tear_no_aligned_u32, stores_tear_no_aligned_u32: 4 bytes, not by load_u16s, store_u16s;
    loads_tear_no_aligned_u64, stores_tear_no_aligned_u64: 8 bytes, not by load_u32s, store_u32s;
}

/// A 2-byte field resolves exactly when one allocation holds it at an even offset, and then to
/// that allocation's bytes.
#[kani::proof]
#[kani::unwind(3)]
fn a_field_resolves_only_aligned_inside_one_allocation() {
    let (mut first, mut second): (Host, Host) = (kani::any(), kani::any());
    let backing = backing(&mut first, &mut second);
    let addr: u64 = kani::any();
    let holder = holding_allocation(backing, addr, 2);
    let field = backing.resolve_u16(addr).map(AtomicU16::as_ptr);
    match holder {
        Some((index, offset)) if offset % 2 == 0 => {
            let base = backing.allocations[index].address.as_ptr();
            assert!(field.map(<*mut u16>::cast) == Some(base.wrapping_add(offset)));
        }
        _ => assert!(field.is_none()),
    }
    kani::cover!(field.is_some(), "an aligned field");
    kani::cover!(field.is_none() && holder.is_some(), "an unaligned field");
    kani::cover!(holder.is_none(), "a field outside RAM");
}

const FEW_BYTES: usize = 4;

/// A copy into the guest moves the shorter of its two lengths and says so, and the guest's other
/// bytes stay as they were.
#[kani::proof]
#[kani::unwind(6)]
fn a_copy_moves_the_shorter_of_its_two_lengths() {
    let (guest_bytes, host_bytes): ([u8; FEW_BYTES], [u8; FEW_BYTES]) = kani::any();
    let guest = guest_bytes.map(AtomicU8::new);
    let guest_len = kani::any_where(|len: &usize| *len <= FEW_BYTES);
    let host_len = kani::any_where(|len: &usize| *len <= FEW_BYTES);
    let moved = guest_len.min(host_len);
    let index = kani::any_where(|index: &usize| *index < FEW_BYTES);

    assert!(copy_to_guest(&guest[..guest_len], &host_bytes[..host_len]) == moved);
    let source = if index < moved {
        host_bytes
    } else {
        guest_bytes
    };
    assert!(guest[index].load(Ordering::Relaxed) == source[index]);

    kani::cover!(guest_len < host_len && guest_len > 0, "fewer guest bytes");
    kani::cover!(guest_len > host_len && host_len > 0, "fewer host bytes");
    kani::cover!(moved == FEW_BYTES, "equal lengths");
}
