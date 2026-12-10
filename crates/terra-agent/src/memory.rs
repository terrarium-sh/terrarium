//! Hands guest memory the workload no longer uses back to the host's free page reporting.

use std::time::Duration;

const TRIM_INTERVAL: Duration = Duration::from_secs(60);
/// Growth in unreportable free memory that warrants another compaction; free memory pinned by
/// unmovable pages stays fragmented, and compacting it again every pass would only burn CPU.
const COMPACTION_TRIGGER_BYTES: u64 = 32 << 20;
const MEMORY_STAT: &str = "/sys/fs/cgroup/memory.stat";
const MEMORY_RECLAIM: &str = "/sys/fs/cgroup/memory.reclaim";
const BUDDYINFO: &str = "/proc/buddyinfo";
const PAGE_REPORTING_ORDER: &str = "/sys/module/page_reporting/parameters/page_reporting_order";
const COMPACT_MEMORY: &str = "/proc/sys/vm/compact_memory";

/// Trims on a detached thread: dropping the agent's runtime waits for its blocking tasks, so a
/// compaction run as one would hold up the guest's power-off.
pub(crate) fn start_trimming() {
    std::thread::spawn(|| {
        let mut unreportable_after_compaction = 0;
        loop {
            std::thread::sleep(TRIM_INTERVAL);
            unreportable_after_compaction = trim_once(unreportable_after_compaction);
        }
    });
}

/// Returns the unreportable free bytes the next pass compares against.
fn trim_once(unreportable_after_compaction: u64) -> u64 {
    reclaim_inactive_file_cache();
    let Some(unreportable) = read_unreportable_free_bytes() else {
        return unreportable_after_compaction;
    };
    if !is_compaction_due(unreportable, unreportable_after_compaction) {
        return unreportable.min(unreportable_after_compaction);
    }
    let _ = std::fs::write(COMPACT_MEMORY, "1");
    read_unreportable_free_bytes().unwrap_or(unreportable)
}

fn is_compaction_due(unreportable: u64, unreportable_after_compaction: u64) -> bool {
    unreportable >= unreportable_after_compaction.saturating_add(COMPACTION_TRIGGER_BYTES)
}

/// The guest's file cache duplicates the host's cache of the same disk, so a file read once and
/// left alone costs a re-read from host memory instead of holding guest RAM the host cannot reuse.
fn reclaim_inactive_file_cache() {
    if let Some(inactive) = std::fs::read_to_string(MEMORY_STAT)
        .ok()
        .and_then(|stat| parse_inactive_file_bytes(&stat))
    {
        // EAGAIN means less than asked was reclaimable, which is still progress.
        let _ = std::fs::write(MEMORY_RECLAIM, inactive.to_string());
    }
}

fn parse_inactive_file_bytes(memory_stat: &str) -> Option<u64> {
    memory_stat
        .lines()
        .find_map(|line| line.strip_prefix("inactive_file ")?.parse().ok())
}

/// Free memory in blocks below the reporting order, which free page reporting never returns.
fn read_unreportable_free_bytes() -> Option<u64> {
    let reporting_order = std::fs::read_to_string(PAGE_REPORTING_ORDER)
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let buddyinfo = std::fs::read_to_string(BUDDYINFO).ok()?;
    Some(sum_free_bytes_below_order(
        &buddyinfo,
        reporting_order,
        rustix::param::page_size() as u64,
    ))
}

fn sum_free_bytes_below_order(buddyinfo: &str, reporting_order: usize, page_bytes: u64) -> u64 {
    buddyinfo
        .lines()
        .flat_map(|zone| {
            zone.split_whitespace()
                .skip(4)
                .take(reporting_order)
                .enumerate()
        })
        .map(|(order, count)| count.parse::<u64>().unwrap_or(0) * (page_bytes << order))
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Compaction runs once unreportable free memory has grown by the trigger since the last
    /// one, and not again for leftovers it could not merge, which would make every pass futile.
    #[test]
    fn compaction_is_due_only_after_fresh_fragmentation() {
        let leftovers = 180 << 20;
        assert!(is_compaction_due(COMPACTION_TRIGGER_BYTES, 0));
        assert!(!is_compaction_due(COMPACTION_TRIGGER_BYTES - 1, 0));
        assert!(!is_compaction_due(leftovers, leftovers));
        assert!(is_compaction_due(
            leftovers + COMPACTION_TRIGGER_BYTES,
            leftovers
        ));
    }

    #[test]
    fn parse_inactive_file_bytes_reads_only_the_inactive_file_line() {
        let stat = "anon 4096\nfile 425000000\nactive_file 1716224\ninactive_file 421621760\n";
        assert_eq!(parse_inactive_file_bytes(stat), Some(421_621_760));
        assert_eq!(parse_inactive_file_bytes("file 1\nactive_file 1\n"), None);
    }

    /// Free blocks at or above the reporting order are already returned to the host, so only the
    /// smaller ones count, across every zone.
    #[test]
    fn sum_free_bytes_below_order_counts_smaller_blocks_in_every_zone() {
        let buddyinfo = "Node 0, zone      DMA      1      0      0      0      0      0      0      0      0      1      3 \n\
                         Node 0, zone    DMA32      2      1      0      0      0      0      0      0      0      7    447 \n";
        assert_eq!(
            sum_free_bytes_below_order(buddyinfo, 9, 4096),
            (1 + 2 + 2) * 4096
        );
        assert_eq!(
            sum_free_bytes_below_order(buddyinfo, 10, 4096),
            5 * 4096 + 8 * (4096 << 9)
        );
        assert_eq!(sum_free_bytes_below_order("", 9, 4096), 0);
    }
}
