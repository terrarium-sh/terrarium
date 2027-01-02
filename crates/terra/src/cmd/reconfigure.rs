//! Apply a recipe to a stopped box while keeping its root and volumes.

use crate::approval::{ApplyEffect, ApprovalMode, RecipeReview};
use crate::cli::TrustArgs;
use crate::recipe::resolve;
use crate::state::RecipeUpdate;
use anyhow::{Result, bail};
use std::path::Path;
use std::process::ExitCode;

pub fn run(
    args: &TrustArgs,
    name: Option<&str>,
    project_dir: &Path,
    is_at_a_terminal: bool,
) -> Result<ExitCode> {
    let target = resolve::resolve_project_recipe(name, project_dir)?;
    let _lock = target.bx.lock_finished()?;
    let loaded = target.load()?;
    let applied = loaded.read_applied_recipe_if_external()?;
    let growth = match loaded
        .bx
        .plan_recipe_update(applied.as_ref().unwrap_or(&loaded.written), &loaded.written)?
    {
        RecipeUpdate::Reconfigure(growth) => growth,
        RecipeUpdate::Setup(reason) => bail!(reason),
    };
    let review = RecipeReview::new(loaded, applied.as_ref())?;
    let approved = review.approve(
        ApprovalMode::Apply,
        args,
        ApplyEffect::Update,
        is_at_a_terminal,
    )?;
    let bx = &approved.bx;
    if approved.changes_nothing() && growth.is_empty() {
        eprintln!("terra: nothing changed - {bx} already uses this recipe");
        return Ok(ExitCode::SUCCESS);
    }
    approved.apply(&growth)?;
    bx.report_ready();
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::setup::tests::{
        NO_TRUST, TRUST_ANY, TRUST_BOTH, get_size_mib, has_guest_data, set_up_box, snapshot,
    };
    use crate::state::{self, BoxRef};
    use crate::sys::TestHome;

    const RECIPE: &str = "\
hw: {rootfs_mib: 256}
components: {memory_mib: 64}
env: {A: one}
env_file: ./env
setup: {run: [make], workdir: /srv, mounts: [./first:/tools:ro], network: {enabled: false}}
workload: {run: serve, workdir: /work, mounts: [./first:/share:rw], network: {enabled: false}}
volumes:
  - {name: kept, guest: /kept, size_mib: 16}
  - {name: cache, guest: /cache, size_mib: 16, lifetime: setup}
  - {name: scratch, guest: /scratch, size_mib: 16, lifetime: boot}
";

    fn make_project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for share in ["first", "second"] {
            std::fs::create_dir(dir.path().join(share)).unwrap();
        }
        for env_file in ["env", "other-env"] {
            std::fs::write(dir.path().join(env_file), "B=two\n").unwrap();
        }
        dir
    }

    fn edit_recipe(project: &Path, from: &str, to: &str) -> String {
        assert!(RECIPE.contains(from), "{from}");
        let text = RECIPE.replace(from, to);
        std::fs::write(project.join("dev.yaml"), &text).unwrap();
        text
    }

    fn reconfigure(name: &str, project: &Path, trust: &TrustArgs) -> Result<()> {
        let exit_code = run(trust, Some(name), project, false)?;
        assert_eq!(exit_code, ExitCode::SUCCESS);
        Ok(())
    }

    fn assert_images_kept(bx: &BoxRef) {
        for image in bx.list_images().unwrap() {
            assert!(has_guest_data(&image), "{}", image.display());
        }
    }

    /// Run-time fields, a mount's host path and mode, and larger images apply in place: the root,
    /// its finished marker and the data in every kept volume stay.
    #[test]
    fn runtime_edits_and_larger_images_keep_the_finished_box() {
        for (from, to) in [
            (
                "rootfs_mib: 256",
                "rootfs_mib: 300, cpus: 3, mem_mib: 2048, rootfs_readonly: true",
            ),
            ("memory_mib: 64", "memory_mib: 96"),
            (
                "run: serve",
                "run: other, daemons: [sleep 9], on_start: ['true'], pre_stop: ['true'], sudo: [apk]",
            ),
            ("./first:/share:rw", "./second:/share:ro"),
            (
                "/share:rw], network: {enabled: false}",
                "/share:rw], network: {mode: unrestricted-public, allow: ['a.test:443'], \
                 hosts: [{name: a.test, addr: 10.0.0.5}], ports: ['8080:80']}",
            ),
            ("size_mib: 16", "size_mib: 24"),
            (
                "size_mib: 16, lifetime: boot",
                "size_mib: 8, lifetime: boot",
            ),
        ] {
            let _home = TestHome::new();
            let dir = make_project();
            let project = dir.path();
            let bx = set_up_box(project, RECIPE);
            let text = edit_recipe(project, from, to);
            reconfigure("dev", project, &TRUST_ANY).unwrap();
            assert!(bx.is_set_up(), "{to}");
            assert!(bx.is_recipe_applied(&text), "{to}");
            assert_images_kept(&bx);
            let recipe = bx.load_applied_recipe().unwrap();
            let root = bx.get_dir().join(state::ROOTFS_FILE);
            assert_eq!(get_size_mib(&root), u64::from(recipe.hw.rootfs_mib));
            for volume in &recipe.volumes {
                let image = bx.get_volume_image_path(&volume.name);
                assert_eq!(image.exists(), volume.lifetime.survives_a_boot());
                if image.exists() {
                    assert_eq!(get_size_mib(&image), u64::from(volume.size_mib));
                }
            }
        }
    }

    #[test]
    fn setup_changes_name_the_field_and_the_fix_and_leave_the_box_alone() {
        let _home = TestHome::new();
        let dir = make_project();
        let project = dir.path();
        let bx = set_up_box(project, RECIPE);
        let before = snapshot(&bx);
        for (from, to, changed) in [
            ("run: [make]", "run: [make, install]", "`setup.run`"),
            ("workdir: /srv", "workdir: /opt", "`setup.workdir`"),
            ("./first:/tools", "./second:/tools", "`setup.mounts`"),
            ("/tools:ro", "/tools:rw", "`setup.mounts`"),
            (
                "ro], network: {enabled: false}",
                "ro], network: {ports: ['8080:80']}",
                "`setup.network`",
            ),
            ("A: one", "A: two", "`env`"),
            ("./env", "./other-env", "`env_file`"),
            ("workdir: /work", "workdir: /srv", "`workload.workdir`"),
            ("/share:rw", "/moved:rw", "`workload.mounts` guest paths"),
            (
                "./first:/share:rw",
                "./first:/share:rw, ./second:/added:rw",
                "`workload.mounts` guest paths",
            ),
            ("guest: /kept", "guest: /moved", "`volumes`"),
            ("name: kept", "name: renamed", "`volumes`"),
            ("lifetime: setup", "lifetime: box", "`volumes`"),
            (
                "[make], workdir: /srv",
                "[install], workdir: /opt",
                "`setup.run`, `setup.workdir`",
            ),
        ] {
            edit_recipe(project, from, to);
            let error = reconfigure("dev", project, &TRUST_ANY)
                .unwrap_err()
                .to_string();
            let refusal = format!("{changed} changed - {}", bx.describe_setup_fix());
            assert_eq!(error, refusal, "{to}");
            assert_eq!(snapshot(&bx), before, "{to}");
        }
    }

    #[test]
    fn setup_changes_are_reported_before_resolving_workload_mounts() {
        let _home = TestHome::new();
        let dir = make_project();
        let project = dir.path();
        let bx = set_up_box(project, RECIPE);
        std::fs::remove_dir(project.join("first")).unwrap();
        let before = snapshot(&bx);
        edit_recipe(project, "run: [make]", "run: [install]");

        let error = reconfigure("dev", project, &TRUST_ANY)
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            format!("`setup.run` changed - {}", bx.describe_setup_fix())
        );
        assert_eq!(snapshot(&bx), before);
    }

    #[test]
    fn shrinking_an_image_suggests_setup_only_when_setup_can_recreate_it() {
        let _home = TestHome::new();
        let dir = make_project();
        let project = dir.path();
        let bx = set_up_box(project, RECIPE);
        let before = snapshot(&bx);
        let setup_fix = bx.describe_setup_fix();
        let recreate = |minimum| format!("set it to {minimum} or more, or {setup_fix}");
        for (from, to, field, fix) in [
            (
                "rootfs_mib: 256",
                "rootfs_mib: 255",
                "`hw.rootfs_mib` is 255",
                recreate(256),
            ),
            (
                "cache, size_mib: 16",
                "cache, size_mib: 15",
                "`size_mib` of volume 'cache' is 15",
                recreate(16),
            ),
        ] {
            edit_recipe(project, from, to);
            let error = reconfigure("dev", project, &TRUST_ANY)
                .unwrap_err()
                .to_string();
            assert!(error.contains(field), "{error}");
            assert!(error.ends_with(&fix), "{error}");
            assert_eq!(snapshot(&bx), before, "{to}");
        }

        for setup in ["make", "install"] {
            let text = RECIPE
                .replace("make", setup)
                .replace("kept, size_mib: 16", "kept, size_mib: 15");
            std::fs::write(project.join("dev.yaml"), &text).unwrap();
            let error = reconfigure("dev", project, &TRUST_ANY)
                .unwrap_err()
                .to_string();
            assert!(error.contains("volume 'kept'"), "{error}");
            assert!(error.contains("choose a new volume name"), "{error}");
            assert!(!error.contains(&setup_fix), "{error}");
        }
        assert_eq!(snapshot(&bx), before);
    }

    #[test]
    fn reconfigure_needs_both_approval_and_the_lock() {
        let _home = TestHome::new();
        let dir = make_project();
        let project = dir.path();
        let bx = set_up_box(project, RECIPE);
        let before = snapshot(&bx);
        edit_recipe(project, "run: serve", "run: other");
        let refusal = reconfigure("dev", project, &NO_TRUST)
            .unwrap_err()
            .to_string();
        assert!(refusal.contains("keep its root"), "{refusal}");
        assert!(refusal.contains("--trust-recipe="), "{refusal}");
        assert_eq!(snapshot(&bx), before);
        let lock = bx.lock_run().unwrap();
        let error = reconfigure("dev", project, &TRUST_ANY)
            .unwrap_err()
            .to_string();
        assert!(error.contains("locked by another terra command"), "{error}");
        drop(lock);
        assert_eq!(snapshot(&bx), before);
    }

    /// With nothing to apply there is nothing to approve, from the project's recipe or the saved
    /// one.
    #[test]
    fn a_box_that_already_uses_its_recipe_is_left_alone_without_asking() {
        let _home = TestHome::new();
        let dir = make_project();
        let project = dir.path();
        let bx = set_up_box(project, RECIPE);
        let before = snapshot(&bx);
        let commented = format!("# edited\n{RECIPE}");
        std::fs::write(project.join("dev.yaml"), commented).unwrap();
        reconfigure("dev", project, &NO_TRUST).unwrap();
        assert_eq!(snapshot(&bx), before);
        std::fs::remove_file(project.join("dev.yaml")).unwrap();
        reconfigure("dev", project, &NO_TRUST).unwrap();
        assert_eq!(snapshot(&bx), before);
    }

    /// A box that was never set up gets no state directory, and an unfinished one keeps what it has.
    #[test]
    fn a_box_without_a_finished_setup_is_refused() {
        let _home = TestHome::new();
        let dir = make_project();
        let project = dir.path();
        std::fs::write(project.join("dev.yaml"), RECIPE).unwrap();
        let refuse = || {
            let error = reconfigure("dev", project, &TRUST_ANY)
                .unwrap_err()
                .to_string();
            let bx = BoxRef::resolve(project, "dev").unwrap();
            assert_eq!(error, bx.describe_missing_setup());
        };
        refuse();
        assert!(!BoxRef::resolve(project, "dev").unwrap().get_dir().exists());

        let bx = set_up_box(project, RECIPE);
        bx.remove_setup_stamp().unwrap();
        std::fs::remove_dir(project.join("first")).unwrap();
        let before = snapshot(&bx);
        refuse();
        assert_eq!(snapshot(&bx), before);
    }

    /// Apply an approved update while `file_name` cannot be replaced, then restore that file.
    fn fail_to_replace(
        file_name: &str,
        approved: &crate::approval::ApprovedRecipe,
        growth: &[crate::vm::image::ImageGrowth],
    ) {
        let path = approved.bx.get_dir().join(file_name);
        let saved = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(approved.apply(growth).is_err());
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, saved).unwrap();
    }

    /// Here `./first` moves to a new directory and becomes read-only in one edit. An update that
    /// stops half-way must not boot the old recipe, which would share the new directory writable.
    #[test]
    fn an_old_recipe_never_meets_newly_approved_paths() {
        let _home = TestHome::new();
        let dir = make_project();
        let project = dir.path();
        std::fs::remove_dir(project.join("first")).unwrap();
        std::fs::create_dir(project.join("safe")).unwrap();
        crate::sys::symlink_dir(project.join("safe"), project.join("first")).unwrap();
        let bx = set_up_box(project, RECIPE);
        crate::sys::remove_directory_symlink(project.join("first")).unwrap();
        crate::sys::symlink_dir(project.join("second"), project.join("first")).unwrap();
        let text = edit_recipe(project, "./first:/share:rw", "./first:/share:ro")
            .replace("rootfs_mib: 256", "rootfs_mib: 300");
        std::fs::write(project.join("dev.yaml"), &text).unwrap();
        let applied = bx.read_applied_recipe().unwrap();
        let loaded = resolve::resolve_project_recipe(Some("dev"), project)
            .unwrap()
            .load()
            .unwrap();
        let Ok(RecipeUpdate::Reconfigure(growth)) =
            bx.plan_recipe_update(&applied, &loaded.written)
        else {
            panic!("the edit applies in place")
        };
        let review = RecipeReview::new(loaded, Some(&applied)).unwrap();
        let approved = review
            .approve(ApprovalMode::Apply, &TRUST_ANY, ApplyEffect::Update, false)
            .unwrap();

        fail_to_replace(state::PINNED_PATHS_FILE, &approved, &growth);
        assert_eq!(bx.read_applied_recipe().unwrap(), applied);
        let error = bx.load_applied_recipe().unwrap_err().to_string();
        assert!(error.contains("moved since the last approval"), "{error}");

        fail_to_replace(state::RECIPE_FILE, &approved, &growth);
        let error = bx.load_applied_recipe().unwrap_err().to_string();
        assert!(error.contains("pinned-paths.yaml is missing"), "{error}");

        reconfigure("dev", project, &TRUST_ANY).unwrap();
        bx.load_applied_recipe().unwrap();
        assert_eq!(get_size_mib(&bx.get_dir().join(state::ROOTFS_FILE)), 300);
    }

    #[test]
    fn missing_pins_are_approved_again_and_the_root_is_kept() {
        for recipe in [RECIPE, "workload: {network: {enabled: false}}\n"] {
            let _home = TestHome::new();
            let dir = make_project();
            let project = dir.path();
            let bx = set_up_box(project, recipe);
            std::fs::remove_file(bx.get_dir().join(state::PINNED_PATHS_FILE)).unwrap();
            let error = bx.load_applied_recipe().unwrap_err().to_string();
            assert!(error.contains("pinned-paths.yaml is missing"), "{error}");
            let reconfigure_command = bx.build_box_command("reconfigure");
            assert!(
                error.contains(&format!("`{reconfigure_command}`")),
                "{error}"
            );
            let before = snapshot(&bx);
            let error = reconfigure("dev", project, &NO_TRUST)
                .unwrap_err()
                .to_string();
            assert!(error.contains("pinned-paths.yaml is missing"), "{error}");
            assert!(error.contains("    workload:\n"), "every path: {error}");
            assert!(error.contains("--trust-recipe="), "{error}");
            assert_eq!(snapshot(&bx), before);

            reconfigure("dev", project, &TRUST_ANY).unwrap();
            bx.load_applied_recipe().unwrap();
            assert!(bx.is_set_up());
            assert_images_kept(&bx);
        }
    }

    /// A retargeted share or `env_file` boots only after its new target is approved, whichever way
    /// the recipe is named and whether or not it changed too.
    #[test]
    fn a_changed_target_needs_explicit_trust_before_any_source_can_boot_it() {
        for changed in ["share", "env"] {
            let _home = TestHome::new();
            let dir = tempfile::tempdir().unwrap();
            let [project, safe, private] =
                ["project", "safe", "private"].map(|name| dir.path().join(name));
            std::fs::create_dir(&project).unwrap();
            for target in [&safe, &private] {
                std::fs::create_dir_all(target.join("share")).unwrap();
                std::fs::write(target.join("env"), "A=one\n").unwrap();
            }
            crate::sys::symlink_dir(safe.join("share"), project.join("share")).unwrap();
            crate::sys::symlink_file(safe.join("env"), project.join("env")).unwrap();
            let recipe = "workload: {mounts: [./share:/work:rw]}\nenv_file: ./env\n";
            let bx = set_up_box(&project, recipe);
            bx.load_applied_recipe().unwrap();

            let link = project.join(changed);
            if changed == "share" {
                crate::sys::remove_directory_symlink(&link).unwrap();
                crate::sys::symlink_dir(private.join(changed), &link).unwrap();
            } else {
                std::fs::remove_file(&link).unwrap();
                crate::sys::symlink_file(private.join(changed), &link).unwrap();
            }
            let error = bx.load_applied_recipe().unwrap_err().to_string();
            assert!(error.contains("moved since the last approval"), "{error}");
            let reconfigure_command = bx.build_box_command("reconfigure");
            assert!(
                error.contains(&format!("`{reconfigure_command}`")),
                "{error}"
            );

            let before = snapshot(&bx);
            let [old_target, new_target] = [&safe, &private]
                .map(|target| std::fs::canonicalize(target.join(changed)).unwrap());
            let refuse = || {
                let error = reconfigure("dev", &project, &NO_TRUST)
                    .unwrap_err()
                    .to_string();
                assert!(
                    error.contains(&format!(
                        "target changed since the last approval: {old_target:?} -> {new_target:?}"
                    )),
                    "{error}"
                );
                assert!(error.contains("--trust-recipe="), "{error}");
                assert_eq!(snapshot(&bx), before);
            };
            std::fs::remove_file(project.join("dev.yaml")).unwrap();
            refuse();
            std::fs::write(project.join("dev.yaml"), recipe).unwrap();
            refuse();
            let edited = format!("{recipe}hw: {{cpus: 3}}\n");
            std::fs::write(project.join("dev.yaml"), edited).unwrap();
            refuse();
            std::fs::write(project.join("terra.yaml"), "boxes: {dev: ./dev.yaml}\n").unwrap();
            refuse();

            reconfigure("dev", &project, &TRUST_BOTH).unwrap();
            assert_eq!(bx.load_applied_recipe().unwrap().hw.cpus, 3);
            assert_images_kept(&bx);
        }
    }

    /// Only a setup boot uses `setup.mounts`, so `reconfigure` accepts a source that is missing or
    /// points elsewhere, and leaves asking about it to the next setup.
    #[tokio::test]
    async fn setup_mount_sources_are_checked_by_setup_and_not_by_reconfigure() {
        let _home = TestHome::new();
        let dir = make_project();
        let project = dir.path();
        let source = project.join("sdk");
        crate::sys::symlink_dir(project.join("first"), &source).unwrap();
        let recipe = "setup: {mounts: [./sdk:/sdk:rw]}\n";
        let bx = set_up_box(project, recipe);
        let setup = async || {
            let args = crate::cli::SetupArgs {
                trust: NO_TRUST,
                dry_run: false,
                timeout: None,
            };
            crate::cmd::setup::run(&args, Some("dev"), project, false)
                .await
                .unwrap_err()
                .to_string()
        };

        crate::sys::remove_directory_symlink(&source).unwrap();
        let edited = format!("{recipe}hw: {{cpus: 3}}\n");
        std::fs::write(project.join("dev.yaml"), &edited).unwrap();
        reconfigure("dev", project, &TRUST_ANY).unwrap();
        assert!(bx.is_recipe_applied(&edited));
        let error = setup().await;
        assert!(error.contains("resolving mount host path"), "{error}");

        crate::sys::symlink_dir(project.join("second"), &source).unwrap();
        reconfigure("dev", project, &NO_TRUST).unwrap();
        let error = setup().await;
        assert!(
            error.contains("/sdk:rw\"  # resolves to "),
            "a setup page names the source it would mount: {error}"
        );
        std::fs::write(project.join("dev.yaml"), recipe).unwrap();
        let error = reconfigure("dev", project, &NO_TRUST)
            .unwrap_err()
            .to_string();
        assert!(error.contains("cpus: 2"), "{error}");

        std::fs::write(project.join("dev.yaml"), &edited).unwrap();
        crate::sys::remove_directory_symlink(&source).unwrap();
        crate::sys::symlink_dir(bx.get_dir(), &source).unwrap();
        reconfigure("dev", project, &NO_TRUST).unwrap();
        let error = setup().await;
        assert!(error.contains("this box's own state"), "{error}");
        assert_images_kept(&bx);
        assert!(bx.is_set_up());
    }

    /// Creating an empty volume would hide that data was lost, so the user decides.
    #[test]
    fn a_missing_volume_image_is_refused_with_the_cost_of_a_setup() {
        let _home = TestHome::new();
        let dir = make_project();
        let bx = set_up_box(dir.path(), RECIPE);
        for name in ["kept", "cache"] {
            let image = bx.get_volume_image_path(name);
            let backup = image.with_extension("backup");
            std::fs::rename(&image, &backup).unwrap();
            let before = snapshot(&bx);
            let error = reconfigure("dev", dir.path(), &TRUST_ANY)
                .unwrap_err()
                .to_string();
            assert!(error.contains(&image.display().to_string()), "{error}");
            assert!(error.ends_with(&bx.describe_setup_fix()), "{error}");
            assert_eq!(snapshot(&bx), before);
            std::fs::rename(&backup, &image).unwrap();
        }
        reconfigure("dev", dir.path(), &NO_TRUST).unwrap();
    }
}
