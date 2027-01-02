//! `terra show` - print the applied recipe or compare pending edits.

mod changes;

use crate::approval::ShownRecipe;
use crate::policy::mount;
use crate::recipe::resolve::{self, Existence, FileHashes, ResolvedRecipe};
use crate::render;
use crate::state::{BoxRef, RecipeUpdate};
use anyhow::{Context, Result};
use changes::{FieldChange, list_field_changes};
use serde::Serialize;
use std::fmt::Write as _;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

pub fn run(
    args: &crate::cli::ShowArgs,
    name: Option<&str>,
    project_dir: &Path,
) -> Result<ExitCode> {
    if args.diff {
        let target = resolve::resolve_project_recipe(name, project_dir)?;
        ensure_recipe_is_applied(&target.bx)?;
        let diff = RecipeDiff::compare(target)?;
        return print_review(&diff, args.json, || diff.render());
    }
    let bx = resolve::resolve_box(name, project_dir, Existence::MayBeMissing)?;
    ensure_recipe_is_applied(&bx)?;
    let written = bx.read_applied_recipe()?;
    let mut recipe = bx.resolve_applied_paths(written.clone())?;
    mount::resolve_mount_prefixes(&mut recipe.setup.mounts);
    let detours = mount::find_detours(&written, &recipe, project_dir)?;
    let mut shown = ShownRecipe::new(&written, &detours)?;
    for mount in mount::find_sensitive_mounts(&recipe, mount::GrantPhases::Workload) {
        eprintln!("terra: warning: {}", mount.warning());
    }
    if !written.env.is_empty() {
        let warning = "Output includes inline env: values. Check for secrets before sharing.";
        shown.note_inline_env(warning);
        eprintln!("terra: warning: {warning}");
    }
    print_review(&shown, args.json, || Ok(shown.render_yaml()))
}

fn ensure_recipe_is_applied(bx: &BoxRef) -> Result<()> {
    anyhow::ensure!(
        bx.has_applied_recipe(),
        "{bx} has no applied recipe - review the project recipe with `{}`",
        bx.build_box_command("setup --dry-run")
    );
    Ok(())
}

fn print_review(
    review: &impl Serialize,
    json: bool,
    render_text: impl FnOnce() -> Result<String>,
) -> Result<ExitCode> {
    let output = if json {
        let json =
            serde_json::to_string_pretty(review).context("serializing the review to JSON")?;
        format!("{json}\n")
    } else {
        render_text()?
    };
    render::finish_stdout_write(std::io::stdout().lock().write_all(output.as_bytes()))?;
    Ok(ExitCode::SUCCESS)
}

#[derive(Serialize)]
struct RecipeDiff {
    action: PendingAction,
    changes: Vec<FieldChange>,
    advice: String,
    #[serde(flatten)]
    hashes: FileHashes,
}

/// The command that applies the project's recipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum PendingAction {
    None,
    Reconfigure,
    Setup,
}

impl RecipeDiff {
    fn compare(target: ResolvedRecipe) -> Result<Self> {
        let loaded = target.load()?;
        let bx = &loaded.bx;
        let written = &loaded.written;
        let applied = loaded.read_applied_recipe_if_external()?;
        let applied = applied.as_ref().unwrap_or(written);
        let (action, advice) = match bx.plan_recipe_update(applied, written)? {
            RecipeUpdate::Setup(reason) => (PendingAction::Setup, reason),
            RecipeUpdate::Reconfigure(growth) if growth.is_empty() && applied == written => (
                PendingAction::None,
                format!("no recipe changes to apply to {bx}"),
            ),
            RecipeUpdate::Reconfigure(_) => (
                PendingAction::Reconfigure,
                format!(
                    "run `{}` to apply the changes in place",
                    bx.build_box_command("reconfigure")
                ),
            ),
        };
        Ok(Self {
            action,
            changes: list_field_changes(applied, written)?,
            advice,
            hashes: loaded.hashes,
        })
    }

    fn render(&self) -> Result<String> {
        let mut output = String::new();
        for change in &self.changes {
            writeln!(output, "{change}")?;
        }
        writeln!(output, "{}.", self.advice)?;
        writeln!(output, "Approval flags: {}", self.hashes)?;
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::setup::tests::{set_up_box, snapshot};
    use crate::recipe::resolve_env_file;
    use crate::recipe::tests::parse_in_project;
    use crate::state;

    fn preview(bx: &BoxRef, text: &str) -> Result<RecipeDiff> {
        RecipeDiff::compare(ResolvedRecipe::from_text(bx, text))
    }

    /// The diff reads the box without its lock, so it also answers for a running one.
    #[test]
    fn a_diff_names_the_command_that_applies_the_edit() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let recipe = "hw: {rootfs_mib: 256}\n\
                      volumes: [{name: media, guest: /media, size_mib: 16}]\n";
        let bx = set_up_box(dir.path(), recipe);
        let lock = bx.lock_run().unwrap();
        BoxRef::mark_running(&lock).unwrap();
        let before = snapshot(&bx);
        for (edited, action, advice) in [
            (
                recipe.to_string(),
                PendingAction::None,
                "no recipe changes".to_string(),
            ),
            (
                recipe.replace("256", "257"),
                PendingAction::Reconfigure,
                bx.build_box_command("reconfigure"),
            ),
            (
                recipe.replace("256", "255"),
                PendingAction::Setup,
                bx.describe_setup_fix(),
            ),
            (
                format!("{recipe}setup: {{run: ['true']}}\n"),
                PendingAction::Setup,
                bx.describe_setup_fix(),
            ),
        ] {
            let diff = preview(&bx, &edited).unwrap();
            assert_eq!(diff.action, action);
            assert!(diff.render().unwrap().contains(&advice), "{}", diff.advice);
        }
        let Err(error) = preview(&bx, &recipe.replace("16", "15")) else {
            panic!("a smaller box volume cannot be applied")
        };
        assert!(error.to_string().contains("choose a new volume name"));
        assert_eq!(snapshot(&bx), before);
    }

    #[test]
    fn a_box_with_an_unfinished_setup_needs_setup_whatever_the_recipe() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let bx = set_up_box(dir.path(), "{}");
        bx.remove_setup_stamp().unwrap();
        assert_eq!(preview(&bx, "{}").unwrap().action, PendingAction::Setup);
    }

    #[tokio::test]
    async fn a_missing_env_file_blocks_setup_but_allows_a_diff() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        set_up_box(&project, "{}");
        std::fs::write(
            project.join("dev.yaml"),
            "env:\n  MODEL: gpt-4o\nenv_file: ./secrets.env\n",
        )
        .unwrap();

        let show = crate::cli::ShowArgs {
            diff: true,
            ..Default::default()
        };
        assert_eq!(
            run(&show, Some("dev"), &project)
                .expect("an edit naming a missing dotenv must still appear in the diff"),
            ExitCode::SUCCESS
        );

        let err = crate::cmd::setup::run(
            &crate::cli::SetupArgs {
                trust: crate::cli::TrustArgs::default(),
                dry_run: true,
                timeout: None,
            },
            Some("dev"),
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
            let mut recipe = parse_in_project(recipe, &project, Path::new("dev.yaml")).unwrap();
            mount::resolve_workload_mounts(&mut recipe, &bx).unwrap();
            resolve_env_file(&mut recipe).unwrap();
            std::fs::write(
                bx.get_dir().join(state::PINNED_PATHS_FILE),
                yaml_serde::to_string(&state::PinnedPaths::new(&recipe)).unwrap(),
            )
            .unwrap();

            let show = crate::cli::ShowArgs::default();
            assert!(run(&show, Some("dev"), &project).is_ok());

            crate::sys::remove_directory_symlink(project.join("share")).unwrap();
            crate::sys::symlink_dir(&private, project.join("share")).unwrap();
            let err = run(&show, Some("dev"), &project)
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
        set_up_box(
            &project,
            &format!(
                "workload:\n  mounts:\n    - {}:/ssh:ro\n",
                ssh_dir.display()
            ),
        );

        let show = crate::cli::ShowArgs::default();
        assert!(run(&show, Some("dev"), &project).is_ok());
    }
}
