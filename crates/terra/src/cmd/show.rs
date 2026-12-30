//! `terra show` - print a recipe for review.

use crate::approval::ShownRecipe;
use crate::policy::mount;
use crate::recipe::resolve;
use crate::render;
use anyhow::{Context, Result};
use std::fmt::Write as _;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

pub fn run(
    args: &crate::cli::ShowArgs,
    name: Option<&str>,
    project_dir: &Path,
    cwd: &Path,
) -> Result<ExitCode> {
    let target = resolve::resolve_recipe(name, project_dir, resolve::Purpose::Read { cwd })?;
    target.report_manifest_change(&target.bx.build_box_command(None, cwd));

    let written = target.read_written_recipe()?;
    let mut recipe = match target.source {
        resolve::Source::Applied => target.resolve_applied_recipe(written.clone())?,
        resolve::Source::File(_) | resolve::Source::Manifest(_) | resolve::Source::Artifact(_) => {
            target.resolve_settings(written.clone())?
        }
    };
    mount::resolve_mount_prefixes(&mut recipe.setup.mounts);
    mount::resolve_mount_prefixes(&mut recipe.workload.mounts);
    if let Some(file) = &mut recipe.env_file {
        *file = crate::sys::canonicalize_existing_prefix(file);
    }
    for mount in mount::find_sensitive_mounts(&recipe, mount::GrantPhases::Workload) {
        eprintln!("terra: warning: {}", mount.warning());
    }
    let mut shown = ShownRecipe::new(&written, &recipe, project_dir)?;
    if !written.env.is_empty() {
        let warning = "Output includes inline env: values. Check for secrets before sharing.";
        shown.note_inline_env(warning);
        eprintln!("terra: warning: {warning}");
    }
    if args.json {
        let json =
            serde_json::to_string_pretty(&shown).context("serializing the recipe to json")?;
        render::finish_stdout_write(writeln!(std::io::stdout().lock(), "{json}"))?;
        return Ok(ExitCode::SUCCESS);
    }

    let mut output = shown.render_yaml();
    writeln!(output, "# review hash: {}", shown.review_hash)?;
    render::finish_stdout_write(std::io::stdout().lock().write_all(output.as_bytes()))?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recipe::{parse_recipe, resolve_env_file};
    use crate::state::{self, BoxRef};

    #[tokio::test]
    async fn a_missing_env_file_blocks_setup_but_allows_review() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join("dev.yaml"),
            "env:\n  MODEL: gpt-4o\nenv_file: ./secrets.env\n",
        )
        .unwrap();

        let show = crate::cli::ShowArgs { json: false };
        assert_eq!(
            run(&show, Some("./dev.yaml"), &project, &project)
                .expect("a recipe naming a dotenv nobody has created yet must still print"),
            ExitCode::SUCCESS
        );

        let err = crate::cmd::setup::run(
            &crate::cli::SetupArgs {
                trust: crate::cli::TrustRecipeArg::default(),
                dry_run: true,
                timeout: None,
            },
            Some("./dev.yaml"),
            &project,
            &project,
            false,
        )
        .await
        .expect_err("an applied recipe must still refuse a dotenv it cannot read")
        .to_string();
        assert!(err.contains("resolving env file"), "{err}");
    }

    /// `show` promises the recipe a boot runs, and a boot refuses an applied recipe
    /// whose share moved: it used to print the repointed target, a mount no
    /// boot would grant.
    #[test]
    fn show_refuses_an_applied_recipe_whose_paths_moved() {
        let _home = crate::sys::TestHome::new();
        for recipe in [
            "workload:\n  mounts:\n    - ./share:/work:rw\n",
            "env_file: ./share/values.env\n",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let project = dir.path().join("project");
            let safe = dir.path().join("safe");
            let private = dir.path().join("private");
            std::fs::create_dir_all(&project).unwrap();
            std::fs::create_dir_all(&safe).unwrap();
            std::fs::create_dir_all(&private).unwrap();
            std::fs::write(safe.join("values.env"), "KEY=value\n").unwrap();
            std::fs::write(private.join("values.env"), [0xff]).unwrap();
            crate::sys::symlink_dir(&safe, project.join("share")).unwrap();

            let bx = BoxRef::resolve(&project, "dev").unwrap();
            std::fs::create_dir_all(bx.get_dir()).unwrap();
            std::fs::write(bx.get_dir().join(state::RECIPE_FILE), recipe).unwrap();
            let mut recipe = parse_recipe(recipe, &project, Path::new("dev.yaml")).unwrap();
            mount::resolve_workload_mounts(&mut recipe, &bx).unwrap();
            resolve_env_file(&mut recipe).unwrap();
            std::fs::write(
                bx.get_dir().join(state::PINNED_PATHS_FILE),
                yaml_serde::to_string(&state::PinnedPaths::new(&recipe, Some(Vec::new()))).unwrap(),
            )
            .unwrap();

            let show = crate::cli::ShowArgs { json: false };
            assert!(run(&show, Some("dev"), &project, &project).is_ok());

            crate::sys::remove_directory_symlink(project.join("share")).unwrap();
            crate::sys::symlink_dir(&private, project.join("share")).unwrap();
            let err = run(&show, Some("dev"), &project, &project)
                .expect_err("a repointed path must not print clean")
                .to_string();
            assert!(err.contains("moved since the last approval"), "{err}");
        }
    }

    #[test]
    fn show_prints_recipe_with_sensitive_mounts() {
        let home = crate::sys::TestHome::new();
        let ssh_dir = home.get_path().join(".ssh");
        std::fs::create_dir_all(&ssh_dir).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join("dev.yaml"),
            format!(
                "workload:\n  mounts:\n    - {}:/ssh:ro\n",
                ssh_dir.display()
            ),
        )
        .unwrap();

        let show = crate::cli::ShowArgs { json: false };
        assert!(run(&show, Some("./dev.yaml"), &project, &project).is_ok());
    }
}
