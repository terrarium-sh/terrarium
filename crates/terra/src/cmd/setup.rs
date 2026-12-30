//! `terra setup`: apply an approved recipe, then build the guest filesystem from scratch.

use crate::approval::{ApplyEffect, Approval, ApprovedRecipe, review_recipe};
use crate::recipe::{Volume, resolve};
use crate::state::{BoxRef, BoxSetupState};
use crate::sys::KILL_REAP_WAIT;
use crate::vm::boot;
use crate::vm::image::{self, ImageGrowth};
use crate::{cli, state};
use anyhow::{Context, Result};
use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

pub async fn run(
    args: &cli::SetupArgs,
    name: Option<&str>,
    project_dir: &Path,
    cwd: &Path,
    is_at_a_terminal: bool,
) -> Result<ExitCode> {
    let target = resolve::resolve_recipe(name, project_dir, resolve::Purpose::Apply { cwd })?;
    target.bx.ensure_project_dir_exists()?;
    let command = target.bx.build_box_command(name, cwd);
    let held = target.bx.lock_if_present()?;
    let review = review_recipe(target)?;
    let growth = review
        .get_box()
        .plan_box_volume_growth(&review.get_written_recipe().volumes)?;
    let effect = match review.get_box().get_setup_state()? {
        BoxSetupState::Missing | BoxSetupState::NeedsSetup => ApplyEffect::Create,
        BoxSetupState::SetUp => ApplyEffect::Rebuild,
    };
    let trust = args.trust.trust_recipe.clone().into();
    let approval = if args.dry_run {
        Approval::DryRun { trust }
    } else {
        Approval::Apply { trust }
    };
    let approved = review.approve(&approval, effect, is_at_a_terminal)?;
    if args.dry_run {
        eprintln!(
            "terra: --dry-run: setup would {} (review hash {}). No recipe was applied or filesystem built.",
            effect.describe(&approved.bx),
            approved.review_hash
        );
        return Ok(ExitCode::SUCCESS);
    }
    let lock = approved.bx.lock_after_review(held)?;
    BoxRef::mark_setting_up(&lock).context("marking the box as setting up")?;
    prepare_box(&approved, &growth)?;
    let ApprovedRecipe { bx, recipe, .. } = approved;
    if let Err(error) = boot::run_setup_vm(&recipe, &bx, &lock, args.timeout, &command).await {
        drop(lock);
        // A killed setup VM exits a moment after its supervisor and holds the box until then.
        let _ = bx.wait_until_free(Instant::now() + KILL_REAP_WAIT);
        return Err(error);
    }
    bx.write_setup_stamp()?;
    bx.report_ready(cwd);
    Ok(ExitCode::SUCCESS)
}

fn prepare_box(approved: &ApprovedRecipe, growth: &[ImageGrowth]) -> Result<()> {
    let bx = &approved.bx;
    bx.prepare_state_dir()?;
    let recipe = &approved.recipe;
    report_unused_volume_images(bx, &recipe.volumes)?;
    eprintln!(
        "terra: building {bx} from scratch ({} MiB root)",
        recipe.hw.rootfs_mib
    );
    let root = bx.get_dir().join(state::ROOTFS_FILE);
    let staged = image::stage_rootfs_image(&root, recipe.hw.rootfs_mib)
        .with_context(|| format!("preparing {}", root.display()))?;
    // An old stamp beside a new root would read as set up.
    bx.remove_setup_stamp()?;
    staged.commit()?;
    for name in bx.list_volumes_setup_empties(&recipe.volumes) {
        let path = bx.get_volume_image_path(name);
        std::fs::remove_file(&path)
            .with_context(|| format!("emptying volume image {}", path.display()))?;
    }
    image::install_missing_volume_images(bx, &recipe.volumes)?;
    approved.apply(growth)
}

fn report_unused_volume_images(bx: &BoxRef, recipe_volumes: &[Volume]) -> Result<()> {
    for img in bx.list_unused_volume_images(recipe_volumes)? {
        eprintln!(
            "terra: {} holds a volume the recipe no longer names - kept \
             (`terra {} storage prune` removes it)",
            img.display(),
            bx.get_name()
        );
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::approval::tests::approve_as_rebuild;
    use crate::cli::{SetupArgs, TrustRecipeArg};
    use crate::recipe::resolve::ResolvedRecipe;
    use crate::sys::TestHome;
    use std::fs::File;
    use std::io::{Read as _, Write as _};
    use std::path::PathBuf;

    const GUEST_DATA: &[u8] = b"guest data";

    pub(crate) const NO_TRUST: TrustRecipeArg = TrustRecipeArg { trust_recipe: None };
    pub(crate) const TRUST_ANY: TrustRecipeArg = TrustRecipeArg {
        trust_recipe: Some(None),
    };

    pub(crate) fn trust_another_review() -> TrustRecipeArg {
        TrustRecipeArg {
            trust_recipe: Some(Some("0".repeat(64))),
        }
    }

    /// Set up `dev` from `./dev.yaml` without its VM, and write to its images as a guest would.
    pub(crate) fn set_up_box(project: &Path, recipe: &str) -> BoxRef {
        std::fs::write(project.join("dev.yaml"), recipe).unwrap();
        let purpose = resolve::Purpose::Apply { cwd: project };
        let target = resolve::resolve_recipe(Some("./dev.yaml"), project, purpose).unwrap();
        let approved = approve_as_rebuild(target, true, false).unwrap();
        prepare(&approved).unwrap();
        approved.bx.write_setup_stamp().unwrap();
        for image in approved.bx.list_images().unwrap() {
            write_guest_data(&image);
        }
        approved.bx
    }

    pub(crate) fn write_guest_data(image: &Path) {
        let mut image = File::options().write(true).open(image).unwrap();
        image.write_all(GUEST_DATA).unwrap();
    }

    pub(crate) fn has_guest_data(image: &Path) -> bool {
        let mut start = [0; GUEST_DATA.len()];
        File::open(image).unwrap().read_exact(&mut start).unwrap();
        start == GUEST_DATA
    }

    pub(crate) fn get_size_mib(image: &Path) -> u64 {
        image.metadata().unwrap().len() / image::BYTES_PER_MIB
    }

    /// Every file of a box by its size and first bytes, to show that a refusal changed none.
    pub(crate) fn snapshot(bx: &BoxRef) -> Vec<(PathBuf, u64, Vec<u8>)> {
        let mut files = Vec::new();
        for entry in std::fs::read_dir(bx.get_dir()).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                let mut start = Vec::new();
                let file = File::open(&path).unwrap();
                let bytes = file.metadata().unwrap().len();
                file.take(4096).read_to_end(&mut start).unwrap();
                files.push((path, bytes, start));
            }
        }
        files.sort();
        files
    }

    /// Carry out a setup's disk work, as `run` does.
    fn prepare(approved: &ApprovedRecipe) -> Result<()> {
        let _lock = approved.bx.lock_unless_gone()?;
        let growth = approved
            .bx
            .plan_box_volume_growth(&approved.recipe.volumes)?;
        prepare_box(approved, &growth)
    }

    fn approve_change(bx: &BoxRef, text: &str) -> ApprovedRecipe {
        let source = resolve::Source::File(resolve::RecipeFile {
            from: "dev.yaml".into(),
            text: text.into(),
        });
        let target = ResolvedRecipe {
            bx: bx.clone(),
            source,
            manifest: None,
        };
        approve_as_rebuild(target, true, false).unwrap()
    }

    fn setup_args(trust: TrustRecipeArg) -> SetupArgs {
        SetupArgs {
            trust,
            dry_run: false,
            timeout: None,
        }
    }

    fn dry_run_args(trust: TrustRecipeArg) -> SetupArgs {
        SetupArgs {
            dry_run: true,
            ..setup_args(trust)
        }
    }

    #[tokio::test]
    async fn oversized_phase_plans_are_refused_before_replacing_the_applied_recipe_or_root() {
        let original = "setup: {run: ['true']}\n";
        let command = "x".repeat(terra_protocol::MAX_PLAN_BYTES);
        for recipe in [
            format!("setup:\n  run:\n    - {command}\n"),
            format!("{original}workload:\n  run: {command}\n"),
        ] {
            let _home = TestHome::new();
            let dir = tempfile::tempdir().unwrap();
            let project = dir.path();
            let bx = set_up_box(project, original);
            let before = snapshot(&bx);
            std::fs::write(project.join("dev.yaml"), recipe).unwrap();

            let args = setup_args(TRUST_ANY);
            let error = run(&args, Some("./dev.yaml"), project, project, false)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("boot plan exceeds its encoded size limit"),
                "{error}"
            );
            assert_eq!(snapshot(&bx), before);
        }
    }

    /// Setup replaces a finished root even for an unchanged recipe, and may make it smaller. Until
    /// its VM succeeds, the box needs setup and does not boot.
    #[test]
    fn every_setup_builds_a_new_root_that_is_not_bootable_until_its_vm_succeeds() {
        let _home = TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let bx = set_up_box(dir.path(), "hw: {rootfs_mib: 512}\n");
        let root = bx.get_dir().join(state::ROOTFS_FILE);
        for size_mib in [512, 511] {
            assert!(has_guest_data(&root));
            let recipe = format!("hw: {{rootfs_mib: {size_mib}}}\n");
            prepare(&approve_change(&bx, &recipe)).unwrap();
            assert!(!has_guest_data(&root), "the old root was reused");
            assert_eq!(get_size_mib(&root), size_mib);
            assert!(bx.is_recipe_applied(&recipe));
            assert_eq!(bx.get_setup_state().unwrap(), BoxSetupState::NeedsSetup);
            assert!(bx.lock_finished("terra dev").is_err());

            bx.write_setup_stamp().unwrap();
            drop(bx.lock_finished("terra dev").unwrap());
            write_guest_data(&root);
        }
    }

    /// A `box` volume keeps its data and may grow. A `setup` volume starts empty, so it may also
    /// shrink. A `boot` volume is left to the boot, and an image a crashed boot left goes.
    #[test]
    fn setup_keeps_box_volumes_and_empties_setup_volumes() {
        let _home = TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let recipe = |kept_mib, cache_mib| {
            format!(
                "volumes:\n  \
                 - {{name: kept, guest: /kept, size_mib: {kept_mib}}}\n  \
                 - {{name: cache, guest: /cache, size_mib: {cache_mib}, lifetime: setup}}\n  \
                 - {{name: scratch, guest: /scratch, size_mib: 8, lifetime: boot}}\n"
            )
        };
        let bx = set_up_box(dir.path(), &recipe(8, 16));
        let [kept, cache, scratch] =
            ["kept", "cache", "scratch"].map(|name| bx.get_volume_image_path(name));
        assert_eq!((get_size_mib(&kept), get_size_mib(&cache)), (8, 16));
        assert!(!scratch.exists());
        std::fs::write(&scratch, GUEST_DATA).unwrap();

        prepare(&approve_change(&bx, &recipe(16, 8))).unwrap();
        assert_eq!((get_size_mib(&kept), get_size_mib(&cache)), (16, 8));
        assert!(has_guest_data(&kept));
        assert!(!has_guest_data(&cache));
        assert!(!scratch.exists());
    }

    /// Replacing a finished root asks even for an unchanged recipe, and the page names the volumes
    /// setup would empty. Retrying an unfinished setup does not ask again.
    #[tokio::test]
    async fn setup_asks_before_it_replaces_a_finished_root() {
        let _home = TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path();
        let bx = set_up_box(
            project,
            "volumes:\n  - {name: kept, guest: /kept, size_mib: 8}\n  \
             - {name: cache, guest: /cache, size_mib: 8, lifetime: setup}\n",
        );
        let setup =
            async |args: SetupArgs| run(&args, Some("./dev.yaml"), project, project, false).await;
        let before = snapshot(&bx);
        for args in [
            setup_args(NO_TRUST),
            dry_run_args(NO_TRUST),
            setup_args(trust_another_review()),
        ] {
            let refusal = setup(args).await.unwrap_err().to_string();
            assert!(refusal.contains("rebuild dev"), "{refusal}");
            assert!(
                refusal.contains("deletes the data in these volumes: cache.\n"),
                "{refusal}"
            );
            assert!(refusal.contains("--trust-recipe="), "{refusal}");
            assert_eq!(snapshot(&bx), before);
        }
        assert_eq!(
            setup(dry_run_args(TRUST_ANY)).await.unwrap(),
            ExitCode::SUCCESS
        );
        assert_eq!(snapshot(&bx), before);

        bx.remove_setup_stamp().unwrap();
        assert_eq!(
            setup(dry_run_args(NO_TRUST)).await.unwrap(),
            ExitCode::SUCCESS
        );
    }

    #[tokio::test]
    async fn setup_refuses_to_shrink_a_box_volume() {
        let _home = TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path();
        let recipe = "volumes: [{name: data, guest: /data, size_mib: 16}]\n";
        let bx = set_up_box(project, recipe);
        let before = snapshot(&bx);
        std::fs::write(project.join("dev.yaml"), recipe.replace("16", "15")).unwrap();
        let args = setup_args(TRUST_ANY);
        let error = run(&args, Some("./dev.yaml"), project, project, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("`size_mib` of volume 'data' is 15"),
            "{error}"
        );
        assert!(error.contains("16 MiB and cannot shrink"), "{error}");
        assert!(error.contains("choose a new volume name"), "{error}");
        assert_eq!(snapshot(&bx), before);
    }

    /// A volume the recipe dropped keeps its image: `storage prune` is the one command that
    /// removes it, so an approved setup cannot delete data its page never named.
    #[test]
    fn a_dropped_volume_s_image_survives_setup() {
        let _home = TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let recipe = "volumes: [{name: old, guest: /data, size_mib: 8, lifetime: setup}]\n";
        let bx = set_up_box(dir.path(), recipe);
        prepare(&approve_change(&bx, &recipe.replace("old", "new"))).unwrap();
        assert!(has_guest_data(&bx.get_volume_image_path("old")));
        assert!(!has_guest_data(&bx.get_volume_image_path("new")));
    }

    /// Another setup may create the box while this one waits for an answer; what was approved
    /// did not account for that box, so it is left alone.
    #[test]
    fn a_box_created_while_setup_was_asking_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let _home = TestHome::new();
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        drop(bx.lock_after_review(None).unwrap());
        let root = bx.get_dir().join(state::ROOTFS_FILE);
        std::fs::write(&root, b"theirs").unwrap();
        let error = bx.lock_after_review(None).unwrap_err().to_string();
        assert!(error.contains("created during review"), "{error}");
        assert_eq!(std::fs::read(root).unwrap(), b"theirs");
    }

    /// A dry run answers about the setup it stands for and leaves no trace of
    /// it. Both halves are the point: it reaches the same refusals - here a
    /// mount of the box's own state - and a box that was never set up is still
    /// never set up afterwards, so nothing about a `--dry-run` can be the
    /// reason a later real setup behaves differently.
    #[tokio::test]
    async fn a_dry_run_reaches_the_refusals_and_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let _home = TestHome::new();
        let bx = BoxRef::resolve(&project, "dev").unwrap();
        let dry_run = dry_run_args(TRUST_ANY);

        // A recipe a setup would take: reported, and nothing is built.
        std::fs::write(project.join("dev.yaml"), "hw:\n  cpus: 1\n").unwrap();
        assert_eq!(
            run(&dry_run, Some("./dev.yaml"), &project, &project, false)
                .await
                .unwrap(),
            ExitCode::SUCCESS
        );
        assert!(
            !bx.get_dir().join(state::ROOTFS_FILE).exists(),
            "a dry run built the guest filesystem"
        );
        assert!(
            !bx.get_dir().join(state::RECIPE_FILE).exists(),
            "a dry run applied the recipe"
        );

        // …and one it would refuse fails the dry run with the same complaint.
        // Written to the same file name, so the box is still `dev` and the
        // mount is of that box's own state rather than another box's.
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        std::fs::write(
            project.join("dev.yaml"),
            format!(
                "workload:\n  mounts:\n    - {}:/work:rw\n",
                bx.get_dir().display()
            ),
        )
        .unwrap();
        let err = format!(
            "{:#}",
            run(&dry_run, Some("./dev.yaml"), &project, &project, false)
                .await
                .expect_err("a dry run must not pass a recipe `terra setup` would refuse")
        );
        assert!(err.contains("this box's own state"), "{err}");
        assert!(
            !bx.get_dir().join(state::RECIPE_FILE).exists(),
            "a refused dry run applied the recipe"
        );
    }

    /// Setup takes the box's lock before it puts the recipe to anyone, so a
    /// box another terra holds is refused up front - a dry run included - and
    /// nothing changes under the question.
    #[tokio::test]
    async fn a_held_box_is_refused_before_its_recipe_is_asked_about() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let _home = TestHome::new();
        let bx = BoxRef::resolve(&project, "dev").unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        std::fs::write(project.join("dev.yaml"), "hw:\n  cpus: 1\n").unwrap();
        let dry_run = dry_run_args(TRUST_ANY);

        let held = bx.lock_run().unwrap();
        let err = format!(
            "{:#}",
            run(&dry_run, Some("./dev.yaml"), &project, &project, false)
                .await
                .expect_err("a held box must be refused")
        );
        assert!(err.contains("locked by another terra command"), "{err}");
        drop(held);

        assert_eq!(
            run(&dry_run, Some("./dev.yaml"), &project, &project, false)
                .await
                .unwrap(),
            ExitCode::SUCCESS
        );
    }
}
