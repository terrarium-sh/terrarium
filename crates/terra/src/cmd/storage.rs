//! `terra <box> storage` - the box's guest filesystem and volume images.

use crate::approval::{ApplyEffect, Approval, review_recipe};
use crate::cli::{StorageArgs, StorageCmd, StorageFileArgs, StorageImportArgs, TrustRecipeArg};
use crate::recipe::resolve;
use crate::recipe::{MAX_RECIPE_BYTES, Recipe};
use crate::render::{escape_printable, escape_printable_path, finish_stdout_write};
use crate::state::{BoxRef, BoxState, RECIPE_FILE, ROOTFS_FILE};
use crate::vm::image::{self, BYTES_PER_MIB};
use anyhow::{Context, Result};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const STORAGE_ARTIFACT_MAGIC: &[u8; 16] = b"terra-storage-1\n";

pub fn run(
    args: &StorageArgs,
    name: Option<&str>,
    project_dir: &Path,
    is_at_a_terminal: bool,
) -> Result<ExitCode> {
    let applied_box = || resolve::resolve_box(name, project_dir, resolve::Existence::MustExist);
    match &args.cmd {
        StorageCmd::Show(show_args) => show(&applied_box()?, show_args.json),
        StorageCmd::Export(StorageFileArgs { file }) => export(&applied_box()?, file),
        StorageCmd::Import(StorageImportArgs {
            file: StorageFileArgs { file },
            trust: TrustRecipeArg { trust_recipe },
        }) => {
            let bx = resolve::resolve_box(name, project_dir, resolve::Existence::MayBeMissing)?;
            let approval = Approval::Apply {
                trust: trust_recipe.clone().into(),
            };
            import(&bx, file, &approval, is_at_a_terminal)
        }
        StorageCmd::Prune => prune(&applied_box()?),
    }?;
    Ok(ExitCode::SUCCESS)
}

#[derive(Serialize)]
struct StorageShowOutput {
    state: BoxState,
    images: Vec<StorageImageEntry>,
    total_disk_bytes: u64,
}

#[derive(Serialize)]
struct StorageImageEntry {
    name: String,
    path: PathBuf,
    virtual_bytes: u64,
    disk_bytes: u64,
    is_unused: Option<bool>,
}

fn show(bx: &BoxRef, json: bool) -> Result<()> {
    let box_state = bx.get_state()?;
    let images = list_image_entries(bx)?;
    let total_disk_bytes = images.iter().map(|image| image.disk_bytes).sum();
    let mut out = std::io::stdout().lock();
    if json {
        let rendered = serde_json::to_string_pretty(&StorageShowOutput {
            state: box_state,
            images,
            total_disk_bytes,
        })
        .context("serializing storage images to json")?;
        return finish_stdout_write(writeln!(out, "{rendered}"));
    }
    if images.is_empty() {
        eprintln!(
            "terra: {bx} has no images yet - `terra {} setup` builds them",
            bx.get_name()
        );
        return Ok(());
    }
    let names: Vec<String> = images
        .iter()
        .map(|image| escape_printable_path(Path::new(&image.name)))
        .collect();
    let width = names.iter().map(String::len).max().unwrap_or(0);
    finish_stdout_write(writeln!(out, "{:<12} {}", box_state, bx.get_name()))?;
    for (name, image) in names.iter().zip(&images) {
        let note = match image.is_unused {
            Some(true) => format!(
                "  (unused - `terra {} storage prune` removes it)",
                bx.get_name()
            ),
            Some(false) => String::new(),
            None => "  (usage unknown - applied recipe could not be read)".to_string(),
        };
        finish_stdout_write(writeln!(
            out,
            "  {name:<width$}  {:>12}  {:>12} on disk{note}",
            format_mib(image.virtual_bytes),
            format_mib(image.disk_bytes)
        ))?;
    }
    finish_stdout_write(writeln!(
        out,
        "  {:<width$}  {:>12}  {:>12} on disk",
        "total",
        "",
        format_mib(total_disk_bytes)
    ))
}

fn list_image_entries(bx: &BoxRef) -> Result<Vec<StorageImageEntry>> {
    let images = bx.list_images()?;
    if images.is_empty() {
        // A box with no images may have no applied recipe to name its volumes by.
        return Ok(Vec::new());
    }
    let unused = match bx.load_applied_recipe() {
        Ok(recipe) => Some(bx.list_unused_volume_images(&recipe.volumes)?),
        Err(error) => {
            eprintln!("terra: warning: {error:#}");
            None
        }
    };
    images
        .into_iter()
        .map(|path| {
            let meta = std::fs::metadata(&path)
                .with_context(|| format!("reading {}", escape_printable_path(&path)))?;
            Ok(StorageImageEntry {
                name: path
                    .file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
                    .into_owned(),
                virtual_bytes: meta.len(),
                disk_bytes: crate::sys::allocated_size(&path, &meta),
                is_unused: if path == bx.get_dir().join(ROOTFS_FILE) {
                    Some(false)
                } else {
                    unused.as_ref().map(|unused| unused.contains(&path))
                },
                path,
            })
        })
        .collect()
}

/// Bytes as MiB with one decimal - integer arithmetic, so no size is rounded
/// by the float that printed it.
#[must_use]
fn format_mib(bytes: u64) -> String {
    format!(
        "{}.{} MiB",
        bytes / BYTES_PER_MIB,
        (bytes % BYTES_PER_MIB) * 10 / BYTES_PER_MIB
    )
}

fn export(bx: &BoxRef, to: &Path) -> Result<()> {
    refuse_a_destination_inside_box_state(bx, to)?;
    let _lock = bx.lock_run()?;
    let mut recipe = bx.load_applied_recipe()?;
    recipe.volumes.retain(|v| v.lifetime.survives_a_boot());
    let mut images = image_size_limits(bx, &recipe);
    images.retain(|path, _| path.exists());
    anyhow::ensure!(
        bx.is_set_up(),
        "{bx} is not set up - `terra {} setup` finishes it; an artifact carries the \
         recipe its root was set up for",
        bx.get_name()
    );
    let recipe_path = bx.get_dir().join(RECIPE_FILE);
    let recipe = std::fs::read(&recipe_path)
        .with_context(|| format!("reading {}", recipe_path.display()))?;
    image::staged_write(to, |out| write_artifact(&recipe, &images, out))
        .with_context(|| format!("writing {}", escape_printable_path(to)))?;
    for img in images.keys() {
        eprintln!("terra: exported {}", escape_printable_path(img));
    }
    eprintln!("terra: wrote {}", escape_printable_path(to));
    Ok(())
}

fn refuse_a_destination_inside_box_state(bx: &BoxRef, to: &Path) -> Result<()> {
    let destination = std::path::absolute(to).context("resolving export destination")?;
    let rename_destination = destination
        .parent()
        .zip(destination.file_name())
        .map(|(parent, name)| crate::sys::canonicalize_existing_prefix(parent).join(name));
    let destination = crate::sys::canonicalize_existing_prefix(&destination);
    let box_dir = crate::sys::canonicalize_existing_prefix(bx.get_dir());
    anyhow::ensure!(
        !destination.starts_with(&box_dir)
            && rename_destination.is_none_or(|path| !path.starts_with(&box_dir)),
        "export destination {} is inside box state; choose a destination outside {}",
        escape_printable_path(to),
        escape_printable_path(&box_dir)
    );
    Ok(())
}

fn image_size_limits(bx: &BoxRef, recipe: &Recipe) -> BTreeMap<PathBuf, u64> {
    let root = bx.get_dir().join(ROOTFS_FILE);
    let mut limits = BTreeMap::from([(root, u64::from(recipe.hw.rootfs_mib) * BYTES_PER_MIB)]);
    for volume in &recipe.volumes {
        let path = bx.get_volume_image_path(&volume.name);
        limits.insert(path, u64::from(volume.size_mib) * BYTES_PER_MIB);
    }
    limits
}

fn write_artifact(recipe: &[u8], images: &BTreeMap<PathBuf, u64>, to: &mut File) -> Result<()> {
    // `fast`: the images are mostly the zeros a sparse file reads as, which
    // compress the same at any level, and a multi-GiB box should not spend
    // minutes on the rest.
    let mut gz = GzEncoder::new(BufWriter::new(to), Compression::fast());
    gz.write_all(STORAGE_ARTIFACT_MAGIC)?;
    write_entry_header(&mut gz, RECIPE_FILE, recipe.len() as u64)?;
    gz.write_all(recipe)?;
    for (img, &limit) in images {
        let printable = escape_printable_path(img);
        let name = img
            .file_name()
            .and_then(|n| n.to_str())
            .with_context(|| format!("{printable} is not a name an artifact can carry"))?;
        let mut file = File::open(img).with_context(|| format!("opening {printable}"))?;
        let len = file
            .metadata()
            .with_context(|| format!("reading {printable}"))?
            .len();
        anyhow::ensure!(
            len <= limit,
            "{printable} is {len} bytes, past the recipe's {limit}-byte limit - raise the image size in the recipe and run `terra <box> reconfigure` before exporting"
        );
        write_entry_header(&mut gz, name, len)?;
        let copied =
            std::io::copy(&mut file, &mut gz).with_context(|| format!("reading {printable}"))?;
        anyhow::ensure!(
            copied == len,
            "{printable} changed size while it was being exported"
        );
    }
    gz.finish()
        .context("compressing the artifact")?
        .flush()
        .context("writing the artifact")
}

fn write_entry_header(out: &mut impl Write, name: &str, len: u64) -> Result<()> {
    let name_len = u16::try_from(name.len())
        .with_context(|| format!("{name} is too long to name in an artifact"))?;
    out.write_all(&name_len.to_le_bytes())?;
    out.write_all(&len.to_le_bytes())?;
    out.write_all(name.as_bytes())?;
    Ok(())
}

/// The next entry's name and length, or `None` at the end of the artifact.
fn read_entry_header(src: &mut impl Read) -> Result<Option<(String, u64)>> {
    let mut head = [0u8; 10];
    match src.read_exact(&mut head[..1]) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e).context("reading the artifact"),
    }
    src.read_exact(&mut head[1..])
        .context("reading the artifact")?;
    // Bounded by its own type: at most 64 KiB of name is allocated for it.
    let name_len = usize::from(u16::from_le_bytes([head[0], head[1]]));
    let len = u64::from_le_bytes([
        head[2], head[3], head[4], head[5], head[6], head[7], head[8], head[9],
    ]);
    let mut name = vec![0u8; name_len];
    src.read_exact(&mut name).context("reading the artifact")?;
    let name = String::from_utf8(name).context("the artifact names a file in no known encoding")?;
    Ok(Some((name, len)))
}

/// Check the artifact's magic and read its leading recipe.
fn read_artifact_recipe(artifact: &mut impl Read, from: &Path) -> Result<String> {
    let mut magic = [0u8; STORAGE_ARTIFACT_MAGIC.len()];
    if artifact.read_exact(&mut magic).is_err() || magic != *STORAGE_ARTIFACT_MAGIC {
        anyhow::bail!(
            "{} is not a terra storage artifact (`terra <box> storage export` \
             writes one)",
            escape_printable_path(from)
        );
    }
    let recipe_len = match read_entry_header(artifact)? {
        Some((name, len)) if name == RECIPE_FILE => len,
        _ => anyhow::bail!(
            "{} is not a valid storage artifact - the first entry must be {RECIPE_FILE}",
            escape_printable_path(from)
        ),
    };
    anyhow::ensure!(
        recipe_len <= MAX_RECIPE_BYTES,
        "{} carries a recipe past the {}-byte limit",
        escape_printable_path(from),
        MAX_RECIPE_BYTES
    );
    let mut text = String::new();
    artifact
        .take(recipe_len)
        .read_to_string(&mut text)
        .context("reading the artifact's recipe")?;
    anyhow::ensure!(
        text.len() as u64 == recipe_len,
        "the artifact ends part-way through its recipe"
    );
    Ok(text)
}

fn import(bx: &BoxRef, from: &Path, approval: &Approval, is_at_a_terminal: bool) -> Result<()> {
    let file = crate::sys::open_regular_file(from)
        .with_context(|| format!("opening {}", escape_printable_path(from)))?;
    let mut artifact = GzDecoder::new(BufReader::new(file));
    let recipe = resolve::RecipeFile {
        from: std::path::absolute(from).context("resolving the artifact path")?,
        text: read_artifact_recipe(&mut artifact, from)?,
    };
    let held = bx.lock_if_present()?;
    let approved = review_recipe(resolve::ResolvedRecipe {
        bx: bx.clone(),
        source: resolve::Source::Artifact(recipe),
        manifest: None,
    })?
    .approve(approval, ApplyEffect::Import, is_at_a_terminal)?;
    let _lock = bx.lock_after_review(held)?;
    bx.prepare_state_dir()?;
    let mut image_names = Vec::new();
    bx.replace_files(&[], |incoming| {
        image_names = unpack_images(incoming, from, &approved.recipe, &mut artifact)?;
        approved.write_applied_recipe(incoming.get_dir())?;
        incoming.write_setup_stamp()
    })?;
    let images: Vec<PathBuf> = image_names
        .iter()
        .map(|name| bx.get_dir().join(name))
        .collect();
    report_images(bx, &images)?;
    eprintln!(
        "terra: imported into {bx} - `terra {}` boots it",
        bx.get_name()
    );
    Ok(())
}

fn unpack_images(
    incoming: &BoxRef,
    from: &Path,
    recipe: &Recipe,
    gz: &mut impl Read,
) -> Result<Vec<String>> {
    let limits = image_size_limits(incoming, recipe);
    let total_limit = limits.values().sum::<u64>();
    let mut image_names: Vec<String> = Vec::new();
    let mut total = 0u64;
    while let Some((name, len)) = read_entry_header(gz)? {
        let path = incoming.find_image_named(&name).with_context(|| {
            format!(
                "{} carries '{}', which is not an image a box holds",
                escape_printable_path(from),
                escape_printable(&name)
            )
        })?;
        anyhow::ensure!(
            !image_names.contains(&name),
            "{} carries '{}' twice",
            escape_printable_path(from),
            escape_printable(&name)
        );
        let &limit = limits
            .get(&path)
            .with_context(|| format!("{name} is not an image the recipe names"))?;
        anyhow::ensure!(
            len <= limit,
            "{} carries '{}' at {len} bytes, past the recipe's {limit}-byte limit",
            escape_printable_path(from),
            escape_printable(&name)
        );
        total = total
            .checked_add(len)
            .context("the artifact's image lengths overflow")?;
        anyhow::ensure!(
            total <= total_limit,
            "{} carries {total} bytes of images, past the {total_limit}-byte import limit",
            escape_printable_path(from)
        );
        unpack_image(&path, gz, len)
            .with_context(|| format!("restoring {}", escape_printable(&name)))?;
        image_names.push(name);
    }
    anyhow::ensure!(
        image_names.iter().any(|name| name == ROOTFS_FILE),
        "{} carries no {ROOTFS_FILE}",
        escape_printable_path(from)
    );
    Ok(image_names)
}

fn report_images(bx: &BoxRef, imported_images: &[PathBuf]) -> Result<()> {
    for image in imported_images {
        eprintln!("terra: restored {}", escape_printable_path(image));
    }
    for kept in bx
        .list_images()?
        .iter()
        .filter(|image| !imported_images.contains(image))
    {
        eprintln!(
            "terra: warning: keeping {} - the artifact did not carry it \
             (`terra {} storage prune` removes it if the recipe no longer \
             names that volume)",
            escape_printable_path(kept),
            bx.get_name()
        );
    }
    Ok(())
}

/// The images are sparse, and a plain copy would give a 512 MiB filesystem
/// holding 40 MiB the whole 512 on the disk it lands on.
fn unpack_image(path: &Path, src: &mut impl Read, len: u64) -> Result<()> {
    image::install_sparse(path, &mut src.take(len), |out, copied| {
        anyhow::ensure!(copied == len, "the artifact ends part-way through it");
        out.set_len(len).context("sizing the image")
    })
}

fn prune(bx: &BoxRef) -> Result<()> {
    let _lock = bx.lock_run()?;
    let recipe = bx.load_applied_recipe()?;
    let unused = bx.list_unused_volume_images(&recipe.volumes)?;
    if unused.is_empty() {
        eprintln!("terra: {bx} holds no volume image its recipe dropped");
        return Ok(());
    }
    for img in unused {
        let printable = escape_printable_path(&img);
        std::fs::remove_file(&img).with_context(|| format!("removing {printable}"))?;
        eprintln!("terra: removed {printable} - the recipe no longer names that volume");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approval::RecipeTrust;
    use crate::cmd::setup::tests::{NO_TRUST, TRUST_ANY, has_guest_data, write_guest_data};
    use crate::sys::TestHome;

    #[test]
    fn sparse_import_retries_interrupted_reads() {
        use crate::cmd::InterruptedOnce;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("disk.img");
        let payload = [1, 0, 0, 2, 0, 0];
        let mut source = InterruptedOnce(true).chain(payload.as_slice());
        unpack_image(&path, &mut source, payload.len() as u64).unwrap();
        assert_eq!(std::fs::read(path).unwrap(), payload);
    }

    const TEST_RECIPE: &str =
        "hw:\n  cpus: 1\nvolumes:\n  - {name: data, guest: /v0, size_mib: 8}\n";

    fn write_test_recipe(gz: &mut impl Write) {
        write_entry_header(gz, RECIPE_FILE, TEST_RECIPE.len() as u64).unwrap();
        gz.write_all(TEST_RECIPE.as_bytes()).unwrap();
    }

    fn import_trusting(bx: &BoxRef, from: &Path, trust_recipe: bool) -> Result<()> {
        let trust = trust_recipe.then_some(None).into();
        super::import(bx, from, &Approval::Apply { trust }, false)
    }

    fn import(bx: &BoxRef, from: &Path) -> Result<()> {
        import_trusting(bx, from, true)
    }

    /// A set-up box with an applied recipe, a root filesystem and the volumes
    /// named.
    fn build_box_ref(project_dir: &Path, volumes: &[&str]) -> BoxRef {
        use std::fmt::Write as _;
        let bx = BoxRef::resolve(project_dir, "dev").unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        let mut recipe = String::from("hw:\n  cpus: 1\nvolumes:\n");
        for (i, name) in volumes.iter().enumerate() {
            let _ = writeln!(recipe, "  - {{name: {name}, guest: /v{i}, size_mib: 8}}");
            std::fs::write(
                bx.get_volume_image_path(name),
                format!("{name} data").as_bytes(),
            )
            .unwrap();
        }
        std::fs::write(bx.get_dir().join(crate::state::RECIPE_FILE), recipe).unwrap();
        std::fs::write(bx.get_dir().join(crate::state::ROOTFS_FILE), b"rootfs data").unwrap();
        bx.write_setup_stamp().unwrap();
        bx
    }

    /// The whole point of the artifact: every image of one box arrives in
    /// another byte for byte, sizes included - a rootfs whose tail is a hole
    /// has to come back the same length, or the guest's filesystem is truncated.
    #[test]
    fn an_artifact_carries_every_image_of_a_box_into_another() {
        let dir = tempfile::tempdir().unwrap();
        let _home = TestHome::new();
        let from = build_box_ref(dir.path(), &["data", "cache"]);
        // A sparse tail, which is what a real rootfs image is mostly made of.
        File::options()
            .write(true)
            .open(from.get_dir().join(crate::state::ROOTFS_FILE))
            .unwrap()
            .set_len(1 << 20)
            .unwrap();

        let artifact = dir.path().join("dev.terra");
        export(&from, &artifact).unwrap();

        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let into = BoxRef::resolve(&elsewhere, "dev").unwrap();
        import(&into, &artifact).unwrap();
        assert_eq!(
            std::fs::read(into.get_dir().join(RECIPE_FILE)).unwrap(),
            std::fs::read(from.get_dir().join(RECIPE_FILE)).unwrap()
        );
        assert!(into.is_set_up(), "an import must boot without a setup");

        for image in [
            from.get_dir().join(crate::state::ROOTFS_FILE),
            from.get_volume_image_path("data"),
            from.get_volume_image_path("cache"),
        ] {
            let name = image.file_name().unwrap().to_str().unwrap();
            let there = into.get_dir().join(name);
            assert_eq!(
                std::fs::read(&there).unwrap(),
                std::fs::read(&image).unwrap(),
                "{name} did not survive the round trip"
            );
            assert_eq!(
                std::fs::metadata(&there).unwrap().len(),
                std::fs::metadata(&image).unwrap().len(),
                "{name} changed size"
            );
        }
    }

    #[test]
    fn export_refuses_an_image_that_import_would_reject() {
        let dir = tempfile::tempdir().unwrap();
        let _home = TestHome::new();
        let bx = build_box_ref(dir.path(), &["data"]);
        let volume = File::options()
            .write(true)
            .open(bx.get_volume_image_path("data"))
            .unwrap();
        let artifact = dir.path().join("dev.terra");
        let limit = 8 * BYTES_PER_MIB;
        volume.set_len(limit).unwrap();
        export(&bx, &artifact).unwrap();
        let original = std::fs::read(&artifact).unwrap();
        volume.set_len(limit + 1).unwrap();
        let error = export(&bx, &artifact).unwrap_err();
        assert!(format!("{error:#}").contains("vol-data.img"));
        assert_eq!(std::fs::read(&artifact).unwrap(), original);
    }

    #[test]
    fn export_omits_volume_images_the_recipe_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let _home = TestHome::new();
        let from = build_box_ref(dir.path(), &["data"]);
        std::fs::write(from.get_volume_image_path("old"), b"dropped").unwrap();

        let artifact = dir.path().join("dev.terra");
        export(&from, &artifact).unwrap();

        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let into = BoxRef::resolve(&elsewhere, "dev").unwrap();
        import(&into, &artifact).unwrap();
        assert!(!into.get_volume_image_path("old").exists());
    }

    /// Setup sources may be missing, unusable, or protected on the host that
    /// imports the baked root. Workload mounts still need approved targets.
    #[test]
    fn an_import_defers_setup_sources_and_pins_workload_targets() {
        let dir = tempfile::tempdir().unwrap();
        let _home = TestHome::new();
        let text = concat!(
            "setup:\n",
            "  network: {enabled: false}\n",
            "  mounts:\n",
            "    - ./missing:/missing:rw\n",
            "    - ./file:/file:rw\n",
            "    - ./protected:/protected:rw\n",
            "workload: {network: {enabled: false}, mounts: [./workload:/work:rw]}\n",
        );
        let artifact = dir.path().join("dev.terra");
        write_crafted_artifact(&artifact, Some(text), &[(ROOTFS_FILE, 16)]);

        let into = new_project(dir.path());
        let project = into.get_project_dir();
        std::fs::write(project.join("file"), b"file").unwrap();
        let terra_home = crate::state::get_terra_home_path().unwrap();
        std::fs::create_dir_all(&terra_home).unwrap();
        crate::sys::symlink_dir(terra_home, project.join("protected")).unwrap();
        let workload_source = dir.path().join("workload-source");
        std::fs::create_dir(&workload_source).unwrap();
        let workload_link = project.join("workload");
        crate::sys::symlink_dir(&workload_source, &workload_link).unwrap();

        import(&into, &artifact).unwrap();
        assert!(into.is_set_up());
        assert_eq!(
            std::fs::read_to_string(into.get_dir().join(RECIPE_FILE)).unwrap(),
            text
        );
        assert_eq!(
            into.load_pinned_paths().unwrap().unwrap().setup_mounts,
            None
        );

        let target = || resolve::ResolvedRecipe {
            bx: into.clone(),
            source: resolve::Source::Applied,
            manifest: None,
        };
        let (_, recipe) = target().load_applied_recipe().unwrap();
        assert_eq!(
            recipe.workload.mounts[0].host,
            std::fs::canonicalize(&workload_source).unwrap()
        );

        let replacement = dir.path().join("replacement");
        std::fs::create_dir(&replacement).unwrap();
        crate::sys::remove_directory_symlink(&workload_link).unwrap();
        crate::sys::symlink_dir(&replacement, &workload_link).unwrap();
        let error = target().load_applied_recipe().unwrap_err().to_string();
        assert!(error.contains("terra dev reconfigure"), "{error}");

        // Setup would replace the imported root, so moved paths are approved again over it.
        let root = into.get_dir().join(ROOTFS_FILE);
        write_guest_data(&root);
        let reconfigure =
            |trust| crate::cmd::reconfigure::run(&trust, Some("dev"), project, project, false);
        let error = reconfigure(NO_TRUST).unwrap_err().to_string();
        assert!(
            error.contains("workload.mounts[0] target changed"),
            "{error}"
        );
        assert!(target().load_applied_recipe().is_err());
        assert_eq!(reconfigure(TRUST_ANY).unwrap(), ExitCode::SUCCESS);
        let (_, recipe) = target().load_applied_recipe().unwrap();
        assert_eq!(
            recipe.workload.mounts[0].host,
            std::fs::canonicalize(&replacement).unwrap()
        );
        assert!(into.is_set_up());
        assert!(has_guest_data(&root));
        assert_eq!(
            into.load_pinned_paths().unwrap().unwrap().setup_mounts,
            None
        );
    }

    /// The import page lists only workload grants, so an imported setup with
    /// no mounts (its network rules, its commands) is still unapproved here:
    /// the first local setup says so instead of running it silently.
    #[tokio::test]
    async fn setting_up_an_imported_box_asks_even_without_setup_mounts() {
        let dir = tempfile::tempdir().unwrap();
        let _home = TestHome::new();
        let into = new_project(dir.path());
        let text = "setup: {network: {allow: ['a.test:443'], ports: ['9000:80']}}\n";
        let artifact = dir.path().join("dev.terra");
        write_crafted_artifact(&artifact, Some(text), &[(ROOTFS_FILE, 16)]);
        import(&into, &artifact).unwrap();
        let project = into.get_project_dir();
        let dry_run = crate::cli::SetupArgs {
            trust: crate::cli::TrustRecipeArg::default(),
            dry_run: true,
            timeout: None,
        };
        let error = crate::cmd::setup::run(&dry_run, Some("dev"), project, project, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("no setup approval is recorded for it on this host"),
            "{error}"
        );
        assert!(error.contains("- \"a.test:443\""), "{error}");
    }

    /// Even a byte-identical artifact replaces the root and clears local setup
    /// approvals, so the next setup needs its own approval.
    #[tokio::test]
    async fn an_import_clears_local_setup_approvals_and_the_next_setup_asks() {
        let dir = tempfile::tempdir().unwrap();
        let _home = TestHome::new();
        let into = new_project(dir.path());
        let project = into.get_project_dir();
        let setup = project.join("setup");
        std::fs::create_dir(&setup).unwrap();
        let text = "setup: {network: {enabled: false}, mounts: [./setup:/setup:ro]}\n\
                    workload: {network: {enabled: false}}\n";
        let artifact = dir.path().join("dev.terra");
        write_crafted_artifact(&artifact, Some(text), &[(ROOTFS_FILE, 16)]);
        let dry_run = crate::cli::SetupArgs {
            trust: crate::cli::TrustRecipeArg::default(),
            dry_run: true,
            timeout: None,
        };

        for has_local_approval in [false, true] {
            if has_local_approval {
                let target = resolve::ResolvedRecipe {
                    bx: into.clone(),
                    source: resolve::Source::Applied,
                    manifest: None,
                };
                let approved =
                    crate::approval::tests::approve_as_rebuild(target, true, false).unwrap();
                approved.write_applied_recipe(into.get_dir()).unwrap();
                assert_eq!(
                    into.load_pinned_paths().unwrap().unwrap().setup_mounts,
                    Some(vec![std::fs::canonicalize(&setup).unwrap()])
                );
            }

            import(&into, &artifact).unwrap();
            assert!(into.is_set_up());
            assert_eq!(
                into.load_pinned_paths().unwrap().unwrap().setup_mounts,
                None
            );
            let error = crate::cmd::setup::run(&dry_run, Some("dev"), project, project, false)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("no setup approval is recorded for it on this host"),
                "{error}"
            );
            assert!(!error.contains("setup.mounts[0] target changed"), "{error}");
            assert!(error.contains("--trust-recipe"), "{error}");
        }
    }

    #[test]
    fn an_import_refuses_unusable_workload_sources() {
        let dir = tempfile::tempdir().unwrap();
        let home = TestHome::new();
        let into = new_project(dir.path());
        let artifact = dir.path().join("dev.terra");
        let file = dir.path().join("file");
        std::fs::write(&file, b"file").unwrap();
        for (host, expected) in [
            (dir.path().join("missing"), "resolving mount host path"),
            (file, "must be a directory"),
            (
                home.get_path().to_path_buf(),
                "would share this box's own state",
            ),
        ] {
            let text = format!(
                "setup: {{mounts: [./missing-setup:/setup:rw]}}\n\
                 workload: {{mounts: [{}:/work:rw]}}\n",
                host.display()
            );
            write_crafted_artifact(&artifact, Some(&text), &[(ROOTFS_FILE, 16)]);
            let error = import(&into, &artifact).unwrap_err();
            assert!(error.to_string().contains(expected), "{host:?}: {error:#}");
            assert!(!into.get_dir().exists());
        }
    }

    /// A boot-lifetime image can outlive a crashed VM, but the artifact carries
    /// only what a restart would have kept.
    #[test]
    fn export_skips_boot_lifetime_volumes() {
        let dir = tempfile::tempdir().unwrap();
        let _home = TestHome::new();
        let bx = build_box_ref(dir.path(), &["data"]);
        for name in ["cache", "scratch"] {
            std::fs::write(bx.get_volume_image_path(name), b"guest data").unwrap();
        }
        std::fs::write(
            bx.get_dir().join(crate::state::RECIPE_FILE),
            "volumes:\n  - {name: data, guest: /v0, size_mib: 8}\n  \
             - {name: cache, guest: /v1, size_mib: 8, lifetime: setup}\n  \
             - {name: scratch, guest: /v2, size_mib: 8, lifetime: boot}\n",
        )
        .unwrap();

        let artifact = dir.path().join("dev.terra");
        export(&bx, &artifact).unwrap();

        assert_eq!(
            artifact_entry_names(&artifact),
            [RECIPE_FILE, "rootfs.img", "vol-cache.img", "vol-data.img"]
        );
    }

    fn write_crafted_artifact(path: &Path, recipe: Option<&str>, images: &[(&str, u64)]) {
        let mut gz = GzEncoder::new(File::create(path).unwrap(), Compression::fast());
        gz.write_all(STORAGE_ARTIFACT_MAGIC).unwrap();
        if let Some(recipe) = recipe {
            write_entry_header(&mut gz, RECIPE_FILE, recipe.len() as u64).unwrap();
            gz.write_all(recipe.as_bytes()).unwrap();
        }
        for (name, len) in images {
            write_entry_header(&mut gz, name, *len).unwrap();
            gz.write_all(&vec![0; usize::try_from(*len).unwrap()])
                .unwrap();
        }
        gz.finish().unwrap();
    }

    fn new_project(dir: &Path) -> BoxRef {
        let project = dir.join("elsewhere");
        std::fs::create_dir(&project).unwrap();
        BoxRef::resolve(&project, "dev").unwrap()
    }

    #[test]
    fn export_refuses_a_box_that_is_not_set_up() {
        let dir = tempfile::tempdir().unwrap();
        let _home = TestHome::new();
        let bx = build_box_ref(dir.path(), &[]);
        bx.remove_setup_stamp().unwrap();
        let error = export(&bx, &dir.path().join("dev.terra"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("terra dev setup"), "{error}");
        assert!(!dir.path().join("dev.terra").exists());
    }

    /// With nobody to ask and no `--trust-recipe`, the import shows the carried
    /// recipe - it has no file to point at - and unpacks nothing; the hash it
    /// prints imports it.
    #[test]
    fn an_untrusted_import_shows_the_recipe_and_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let _home = TestHome::new();
        let artifact = dir.path().join("dev.terra");
        write_crafted_artifact(
            &artifact,
            Some(TEST_RECIPE),
            &[("rootfs.img", 1 << 20), ("vol-data.img", 1 << 20)],
        );
        let into = new_project(dir.path());

        let error = import_trusting(&into, &artifact, false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("cpus: 1"), "{error}");
        assert!(error.contains("setup:  # setup does not run"), "{error}");
        assert!(
            !into.get_dir().exists(),
            "a refused import left a box behind"
        );

        let trust = RecipeTrust::Reviewed(crate::approval::tests::printed_hash(&error));
        super::import(&into, &artifact, &Approval::Apply { trust }, false).unwrap();
        assert!(into.is_set_up());
    }

    /// An import stamps the root it brings for the carried recipe, so an
    /// artifact without one would stamp the box's old root for a recipe that
    /// never baked it.
    #[test]
    fn an_artifact_without_a_root_is_refused_and_keeps_the_box() {
        let dir = tempfile::tempdir().unwrap();
        let _home = TestHome::new();
        let bx = build_box_ref(dir.path(), &["data"]);
        let artifact = dir.path().join("partial.terra");
        write_crafted_artifact(&artifact, Some(TEST_RECIPE), &[("vol-data.img", 1 << 20)]);
        assert!(import(&bx, &artifact).is_err());
        assert!(bx.is_set_up());
    }

    #[test]
    fn an_artifact_without_a_leading_recipe_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let _home = TestHome::new();
        let bx = build_box_ref(dir.path(), &[]);
        let artifact = dir.path().join("missing-recipe.terra");
        write_crafted_artifact(&artifact, None, &[("rootfs.img", 1 << 20)]);
        let error = import(&bx, &artifact).unwrap_err().to_string();
        assert!(
            error.contains("the first entry must be recipe.yaml"),
            "{error}"
        );
    }

    fn artifact_entry_names(path: &Path) -> Vec<String> {
        let mut src = GzDecoder::new(BufReader::new(File::open(path).unwrap()));
        let mut magic = [0u8; STORAGE_ARTIFACT_MAGIC.len()];
        src.read_exact(&mut magic).unwrap();
        assert_eq!(&magic, STORAGE_ARTIFACT_MAGIC);
        let mut names = Vec::new();
        while let Some((name, len)) = read_entry_header(&mut src).unwrap() {
            names.push(name);
            std::io::copy(&mut (&mut src).take(len), &mut std::io::sink()).unwrap();
        }
        names
    }

    #[test]
    fn export_refuses_box_state_and_preserves_its_files() {
        let dir = tempfile::tempdir().unwrap();
        let _home = TestHome::new();
        let bx = build_box_ref(dir.path(), &[]);
        let pid = bx.get_dir().join(crate::state::PID_FILE);
        std::fs::write(&pid, b"keep identity").unwrap();
        for name in [
            crate::state::ROOTFS_FILE,
            crate::state::RECIPE_FILE,
            crate::state::PID_FILE,
        ] {
            let destination = bx.get_dir().join(name);
            let original = std::fs::read(&destination).unwrap();
            let error = export(&bx, &destination).unwrap_err().to_string();
            assert!(error.contains("inside box state"), "{error}");
            assert_eq!(std::fs::read(destination).unwrap(), original);
        }
        for destination in [
            bx.get_dir().to_path_buf(),
            bx.get_dir().join("new/artifact"),
        ] {
            assert!(
                export(&bx, &destination)
                    .unwrap_err()
                    .to_string()
                    .contains("inside box state")
            );
        }
        let alias = dir.path().join("state-alias");
        crate::sys::symlink_dir(bx.get_dir(), &alias).unwrap();
        assert!(
            export(&bx, &alias.join("artifact"))
                .unwrap_err()
                .to_string()
                .contains("inside box state")
        );

        let outside = dir.path().join("outside");
        std::fs::write(&outside, b"keep outside").unwrap();
        let internal_link = bx.get_dir().join("link");
        crate::sys::symlink_file(&outside, &internal_link).unwrap();
        assert!(
            export(&bx, &internal_link)
                .unwrap_err()
                .to_string()
                .contains("inside box state")
        );
        assert!(
            std::fs::symlink_metadata(internal_link)
                .unwrap()
                .is_symlink()
        );
        assert_eq!(std::fs::read(pid).unwrap(), b"keep identity");
    }

    #[test]
    fn export_replaces_a_symlink_destination() {
        let dir = tempfile::tempdir().unwrap();
        let _home = TestHome::new();
        let bx = build_box_ref(dir.path(), &["data"]);
        let sentinel = dir.path().join("sentinel");
        let destination = dir.path().join("export");
        std::fs::write(&sentinel, b"keep me").unwrap();
        crate::sys::symlink_file(&sentinel, &destination).unwrap();

        export(&bx, &destination).unwrap();
        assert!(std::fs::symlink_metadata(&destination).unwrap().is_file());
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"keep me");
    }

    #[test]
    fn export_follows_a_symlinked_destination_parent() {
        let dir = tempfile::tempdir().unwrap();
        let _home = TestHome::new();
        let bx = build_box_ref(dir.path(), &[]);
        let real_parent = dir.path().join("real");
        let linked_parent = dir.path().join("linked");
        std::fs::create_dir(&real_parent).unwrap();
        crate::sys::symlink_dir(&real_parent, &linked_parent).unwrap();

        export(&bx, &linked_parent.join("export.terra")).unwrap();
        assert!(real_parent.join("export.terra").is_file());
    }

    /// The names in an artifact were written on another machine, so they are
    /// matched against what this box would call its own images rather than
    /// joined onto its directory - `../../` in one would otherwise write
    /// through the box and over a file of the user's.
    #[test]
    fn an_artifact_naming_a_path_outside_the_box_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let _home = TestHome::new();
        let bx = build_box_ref(dir.path(), &[]);
        let outside = dir.path().join("private.txt");
        std::fs::write(&outside, b"mine").unwrap();

        for smuggled in [
            "../../private.txt",
            "/etc/passwd",
            "vol-../../private.txt.img",
            "recipe.yaml",
            "",
        ] {
            let artifact = dir.path().join("evil.terra");
            let mut gz = GzEncoder::new(
                BufWriter::new(File::create(&artifact).unwrap()),
                Compression::fast(),
            );
            gz.write_all(STORAGE_ARTIFACT_MAGIC).unwrap();
            write_test_recipe(&mut gz);
            write_entry_header(&mut gz, smuggled, 4).unwrap();
            gz.write_all(b"pwnd").unwrap();
            gz.finish().unwrap().flush().unwrap();

            let err = import(&bx, &artifact)
                .expect_err("a name that is not one of this box's images must be refused")
                .to_string();
            assert!(
                err.contains("not an image a box holds"),
                "{smuggled}: {err}"
            );
        }
        assert_eq!(std::fs::read(&outside).unwrap(), b"mine");
        assert!(
            std::fs::read_to_string(bx.get_dir().join(crate::state::RECIPE_FILE))
                .unwrap()
                .contains("cpus")
        );
    }

    /// An import writes over the box's filesystem, so a file that is not an
    /// artifact has to be refused by the header rather than part-way through.
    #[test]
    fn a_file_that_is_not_an_artifact_is_refused_before_anything_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let _home = TestHome::new();
        let bx = build_box_ref(dir.path(), &[]);
        let not_one = dir.path().join("holiday.jpg");
        std::fs::write(&not_one, b"\xff\xd8\xff\xe0 not a terra artifact at all").unwrap();

        let err = import(&bx, &not_one).unwrap_err().to_string();
        assert!(err.contains("not a terra storage artifact"), "{err}");
        assert_eq!(
            std::fs::read(bx.get_dir().join(crate::state::ROOTFS_FILE)).unwrap(),
            b"rootfs data"
        );

        // …and one that is an artifact but carries no images: an empty box is
        // never what an import was asked for.
        let empty = dir.path().join("empty.terra");
        let mut gz = GzEncoder::new(File::create(&empty).unwrap(), Compression::fast());
        gz.write_all(STORAGE_ARTIFACT_MAGIC).unwrap();
        write_test_recipe(&mut gz);
        gz.finish().unwrap();
        assert!(
            import(&bx, &empty)
                .unwrap_err()
                .to_string()
                .contains("carries no rootfs.img")
        );
    }

    #[test]
    fn an_artifact_larger_than_the_recipe_allows_is_refused_before_staging() {
        let dir = tempfile::tempdir().unwrap();
        let _home = TestHome::new();
        let bx = build_box_ref(dir.path(), &[]);
        let artifact = dir.path().join("too-large.terra");
        let mut gz = GzEncoder::new(File::create(&artifact).unwrap(), Compression::fast());
        gz.write_all(STORAGE_ARTIFACT_MAGIC).unwrap();
        write_test_recipe(&mut gz);
        write_entry_header(&mut gz, "rootfs.img", 512 * 1024 * 1024 + 1).unwrap();
        gz.finish().unwrap();

        let err = import(&bx, &artifact).unwrap_err().to_string();
        assert!(err.contains("the recipe's"), "{err}");
        assert_eq!(
            std::fs::read(bx.get_dir().join(crate::state::ROOTFS_FILE)).unwrap(),
            b"rootfs data"
        );
    }

    #[test]
    fn a_partial_entry_header_is_refused_as_incomplete() {
        for len in 1..10 {
            let bytes = vec![0; len];
            assert!(
                read_entry_header(&mut std::io::Cursor::new(bytes)).is_err(),
                "{len}"
            );
        }
    }

    /// A truncated later entry leaves every live image unchanged, including earlier complete entries.
    #[test]
    fn an_import_cut_off_part_way_leaves_the_images_it_reached_intact() {
        let dir = tempfile::tempdir().unwrap();
        let _home = TestHome::new();
        let bx = build_box_ref(dir.path(), &["data"]);

        let artifact = dir.path().join("cut-off.terra");
        let mut gz = GzEncoder::new(
            BufWriter::new(File::create(&artifact).unwrap()),
            Compression::fast(),
        );
        gz.write_all(STORAGE_ARTIFACT_MAGIC).unwrap();
        write_test_recipe(&mut gz);
        write_entry_header(&mut gz, "rootfs.img", 1 << 20).unwrap();
        gz.write_all(&vec![0; 1 << 20]).unwrap();
        write_entry_header(&mut gz, "vol-data.img", 1 << 20).unwrap();
        gz.write_all(b"a few bytes").unwrap(); // far short of the declared length
        gz.finish().unwrap().flush().unwrap();

        let err = format!("{:#}", import(&bx, &artifact).unwrap_err());
        assert!(err.contains("part-way through"), "{err}");
        assert_eq!(
            std::fs::read(bx.get_dir().join(crate::state::ROOTFS_FILE)).unwrap(),
            b"rootfs data",
            "a truncated artifact replaced the live image"
        );
        assert_eq!(
            std::fs::read(bx.get_volume_image_path("data")).unwrap(),
            b"data data",
            "an earlier complete artifact entry replaced the live image"
        );
        let has_left_directory = std::fs::read_dir(bx.get_dir())
            .unwrap()
            .any(|entry| entry.unwrap().path().is_dir());
        assert!(!has_left_directory, "the unpacked images were left");
        assert!(bx.is_set_up(), "the old box no longer boots");
    }

    /// An import that stops while it moves its files must not boot new images beside old ones. The
    /// next command that locks the box finishes it.
    #[test]
    fn an_import_stopped_while_moving_its_files_is_finished_by_the_next_lock() {
        let dir = tempfile::tempdir().unwrap();
        let _home = TestHome::new();
        let bx = build_box_ref(dir.path(), &["data"]);
        let artifact = dir.path().join("dev.terra");
        write_crafted_artifact(
            &artifact,
            Some(TEST_RECIPE),
            &[("rootfs.img", 1 << 20), ("vol-data.img", 1 << 20)],
        );
        let blocked = bx.get_volume_image_path("data");
        std::fs::remove_file(&blocked).unwrap();
        std::fs::create_dir(&blocked).unwrap();

        let error = format!("{:#}", import(&bx, &artifact).unwrap_err());
        assert!(error.contains("rm --purge"), "{error}");
        assert!(error.contains("vol-data.img"), "{error}");
        assert!(bx.lock_finished("terra dev").is_err());

        std::fs::remove_dir(&blocked).unwrap();
        let _lock = bx.lock_finished("terra dev").unwrap();
        for image in [bx.get_dir().join(ROOTFS_FILE), blocked] {
            assert_eq!(std::fs::metadata(image).unwrap().len(), 1 << 20);
        }
        let recipe = std::fs::read_to_string(bx.get_dir().join(RECIPE_FILE)).unwrap();
        assert_eq!(recipe, TEST_RECIPE);
    }

    /// `prune` takes the volume images the recipe dropped, and only those: it
    /// is the one command whose whole job is deleting a box's data, so a
    /// volume that is still named must survive it.
    #[test]
    fn prune_removes_the_volumes_the_recipe_dropped_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let _home = TestHome::new();
        let bx = build_box_ref(dir.path(), &["data"]);
        std::fs::write(bx.get_volume_image_path("old"), b"dropped").unwrap();

        prune(&bx).unwrap();
        assert!(
            !bx.get_volume_image_path("old").exists(),
            "the dropped volume was kept"
        );
        assert!(
            bx.get_volume_image_path("data").exists(),
            "a named volume was removed"
        );
        assert!(
            bx.get_dir().join(crate::state::ROOTFS_FILE).exists(),
            "the guest filesystem was removed"
        );

        // Nothing left to take is not an error - a prune in a script runs again.
        prune(&bx).unwrap();
    }

    /// Neither an export nor an import may run against a live VM: one would
    /// copy a filesystem mid-write, and the other would replace the image a
    /// guest is running out of.
    #[test]
    fn a_running_box_is_neither_exported_nor_imported() {
        let dir = tempfile::tempdir().unwrap();
        let _home = TestHome::new();
        let bx = build_box_ref(dir.path(), &[]);
        let artifact = dir.path().join("dev.terra");
        export(&bx, &artifact).unwrap();

        let running = bx.lock_run().unwrap();
        for refused in [export(&bx, &artifact), import(&bx, &artifact)] {
            assert!(
                refused
                    .unwrap_err()
                    .to_string()
                    .contains("locked by another terra command"),
                "a box a VM is holding was operated on"
            );
        }
        drop(running);
        import(&bx, &artifact).unwrap();
    }

    #[test]
    fn storage_show_json_renders_images_and_total() {
        let dir = tempfile::tempdir().unwrap();
        let _home = TestHome::new();
        let bx = build_box_ref(dir.path(), &["data"]);

        let output = StorageShowOutput {
            state: BoxState::Stopped,
            images: vec![StorageImageEntry {
                name: "rootfs.ext4".to_string(),
                path: PathBuf::from("/tmp/rootfs.ext4"),
                virtual_bytes: 1024,
                disk_bytes: 512,
                is_unused: Some(false),
            }],
            total_disk_bytes: 512,
        };
        let json = serde_json::to_string(&output).unwrap();
        assert!(json.contains(r#""name":"rootfs.ext4""#));
        assert!(json.contains(r#""virtual_bytes":1024"#));
        assert!(json.contains(r#""disk_bytes":512"#));
        assert!(json.contains(r#""is_unused":false"#));
        assert!(json.contains(r#""total_disk_bytes":512"#));

        assert!(show(&bx, true).is_ok());
    }
}
