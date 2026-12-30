//! Apply a recipe to a stopped box while keeping its root and volumes.

use crate::approval::{ApplyEffect, Approval, review_recipe};
use crate::cli::TrustRecipeArg;
use crate::recipe::resolve;
use crate::vm::image;
use anyhow::Result;
use std::path::Path;
use std::process::ExitCode;

pub fn run(
    args: &TrustRecipeArg,
    name: Option<&str>,
    project_dir: &Path,
    cwd: &Path,
    is_at_a_terminal: bool,
) -> Result<ExitCode> {
    let target = resolve::resolve_recipe(name, project_dir, resolve::Purpose::Apply { cwd })?;
    let command = target.bx.build_box_command(name, cwd);
    let _lock = target.bx.lock_finished(&command)?;
    let review = review_recipe(target)?;
    let growth = review
        .get_box()
        .plan_reconfigure(review.get_written_recipe(), &command)?;
    let approval = Approval::Apply {
        trust: args.trust_recipe.clone().into(),
    };
    let approved = review.approve(&approval, ApplyEffect::Update, is_at_a_terminal)?;
    let bx = &approved.bx;
    image::install_missing_volume_images(bx, &approved.recipe.volumes)?;
    approved.apply(&growth)?;
    bx.report_ready(cwd);
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::setup::tests::{
        NO_TRUST, TRUST_ANY, get_size_mib, has_guest_data, set_up_box, snapshot,
        trust_another_review,
    };
    use crate::recipe::resolve::Purpose;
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

    fn reconfigure(name: &str, project: &Path, trust: &TrustRecipeArg) -> Result<()> {
        let exit_code = run(trust, Some(name), project, project, false)?;
        assert_eq!(exit_code, ExitCode::SUCCESS);
        Ok(())
    }

    fn load_boot_recipe(project: &Path) -> Result<crate::recipe::Recipe> {
        let target = resolve::resolve_recipe(Some("dev"), project, Purpose::Boot)?;
        Ok(target.load_applied_recipe()?.1)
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
            reconfigure("./dev.yaml", project, &TRUST_ANY).unwrap();
            assert!(bx.is_set_up(), "{to}");
            assert!(bx.is_recipe_applied(&text), "{to}");
            assert_images_kept(&bx);
            let recipe = load_boot_recipe(project).unwrap();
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
        let run_setup = "run `terra ./dev.yaml setup`";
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
            let error = reconfigure("./dev.yaml", project, &TRUST_ANY)
                .unwrap_err()
                .to_string();
            let refusal = format!("{changed} changed - {run_setup} to rebuild the root");
            assert_eq!(error, refusal, "{to}");
            assert_eq!(snapshot(&bx), before, "{to}");
        }
    }

    #[test]
    fn shrinking_an_image_suggests_setup_only_when_setup_can_recreate_it() {
        let _home = TestHome::new();
        let dir = make_project();
        let project = dir.path();
        let bx = set_up_box(project, RECIPE);
        let before = snapshot(&bx);
        let run_setup = "run `terra ./dev.yaml setup`";
        let recreate =
            |minimum| format!("set it to {minimum} or more, or {run_setup} to recreate it");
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
            let error = reconfigure("./dev.yaml", project, &TRUST_ANY)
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
            let error = reconfigure("./dev.yaml", project, &TRUST_ANY)
                .unwrap_err()
                .to_string();
            assert!(error.contains("volume 'kept'"), "{error}");
            assert!(error.contains("choose a new volume name"), "{error}");
            assert!(!error.contains(run_setup), "{error}");
        }
        assert_eq!(snapshot(&bx), before);
    }

    /// What `start` and `show` say about an edited recipe names the command that accepts it.
    #[test]
    fn an_edited_recipe_is_described_by_the_command_that_applies_it() {
        let _home = TestHome::new();
        let dir = make_project();
        let bx = set_up_box(dir.path(), RECIPE);
        let describe = |text: &str| bx.describe_how_to_apply(text, "terra dev");
        let runtime_edit = RECIPE.replace("run: serve", "run: other");
        let setup_edit = RECIPE.replace("[make]", "[install]");

        assert_eq!(describe(&format!("# edited\n{RECIPE}")).unwrap(), None);
        for (text, advice) in [
            (
                &runtime_edit,
                "Run `terra dev reconfigure` to apply the change in place",
            ),
            (
                &setup_edit,
                "`setup.run` changed - run `terra dev setup` to rebuild the root",
            ),
        ] {
            assert_eq!(describe(text).unwrap().as_deref(), Some(advice));
        }
        assert!(describe("hw: {cpus: 0}").is_err());

        bx.remove_setup_stamp().unwrap();
        assert_eq!(
            describe(&runtime_edit).unwrap().as_deref(),
            Some("Run `terra dev setup` to apply the change")
        );
    }

    #[test]
    fn reconfigure_needs_both_approval_and_the_lock() {
        let _home = TestHome::new();
        let dir = make_project();
        let project = dir.path();
        let bx = set_up_box(project, RECIPE);
        let before = snapshot(&bx);
        edit_recipe(project, "run: serve", "run: other");
        for trust in [NO_TRUST, trust_another_review()] {
            let error = reconfigure("./dev.yaml", project, &trust)
                .unwrap_err()
                .to_string();
            assert!(error.contains("keep its root"), "{error}");
            assert!(error.contains("--trust-recipe="), "{error}");
            assert_eq!(snapshot(&bx), before);
        }
        let lock = bx.lock_run().unwrap();
        let error = reconfigure("./dev.yaml", project, &TRUST_ANY)
            .unwrap_err()
            .to_string();
        assert!(error.contains("locked by another terra command"), "{error}");
        drop(lock);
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
            let error = reconfigure("./dev.yaml", project, &TRUST_ANY)
                .unwrap_err()
                .to_string();
            assert!(
                error.ends_with("is not set up - run `terra ./dev.yaml setup`"),
                "{error}"
            );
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

    #[test]
    fn an_interrupted_reconfigure_finishes_with_matching_pins_and_image_sizes() {
        let _home = TestHome::new();
        let dir = make_project();
        let project = dir.path();
        let bx = set_up_box(project, RECIPE);
        let text = edit_recipe(project, "./first:/share:rw", "./second:/share:ro")
            .replace("rootfs_mib: 256", "rootfs_mib: 300");
        std::fs::write(project.join("dev.yaml"), &text).unwrap();
        let target =
            resolve::resolve_recipe(Some("./dev.yaml"), project, Purpose::Apply { cwd: project })
                .unwrap();
        let lock = bx.lock_run().unwrap();
        let review = review_recipe(target).unwrap();
        let growth = bx
            .plan_reconfigure(review.get_written_recipe(), "terra ./dev.yaml")
            .unwrap();
        let approval = Approval::Apply {
            trust: TRUST_ANY.trust_recipe.into(),
        };
        let approved = review
            .approve(&approval, ApplyEffect::Update, false)
            .unwrap();

        let pins = bx.get_dir().join(state::PINNED_PATHS_FILE);
        std::fs::remove_file(&pins).unwrap();
        std::fs::create_dir(&pins).unwrap();
        assert!(approved.apply(&growth).is_err());
        drop(lock);
        assert!(bx.lock_run().is_err());
        std::fs::remove_dir(&pins).unwrap();

        let _lock = bx.lock_finished("terra dev").unwrap();
        let recipe = load_boot_recipe(project).unwrap();
        assert_eq!(recipe.hw.rootfs_mib, 300);
        assert_eq!(get_size_mib(&bx.get_dir().join(state::ROOTFS_FILE)), 300);
        assert!(bx.is_recipe_applied(&text));
        assert_images_kept(&bx);
    }

    #[test]
    fn missing_pins_are_approved_again_and_the_root_is_kept() {
        for recipe in [RECIPE, "workload: {network: {enabled: false}}\n"] {
            let _home = TestHome::new();
            let dir = make_project();
            let project = dir.path();
            let bx = set_up_box(project, recipe);
            std::fs::remove_file(bx.get_dir().join(state::PINNED_PATHS_FILE)).unwrap();
            let error = load_boot_recipe(project).unwrap_err().to_string();
            assert!(error.contains("pinned-paths.yaml is missing"), "{error}");
            assert!(error.contains("`terra dev reconfigure`"), "{error}");
            let before = snapshot(&bx);
            for name in ["dev", "./dev.yaml"] {
                let error = reconfigure(name, project, &NO_TRUST)
                    .unwrap_err()
                    .to_string();
                assert!(error.contains("pinned-paths.yaml is missing"), "{error}");
                assert!(error.contains("--trust-recipe="), "{error}");
                assert_eq!(snapshot(&bx), before);
            }

            reconfigure("dev", project, &TRUST_ANY).unwrap();
            load_boot_recipe(project).unwrap();
            assert!(bx.is_set_up());
            assert_images_kept(&bx);
            assert_eq!(bx.load_pinned_paths().unwrap().unwrap().setup_mounts, None);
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
            load_boot_recipe(&project).unwrap();

            let link = project.join(changed);
            if changed == "share" {
                crate::sys::remove_directory_symlink(&link).unwrap();
                crate::sys::symlink_dir(private.join(changed), &link).unwrap();
            } else {
                std::fs::remove_file(&link).unwrap();
                crate::sys::symlink_file(private.join(changed), &link).unwrap();
            }
            let error = load_boot_recipe(&project).unwrap_err().to_string();
            assert!(error.contains("moved since the last approval"), "{error}");
            assert!(error.contains("`terra dev reconfigure`"), "{error}");

            let before = snapshot(&bx);
            let [old_target, new_target] = [&safe, &private]
                .map(|target| std::fs::canonicalize(target.join(changed)).unwrap());
            let refuse = |name: &str| {
                let error = reconfigure(name, &project, &NO_TRUST)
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
            refuse("dev");
            refuse("./dev.yaml");
            let edited = format!("{recipe}hw: {{cpus: 3}}\n");
            std::fs::write(project.join("dev.yaml"), edited).unwrap();
            refuse("./dev.yaml");
            std::fs::write(project.join("terra.yaml"), "boxes: {dev: ./dev.yaml}\n").unwrap();
            refuse("dev");

            reconfigure("dev", &project, &TRUST_ANY).unwrap();
            assert_eq!(load_boot_recipe(&project).unwrap().hw.cpus, 3);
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
            crate::cmd::setup::run(&args, Some("./dev.yaml"), project, project, false)
                .await
                .unwrap_err()
                .to_string()
        };

        crate::sys::remove_directory_symlink(&source).unwrap();
        let edited = format!("{recipe}hw: {{cpus: 3}}\n");
        std::fs::write(project.join("dev.yaml"), &edited).unwrap();
        reconfigure("./dev.yaml", project, &TRUST_ANY).unwrap();
        assert!(bx.is_recipe_applied(&edited));
        let error = setup().await;
        assert!(error.contains("resolving mount host path"), "{error}");

        crate::sys::symlink_dir(project.join("second"), &source).unwrap();
        reconfigure("./dev.yaml", project, &NO_TRUST).unwrap();
        let error = setup().await;
        let [old_target, new_target] =
            ["first", "second"].map(|name| std::fs::canonicalize(project.join(name)).unwrap());
        assert!(
            error.contains(&format!(
                "setup.mounts[0] target changed since the last approval: {old_target:?} -> {new_target:?}"
            )),
            "{error}"
        );

        crate::sys::remove_directory_symlink(&source).unwrap();
        crate::sys::symlink_dir(bx.get_dir(), &source).unwrap();
        reconfigure("./dev.yaml", project, &NO_TRUST).unwrap();
        let error = setup().await;
        assert!(error.contains("this box's own state"), "{error}");
        assert_images_kept(&bx);
        assert!(bx.is_set_up());
    }

    /// Setup would wipe the root to bring one volume back, so `reconfigure` creates it instead.
    #[test]
    fn a_missing_kept_volume_image_is_created_empty() {
        let _home = TestHome::new();
        let dir = make_project();
        let bx = set_up_box(dir.path(), RECIPE);
        let kept = bx.get_volume_image_path("kept");
        std::fs::remove_file(&kept).unwrap();
        reconfigure("dev", dir.path(), &NO_TRUST).unwrap();
        assert!(!has_guest_data(&kept));
        assert_eq!(get_size_mib(&kept), 16);
        assert!(has_guest_data(&bx.get_volume_image_path("cache")));
    }
}
