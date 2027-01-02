use super::{MAX_IO_BYTES, pio_length, validate_ram_range};
use terra_limits::{
    RAM_PAGE_SIZE, RamLayout, X86_HIGH_RAM_BASE, X86_KVM_IDENTITY_MAP_ADDR, X86_KVM_TSS_ADDR,
    X86_MMIO_BASE, X86_RAM_BASE, x86_ram_layout,
};

#[kani::proof]
#[kani::unwind(4)]
fn guest_ram_fills_low_memory_then_skips_the_device_hole() {
    let size: u64 = kani::any();
    let capacity = X86_MMIO_BASE - X86_RAM_BASE;
    let high_size = size.saturating_sub(capacity);
    let fits = u128::from(X86_HIGH_RAM_BASE) + u128::from(high_size) <= u128::from(u64::MAX);
    let layout = x86_ram_layout(size);
    assert!(layout.is_some() == (size != 0 && size % RAM_PAGE_SIZE == 0 && fits));
    let Some(layout) = layout else { return };

    match layout {
        RamLayout::One(low) => {
            assert!(low.base == X86_RAM_BASE && low.size == size && size <= capacity)
        }
        RamLayout::Two(low, high) => {
            assert!(low.base == X86_RAM_BASE && low.size == capacity);
            assert!(high.base == X86_HIGH_RAM_BASE && high.size == high_size && high_size > 0);
        }
    }
    for region in layout.regions() {
        assert!(validate_ram_range(region.base, region.size).is_ok());
    }
    kani::cover!(size == capacity);
    kani::cover!(high_size == RAM_PAGE_SIZE);
}

#[kani::proof]
#[kani::unwind(2)]
fn ram_ranges_exclude_overflow_and_the_four_reserved_kvm_pages() {
    let (base, len): (u64, u64) = kani::any();
    let end = u128::from(base) + u128::from(len);
    let before = end <= u128::from(X86_KVM_IDENTITY_MAP_ADDR);
    let after = base >= X86_KVM_TSS_ADDR + 3 * RAM_PAGE_SIZE;
    let valid = validate_ram_range(base, len).is_ok();
    assert!(valid == (end <= u128::from(u64::MAX) && (before || after)));
    kani::cover!(valid && end == u128::from(X86_KVM_IDENTITY_MAP_ADDR));
    kani::cover!(!valid && base == X86_KVM_TSS_ADDR && len == RAM_PAGE_SIZE);
}

#[kani::proof]
#[kani::unwind(2)]
fn pio_length_preserves_every_transfer_within_the_limit() {
    let len = kani::any();
    let length = pio_length(len).ok();
    assert!(length == (len <= MAX_IO_BYTES).then_some(len as u32));
    kani::cover!(length == Some(MAX_IO_BYTES as u32));
    kani::cover!(length.is_none() && len == MAX_IO_BYTES + 1);
}
