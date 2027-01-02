//! Loading the embedded guest kernel and installing boot and filesystem images.

use crate::recipe::Volume;
use crate::staging::{StagedFile, stage_file};
use crate::state::BoxRef;
use anyhow::{Context, Result};
use std::cmp::Ordering;
use std::fs::File;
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

pub(crate) fn stage_sparse(
    path: &Path,
    src: &mut impl Read,
    finish: impl FnOnce(&File, u64) -> Result<()>,
) -> Result<StagedFile> {
    stage_file(path, |out| {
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

fn stage_image(path: &Path, size_mib: u32, gz: &[u8]) -> Result<StagedFile> {
    stage_sparse(path, &mut flate2::read::GzDecoder::new(gz), |out, _| {
        out.set_len(u64::from(size_mib) * BYTES_PER_MIB)
            .with_context(|| format!("sizing {}", path.display()))
    })
}

pub(crate) struct ImageGrowth {
    path: PathBuf,
    target_bytes: u64,
}

pub(crate) enum ImageResize {
    /// The image is the wanted size, or missing.
    Keep,
    GrowAndSync(ImageGrowth),
    TooSmall(String),
}

impl ImageResize {
    pub(crate) fn plan(
        path: PathBuf,
        size_field: &str,
        size_mib: u32,
        applied_size_mib: Option<u32>,
    ) -> Result<Self> {
        let metadata = match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Self::Keep),
            metadata => metadata.with_context(|| format!("checking {}", path.display()))?,
        };
        anyhow::ensure!(
            metadata.is_file(),
            "{} is not a regular file",
            path.display()
        );
        let target_bytes = u64::from(size_mib) * BYTES_PER_MIB;
        Ok(match metadata.len().cmp(&target_bytes) {
            Ordering::Equal if applied_size_mib == Some(size_mib) => Self::Keep,
            Ordering::Less | Ordering::Equal => {
                Self::GrowAndSync(ImageGrowth { path, target_bytes })
            }
            Ordering::Greater => {
                let current_mib = metadata.len().div_ceil(BYTES_PER_MIB);
                Self::TooSmall(format!(
                    "{size_field} is {size_mib}, but {} is {current_mib} MiB and cannot shrink - \
                     set it to {current_mib} or more",
                    crate::render::escape_printable_path(&path)
                ))
            }
        })
    }

    pub(crate) fn plan_volume(
        bx: &BoxRef,
        volume: &Volume,
        applied_volumes: &[Volume],
    ) -> Result<Self> {
        let applied_size_mib = applied_volumes
            .iter()
            .find(|applied| applied.name == volume.name)
            .map(|applied| applied.size_mib);
        Self::plan(
            bx.get_volume_image_path(&volume.name),
            &format!("`size_mib` of volume '{}'", volume.name),
            volume.size_mib,
            applied_size_mib,
        )
    }
}

impl ImageGrowth {
    fn grow_and_sync(
        &self,
        sync: impl FnOnce(&File) -> std::io::Result<()>,
    ) -> std::io::Result<bool> {
        let image =
            crate::sys::open_regular_file_for_write(&self.path, crate::sys::WriteOpen::Existing)?;
        let grew = image.metadata()?.len() < self.target_bytes;
        if grew {
            crate::sys::make_sparse(&image)?;
            image.set_len(self.target_bytes)?;
        }
        sync(&image)?;
        Ok(grew)
    }
}

/// A failure leaves the images it reached larger under the old recipe; running the command again
/// finishes the change.
pub(crate) fn grow_images(images: &[ImageGrowth]) -> Result<()> {
    for image in images {
        let path = image.path.display();
        if image
            .grow_and_sync(File::sync_all)
            .with_context(|| format!("growing and syncing {path}"))?
        {
            eprintln!(
                "terra: {path} grew to {} MiB - the guest expands it at its next writable boot",
                image.target_bytes / BYTES_PER_MIB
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

    fn plan_resize(path: &Path, size_mib: u32) -> Result<ImageResize> {
        ImageResize::plan(path.to_path_buf(), "`size_mib`", size_mib, Some(size_mib))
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

        assert!(matches!(plan_resize(&img, 4).unwrap(), ImageResize::Keep));
        let ImageResize::GrowAndSync(growth) = plan_resize(&img, 16).unwrap() else {
            panic!("expected image growth")
        };
        grow_images(&[growth]).unwrap();
        assert_eq!(std::fs::metadata(&img).unwrap().len(), 16 * mib);
        assert!(matches!(
            plan_resize(&img, 8).unwrap(),
            ImageResize::TooSmall(_)
        ));
        assert_eq!(std::fs::metadata(&img).unwrap().len(), 16 * mib);
    }

    /// A growth that stops part-way keeps what it did, and the next plan holds only the rest.
    #[test]
    fn a_failed_growth_is_finished_by_planning_again() {
        let dir = tempfile::tempdir().unwrap();
        let [first, second] = ["first.img", "second.img"].map(|name| dir.path().join(name));
        for image in [&first, &second] {
            std::fs::write(image, [0; 16]).unwrap();
        }
        let plan = || -> Vec<ImageGrowth> {
            [&first, &second]
                .into_iter()
                .filter_map(|image| match plan_resize(image, 1).unwrap() {
                    ImageResize::GrowAndSync(growth) => Some(growth),
                    ImageResize::Keep => None,
                    ImageResize::TooSmall(reason) => panic!("{reason}"),
                })
                .collect()
        };
        let growth = plan();
        std::fs::remove_file(&second).unwrap();
        let error = grow_images(&growth).unwrap_err().to_string();
        assert!(error.contains("second.img"), "{error}");
        assert_eq!(std::fs::metadata(&first).unwrap().len(), BYTES_PER_MIB);

        std::fs::write(&second, [0; 16]).unwrap();
        let rest = plan();
        assert_eq!(rest.len(), 1);
        grow_images(&rest).unwrap();
        assert!(plan().is_empty());
    }

    /// Once the file length changes, a failed sync still leaves that growth pending until the
    /// new recipe can be published. This applies to the root and every persistent volume.
    #[test]
    fn reconfigure_retries_growth_whose_file_sync_failed() {
        use crate::state::RecipeUpdate;

        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let original = "hw: {rootfs_mib: 64}
setup: {network: {enabled: false}}
workload: {network: {enabled: false}}
volumes:
  - {name: kept, guest: /data, size_mib: 8}
  - {name: cache, guest: /cache, size_mib: 8, lifetime: setup}
  - {name: scratch, guest: /scratch, size_mib: 8, lifetime: boot}
";
        let bx = crate::cmd::setup::tests::set_up_box(dir.path(), original);
        let applied = bx.read_applied_recipe().unwrap();
        let wanted = crate::recipe::parse_recipe(
            &original
                .replace("rootfs_mib: 64", "rootfs_mib: 65")
                .replace("size_mib: 8", "size_mib: 9"),
            &dir.path().join("dev.yaml"),
        )
        .unwrap();
        let plan = |applied| {
            let RecipeUpdate::Reconfigure(growth) =
                bx.plan_recipe_update(applied, &wanted).unwrap()
            else {
                panic!("larger images can be applied in place");
            };
            growth
        };
        let growth = plan(&applied);
        assert_eq!(growth.len(), 3);
        for image in &growth {
            let error = image
                .grow_and_sync(|file| {
                    assert_eq!(file.metadata().unwrap().len(), image.target_bytes);
                    Err(std::io::Error::other("image sync failed"))
                })
                .unwrap_err();
            assert_eq!(error.to_string(), "image sync failed");
        }

        let retry = plan(&applied);
        assert_eq!(retry.len(), 3);
        for image in &retry {
            assert!(!image.grow_and_sync(File::sync_all).unwrap());
        }
        assert!(plan(&wanted).is_empty());
    }

    #[test]
    fn resizing_an_image_rejects_symlink_redirection() {
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("vol-data.img");
        let redirected = directory.path().join("outside");
        std::fs::write(&redirected, b"original").unwrap();
        crate::sys::symlink_file(&redirected, &image).unwrap();

        for target in [0, 8, 16] {
            assert!(plan_resize(&image, target).is_err());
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

        stage_sparse(&path, &mut source, |out, copied| Ok(out.set_len(copied)?))
            .unwrap()
            .commit()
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
}
