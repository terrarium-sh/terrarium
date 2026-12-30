//! Loading the embedded guest kernel and installing boot and filesystem images.

use crate::recipe::Volume;
use crate::state::BoxRef;
use anyhow::{Context, Result};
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

pub(crate) const MIN_ROOTFS_MIB: u32 = read_unpacked_mib(ROOTFS_IMG_GZ);
pub(crate) const MIN_VOLUME_MIB: u32 = read_unpacked_mib(VOLUME_IMG_GZ);

const fn read_unpacked_mib(gz: &[u8]) -> u32 {
    match gz.last_chunk::<4>() {
        Some(unpacked_bytes) => u32::from_le_bytes(*unpacked_bytes).div_ceil(1 << 20),
        None => 0,
    }
}

fn write_sparse_chunk(out: &mut File, chunk: &[u8]) -> std::io::Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    if chunk.iter().all(|byte| *byte == 0) {
        let offset = i64::try_from(chunk.len()).map_err(std::io::Error::other)?;
        out.seek(SeekFrom::Current(offset))?;
        Ok(())
    } else {
        out.write_all(chunk)
    }
}

const STAGING_FILE_PREFIX: &str = ".terra-stage.";
const STAGING_FILE_SUFFIX: &str = ".tmp";

fn to_stage_path(path: &Path, attempt: u64) -> PathBuf {
    path.with_file_name(format!(
        "{STAGING_FILE_PREFIX}{attempt}.{}{STAGING_FILE_SUFFIX}",
        std::process::id()
    ))
}

fn is_staging_temp(name: &str) -> bool {
    name.starts_with(STAGING_FILE_PREFIX) && name.ends_with(STAGING_FILE_SUFFIX)
}

/// Remove abandoned staging files while holding the box lock.
pub(crate) fn sweep_staging_temps(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        if entry.file_name().to_str().is_some_and(is_staging_temp) {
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

/// Copy `src` into `out`, leaving a hole for each all-zero chunk, and return the bytes copied. The
/// caller sets the length: a hole at the end does not extend the file.
fn copy_sparse(src: &mut impl Read, out: &mut File) -> Result<u64> {
    crate::sys::make_sparse(out).context("making the image sparse")?;
    let mut buf = vec![0; 64 * 1024];
    let mut copied = 0;
    loop {
        let read = match src.read(&mut buf) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result.context("reading the image")?,
        };
        if read == 0 {
            return Ok(copied);
        }
        write_sparse_chunk(out, &buf[..read]).context("writing the image")?;
        copied += u64::try_from(read)?;
    }
}

pub(crate) fn install_sparse(
    path: &Path,
    src: &mut impl Read,
    finish: impl FnOnce(&File, u64) -> Result<()>,
) -> Result<()> {
    staged_write(path, |out| {
        let copied = copy_sparse(src, out)?;
        finish(out, copied)
    })
}

pub(crate) fn stage_rootfs_image(path: &Path, size_mib: u32) -> Result<StagedFile> {
    stage_image(path, size_mib, ROOTFS_IMG_GZ)
}

pub fn install_volume_image(path: &Path, size_mib: u32) -> Result<()> {
    stage_image(path, size_mib, VOLUME_IMG_GZ)?.commit()
}

/// Create the images a boot expects to find and does not make itself.
pub(crate) fn install_missing_volume_images(bx: &BoxRef, volumes: &[Volume]) -> Result<()> {
    for volume in volumes {
        let path = bx.get_volume_image_path(&volume.name);
        if volume.lifetime.survives_a_boot() && !path.try_exists()? {
            install_volume_image(&path, volume.size_mib)
                .with_context(|| format!("preparing volume image {}", path.display()))?;
        }
    }
    Ok(())
}

fn stage_image(path: &Path, size_mib: u32, gz: &[u8]) -> Result<StagedFile> {
    let mut staged = StagedFile::new(path)?;
    copy_sparse(&mut flate2::read::GzDecoder::new(gz), &mut staged.file)?;
    staged
        .file
        .set_len(u64::from(size_mib) * BYTES_PER_MIB)
        .with_context(|| format!("sizing {}", path.display()))?;
    Ok(staged)
}

pub(crate) struct ImageGrowth {
    path: PathBuf,
    original_bytes: u64,
    target_bytes: u64,
}

impl ImageGrowth {
    /// `None` for an image that is missing or already has this size. `alternative` is the fix for a
    /// smaller one besides raising `size_field`.
    pub(crate) fn plan(
        path: PathBuf,
        size_field: &str,
        size_mib: u32,
        alternative: &str,
    ) -> Result<Option<Self>> {
        let metadata = match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            metadata => metadata.with_context(|| format!("checking {}", path.display()))?,
        };
        anyhow::ensure!(
            metadata.is_file(),
            "{} is not a regular file",
            path.display()
        );
        let original_bytes = metadata.len();
        let target_bytes = u64::from(size_mib) * BYTES_PER_MIB;
        if original_bytes > target_bytes {
            let current_mib = original_bytes.div_ceil(BYTES_PER_MIB);
            anyhow::bail!(
                "{size_field} is {size_mib}, but {} is {current_mib} MiB and cannot shrink - \
                 set it to {current_mib} or more, or {alternative}",
                path.display()
            );
        }
        Ok((original_bytes < target_bytes).then_some(Self {
            path,
            original_bytes,
            target_bytes,
        }))
    }

    pub(crate) fn plan_volume(
        bx: &BoxRef,
        volume: &Volume,
        alternative: &str,
    ) -> Result<Option<Self>> {
        Self::plan(
            bx.get_volume_image_path(&volume.name),
            &format!("`size_mib` of volume '{}'", volume.name),
            volume.size_mib,
            alternative,
        )
    }

    fn resize(&self, bytes: u64) -> std::io::Result<()> {
        let image = crate::sys::open_regular_file_for_write(&self.path, false)?;
        crate::sys::make_sparse(&image)?;
        image.set_len(bytes)
    }
}

/// A kill before `apply` returns leaves larger images under the old recipe. No data is lost, and
/// applying the larger size again finishes the change.
pub(crate) fn grow_images(
    images: &[ImageGrowth],
    apply: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let result = images
        .iter()
        .try_for_each(|image| {
            image
                .resize(image.target_bytes)
                .with_context(|| format!("growing {}", image.path.display()))
        })
        .and_then(|()| apply());
    for image in images {
        let path = image.path.display();
        if result.is_ok() {
            eprintln!(
                "terra: {path} grew to {} MiB - the guest expands it at its next writable boot",
                image.target_bytes / BYTES_PER_MIB
            );
        } else if let Err(error) = image.resize(image.original_bytes) {
            eprintln!("terra: warning: could not restore the size of {path}: {error}");
        }
    }
    result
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

    fn plan_growth(path: PathBuf, size_mib: u32) -> Result<Option<ImageGrowth>> {
        ImageGrowth::plan(path, "`size_mib`", size_mib, "choose a new volume name")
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

        assert!(plan_growth(img.clone(), 4).unwrap().is_none());
        let growth = plan_growth(img.clone(), 16).unwrap().unwrap();
        assert!(grow_images(&[growth], || anyhow::bail!("the recipe write failed")).is_err());
        assert_eq!(std::fs::metadata(&img).unwrap().len(), 4 * mib);
        let growth = plan_growth(img.clone(), 16).unwrap().unwrap();
        grow_images(&[growth], || Ok(())).unwrap();
        assert_eq!(std::fs::metadata(&img).unwrap().len(), 16 * mib);
        assert!(plan_growth(img.clone(), 8).is_err());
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
            assert!(plan_growth(image.clone(), target).is_err());
            assert_eq!(std::fs::read(&redirected).unwrap(), b"original");
        }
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

    /// A new image is cut to the size the recipe asks for, so the smallest size a recipe may ask
    /// for must hold the whole prebaked filesystem.
    #[test]
    fn the_smallest_images_hold_the_prebaked_filesystems() {
        for (gz, min_mib) in [
            (ROOTFS_IMG_GZ, MIN_ROOTFS_MIB),
            (VOLUME_IMG_GZ, MIN_VOLUME_MIB),
        ] {
            let mut unpacked = flate2::read::GzDecoder::new(gz);
            let bytes = std::io::copy(&mut unpacked, &mut std::io::sink()).unwrap();
            assert!(bytes <= u64::from(min_mib) * BYTES_PER_MIB, "{bytes}");
        }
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
            assert!(is_staging_temp(
                staged
                    .staging
                    .temporary
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
            ));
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
    fn a_sweep_takes_only_files_with_staging_names() {
        let dir = tempfile::tempdir().unwrap();
        let staged = to_stage_path(&dir.path().join("rootfs.img"), 0);
        std::fs::write(&staged, b"staging").unwrap();
        let kept_names = ["vol-data.img", ".notes.4242.tmp", ".terra-stage.0.42.bak"];
        for name in kept_names {
            std::fs::write(dir.path().join(name), b"keep me").unwrap();
        }

        sweep_staging_temps(dir.path());

        assert!(!staged.exists());
        for name in kept_names {
            assert!(dir.path().join(name).exists(), "swept {name}");
        }
    }
}
