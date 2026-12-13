//! `terra show` - print a recipe for review.

use crate::approval::ShownRecipe;
use crate::policy::mount;
use crate::recipe::resolve;
use crate::recipe::{merge_env_file, resolve_env_file};
use crate::render::{self, quote_shell_word};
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
    let bx = &target.bx;
    let divergence = target.find_manifest_divergence();
    let mut can_suggest_setup = divergence.is_none();
    if let Some(resolve::ManifestDivergence::Changed(from)) = divergence {
        eprintln!(
            "terra: note: this is {box_name}'s applied recipe, which is what a boot runs - \
             {} now gives a different recipe, and `terra {box_name} setup` would apply that one",
            resolve::describe_manifest_entry(bx.get_name(), &from),
            box_name = bx.get_name(),
        );
    }

    let is_applied = matches!(target.source, resolve::Source::Applied);
    let written = target.read_written_recipe()?;
    let mut recipe = target.resolve_settings(written.clone())?;
    mount::resolve_mount_prefixes(&mut recipe.setup.mounts);
    match mount::resolve_workload_mounts(&mut recipe, bx) {
        Ok(()) => {
            for mount in mount::find_sensitive_mounts(&recipe, mount::GrantPhases::Workload) {
                eprintln!("terra: warning: {}", mount.warning());
            }
        }
        Err(e) if is_applied => return Err(e),
        Err(e) => {
            mount::resolve_mount_prefixes(&mut recipe.workload.mounts);
            can_suggest_setup = false;
            warn_setup_refusal(&e);
        }
    }
    let boot_check = resolve_env_file(&mut recipe).and_then(|()| {
        if is_applied {
            bx.verify_workload_pins(&recipe)?;
        }
        merge_env_file(&mut recipe)
    });
    if let Err(e) = boot_check {
        if is_applied {
            return Err(e);
        }
        if let Some(file) = &mut recipe.env_file {
            *file = crate::sys::canonicalize_existing_prefix(file);
        }
        can_suggest_setup = false;
        eprintln!(
            "terra: warning: {}\nterra: a boot would refuse this recipe",
            render::render_error(&e)
        );
    }
    if let Err(e) = mount::refuse_writable_env_file(&written, &recipe, project_dir) {
        can_suggest_setup = false;
        warn_setup_refusal(&e);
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
    if can_suggest_setup {
        output.push_str("# terra");
        let needs_project = project_dir != cwd;
        if needs_project {
            write!(output, " --project {}", quote_shell_word(project_dir))?;
        }
        if needs_project && let resolve::Source::File(file) = &target.source {
            write!(output, " {}", quote_shell_word(&file.from))?;
        } else if let Some(name) = name {
            write!(output, " {}", quote_shell_word(name))?;
        }
        writeln!(output, " setup --trust-recipe={}", shown.review_hash)?;
    } else {
        writeln!(output, "# review hash: {}", shown.review_hash)?;
    }
    render::finish_stdout_write(std::io::stdout().lock().write_all(output.as_bytes()))?;
    Ok(ExitCode::SUCCESS)
}

fn warn_setup_refusal(error: &anyhow::Error) {
    eprintln!(
        "terra: warning: `terra setup` would refuse this recipe:\n{}",
        render::render_error(error)
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recipe::parse_recipe;
    use crate::state::{self, BoxRef};

    /// Reviewing a workload share should reveal the directory a boot would
    /// grant and flag a share that overlaps Terra's state.
    #[test]
    fn show_resolves_and_judges_the_mounts_a_boot_would_get() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::create_dir_all(project.join("sub")).unwrap();
        let _home = crate::sys::TestHome::new();
        let bx = BoxRef::resolve(&project, "dev").unwrap();

        // A mount of the box's own state is what `terra setup` refuses.
        let mut refused = parse_recipe(
            &format!(
                "workload:\n  mounts:\n    - {}:/work:rw\n",
                bx.get_dir().display()
            ),
            &project,
            Path::new("r.yaml"),
        )
        .unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        let err = mount::resolve_workload_mounts(&mut refused, &bx)
            .expect_err("a mount of the box's own state must be reported")
            .to_string();
        assert!(err.contains("this box's own state"), "{err}");

        let mut ok = parse_recipe(
            "workload:\n  mounts:\n    - ./sub/../src:/work:rw\n",
            &project,
            Path::new("r.yaml"),
        )
        .unwrap();
        mount::resolve_workload_mounts(&mut ok, &bx).unwrap();
        assert_eq!(
            ok.workload.mounts[0].host,
            std::fs::canonicalize(project.join("src")).unwrap()
        );
    }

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
                rebuild: false,
                dry_run: true,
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
            assert!(err.contains("moved since the last setup"), "{err}");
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
