//! Block regressions through the production MMIO queues, memory, and disk imports.

use crate::component::block::BlockHost;
use crate::component::block::backing::tests::temporary_disk;
use crate::component::block::backing::{DiskGrant, DiskHandle};
use crate::component::{AccessMode, StandaloneDevice};
use crate::engine::{device_engine, precompile_component};
use crate::memory::GuestRam;
use crate::memory::tests::guest_bytes;
use crate::test_support::virtio;
use terra_hypervisor::memory::MemoryRange as Range;
use wasmtime::component::Component;

const RAM: u64 = 1024 * 1024;
pub(super) const DATA: u64 = 0x2000;
pub(super) const STATUS: u64 = 0x3000;
const HEADER: u64 = 0x1000;
const DESCRIPTORS: u64 = 0x21000;
/// The descriptor of a staged request's first range.
pub(super) const DATA_DESCRIPTOR: u64 = DESCRIPTORS + 16;
const AVAILABLE: u64 = 0x22000;
pub(super) const USED: u64 = 0x23000;
const QUEUE_SIZE: u16 = 128;
pub(super) const T_IN: u32 = 0;
const T_OUT: u32 = 1;
pub(super) const T_FLUSH: u32 = 4;
const T_DISCARD: u32 = 11;

type Descriptor = (u64, u32, u16, u16);

pub(super) fn one(addr: u64, len: u64) -> Vec<Range> {
    vec![Range { addr, len }]
}

pub(super) struct Fixture {
    pub(super) device: StandaloneDevice,
    ram: GuestRam,
    available: u16,
    used: u16,
    is_queue_ready: bool,
}

impl Fixture {
    pub(super) fn write(&self, address: u64, bytes: &[u8]) -> Option<()> {
        self.ram.memory().write(address, bytes)
    }

    pub(super) fn read(&self, address: u64, len: usize) -> Option<Vec<u8>> {
        self.ram.memory().read(address, len)
    }

    fn read_register(&self, offset: u64) -> u64 {
        u64::from(u32::from_le_bytes(
            self.device.read(offset, 4).unwrap().try_into().unwrap(),
        ))
    }

    fn drain_interrupt(&self) -> bool {
        let interrupt = self.read_register(virtio::INTERRUPT_STATUS);
        self.device
            .write(virtio::INTERRUPT_ACK, &1_u32.to_le_bytes())
            .unwrap();
        interrupt != 0
    }

    fn configure_queue_without_driver_ok(&mut self) {
        let layout = virtio::QueueLayout {
            size: QUEUE_SIZE,
            descriptors: DESCRIPTORS,
            available: AVAILABLE,
            used: USED,
        };
        virtio::negotiate_features(&self.device, 0).unwrap();
        virtio::enable_queue(&self.device, 0, layout).unwrap();
        self.is_queue_ready = true;
    }

    fn configure_queue(&mut self) {
        self.configure_queue_without_driver_ok();
        virtio::set_driver_ok(&self.device).unwrap();
    }

    fn stage_descriptors(&mut self, descriptors: &[Descriptor]) {
        if !self.is_queue_ready {
            self.configure_queue();
        }
        for (index, (address, len, flags, next)) in descriptors.iter().enumerate() {
            let mut bytes = [0; 16];
            bytes[..8].copy_from_slice(&address.to_le_bytes());
            bytes[8..12].copy_from_slice(&len.to_le_bytes());
            bytes[12..14].copy_from_slice(&flags.to_le_bytes());
            bytes[14..].copy_from_slice(&next.to_le_bytes());
            self.write(DESCRIPTORS + u64::try_from(index).unwrap() * 16, &bytes)
                .unwrap();
        }
        self.write(
            AVAILABLE + 4 + u64::from(self.available % QUEUE_SIZE) * 2,
            &0_u16.to_le_bytes(),
        )
        .unwrap();
        self.available = self.available.wrapping_add(1);
        self.write(AVAILABLE + 2, &self.available.to_le_bytes())
            .unwrap();
    }

    pub(super) fn stage_request(
        &mut self,
        request_type: u32,
        sector: u64,
        ranges: &[Range],
        status_addr: u64,
    ) {
        let mut header = [0; 16];
        header[..4].copy_from_slice(&request_type.to_le_bytes());
        header[8..].copy_from_slice(&sector.to_le_bytes());
        self.write(HEADER, &header).unwrap();
        self.write(status_addr, &[0xFF]).unwrap();
        let mut descriptors = vec![(HEADER, 16, 1, 1)];
        let writable = u16::from(!matches!(request_type, T_OUT | T_DISCARD)) * 2;
        descriptors.extend(ranges.iter().enumerate().map(|(index, range)| {
            (
                range.addr,
                u32::try_from(range.len).unwrap(),
                1 | writable,
                u16::try_from(index + 2).unwrap(),
            )
        }));
        descriptors.push((status_addr, 1, 2, 0));
        self.stage_descriptors(&descriptors);
    }

    pub(super) async fn complete_request(&mut self) -> u32 {
        self.device
            .write(virtio::QUEUE_NOTIFY, &0_u32.to_le_bytes())
            .unwrap();
        let expected = self.used.wrapping_add(1);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while self.ram.read_u16(USED + 2).unwrap() != expected {
                assert!(
                    self.device.failure().is_none(),
                    "{:?}",
                    self.device.failure()
                );
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("queue request completes");
        let entry = USED + 4 + u64::from(self.used % QUEUE_SIZE) * 8;
        assert_eq!(self.read(entry, 4).unwrap(), [0; 4]);
        let used_len = u32::from_le_bytes(self.read(entry + 4, 4).unwrap().try_into().unwrap());
        self.used = self.used.wrapping_add(1);
        used_len
    }

    pub(super) async fn submit_request(
        &mut self,
        request_type: u32,
        sector: u64,
        ranges: &[Range],
        status_addr: u64,
    ) -> u8 {
        self.stage_request(request_type, sector, ranges, status_addr);
        self.complete_request().await;
        self.read(status_addr, 1).unwrap()[0]
    }
}

async fn fixture(capacity_sectors: u64, access: AccessMode) -> Fixture {
    fixture_with_grant(temporary_disk(capacity_sectors * 512, access)).await
}

async fn fixture_with_grant(disk: DiskGrant) -> Fixture {
    let engine = device_engine().expect("engine builds");
    let component = Component::new(&engine, crate::test_fixtures::wasm::BLOCK)
        .expect("block component compiles");
    fixture_with_disk(&engine, disk, &component).await
}

async fn fixture_with_disk(
    engine: &wasmtime::Engine,
    disk: DiskGrant,
    component: &Component,
) -> Fixture {
    fixture_with_host(
        engine,
        BlockHost::new(GuestRam::new(RAM).unwrap(), disk),
        component,
    )
    .await
}

pub(super) async fn fixture_with_host(
    engine: &wasmtime::Engine,
    host: BlockHost,
    component: &Component,
) -> Fixture {
    let ram = host.context.guest_ram().clone();
    let device = crate::component::block::instantiate(engine, host, component)
        .await
        .expect("block worker starts");
    Fixture {
        device,
        ram,
        available: 0,
        used: 0,
        is_queue_ready: false,
    }
}

async fn benchmark_block_io(
    fixture: &mut Fixture,
    disk_path: &std::path::Path,
    version: &str,
    request_type: u32,
    ranges: &[Range],
    pattern: u8,
) {
    const CALLS_PER_SAMPLE: usize = 128;
    const MEASURED_SAMPLES: usize = 7;

    let bytes = ranges.iter().map(|range| range.len).sum::<u64>();
    let mut ns_per_call = Vec::with_capacity(MEASURED_SAMPLES);
    for sample in 0..=MEASURED_SAMPLES {
        if request_type == T_IN {
            for range in ranges {
                fixture
                    .write(
                        range.addr,
                        &vec![0; usize::try_from(range.len).expect("range fits usize")],
                    )
                    .expect("read destination cleared");
            }
        }
        let start = std::time::Instant::now();
        for _ in 0..CALLS_PER_SAMPLE {
            let result = fixture
                .submit_request(request_type, 0, ranges, 0x20000)
                .await;
            assert_eq!(result, 0);
        }
        let elapsed = start.elapsed();
        assert_eq!(fixture.read(0x20000, 1).expect("status readable"), [0]);
        if request_type == T_IN {
            for range in ranges {
                let data = fixture
                    .read(range.addr, usize::try_from(range.len).unwrap())
                    .expect("read payload readable");
                assert!(data.iter().all(|byte| *byte == pattern));
            }
        } else {
            let data = std::fs::read(disk_path).expect("disk readable");
            assert!(
                data[..usize::try_from(bytes).expect("transfer fits usize")]
                    .iter()
                    .all(|byte| *byte == pattern)
            );
        }
        if sample != 0 {
            ns_per_call.push(
                elapsed.as_nanos() / u128::try_from(CALLS_PER_SAMPLE).expect("count fits u128"),
            );
        }
    }
    ns_per_call.sort_unstable();
    let median_ns = ns_per_call[MEASURED_SAMPLES / 2];
    let p95_ns = ns_per_call[(MEASURED_SAMPLES * 95).div_ceil(100) - 1];
    let bytes_per_second = u128::from(bytes) * 1_000_000_000 / median_ns;
    println!(
        "terra_block_bench path=mmio_queue version={version} operation={} bytes={bytes} calls_per_sample={CALLS_PER_SAMPLE} samples={MEASURED_SAMPLES} median_ns_per_call={median_ns} p95_ns_per_call={p95_ns} median_bytes_per_second={bytes_per_second}",
        if request_type == T_IN {
            "read"
        } else {
            "write"
        },
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "AOT file-backed MMIO queue benchmark; run with --release --ignored --nocapture"]
#[allow(unsafe_code)]
async fn benchmark_aot_file_backed_block_transfers() {
    let engine = device_engine().expect("engine builds");
    let current_wasm = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../components/target/wasm-components/release/terra_block_component.wasm"),
    )
    .expect("current block component");
    let current_aot = precompile_component(&engine, &current_wasm).expect("current block AOT");
    let mut components = Vec::new();
    if let Some(path) = std::env::var_os("TERRA_BASELINE_BLOCK_COMPONENT") {
        let baseline_aot = std::fs::read(path).expect("baseline block AOT");
        components.push((
            "baseline",
            // SAFETY: The benchmark reads the trusted artifact saved from this repository's baseline build.
            unsafe { Component::deserialize(&engine, baseline_aot) }
                .expect("baseline block component"),
        ));
    }
    components.push((
        "candidate",
        // SAFETY: `precompile_component` produced this artifact with the same engine above.
        unsafe { Component::deserialize(&engine, current_aot) }.expect("current block component"),
    ));
    if std::env::var_os("TERRA_BENCH_CANDIDATE_FIRST").is_some() {
        components.reverse();
    }
    for (version, component) in components {
        for (bytes, ranges, pattern) in [
            (4 * 1024, one(0x4000, 4 * 1024), 0x41),
            (
                64 * 1024,
                (0..16)
                    .map(|index| Range {
                        addr: 0x4000 + index * 4096,
                        len: 4096,
                    })
                    .collect(),
                0x64,
            ),
        ] {
            let disk = tempfile::NamedTempFile::new().expect("disk file");
            disk.as_file().set_len(128 * 1024).expect("disk capacity");
            let backing =
                DiskHandle::open(disk.path(), AccessMode::ReadWrite).expect("file-backed disk");
            let mut fixture =
                fixture_with_disk(&engine, DiskGrant::File(backing), &component).await;
            for range in &ranges {
                fixture
                    .write(
                        range.addr,
                        &vec![pattern; usize::try_from(range.len).expect("range fits usize")],
                    )
                    .expect("write payload staged");
            }
            assert_eq!(ranges.iter().map(|range| range.len).sum::<u64>(), bytes);
            benchmark_block_io(&mut fixture, disk.path(), version, T_OUT, &ranges, pattern).await;
            benchmark_block_io(&mut fixture, disk.path(), version, T_IN, &ranges, pattern).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn component_mmio_state_survives_async_calls_and_close_is_terminal() {
    let fixture = fixture(8, AccessMode::ReadWrite).await;
    assert_eq!(
        fixture.device.read(virtio::MAGIC_VALUE, 4).unwrap(),
        virtio::MAGIC.to_le_bytes()
    );
    fixture
        .device
        .write(virtio::STATUS, &1_u32.to_le_bytes())
        .unwrap();
    assert_eq!(
        fixture.device.read(virtio::STATUS, 4).unwrap(),
        1_u32.to_le_bytes()
    );
    assert_eq!(
        fixture.device.read(virtio::INTERRUPT_STATUS, 4).unwrap(),
        [0; 4]
    );
    fixture.device.close().unwrap();
    assert!(fixture.device.read(0x044, 4).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn component_advertises_bounded_io_flush_and_discard() {
    let fixture = fixture(256, AccessMode::ReadWrite).await;
    assert_eq!(fixture.read_register(0x108), 4096);
    assert_eq!(fixture.read_register(0x10c), 64);
    assert_eq!(fixture.read_register(0x11c) * 512, 256 * 1024);
    assert_eq!(
        fixture.read_register(0x010),
        u64::from((1u32 << 1) | (1 << 2) | (1 << 9) | (1 << 10) | (1 << 13))
    );
    assert_eq!(
        fixture.read_register(0x124),
        terra_limits::MAX_GUEST_DISCARD_BYTES / 512
    );
    assert_eq!(fixture.read_register(0x128), 1);
    fixture.device.write(0x014, &1_u32.to_le_bytes()).unwrap();
    assert_eq!(fixture.read_register(0x010), 1);
}

fn status(fixture: &Fixture) -> u8 {
    fixture.read(STATUS, 1).expect("status readable")[0]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn component_read_write_round_trip() {
    let mut fixture = fixture(8, AccessMode::ReadWrite).await;
    fixture.write(DATA, &[0xCDu8; 512]).expect("payload staged");
    let result = fixture
        .submit_request(T_OUT, 1, &one(DATA, 512), STATUS)
        .await;
    assert_eq!(result, 0);
    assert_eq!(status(&fixture), 0);
    assert!(fixture.drain_interrupt());
    fixture.write(DATA, &[0u8; 512]).expect("buffer cleared");
    let result = fixture
        .submit_request(T_IN, 1, &one(DATA, 512), STATUS)
        .await;
    assert_eq!(result, 0);
    assert_eq!(fixture.read(DATA, 512).expect("read back"), [0xCDu8; 512]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn component_discard_reaches_the_backing_without_changing_neighbors() {
    let mut fixture = fixture(8, AccessMode::ReadWrite).await;
    fixture.write(DATA, &[0x5A; 1536]).expect("payload staged");
    let status = fixture
        .submit_request(T_OUT, 0, &one(DATA, 1536), STATUS)
        .await;
    assert_eq!(status, 0);

    let mut discard = [0; 16];
    discard[..8].copy_from_slice(&1_u64.to_le_bytes());
    discard[8..12].copy_from_slice(&1_u32.to_le_bytes());
    fixture.write(DATA, &discard).expect("discard range staged");
    let status = fixture
        .submit_request(T_DISCARD, 0, &one(DATA, 16), STATUS)
        .await;
    assert_eq!(status, 0);

    let status = fixture
        .submit_request(T_IN, 0, &one(DATA, 1536), STATUS)
        .await;
    assert_eq!(status, 0);
    let contents = fixture.read(DATA, 1536).expect("read back");
    assert_eq!(&contents[..512], &[0x5A; 512]);
    assert_eq!(&contents[512..1024], &[0; 512]);
    assert_eq!(&contents[1024..], &[0x5A; 512]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn component_scatters_across_ranges_in_order() {
    let mut fixture = fixture(8, AccessMode::ReadWrite).await;
    fixture
        .write(DATA, &[0x11u8; 512])
        .expect("first half staged");
    fixture
        .write(DATA + 512, &[0x22u8; 512])
        .expect("second half staged");
    let ranges = vec![
        Range {
            addr: DATA,
            len: 512,
        },
        Range {
            addr: DATA + 512,
            len: 512,
        },
    ];
    let result = fixture.submit_request(T_OUT, 4, &ranges, STATUS).await;
    assert_eq!(result, 0);
    fixture.write(DATA, &[0u8; 512]).expect("buffer cleared");
    fixture
        .write(DATA + 512, &[0u8; 512])
        .expect("buffer cleared");
    let ranges = vec![
        Range {
            addr: DATA,
            len: 512,
        },
        Range {
            addr: DATA + 512,
            len: 512,
        },
    ];
    let result = fixture.submit_request(T_IN, 4, &ranges, STATUS).await;
    assert_eq!(result, 0);
    assert_eq!(fixture.read(DATA, 512).expect("first back"), [0x11u8; 512]);
    assert_eq!(
        fixture.read(DATA + 512, 512).expect("second back"),
        [0x22u8; 512]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn component_transfers_the_largest_request_from_scattered_pages() {
    const PAGES: u8 = 64;
    let mut fixture = fixture(512, AccessMode::ReadWrite).await;
    let mut pages: Vec<_> = (0..u64::from(PAGES))
        .map(|index| Range {
            addr: 0x4_0000 + index * 2 * 4096,
            len: 4096,
        })
        .collect();
    for (page, pattern) in pages.iter().zip(1..=PAGES) {
        fixture.write(page.addr, &[pattern; 4096]).unwrap();
    }
    assert_eq!(fixture.submit_request(T_OUT, 0, &pages, STATUS).await, 0);
    for page in &pages {
        fixture.write(page.addr, &[0; 4096]).unwrap();
    }
    assert_eq!(fixture.submit_request(T_IN, 0, &pages, STATUS).await, 0);
    for (page, pattern) in pages.iter().zip(1..=PAGES) {
        assert_eq!(fixture.read(page.addr, 4096).unwrap(), [pattern; 4096]);
    }
    let oversized_page = one(0x4_0000, 4096 + 1);
    assert_eq!(
        fixture
            .submit_request(T_OUT, 0, &oversized_page, STATUS)
            .await,
        1
    );
    pages.push(Range {
        addr: 0x4_0000,
        len: 512,
    });
    assert_eq!(fixture.submit_request(T_OUT, 0, &pages, STATUS).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn component_ignores_zero_length_ranges_at_invalid_addresses() {
    let mut fixture = fixture(8, AccessMode::ReadWrite).await;
    fixture.write(DATA, &[0xA5; 512]).expect("payload staged");
    let ranges = vec![
        Range {
            addr: u64::MAX,
            len: 0,
        },
        Range {
            addr: DATA,
            len: 512,
        },
        Range {
            addr: u64::MAX,
            len: 0,
        },
    ];
    let write_status = fixture.submit_request(T_OUT, 0, &ranges, STATUS).await;
    assert_eq!(write_status, 0);
    fixture.write(DATA, &[0; 512]).expect("destination cleared");
    let read_status = fixture.submit_request(T_IN, 0, &ranges, STATUS).await;
    assert_eq!(read_status, 0);
    assert_eq!(
        fixture.read(DATA, 512).expect("payload readable"),
        [0xA5; 512]
    );
    let empty_status = fixture
        .submit_request(T_IN, 0, &one(u64::MAX, 0), STATUS)
        .await;
    assert_eq!(empty_status, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_later_range_does_not_partially_write_a_batch() {
    let mut fixture = fixture(8, AccessMode::ReadWrite).await;
    fixture
        .write(DATA, &[0xA5; 512])
        .expect("first range staged");
    let write_status = fixture
        .submit_request(
            T_OUT,
            0,
            &[
                Range {
                    addr: DATA,
                    len: 512,
                },
                Range {
                    addr: u64::MAX,
                    len: 512,
                },
            ],
            STATUS,
        )
        .await;
    assert_eq!(write_status, 1);
    let read_status = fixture
        .submit_request(T_IN, 0, &one(DATA + 1024, 1024), STATUS)
        .await;
    assert_eq!(read_status, 0);
    assert_eq!(
        fixture
            .read(DATA + 1024, 1024)
            .expect("disk contents copied"),
        [0; 1024]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn component_readonly_and_oob_are_ioerr() {
    let mut fixture = fixture(8, AccessMode::ReadOnly).await;
    assert_ne!(fixture.read_register(0x010) & (1 << 5), 0);
    fixture.write(DATA, &[0xCDu8; 512]).expect("payload staged");
    let result = fixture
        .submit_request(T_OUT, 0, &one(DATA, 512), STATUS)
        .await;
    assert_eq!(result, 1);
    assert_eq!(status(&fixture), 1);
    let result = fixture
        .submit_request(T_IN, 8, &one(DATA, 512), STATUS)
        .await;
    assert_eq!(result, 1);
    let result = fixture
        .submit_request(T_IN, u64::MAX, &one(DATA, 512), STATUS)
        .await;
    assert_eq!(result, 1);
    let result = fixture
        .submit_request(T_IN, 0, &one(DATA, 1 << 20), STATUS)
        .await;
    assert_eq!(result, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn component_flush_identify_and_unsupported() {
    let mut fixture = fixture(8, AccessMode::ReadWrite).await;
    let result = fixture.submit_request(T_FLUSH, 0, &[], STATUS).await;
    assert_eq!(result, 0);
    assert!(fixture.drain_interrupt());
    for (request_type, sector, ranges) in [(T_FLUSH, 7, vec![]), (T_FLUSH, 0, one(DATA, 512))] {
        let result = fixture
            .submit_request(request_type, sector, &ranges, STATUS)
            .await;
        assert_eq!(result, 1);
        assert_eq!(status(&fixture), 1);
    }
    let result = fixture
        .submit_request(0xFFFF, 0, &one(DATA, 512), STATUS)
        .await;
    assert_eq!(result, 2);
    assert_eq!(status(&fixture), 2);
    assert!(fixture.drain_interrupt());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reset_disk_drops_its_queue_and_stays_off() {
    let mut fixture = fixture(8, AccessMode::ReadWrite).await;
    assert_eq!(fixture.submit_request(T_FLUSH, 0, &[], STATUS).await, 0);
    while fixture.read_register(virtio::INTERRUPT_STATUS) == 0 {
        tokio::task::yield_now().await;
    }
    fixture.write(DATA, &[0xCD; 512]).unwrap();
    fixture.stage_request(T_OUT, 1, &one(DATA, 512), STATUS);
    fixture.device.write(virtio::STATUS, &[0; 4]).unwrap();
    assert_eq!(fixture.read_register(virtio::INTERRUPT_STATUS), 0);
    assert_eq!(fixture.read_register(0x044), 0);
    fixture.configure_queue();
    assert_eq!(fixture.read_register(virtio::STATUS), 0);
    fixture.device.write(virtio::QUEUE_NOTIFY, &[0; 4]).unwrap();
    fixture.device.close().unwrap();
    assert_eq!(status(&fixture), 0xFF);
    assert_eq!(fixture.read(USED + 2, 2).unwrap(), 1_u16.to_le_bytes());
}

/// A request that ran before `DRIVER_OK` could outlive a reset and complete for the next driver.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_doorbell_before_driver_ok_starts_no_request() {
    let mut fixture = fixture(8, AccessMode::ReadWrite).await;
    fixture.configure_queue_without_driver_ok();
    fixture.stage_request(T_IN, 0, &one(DATA, 512), STATUS);
    fixture.device.write(virtio::QUEUE_NOTIFY, &[0; 4]).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(status(&fixture), 0xFF);
    assert_eq!(fixture.read(USED + 2, 2).unwrap(), [0; 2]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(unsafe_code)]
async fn component_aot_deserialize_runs() {
    let engine = device_engine().expect("engine builds");
    let artifact =
        precompile_component(&engine, crate::test_fixtures::wasm::BLOCK).expect("precompiles");
    assert_ne!(artifact, [] as [u8; 0]);
    // SAFETY: The artifact was produced from the trusted component above with the same engine.
    let component = unsafe { Component::deserialize(&engine, &artifact).expect("deserializes") };
    let mut fixture = fixture_with_disk(
        &engine,
        temporary_disk(8 * 512, AccessMode::ReadWrite),
        &component,
    )
    .await;
    assert_eq!(
        fixture
            .submit_request(T_IN, 0, &one(DATA, 512), STATUS)
            .await,
        0
    );
    assert_eq!(fixture.read(USED + 8, 4).unwrap(), 513_u32.to_le_bytes());
    assert_eq!(fixture.submit_request(T_FLUSH, 0, &[], STATUS).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn component_operates_on_shared_machine_ram() {
    use terra_hypervisor::memory::GuestMemory;
    let engine = device_engine().expect("engine builds");
    let mem = GuestMemory::from_ranges(&[(0, usize::try_from(RAM).unwrap())]).expect("maps");
    let disk = temporary_disk(8 * 512, AccessMode::ReadWrite);
    disk.write_at(2 * 512, &[&guest_bytes(&[0x5E; 512])])
        .expect("pattern in");
    let component =
        Component::new(&engine, crate::test_fixtures::wasm::BLOCK).expect("component compiles");
    let mut fixture = fixture_with_host(
        &engine,
        BlockHost::new(GuestRam::from_memory(mem.clone()), disk),
        &component,
    )
    .await;
    assert_eq!(
        fixture
            .submit_request(T_IN, 2, &one(DATA, 512), STATUS)
            .await,
        0
    );
    assert_eq!(mem.read(DATA, 512).unwrap(), [0x5E; 512]);
    assert_eq!(mem.read(STATUS, 1).unwrap(), [0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)]
async fn component_rejects_malformed_chains_without_writing_the_disk() {
    let mut fixture = fixture(8, AccessMode::ReadWrite).await;
    let header_addr = 0x1000;
    let mut header = [0; 16];
    header[..4].copy_from_slice(&T_OUT.to_le_bytes());
    fixture.write(header_addr, &header).unwrap();
    fixture.write(DATA, &[0xCD; 512]).unwrap();
    let header = (header_addr, 16_u32, 1_u16, 1_u16);
    let data = (DATA, 512, 1, 2);
    let tail = (STATUS, 1, 2, 0);
    let mut too_many_ranges = vec![header];
    too_many_ranges.extend((2..=66).map(|next| (DATA, 512, 1, next)));
    too_many_ranges.push(tail);
    let cases = [
        (
            "short header",
            vec![(header_addr, 15, 1, 1), data, tail],
            true,
        ),
        (
            "writable header",
            vec![(header_addr, 16, 3, 1), data, tail],
            true,
        ),
        ("missing status", vec![(header_addr, 16, 0, 0)], false),
        (
            "read-only status",
            vec![header, data, (STATUS, 1, 0, 0)],
            false,
        ),
        ("empty status", vec![header, data, (STATUS, 0, 2, 0)], false),
        ("long status", vec![header, data, (STATUS, 2, 2, 0)], false),
        (
            "wrong direction",
            vec![header, (DATA, 512, 3, 2), tail],
            true,
        ),
        (
            "mixed directions",
            vec![header, data, (DATA + 512, 512, 3, 3), tail],
            true,
        ),
        (
            "oversized buffer",
            vec![header, (DATA, 4096 + 512, 1, 2), tail],
            true,
        ),
        (
            "data outside RAM",
            vec![header, (u64::MAX, 512, 1, 2), tail],
            true,
        ),
        ("indirect descriptor", vec![header, (DATA, 32, 4, 0)], false),
        ("cycle", vec![(header_addr, 16, 1, 0)], false),
        ("invalid next", vec![(header_addr, 16, 1, 99)], false),
        ("too many ranges", too_many_ranges, true),
        (
            "partial sector",
            vec![header, (DATA, 100, 1, 2), tail],
            true,
        ),
    ];
    for (name, descriptors, completes_with_ioerr) in cases {
        fixture.write(STATUS, &[0xFF]).unwrap();
        fixture.stage_descriptors(&descriptors);
        let used_len = fixture.complete_request().await;
        assert_eq!(used_len, u32::from(completes_with_ioerr), "{name}");
        assert_eq!(
            status(&fixture),
            if completes_with_ioerr { 1 } else { 0xFF },
            "{name}"
        );
    }
    let result = fixture
        .submit_request(T_IN, 0, &one(DATA, 512), STATUS)
        .await;
    assert_eq!(result, 0);
    assert_eq!(fixture.read(DATA, 512).unwrap(), [0; 512]);
    // The write itself is valid; only its answer has nowhere to go. An unused request would be
    // retried forever and stall the guest's disk.
    fixture.stage_descriptors(&[header, data, (u64::MAX, 1, 2, 0)]);
    assert_eq!(fixture.complete_request().await, 0);
    let result = fixture
        .submit_request(T_IN, 0, &one(DATA, 512), STATUS)
        .await;
    assert_eq!(result, 0);
}

/// An image that its host file no longer covers fails reads.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn component_completes_a_failed_host_read_with_ioerr() {
    let file = tempfile::NamedTempFile::new().unwrap();
    file.as_file().set_len(4096).unwrap();
    let disk = DiskHandle::open(file.path(), AccessMode::ReadWrite).unwrap();
    file.as_file().set_len(0).unwrap();
    let mut fixture = fixture_with_grant(DiskGrant::File(disk)).await;
    let result = fixture
        .submit_request(T_IN, 0, &one(DATA, 512), STATUS)
        .await;
    assert_eq!(result, 1);
}

/// procfs files cannot be synced, so the flush fails on the host.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn component_completes_a_failed_host_sync_with_ioerr() {
    let path = std::path::Path::new("/proc/self/comm");
    let disk = DiskHandle::open(path, AccessMode::ReadOnly).unwrap();
    let mut fixture = fixture_with_grant(DiskGrant::File(disk)).await;
    assert_eq!(fixture.submit_request(T_FLUSH, 0, &[], STATUS).await, 1);
}
