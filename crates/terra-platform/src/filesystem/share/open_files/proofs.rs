use super::*;

/// Whatever the host's descriptor limit, the guest's budget leaves 128 descriptors and a quarter
/// of the rest to the host and stops growing at [`MAX_VM_OPEN_FILES`]. A VM gets exactly the
/// places the budget has beside its share roots, or none if those are fewer than
/// [`MIN_OPEN_FILES`].
#[kani::proof]
#[kani::unwind(2)]
fn a_budget_fits_beside_the_share_roots_and_the_hosts_descriptors() {
    let limit: u64 = kani::any();
    let capacity = capacity_for_limit(limit);
    let counted = usize::try_from(limit).unwrap().min(MAX_VM_OPEN_FILES);
    let outside = counted.saturating_sub(128) - capacity;
    assert!(4 * outside >= counted.saturating_sub(128));
    assert!(outside <= counted.saturating_sub(128) / 4 + 3);
    let shares: usize = kani::any();
    let places = places_beside_roots(shares, capacity);
    match places {
        Some(places) => assert!(places >= MIN_OPEN_FILES && places + shares == capacity),
        None => assert!(capacity < MIN_OPEN_FILES || shares > capacity - MIN_OPEN_FILES),
    }
    kani::cover!(
        limit > MAX_VM_OPEN_FILES as u64,
        "a limit past the most a VM uses"
    );
    kani::cover!(places == Some(MIN_OPEN_FILES), "the smallest budget");
    kani::cover!(
        shares == 1 && places.is_none(),
        "a limit too low for one share"
    );
}
