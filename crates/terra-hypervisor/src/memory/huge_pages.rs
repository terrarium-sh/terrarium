//! The page size behind guest RAM: huge pages while the host has them free, small ones otherwise.

use super::allocations::Backing;
use super::unix::HUGE_PAGE_BYTES;

/// Memory a guest boot touches besides its page records.
const BOOT_WORKING_SET_BYTES: u64 = 32 << 20;

pub(super) fn estimate_bytes_touched_by_boot(ram_bytes: u64) -> u64 {
    // The guest kernel writes a 64-byte record for each 4 KiB page of its RAM.
    let page_records = ram_bytes / 64;
    page_records + BOOT_WORKING_SET_BYTES
}

/// Each zone's line counts its free blocks of 1, 2, 4... pages.
fn sum_free_huge_page_bytes(buddyinfo: &str, page_bytes: u64) -> u64 {
    buddyinfo
        .lines()
        .filter_map(|line| line.split_once("zone"))
        .flat_map(|(_, zone)| zone.split_whitespace().skip(1).enumerate())
        .filter_map(|(order, blocks)| Some((page_bytes << order, blocks.parse::<u64>().ok()?)))
        .filter(|(block_bytes, _)| *block_bytes >= HUGE_PAGE_BYTES as u64)
        .map(|(block_bytes, blocks)| block_bytes * blocks)
        .sum()
}

impl Backing {
    /// Backs newly touched RAM with huge pages if the host has `needed_bytes` of them free. A
    /// request it cannot meet at once would stall the guest CPU while the host tries to make one.
    #[allow(unsafe_code)]
    pub(super) fn choose_page_size(&self, needed_bytes: u64) {
        let free_bytes = std::fs::read_to_string("/proc/buddyinfo").map_or(0, |buddyinfo| {
            sum_free_huge_page_bytes(&buddyinfo, Self::host_page_bytes() as u64)
        });
        let advice = if free_bytes >= needed_bytes {
            libc::MADV_HUGEPAGE
        } else {
            libc::MADV_NOHUGEPAGE
        };
        for allocation in &self.allocations {
            // Failure only costs TLB reach, so it is ignored.
            // SAFETY: both advices change only how the kernel backs the allocation, never its
            // contents.
            unsafe {
                libc::madvise(allocation.address.as_ptr().cast(), allocation.size, advice);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_blocks_of_a_huge_page_or_more_count_as_free() {
        let buddyinfo = "\
Node 0, zone      DMA      1      1      0      0      0      0      0      0      1      1      2
Node 0, zone   Normal  30754  49733  54864  51832  29188  14755   6252   1275    129      3      0
";
        assert_eq!(
            sum_free_huge_page_bytes(buddyinfo, 4096),
            (1 + 2 * 2 + 3) << 21
        );
        assert_eq!(sum_free_huge_page_bytes("", 4096), 0);
    }

    /// The kernel names a mapping's advice in its `VmFlags`: `hg` for huge pages, `nh` for none.
    #[test]
    fn ram_uses_huge_pages_only_when_the_host_has_enough_free() {
        let ram = Backing::new(&[(0, HUGE_PAGE_BYTES)]).unwrap();
        let start = format!("{:x}-", ram.allocations[0].address.as_ptr().addr());
        let has_flag = |flag: &str| {
            let smaps = std::fs::read_to_string("/proc/self/smaps").unwrap();
            let mut lines = smaps.lines().skip_while(|line| !line.starts_with(&start));
            let flags = lines.find(|line| line.starts_with("VmFlags:")).unwrap();
            flags.split_whitespace().any(|name| name == flag)
        };

        ram.choose_page_size(0);
        assert!(has_flag("hg"));
        ram.choose_page_size(u64::MAX);
        assert!(has_flag("nh") && !has_flag("hg"));
    }
}
