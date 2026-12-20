//! Loading the embedded guest kernel and installing boot and filesystem images.

use anyhow::{Context, Result, bail};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use terra_protocol::guest_image::GuestImage;
use terra_protocol::packed_image::PackedImage;

static ROOTFS_IMG_GZ: &[u8] = include_bytes!(env!("TERRA_ROOTFS_IMG"));

/// The prebaked *empty* filesystem for scratch volumes
static VOLUME_IMG_GZ: &[u8] = include_bytes!(env!("TERRA_VOLUME_IMG"));

/// The guest kernel from the pinned kernel source; the Makefile sets
/// `TERRA_KERNEL_IMAGE`.
static KERNEL_PACKED: &[u8] = marked_image(
    include_bytes!(env!("TERRA_KERNEL_IMAGE")),
    GuestImage::Kernel,
);

/// A read-only ext4 with the guest agent and `resize2fs`. The guest's root
/// filesystem is this volume, never a host directory.
static BOOT_PACKED: &[u8] =
    marked_image(include_bytes!(env!("TERRA_BOOT_IMAGE")), GuestImage::Boot);

/// Fails the build, not the first boot, when `make` has not rebuilt an embedded image for this
/// protocol.
const fn marked_image(bytes: &'static [u8], kind: GuestImage) -> &'static [u8] {
    assert!(
        terra_protocol::packed_image::has_marker(bytes, kind),
        "an embedded guest image is stale; run `make` to rebuild the kernel and boot images"
    );
    bytes
}

pub(crate) const BYTES_PER_MIB: u64 = 1024 * 1024;

pub(crate) fn write_sparse_chunk(out: &mut File, chunk: &[u8]) -> std::io::Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    if chunk.iter().all(|byte| *byte == 0) {
        let offset = i64::try_from(chunk.len()).map_err(std::io::Error::other)?;
        out.seek(SeekFrom::Current(offset))?;
        Ok(())
    } else {
        out.write_all(chunk)
    }
}

fn to_stage_path(path: &Path, attempt: u64) -> PathBuf {
    path.with_file_name(format!(".terra-stage.{attempt}.{}.tmp", std::process::id()))
}

fn parse_staged_pid(name: &str) -> Option<u32> {
    name.strip_prefix('.')?
        .strip_suffix(".tmp")?
        .rsplit('.')
        .next()?
        .parse()
        .ok()
}

/// Remove staging temporaries whose writer is gone: `is_alive` answers for
/// the pid in a temp's name, and a live writer keeps its temporary - only it
/// knows how far the write got.
pub(crate) fn sweep_staging_temps(dir: &Path, is_alive: impl Fn(u32) -> bool) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let Some(pid) = entry.file_name().to_str().and_then(parse_staged_pid) else {
            continue;
        };
        if !is_alive(pid) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

pub(crate) struct StagedFile {
    file: File,
    staging: StagedPath,
}

struct StagedPath {
    temporary: PathBuf,
    destination: PathBuf,
    #[cfg(unix)]
    parent: File,
}

impl Drop for StagedPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.temporary);
    }
}

impl StagedFile {
    pub(crate) fn file_mut(&mut self) -> &mut File {
        &mut self.file
    }

    pub(crate) fn new(path: &Path) -> Result<Self> {
        #[cfg(unix)]
        let parent = File::open(
            path.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new(".")),
        )?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut attempt = 0u64;
        let (temporary, file) = loop {
            let temporary = to_stage_path(path, attempt);
            if temporary != path {
                match options.open(&temporary) {
                    Ok(file) => break (temporary, file),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => {
                        return Err(error)
                            .with_context(|| format!("creating {}", temporary.display()));
                    }
                }
            }
            attempt = attempt.checked_add(1).context("too many staging files")?;
        };
        Ok(Self {
            file,
            staging: StagedPath {
                temporary,
                destination: path.to_owned(),
                #[cfg(unix)]
                parent,
            },
        })
    }

    pub(crate) fn commit(self) -> Result<()> {
        let Self { file, staging } = self;
        let result = file.sync_all().context("syncing the staged file");
        drop(file);
        result?;
        std::fs::rename(&staging.temporary, &staging.destination)
            .with_context(|| format!("installing {}", staging.destination.display()))?;
        #[cfg(unix)]
        staging
            .parent
            .sync_all()
            .context("syncing the parent directory")?;
        Ok(())
    }
}

pub(crate) fn staged_write(path: &Path, write: impl FnOnce(&mut File) -> Result<()>) -> Result<()> {
    let mut staged = StagedFile::new(path)?;
    write(&mut staged.file)?;
    staged.commit()
}

fn install_sparse(
    path: &Path,
    src: &mut impl Read,
    finish: impl FnOnce(&File, u64) -> Result<()>,
) -> Result<()> {
    staged_write(path, |out| {
        crate::sys::make_sparse(out)
            .with_context(|| format!("making {} sparse", path.display()))?;
        let mut buf = vec![0; 64 * 1024];
        let mut written = 0;
        loop {
            let read = match src.read(&mut buf) {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                result => result.with_context(|| format!("unpacking {}", path.display()))?,
            };
            if read == 0 {
                break;
            }
            write_sparse_chunk(out, &buf[..read])
                .with_context(|| format!("unpacking {}", path.display()))?;
            written += u64::try_from(read).unwrap_or_default();
        }
        finish(out, written)
    })
}

/// Write the prebaked root filesystem to `path`, sized to `size_mib` (sparse;
/// setup's VM grows the filesystem into it).
pub fn install_or_grow_rootfs_image(path: &Path, size_mib: u32) -> Result<()> {
    install_or_grow_image(path, size_mib, ROOTFS_IMG_GZ, "hw.rootfs_mib")
}

pub fn install_or_grow_volume_image(path: &Path, size_mib: u32) -> Result<()> {
    install_or_grow_image(path, size_mib, VOLUME_IMG_GZ, "size_mib")
}

fn install_or_grow_image(path: &Path, size_mib: u32, gz: &[u8], field: &str) -> Result<()> {
    let target = u64::from(size_mib) * BYTES_PER_MIB;
    if path.exists() {
        return grow_image(path, target, field);
    }
    // One byte past the cap proves it does not fit without unpacking it all.
    let mut bounded = flate2::read::GzDecoder::new(gz).take(target + 1);
    install_sparse(path, &mut bounded, |out, baked| {
        if target < baked {
            bail!(
                "{field} is {size_mib} MiB, but the prebaked filesystem needs at least {} MiB; raise {field}",
                unpacked_size(gz).div_ceil(BYTES_PER_MIB)
            );
        }
        out.set_len(target)
            .with_context(|| format!("sizing {}", path.display()))
    })
}

/// The gzip trailer's ISIZE: the unpacked length modulo 4 GiB, exact for the baked images.
fn unpacked_size(gz: &[u8]) -> u64 {
    gz.last_chunk::<4>()
        .map_or(0, |isize| u64::from(u32::from_le_bytes(*isize)))
}

/// Growing a sparse image is free; shrinking would truncate the filesystem
/// inside it, so a smaller size only warns and keeps the current size.
fn grow_image(path: &Path, target: u64, field: &str) -> Result<()> {
    let image = crate::sys::open_regular_file_for_write(path, false)
        .with_context(|| format!("opening {}", path.display()))?;
    let current = image
        .metadata()
        .with_context(|| format!("reading {}", path.display()))?
        .len();
    let mib = |n: u64| n.div_ceil(BYTES_PER_MIB);
    let name = path.file_name().unwrap_or(path.as_os_str()).display();
    match target.cmp(&current) {
        std::cmp::Ordering::Equal => {}
        std::cmp::Ordering::Greater => {
            crate::sys::make_sparse(&image)
                .with_context(|| format!("making {} sparse", path.display()))?;
            image
                .set_len(target)
                .with_context(|| format!("growing {}", path.display()))?;
            log::info!(
                "{field} raised to {} MiB; guest filesystem {} will expand on boot",
                mib(target),
                name
            );
            eprintln!(
                "terra: {field} raised to {} MiB - the guest will expand {} on this boot",
                mib(target),
                name
            );
        }
        std::cmp::Ordering::Less => {
            log::warn!(
                "{field} is {} MiB but {} is {} MiB; keeping existing filesystem size (`terra rm`, then `terra setup`, rebuilds it)",
                mib(target),
                name,
                mib(current)
            );
            eprintln!(
                "terra: warning: {field} is {} MiB but {} is already {} MiB; \
                 shrinking would truncate the filesystem, so the existing size is kept \
                 (`terra rm`, then `terra setup`, rebuilds the box at the smaller size)",
                mib(target),
                name,
                mib(current),
            );
        }
    }
    Ok(())
}

pub fn load_kernel() -> Result<PackedImage<'static>> {
    Ok(PackedImage::parse(KERNEL_PACKED, GuestImage::Kernel)?)
}

pub fn load_boot_image() -> Result<PackedImage<'static>> {
    Ok(PackedImage::parse(BOOT_PACKED, GuestImage::Boot)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loading_kernel_leaves_no_files_on_disk() {
        let home = crate::sys::TestHome::new();
        let kernel = load_kernel().unwrap();
        assert_ne!(kernel.image_bytes(), 0);
        assert_eq!(std::fs::read_dir(home.get_path()).unwrap().count(), 0);
    }

    #[test]
    fn loading_boot_image_leaves_no_files_on_disk() {
        let home = crate::sys::TestHome::new();
        let image = load_boot_image().unwrap();
        assert_ne!(image.image_bytes(), 0);
        assert_eq!(std::fs::read_dir(home.get_path()).unwrap().count(), 0);
    }

    #[test]
    fn resizing_grows_but_never_shrinks() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join(crate::state::ROOTFS_FILE);
        let mib = 1024 * 1024;
        std::fs::write(&img, vec![0u8; 0]).unwrap();
        File::options()
            .write(true)
            .open(&img)
            .unwrap()
            .set_len(4 * mib)
            .unwrap();

        grow_image(&img, 4 * mib, "hw.rootfs_mib").unwrap(); // unchanged
        assert_eq!(std::fs::metadata(&img).unwrap().len(), 4 * mib);

        grow_image(&img, 16 * mib, "hw.rootfs_mib").unwrap(); // grows
        assert_eq!(std::fs::metadata(&img).unwrap().len(), 16 * mib);

        grow_image(&img, 8 * mib, "hw.rootfs_mib").unwrap(); // refuses to shrink
        assert_eq!(std::fs::metadata(&img).unwrap().len(), 16 * mib);
    }

    #[test]
    fn resizing_an_image_rejects_symlink_redirection() {
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("vol-data.img");
        let redirected = directory.path().join("outside");
        std::fs::write(&redirected, b"original").unwrap();
        crate::sys::symlink_file(&redirected, &image).unwrap();

        for target in [0, 8, 16] {
            assert!(grow_image(&image, target, "size_mib").is_err());
            assert_eq!(std::fs::read(&redirected).unwrap(), b"original");
        }
        assert!(install_or_grow_rootfs_image(&image, 1).is_err());
        assert!(install_or_grow_volume_image(&image, 1).is_err());
    }

    #[test]
    fn a_rootfs_smaller_than_the_prebaked_image_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert!(install_or_grow_rootfs_image(&dir.path().join("tiny.img"), 1).is_err());
    }

    #[test]
    fn sparse_install_preserves_contents_and_trailing_hole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.img");
        let mut bytes = vec![1; 64 * 1024];
        bytes.extend(vec![0; 64 * 1024]);
        bytes.extend(vec![2; 64 * 1024]);
        bytes.extend(vec![0; 64 * 1024]);
        let mut source = bytes.as_slice();

        install_sparse(&path, &mut source, |out, written| {
            out.set_len(written)?;
            Ok(())
        })
        .unwrap();

        assert_eq!(std::fs::metadata(&path).unwrap().len(), bytes.len() as u64);
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }

    /// Nothing is renamed into place until it is whole, and a payload that was
    /// refused takes its temporary with it. A leftover named like the thing it
    /// was going to be is the failure: in a box's state directory
    /// [`crate::state::BoxRef::unused_volume_images`] would read it as a
    /// volume image.
    #[test]
    fn a_refused_payload_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("vol-data.img");

        // A prebaked filesystem that does not fit is the refusal every caller
        // can actually reach.
        assert!(install_or_grow_volume_image(&img, 1).is_err());
        assert!(!img.exists(), "a half-written image was installed");
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(left.is_empty(), "a temporary was left behind: {left:?}");
    }

    /// resize2fs aborts growing a filesystem with a resize inode past 1024x its
    /// baked size, leaving a 16 GiB volume with an 8 MiB filesystem flagged with errors.
    #[test]
    fn prebaked_filesystems_carry_no_resize_inode() {
        const SUPERBLOCK_COMPAT_OFFSET: usize = 1024 + 0x5C;
        const COMPAT_RESIZE_INODE: u32 = 0x10;
        for gz in [ROOTFS_IMG_GZ, VOLUME_IMG_GZ] {
            let mut head = [0; SUPERBLOCK_COMPAT_OFFSET + 4];
            flate2::read::GzDecoder::new(gz)
                .read_exact(&mut head)
                .unwrap();
            let compat = u32::from_le_bytes(head[SUPERBLOCK_COMPAT_OFFSET..].try_into().unwrap());
            assert_eq!(compat & COMPAT_RESIZE_INODE, 0);
        }
    }

    /// The refusal names the smallest size that fits, and that size does fit.
    #[test]
    fn a_volume_too_small_for_the_prebaked_filesystem_names_the_minimum() {
        let dir = tempfile::tempdir().unwrap();
        let minimum = u32::try_from(unpacked_size(VOLUME_IMG_GZ).div_ceil(BYTES_PER_MIB)).unwrap();

        let err = install_or_grow_volume_image(&dir.path().join("small.img"), minimum - 1)
            .expect_err("one MiB under the prebaked filesystem");
        assert!(
            err.to_string()
                .contains(&format!("needs at least {minimum} MiB")),
            "{err}"
        );
        install_or_grow_volume_image(&dir.path().join("fits.img"), minimum).unwrap();
    }

    /// A staged write replaces its target only through the final rename: a
    /// failure anywhere in filling the temporary leaves what was installed
    /// byte-identical and takes the temporary with it.
    #[test]
    fn a_failed_staged_write_leaves_the_installed_file_alone() {
        use std::io::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join(crate::state::ROOTFS_FILE);
        std::fs::write(&target, b"old bytes").unwrap();

        let err = staged_write(&target, |out| {
            out.write_all(b"half of something")?;
            anyhow::bail!("the write failed")
        })
        .expect_err("the closure failed on purpose");
        assert!(err.to_string().contains("the write failed"), "{err}");
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"old bytes",
            "a failed write replaced the live file"
        );
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left.len(), 1, "no temporary was left behind: {left:?}");

        staged_write(&target, |out| {
            out.write_all(b"fresh bytes")?;
            Ok(())
        })
        .expect("an uneventful write installs");
        assert_eq!(std::fs::read(&target).unwrap(), b"fresh bytes");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        let target_dir = dir.path().join("target-dir");
        std::fs::create_dir(&target_dir).unwrap();
        assert!(staged_write(&target_dir, |_| Ok(())).is_err());
        assert!(!to_stage_path(&target_dir, 0).exists());
    }

    #[test]
    fn stale_staging_files_do_not_block_installation() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("image.img");
        for attempt in 0..3 {
            std::fs::write(to_stage_path(&target, attempt), b"stale").unwrap();
        }
        staged_write(&target, |out| {
            std::io::Write::write_all(out, b"new")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert_eq!(std::fs::read(to_stage_path(&target, 0)).unwrap(), b"stale");
        assert!(!to_stage_path(&target, 3).exists());
    }

    #[test]
    fn staging_names_stay_bounded_and_do_not_use_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        let reserved_name = to_stage_path(&dir.path().join("file"), 0);
        for target in [dir.path().join("x".repeat(255)), reserved_name] {
            let mut staged = StagedFile::new(&target).unwrap();
            assert_ne!(staged.staging.temporary, target);
            assert_eq!(staged.staging.temporary.parent(), target.parent());
            assert_eq!(
                parse_staged_pid(
                    staged
                        .staging
                        .temporary
                        .file_name()
                        .unwrap()
                        .to_str()
                        .unwrap()
                ),
                Some(std::process::id())
            );
            std::io::Write::write_all(staged.file_mut(), b"new").unwrap();
            assert!(!target.exists());
            staged.commit().unwrap();
            assert_eq!(std::fs::read(&target).unwrap(), b"new");
            std::fs::remove_file(target).unwrap();
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn a_staged_symlink_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("image.img");
        let redirected = dir.path().join("redirected");
        std::fs::write(&redirected, b"original").unwrap();
        crate::sys::symlink_file(&redirected, to_stage_path(&target, 0)).unwrap();

        staged_write(&target, |_| Ok(())).unwrap();
        assert!(target.is_file());
        assert_eq!(std::fs::read(&redirected).unwrap(), b"original");
    }

    #[test]
    fn a_staged_write_replaces_a_symlink_destination() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("image.img");
        let redirected = dir.path().join("redirected");
        std::fs::write(&redirected, b"original").unwrap();
        crate::sys::symlink_file(&redirected, &target).unwrap();

        staged_write(&target, |_| Ok(())).unwrap();
        assert!(std::fs::symlink_metadata(&target).unwrap().is_file());
        assert_eq!(std::fs::read(&redirected).unwrap(), b"original");
    }

    #[test]
    fn a_staged_write_follows_a_parent_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real_parent = dir.path().join("real");
        std::fs::create_dir(&real_parent).unwrap();
        let linked_parent = dir.path().join("linked");
        crate::sys::symlink_dir(&real_parent, &linked_parent).unwrap();

        staged_write(&linked_parent.join("image.img"), |_| Ok(())).unwrap();
        assert!(real_parent.join("image.img").is_file());
    }

    #[test]
    fn read_stage_pid_from_the_writer_name() {
        assert_eq!(parse_staged_pid(".rootfs.img.42.tmp"), Some(42));
        assert_eq!(parse_staged_pid(".boot-deadbeef.7.tmp"), Some(7));
        for other in ["vol-data.img", ".half", ".x.nopid.tmp", "", ".tmp"] {
            assert_eq!(
                parse_staged_pid(other),
                None,
                "{other:?} is not a staging temp"
            );
        }
    }

    /// The staging sweep trusts only the pid in the name: a writer
    /// that may still be running keeps its temporary, a dead one's is taken,
    /// and anything not named like a staging temp is nobody's to remove.
    #[test]
    fn a_sweep_takes_a_dead_writers_temp_and_keeps_a_live_ones() {
        let dir = tempfile::tempdir().unwrap();
        let mine = format!(".rootfs.img.{}.tmp", std::process::id());
        std::fs::write(dir.path().join(&mine), b"staging").unwrap();
        std::fs::write(dir.path().join(".vmlinux-abc.4242.tmp"), b"staging").unwrap();
        std::fs::write(dir.path().join("vol-data.img"), b"installed").unwrap();
        std::fs::write(dir.path().join(".stray"), b"?").unwrap();

        sweep_staging_temps(dir.path(), |pid| pid == std::process::id());

        assert!(
            dir.path().join(&mine).exists(),
            "our own staging temp was swept"
        );
        assert!(!dir.path().join(".vmlinux-abc.4242.tmp").exists());
        assert!(
            dir.path().join("vol-data.img").exists(),
            "an installed file was swept"
        );
        assert!(
            dir.path().join(".stray").exists(),
            "something not ours was swept"
        );

        // Under a box's lock no writer predates the run: everything staged goes.
        sweep_staging_temps(dir.path(), |_| false);
        assert!(!dir.path().join(&mine).exists());
    }
}
