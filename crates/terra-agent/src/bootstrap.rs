use crate::mounts::{DATA_MOUNT_FLAGS, mount, mount_with_data};
use crate::workload::GuestUser;
use anyhow::{Context, Result, bail};
use rustix::mount::{MountFlags, MountPropagationFlags};
use std::fs::{self, File};
use std::io::{Seek, SeekFrom, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, FileExt, OpenOptionsExt as _, PermissionsExt};
use std::path::Path;
use std::process::Command;
use terra_protocol::guest_root::{
    PER_BOOT_DIR, PER_BOOT_DOAS_CONF, PER_BOOT_DOAS_DIR, PER_BOOT_LINK_DIR, PER_BOOT_LOCALTIME,
    PER_BOOT_RESOLV_CONF, PER_BOOT_SANDBOX_INFO,
};
use terra_protocol::{
    HostState, HostTime, Plan, PlanMode, RESIZE2FS_GUEST_PATH, ROOT_DEVICE, RootfsMount,
    WORKLOAD_ID,
};

const CLEAN_MOUNT: &str = "/mnt/clean";
/// systemd's default hard limit; the kernel's 4096 would cap workloads that raise
/// their soft limit to the hard one, as Node and build tools do.
const GUEST_OPEN_FILES_HARD_LIMIT: u64 = 524_288;
const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

fn raise_open_files_hard_limit() -> Result<()> {
    let limits = rustix::process::getrlimit(rustix::process::Resource::Nofile);
    rustix::process::setrlimit(
        rustix::process::Resource::Nofile,
        rustix::process::Rlimit {
            current: limits.current,
            // `None` is unlimited, which `map` keeps.
            maximum: limits
                .maximum
                .map(|maximum| maximum.max(GUEST_OPEN_FILES_HARD_LIMIT)),
        },
    )
    .context("raising the guest's open-file hard limit")
}

pub(crate) fn enter_root() -> Result<(Plan, crate::mux::Streams)> {
    const NEWROOT: &str = "/mnt/root";

    raise_open_files_hard_limit()?;
    mount("proc", "/proc", "proc", MountFlags::empty())?;
    mount("sysfs", "/sys", "sysfs", MountFlags::empty())?;
    fs::set_permissions("/dev/net/tun", fs::Permissions::from_mode(0o666))
        .context("enabling rootless guest networking on /dev/net/tun")?;
    fs::create_dir_all("/dev/pts")?;
    mount("devpts", "/dev/pts", "devpts", MountFlags::empty())?;
    fs::create_dir_all("/dev/shm")?;
    for (target, fstype) in [("/dev/shm", "tmpfs"), ("/sys/fs/cgroup", "cgroup2")] {
        if let Err(e) = mount(fstype, target, fstype, MountFlags::empty()) {
            eprintln!("terra-agent: warning: could not mount {target}: {e:#}");
        }
    }
    mount("tmpfs", "/mnt", "tmpfs", MountFlags::empty()).context("mounting the staging tmpfs")?;
    fs::create_dir_all(NEWROOT)?;
    fs::create_dir_all(CLEAN_MOUNT)?;

    let mut streams = crate::mux::GuestMux::connect()?;
    let (plan, host_state) = read_boot_plan(&mut streams.control)?;
    setup_env(&plan);
    apply_host_state(&host_state)?;
    for volume in &plan.volumes {
        grow_filesystem(&volume.dev);
    }
    match &plan.rootfs {
        RootfsMount::Writable => grow_filesystem(ROOT_DEVICE),
        RootfsMount::Overlay { upper_dev } => grow_filesystem(upper_dev),
        RootfsMount::ReadOnly => {}
    }
    mount_guest_root(&plan.rootfs, NEWROOT)?;
    for directory in ["proc", "sys", "dev", "terra"] {
        fs::create_dir_all(format!("{NEWROOT}/{directory}"))?;
    }
    for directory in ["proc", "sys", "dev"] {
        let source = format!("/{directory}");
        let target = format!("{NEWROOT}/{directory}");
        mount(&source, &target, "", MountFlags::BIND | MountFlags::REC)
            .with_context(|| format!("binding /{directory} into the guest root"))?;
    }
    std::env::set_current_dir(NEWROOT).context("entering the guest root")?;
    rustix::process::pivot_root(".", ".").context("switching to the guest root")?;
    rustix::mount::unmount(".", rustix::mount::UnmountFlags::DETACH)
        .context("detaching the boot root")?;
    std::env::set_current_dir("/").context("chdir after pivot_root")?;
    rustix::mount::mount_change(
        "/",
        MountPropagationFlags::SHARED | MountPropagationFlags::REC,
    )
    .context("making guest mounts shared for rootless containers")?;
    fs::create_dir_all("/run")?;
    mount("tmpfs", "/run", "tmpfs", DATA_MOUNT_FLAGS)?;
    fs::set_permissions("/run", fs::Permissions::from_mode(0o755))?;
    match GuestUser::from_plan(&plan) {
        GuestUser::Workload => prepare_workload_runtime_dir()?,
        GuestUser::Root => {}
    }
    match plan.rootfs {
        RootfsMount::ReadOnly => mount_scratch_directories()?,
        RootfsMount::Writable | RootfsMount::Overlay { .. } => {}
    }
    write_per_boot_files(Path::new(PER_BOOT_DIR), &plan)?;
    bind_per_boot_link_dir()?;
    Ok((plan, streams))
}

/// Roots baked before [`PER_BOOT_LINK_DIR`] existed still link into
/// [`PER_BOOT_DIR`] and lack the directory, so they boot without the bind.
fn bind_per_boot_link_dir() -> Result<()> {
    if !Path::new(PER_BOOT_LINK_DIR).is_dir() {
        return Ok(());
    }
    mount(PER_BOOT_DIR, PER_BOOT_LINK_DIR, "", MountFlags::BIND)
}

fn mount_guest_root(rootfs: &RootfsMount, new_root: &str) -> Result<()> {
    let mount_image = |target: &str, flags: MountFlags| {
        mount(ROOT_DEVICE, target, "ext4", flags).with_context(|| {
            if flags.contains(MountFlags::RDONLY) {
                format!(
                    "mounting the read-only guest rootfs image ({ROOT_DEVICE}); its journal may need replay - run `terra <box> setup --rebuild`"
                )
            } else {
                format!("mounting the guest rootfs image ({ROOT_DEVICE})")
            }
        })
    };
    match rootfs {
        RootfsMount::Writable => mount_image(new_root, MountFlags::empty()),
        RootfsMount::ReadOnly => mount_image(new_root, MountFlags::RDONLY),
        RootfsMount::Overlay { upper_dev } => {
            fs::create_dir_all("/mnt/upper")?;
            fs::create_dir_all("/mnt/lower")?;
            mount(upper_dev, "/mnt/upper", "ext4", MountFlags::empty())
                .with_context(|| format!("mounting the rootfs overlay volume ({upper_dev})"))?;
            for directory in ["/mnt/upper/upper", "/mnt/upper/work"] {
                fs::create_dir_all(directory).with_context(|| {
                    format!("preparing the rootfs overlay volume ({upper_dev})")
                })?;
            }
            mount_image("/mnt/lower", MountFlags::RDONLY)?;
            mount_with_data(
                "overlay",
                new_root,
                "overlay",
                MountFlags::empty(),
                c"lowerdir=/mnt/lower,upperdir=/mnt/upper/upper,workdir=/mnt/upper/work",
            )
            .with_context(|| format!("mounting the rootfs overlay on {upper_dev}"))
        }
    }
}

fn mount_scratch_directories() -> Result<()> {
    for target in ["/tmp", "/var/tmp"] {
        mount("tmpfs", target, "tmpfs", DATA_MOUNT_FLAGS)?;
        fs::set_permissions(target, fs::Permissions::from_mode(0o1777))?;
    }
    Ok(())
}

/// Reads the boot plan and the host state that follows it.
fn read_boot_plan(reader: &mut impl std::io::Read) -> Result<(Plan, HostState)> {
    let plan: Plan = terra_protocol::read_frame(reader)
        .context("reading the boot plan")?
        .ok_or_else(|| anyhow::anyhow!("control channel closed before receiving boot plan"))?;
    plan.validate_network()
        .context("validating guest network configuration")?;
    let host_state = terra_protocol::read_frame(reader)
        .context("reading the host state")?
        .ok_or_else(|| anyhow::anyhow!("control channel closed before receiving host state"))?;
    Ok((plan, host_state))
}

const SUPERBLOCK_OFFSET: u64 = 1024;
const SUPERBLOCK_LEN: usize = 1024;
const EXT4_MAGIC: u16 = 0xEF53;
const EXT4_MAX_LOG_BLOCK_SIZE: u32 = 6;
const SB_BLOCKS_COUNT_LO: usize = 0x04;
const SB_LOG_BLOCK_SIZE: usize = 0x18;
const SB_MAGIC: usize = 0x38;
const SB_FEATURE_INCOMPAT: usize = 0x60;
const SB_FEATURE_RO_COMPAT: usize = 0x64;
const SB_BLOCKS_COUNT_HI: usize = 0x150;
const INCOMPAT_64BIT: u32 = 0x80;
const RO_COMPAT_BIGALLOC: u32 = 0x200;

/// Whether the ext4 superblock of `device` already counts as many blocks as resize2fs would
/// resize to; any doubt answers `false`.
fn filesystem_already_spans_device(device: &str) -> bool {
    read_superblock(device).is_ok_and(|(superblock, device_bytes)| {
        superblock_spans_device(&superblock, device_bytes, rustix::param::page_size() as u64)
    })
}

fn read_superblock(device: &str) -> std::io::Result<(Vec<u8>, u64)> {
    let mut file = File::open(device)?;
    let device_bytes = file.seek(SeekFrom::End(0))?;
    let mut superblock = vec![0; SUPERBLOCK_LEN];
    file.read_exact_at(&mut superblock, SUPERBLOCK_OFFSET)?;
    Ok((superblock, device_bytes))
}

/// Mirrors resize2fs's default target size (the device rounded down to a page),
/// skipping its group-trimming adjustment: unequal sizes fall back to resizing.
/// A journal awaiting replay cannot change a count that already fills the device:
/// ext4 grows online only up to its device and never shrinks online.
fn superblock_spans_device(superblock: &[u8], device_bytes: u64, page_size: u64) -> bool {
    parse_superblock_span(superblock, device_bytes, page_size).unwrap_or(false)
}

fn parse_superblock_span(superblock: &[u8], device_bytes: u64, page_size: u64) -> Option<bool> {
    let word = |offset: usize| -> Option<u32> {
        let bytes = superblock.get(offset..offset + 4)?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    };
    let magic = superblock.get(SB_MAGIC..SB_MAGIC + 2)?;
    if u16::from_le_bytes(magic.try_into().ok()?) != EXT4_MAGIC {
        return Some(false);
    }
    let incompat = word(SB_FEATURE_INCOMPAT)?;
    if word(SB_FEATURE_RO_COMPAT)? & RO_COMPAT_BIGALLOC != 0 {
        return Some(false);
    }
    let log_block_size = word(SB_LOG_BLOCK_SIZE)?;
    if log_block_size > EXT4_MAX_LOG_BLOCK_SIZE {
        return Some(false);
    }
    let block_size = 1024u64 << log_block_size;
    let mut blocks = u64::from(word(SB_BLOCKS_COUNT_LO)?);
    if incompat & INCOMPAT_64BIT != 0 {
        blocks |= u64::from(word(SB_BLOCKS_COUNT_HI)?) << 32;
    }
    let mut device_blocks = device_bytes / block_size;
    if page_size > block_size {
        device_blocks &= !(page_size / block_size - 1);
    }
    Some(device_blocks == blocks)
}

/// Leaves setup's filesystems clean, failing if a volume or root stays writable.
/// A run boot remounts filesystems read-only when they are not busy.
pub(crate) fn leave_filesystems_clean(plan: &Plan) -> Result<()> {
    match plan.mode {
        PlanMode::Setup => {
            // Linux skips the caller and init, so only leftover guest processes die.
            // SAFETY: kill(2) with pid -1 touches no memory.
            #[allow(unsafe_code)]
            unsafe {
                libc::kill(-1, libc::SIGKILL);
            }
            let workdir = std::env::set_current_dir("/").context("leaving setup workdir");
            let volumes = unmount_setup_volumes(plan);
            let shares = crate::mounts::unmount_shares(plan);
            // Root-image writes could reach a shared directory if detachment failed.
            let root_paths = volumes.and(shares).and_then(|()| finalize_setup_root(plan));
            let root =
                retry_busy_mount(|| rustix::mount::mount_remount("/", MountFlags::RDONLY, ""))
                    .context("remounting the guest root read-only after setup");
            workdir.and(root_paths).and(root)
        }
        PlanMode::Run => {
            for volume in &plan.volumes {
                let _ = rustix::mount::mount_remount(
                    volume.guest.as_str(),
                    DATA_MOUNT_FLAGS | MountFlags::RDONLY,
                    "",
                );
            }
            let _ = rustix::mount::mount_remount("/", MountFlags::RDONLY, "");
            Ok(())
        }
    }
}

fn unmount_setup_volumes(plan: &Plan) -> Result<()> {
    let mut cleanup = Ok(());
    for volume in plan.volumes.iter().rev() {
        match retry_busy_mount(|| {
            rustix::mount::unmount(volume.guest.as_str(), rustix::mount::UnmountFlags::empty())
        }) {
            Ok(()) | Err(rustix::io::Errno::NOENT | rustix::io::Errno::INVAL) => {}
            Err(error) => {
                cleanup = cleanup.and(
                    Err(error).with_context(|| format!("unmounting setup volume {}", volume.guest)),
                );
            }
        }
    }
    cleanup
}

fn finalize_setup_root(plan: &Plan) -> Result<()> {
    let links = terra_protocol::guest_root::link_per_boot_files(Path::new("/"))
        .context("restoring the per-boot links setup replaced");
    let mount_points = crate::mounts::prepare_mount_points(plan);
    let workdir = plan.workload_workdir.as_ref().map_or(Ok(()), |workdir| {
        crate::workload::ensure_directory(Path::new(workdir), GuestUser::Workload)
            .with_context(|| format!("creating workdir {workdir}"))
    });
    links.and(mount_points).and(workdir)
}

fn retry_busy_mount(
    mut operation: impl FnMut() -> rustix::io::Result<()>,
) -> rustix::io::Result<()> {
    for _ in 1..MOUNT_CLEANUP_ATTEMPTS {
        match operation() {
            // A killed process releases its files while exiting, so EBUSY clears within moments.
            Err(rustix::io::Errno::BUSY) => std::thread::sleep(MOUNT_CLEANUP_RETRY_DELAY),
            result => return result,
        }
    }
    operation()
}

const MOUNT_CLEANUP_ATTEMPTS: u32 = 20;
const MOUNT_CLEANUP_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(50);

fn grow_filesystem(device: &str) {
    if filesystem_already_spans_device(device) {
        return;
    }
    if let Err(error) = mount(device, CLEAN_MOUNT, "ext4", MountFlags::empty()) {
        eprintln!("terra-agent: warning: {device} would not mount ({error:#}) - skipping resize");
        return;
    }
    if let Err(error) = rustix::mount::unmount(CLEAN_MOUNT, rustix::mount::UnmountFlags::empty()) {
        eprintln!(
            "terra-agent: warning: could not unmount {CLEAN_MOUNT} ({error}) - skipping resize"
        );
        let _ = rustix::mount::unmount(CLEAN_MOUNT, rustix::mount::UnmountFlags::DETACH);
        return;
    }
    match Command::new(RESIZE2FS_GUEST_PATH)
        .args(["-f", device])
        .status()
    {
        Ok(status) if status.success() => {}
        Ok(status) => eprintln!(
            "terra-agent: warning: resize2fs {device} exited {status} - image may be undersized"
        ),
        Err(error) => {
            eprintln!("terra-agent: warning: could not run resize2fs for {device}: {error}");
        }
    }
}

fn render_doas_policy(sudo: &[String]) -> String {
    use std::fmt::Write as _;
    let mut policy = String::from(
        "# Generated by terra from the recipe's `workload.sudo` - edits are overwritten.\n",
    );
    for command in sudo {
        if command.contains(['\n', '#']) {
            eprintln!("terra-agent: warning: skipping invalid sudo `{command}`");
            continue;
        }
        let _ = writeln!(policy, "permit nopass {WORKLOAD_ID} cmd {command}");
    }
    policy
}

fn write_per_boot_files(directory: &Path, plan: &Plan) -> Result<()> {
    let file = |name: &str| directory.join(name);
    fs::create_dir_all(directory).with_context(|| format!("creating {}", directory.display()))?;
    let write = |name: &str, contents: &[u8]| {
        let path = file(name);
        fs::write(&path, contents).with_context(|| format!("writing {}", path.display()))
    };
    write(
        PER_BOOT_RESOLV_CONF,
        crate::network::render_resolv_conf(plan.net).as_bytes(),
    )?;
    let doas_conf = file(PER_BOOT_DOAS_CONF);
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o640)
        .open(&doas_conf)
        .and_then(|mut policy| policy.write_all(render_doas_policy(&plan.sudo).as_bytes()))
        .with_context(|| format!("writing {}", doas_conf.display()))?;
    let doas_dir = file(PER_BOOT_DOAS_DIR);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o750)
        .create(&doas_dir)
        .with_context(|| format!("creating {}", doas_dir.display()))?;
    if let Some(bytes) = plan.host_tz.as_deref().filter(|bytes| !bytes.is_empty())
        && let Err(error) = write(PER_BOOT_LOCALTIME, bytes)
    {
        eprintln!("terra-agent: warning: {error:#}");
    }
    write(PER_BOOT_SANDBOX_INFO, plan.sandbox_info.as_bytes())
}

fn apply_host_state(state: &HostState) -> Result<()> {
    credit_entropy(&state.seed)?;
    let mut ready = [0];
    rustix::rand::getrandom(&mut ready, rustix::rand::GetRandomFlags::empty())
        .context("waiting for the guest CSPRNG")?;
    set_clock(state.time)
}

#[repr(C)]
struct EntropyCredit {
    entropy_bits: i32,
    byte_count: i32,
    bytes: [u8; 32],
}

#[allow(unsafe_code)]
fn credit_entropy(seed: &[u8; 32]) -> Result<()> {
    let random = fs::OpenOptions::new()
        .write(true)
        .open("/dev/random")
        .context("opening the guest entropy device")?;
    let credit = EntropyCredit {
        entropy_bits: 256,
        byte_count: 32,
        bytes: *seed,
    };
    // SAFETY: RNDADDENTROPY reads this exact C layout and all 32 bytes are a fresh trusted WASI secure-random seed, so crediting 256 bits is sound.
    let request =
        unsafe { rustix::ioctl::Setter::<{ linux_raw_sys::ioctl::RNDADDENTROPY }, _>::new(credit) };
    // SAFETY: `/dev/random` implements RNDADDENTROPY and `request` owns the matching input buffer for the call.
    unsafe { rustix::ioctl::ioctl(&random, request) }
        .map_err(std::io::Error::from)
        .context("crediting the guest CSPRNG")?;
    Ok(())
}

fn set_clock(time: HostTime) -> Result<()> {
    if time.nanoseconds >= 1_000_000_000 {
        bail!("invalid host clock sample");
    }
    rustix::time::clock_settime(
        rustix::time::ClockId::Realtime,
        rustix::time::Timespec {
            tv_sec: time.seconds,
            tv_nsec: time.nanoseconds.into(),
        },
    )
    .map_err(std::io::Error::from)
    .context("synchronizing the guest clock")?;
    Ok(())
}

/// Set the guest clock to the host's when they differ by five seconds or more.
pub(crate) fn sync_clock(time: HostTime) -> Result<()> {
    let current = rustix::time::clock_gettime(rustix::time::ClockId::Realtime);
    if current.tv_sec.abs_diff(time.seconds) < 5 {
        return Ok(());
    }
    set_clock(time)
}

#[allow(unsafe_code)]
fn prepare_workload_runtime_dir() -> Result<()> {
    let runtime_dir = format!("/run/user/{WORKLOAD_ID}");
    fs::create_dir_all(&runtime_dir).with_context(|| format!("creating {runtime_dir}"))?;
    fs::set_permissions(&runtime_dir, fs::Permissions::from_mode(0o700))?;
    crate::workload::hand_over(File::open(&runtime_dir)?, GuestUser::Workload)?;
    // SAFETY: no other thread touches the environment yet.
    unsafe { std::env::set_var("XDG_RUNTIME_DIR", runtime_dir) };
    Ok(())
}

#[allow(unsafe_code)]
fn setup_env(plan: &Plan) {
    // SAFETY: no other thread touches the environment yet.
    unsafe {
        std::env::set_var("PATH", DEFAULT_PATH);
        std::env::set_var("TERM", "xterm-256color");
        for (key, value) in &plan.env {
            if key.is_empty() || key.contains(['=', '\0']) || value.contains('\0') {
                eprintln!("terra-agent: warning: skipping invalid env key `{key}`");
                continue;
            }
            std::env::set_var(key, value);
        }
        std::env::set_var("HOME", terra_protocol::WORKLOAD_HOME);
    }
    let _ = rustix::system::sethostname(plan.hostname.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use terra_protocol::Plan;

    const PAGE: u64 = 4096;

    fn superblock(blocks: u64, log_block_size: u32, incompat: u32, ro_compat: u32) -> Vec<u8> {
        let mut sb = vec![0; SUPERBLOCK_LEN];
        let mut put =
            |offset: usize, value: &[u8]| sb[offset..offset + value.len()].copy_from_slice(value);
        put(0x04, &blocks.to_le_bytes()[..4]);
        put(0x18, &log_block_size.to_le_bytes());
        put(0x38, &EXT4_MAGIC.to_le_bytes());
        put(0x60, &incompat.to_le_bytes());
        put(0x64, &ro_compat.to_le_bytes());
        put(0x150, &blocks.to_le_bytes()[4..8]);
        sb
    }

    #[test]
    fn exact_size_match_skips_resize() {
        assert!(superblock_spans_device(
            &superblock(4096, 2, 0, 0),
            4096 * 4096,
            PAGE
        ));
    }

    #[test]
    fn larger_device_needs_resize() {
        assert!(!superblock_spans_device(
            &superblock(4096, 2, 0, 0),
            8192 * 4096,
            PAGE
        ));
    }

    #[test]
    fn device_size_is_rounded_down_to_a_page_for_small_blocks() {
        let sb = superblock(4096, 0, 0, 0);
        let device_bytes = 4096 * 1024 + 3 * 1024;
        assert!(superblock_spans_device(&sb, device_bytes, PAGE));
        assert!(!superblock_spans_device(&sb, device_bytes + 4096, PAGE));
    }

    #[test]
    fn sixty_four_bit_filesystems_use_the_high_block_count() {
        let blocks = (1u64 << 32) + 8;
        let sb = superblock(blocks, 2, INCOMPAT_64BIT, 0);
        assert!(superblock_spans_device(&sb, blocks * 4096, PAGE));
        assert!(!superblock_spans_device(&sb, 8 * 4096, PAGE));
    }

    /// Every boot after a poweroff without a clean unmount finds the journal flagged for
    /// replay; a filesystem that already fills its device still skips the resize.
    #[test]
    fn journal_awaiting_replay_still_skips_a_filled_device() {
        const INCOMPAT_RECOVER: u32 = 0x4;
        let sb = superblock(4096, 2, INCOMPAT_RECOVER, 0);
        assert!(superblock_spans_device(&sb, 4096 * 4096, PAGE));
        assert!(!superblock_spans_device(&sb, 8192 * 4096, PAGE));
    }

    /// A garbage block-size exponent would wrap `1024 << n` to zero and divide PID 1 by it.
    #[test]
    fn block_size_beyond_ext4s_maximum_needs_resize() {
        for log_block_size in [7, 54, 63, u32::MAX] {
            assert!(!superblock_spans_device(
                &superblock(0, log_block_size, 0, 0),
                4096 * 4096,
                PAGE
            ));
        }
    }

    #[test]
    fn bigalloc_and_bad_magic_need_resize() {
        let size = 4096 * 4096;
        assert!(!superblock_spans_device(
            &superblock(4096, 2, 0, RO_COMPAT_BIGALLOC),
            size,
            PAGE
        ));
        let mut sb = superblock(4096, 2, 0, 0);
        sb[0x38] = 0;
        assert!(!superblock_spans_device(&sb, size, PAGE));
    }

    #[test]
    fn truncated_superblock_needs_resize() {
        let sb = superblock(4096, 2, 0, 0);
        assert!(!superblock_spans_device(&sb[..0x40], 4096 * 4096, PAGE));
        assert!(!superblock_spans_device(&[], 0, PAGE));
    }

    fn test_plan() -> Plan {
        Plan::bare_run(None)
    }

    #[test]
    fn per_boot_files_follow_the_plan() {
        let directory = crate::create_scratch_path("bootstrap", "per-boot");
        let _ = fs::remove_dir_all(&directory);
        let read = |name: &str| fs::read_to_string(directory.join(name)).unwrap();
        let mode = |name: &str| {
            fs::metadata(directory.join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        let mut plan = test_plan();
        plan.net = terra_protocol::Net::Brokered;
        plan.sudo = vec!["/bin/ls".into(), "bad\ncmd".into(), "x # y".into()];
        plan.sandbox_info = "readme".into();
        plan.host_tz = None;
        write_per_boot_files(&directory, &plan).unwrap();
        assert!(read(PER_BOOT_RESOLV_CONF).starts_with("nameserver "));
        assert_eq!(
            read(PER_BOOT_DOAS_CONF).lines().collect::<Vec<_>>()[1..],
            [format!("permit nopass {WORKLOAD_ID} cmd /bin/ls")]
        );
        assert_eq!(mode(PER_BOOT_DOAS_CONF), 0o640);
        assert_eq!(mode(PER_BOOT_DOAS_DIR), 0o750);
        assert_eq!(
            fs::read_dir(directory.join(PER_BOOT_DOAS_DIR))
                .unwrap()
                .count(),
            0
        );
        assert_eq!(read(PER_BOOT_SANDBOX_INFO), "readme");
        assert!(!directory.join("localtime").exists());

        plan.net = terra_protocol::Net::LocalOnly;
        plan.host_tz = Some(b"tzdata".to_vec());
        write_per_boot_files(&directory, &plan).unwrap();
        assert_eq!(read(PER_BOOT_RESOLV_CONF), "# local_only\n");
        assert_eq!(read(PER_BOOT_LOCALTIME), "tzdata");
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn boot_plan_carries_host_state_and_hooks() {
        let mut plan = test_plan();
        plan.on_start.push("exit 99".into());
        let host_state = HostState {
            time: terra_protocol::HostTime {
                seconds: 12,
                nanoseconds: 34,
            },
            seed: [0; 32],
        };
        let mut frames = terra_protocol::encode_frame(&plan).unwrap();
        frames.extend(terra_protocol::encode_frame(&host_state).unwrap());
        assert_eq!(
            read_boot_plan(&mut frames.as_slice()).unwrap(),
            (plan.clone(), host_state)
        );
        let plan_only = terra_protocol::encode_frame(&plan).unwrap();
        assert!(read_boot_plan(&mut plan_only.as_slice()).is_err());
    }

    #[test]
    fn setup_env_allows_plan_to_override_path_and_term_while_preserving_home() {
        const CHILD: &str = "TERRA_TEST_SETUP_ENV_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "bootstrap::tests::setup_env_allows_plan_to_override_path_and_term_while_preserving_home", "--test-threads=1"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let inherited_path = std::env::var("PATH").ok();
        let mut env = std::collections::BTreeMap::new();
        env.insert(
            "PATH".to_string(),
            format!(
                "/custom/bin:{}",
                inherited_path.as_deref().unwrap_or(DEFAULT_PATH)
            ),
        );
        env.insert("TERM".to_string(), "custom-term".to_string());
        env.insert("HOME".to_string(), "/attempted/home".to_string());
        let mut plan = test_plan();
        plan.env = env;
        setup_env(&plan);
        assert!(std::env::var("PATH").unwrap().starts_with("/custom/bin:"));
        assert_eq!(std::env::var("TERM").unwrap(), "custom-term");
        assert_eq!(
            std::env::var("HOME").unwrap(),
            terra_protocol::WORKLOAD_HOME
        );
    }
}
