use std::sync::atomic::AtomicU8;
use terra_runtime::component::AccessMode;
use terra_runtime::component::block::backing::{BlockBacking, FileDisk};
use terra_runtime::memory::GuestRam;

fn filled_guest_bytes(byte: u8, count: usize) -> Vec<AtomicU8> {
    std::iter::repeat_with(|| AtomicU8::new(byte))
        .take(count)
        .collect()
}

#[test]
fn file_grants_retain_the_opened_file_after_path_replacement() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("disk");
    std::fs::write(&path, [1; 16]).unwrap();
    let mut disk = FileDisk::open(&path, AccessMode::ReadWrite).unwrap();
    std::fs::rename(&path, directory.path().join("original")).unwrap();
    std::fs::write(&path, [2; 16]).unwrap();
    disk.write_at(0, &[&filled_guest_bytes(3, 1)]).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), [2; 16]);
    assert_eq!(
        std::fs::read(directory.path().join("original")).unwrap()[0],
        3
    );
    let null_device = if cfg!(windows) { "NUL" } else { "/dev/null" };
    assert!(FileDisk::open(std::path::Path::new(null_device), AccessMode::ReadWrite).is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn file_discard_reclaims_allocated_blocks() {
    use std::os::unix::fs::MetadataExt as _;

    let file = tempfile::NamedTempFile::new().unwrap();
    file.as_file().set_len(1 << 20).unwrap();
    let mut disk = FileDisk::open(file.path(), AccessMode::ReadWrite).unwrap();
    disk.write_at(0, &[&filled_guest_bytes(0xa5, 128 << 10)])
        .unwrap();
    let allocated = file.as_file().metadata().unwrap().blocks();
    disk.discard(0, 128 << 10).unwrap();
    assert!(file.as_file().metadata().unwrap().blocks() < allocated);
}

#[cfg(windows)]
#[test]
fn file_discard_reclaims_allocated_bytes() {
    let file = tempfile::NamedTempFile::new().unwrap();
    file.as_file().set_len(1 << 20).unwrap();
    let mut disk = FileDisk::open(file.path(), AccessMode::ReadWrite).unwrap();
    disk.write_at(0, &[&filled_guest_bytes(0xa5, 128 << 10)])
        .unwrap();
    let allocated = read_allocated_bytes(file.as_file());
    disk.discard(0, 128 << 10).unwrap();
    assert!(read_allocated_bytes(file.as_file()) < allocated);
}

#[cfg(windows)]
fn read_allocated_bytes(file: &std::fs::File) -> u64 {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_STANDARD_INFO, FileStandardInfo, GetFileInformationByHandleEx,
    };

    let mut info = FILE_STANDARD_INFO::default();
    #[allow(unsafe_code)]
    let result = unsafe {
        // SAFETY: `file` owns the handle and `info` has the exact output-buffer size.
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileStandardInfo,
            (&raw mut info).cast(),
            u32::try_from(core::mem::size_of::<FILE_STANDARD_INFO>()).unwrap(),
        )
    };
    assert_ne!(result, 0);
    u64::try_from(info.AllocationSize).unwrap()
}

#[test]
fn boot_results_require_mapped_aligned_addresses_and_one_acceptance() {
    use terra_runtime::component::vmm::{BootEntry, PreparedMachine, VirtualMachine};
    use terra_runtime::machine::{Architecture, MachineConfig};
    struct Machine(terra_runtime::memory::GuestRam);
    impl VirtualMachine for Machine {
        fn memory(&self) -> wasmtime::Result<terra_runtime::memory::GuestRam> {
            Ok(self.0.clone())
        }
    }
    let config = MachineConfig::new(Architecture::Arm, 4096, 1, Vec::new()).unwrap();
    let mut machine = PreparedMachine::new(
        config,
        Machine(terra_runtime::memory::GuestRam::new(4096).unwrap()),
    );
    for (entry, boot_argument) in [(u64::MAX, 0), (4096, 0), (1, 0), (0, 4096), (0, u64::MAX)] {
        assert!(
            machine
                .accept_boot(BootEntry {
                    entry,
                    boot_argument
                })
                .is_err()
        );
    }
    machine
        .accept_boot(BootEntry {
            entry: 0,
            boot_argument: 0,
        })
        .unwrap();
    assert!(
        machine
            .accept_boot(BootEntry {
                entry: 0,
                boot_argument: 0
            })
            .is_err()
    );
}

#[test]
fn nonzero_guest_base_keeps_capacity_and_address_bounds_distinct() {
    use terra_hypervisor::memory::GuestMemory;

    let ram = GuestRam::from_memory(GuestMemory::from_ranges(&[(0x10_0000, 0x4000)]).expect("RAM"));
    assert_eq!(ram.mapped_bytes(), 0x4000);
    assert_eq!(ram.address_limit(), 0x10_4000);
}
