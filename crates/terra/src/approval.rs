//! Review and approve a recipe and its host paths.

use crate::cli::TrustArgs;
use crate::policy::mount;
use crate::recipe::resolve::{FileHashes, ResolvedRecipe, Source};
use crate::recipe::{Recipe, SHA256_HEX_LEN, build_review_value, merge_env_file};
use crate::render::{Note, build_review_notes, escape_printable_path, render_review_yaml};
use crate::staging::StagedFile;
use crate::state::{self, BoxRef, PinnedPaths};
use crate::vm::{boot, image};
use anyhow::{Context, Result};
use std::fmt::Write as _;
use std::path::PathBuf;
use terra_protocol::PlanMode;

pub(crate) const REDACTED: &str = "(redacted)";

/// Whether an approved recipe is applied or only previewed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApprovalMode {
    Apply,
    DryRun,
}

pub(crate) fn parse_file_hash(written: &str) -> Result<String, String> {
    if written.len() == SHA256_HEX_LEN && written.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(written.to_ascii_lowercase())
    } else {
        Err(format!(
            "expected a SHA-256 hash of {SHA256_HEX_LEN} hex digits"
        ))
    }
}

#[derive(Debug)]
pub(crate) struct ApprovedRecipe {
    pub(crate) bx: BoxRef,
    pub(crate) recipe: Recipe,
    changed_recipe: Option<String>,
    changed_paths: Option<PinnedPaths>,
    pub(crate) hashes: FileHashes,
}

impl ApprovedRecipe {
    pub(crate) fn apply(&self, growth: &[image::ImageGrowth]) -> Result<()> {
        self.prepare_update(growth)?
            .into_iter()
            .try_for_each(StagedFile::commit)
    }

    fn prepare_update(&self, growth: &[image::ImageGrowth]) -> Result<Vec<StagedFile>> {
        let staged = self.stage()?;
        image::grow_images(growth)?;
        if self.changed_recipe.is_some() && self.changed_paths.is_some() {
            // After a partial commit a symlink could return to its old target with new permissions.
            crate::staging::remove_durably(&self.bx.get_dir().join(state::PINNED_PATHS_FILE))?;
        }
        Ok(staged)
    }

    pub(crate) fn changes_nothing(&self) -> bool {
        self.changed_recipe.is_none() && self.changed_paths.is_none()
    }

    /// The box's changed files, to commit in this order.
    pub(crate) fn stage(&self) -> Result<Vec<StagedFile>> {
        self.bx
            .stage_applied_recipe(self.changed_recipe.as_deref(), self.changed_paths.as_ref())
    }
}

/// A loaded recipe, before anyone is asked about it.
pub(crate) struct RecipeReview {
    pub(crate) bx: BoxRef,
    pub(crate) written: Recipe,
    recipe: Recipe,
    source: Source,
    is_recipe_changed: bool,
    previous_paths: Option<PinnedPaths>,
    hashes: FileHashes,
}

/// Review a recipe that replaces the applied one, whatever that is.
pub(crate) fn review_recipe(target: ResolvedRecipe) -> Result<RecipeReview> {
    let (written, hashes) = target.read_for_review()?;
    RecipeReview::new(target, written, hashes, None)
}

impl RecipeReview {
    /// `applied` is the recipe the box keeps if `written` equals it. With `None`, a recipe from a
    /// file always counts as changed.
    pub(crate) fn new(
        target: ResolvedRecipe,
        written: Recipe,
        hashes: FileHashes,
        applied: Option<&Recipe>,
    ) -> Result<Self> {
        let ResolvedRecipe { bx, source, .. } = target;
        let is_recipe_changed = match &source {
            Source::Applied => false,
            Source::File(_) | Source::Artifact(_) => applied != Some(&written),
        };
        Ok(Self {
            recipe: bx.resolve_workload_paths(written.clone())?,
            previous_paths: bx.load_pinned_paths()?,
            bx,
            written,
            source,
            is_recipe_changed,
            hashes,
        })
    }

    pub(crate) fn approve(
        mut self,
        mode: ApprovalMode,
        trust: &TrustArgs,
        effect: ApplyEffect,
        is_at_a_terminal: bool,
    ) -> Result<ApprovedRecipe> {
        let action = decide_review_action(mode, trust, &self.hashes, is_at_a_terminal)
            .map_err(anyhow::Error::msg)?;
        match effect.grant_phases() {
            mount::GrantPhases::SetupAndWorkload => {
                mount::resolve_setup_mounts(&mut self.recipe, &self.bx)?;
            }
            mount::GrantPhases::Workload => {
                mount::resolve_mount_prefixes(&mut self.recipe.setup.mounts);
            }
        }
        mount::refuse_writable_env_file(&self.written, &self.recipe, self.bx.get_project_dir())?;
        let paths = PinnedPaths::new(&self.recipe);
        let are_paths_changed = self.previous_paths.as_ref() != Some(&paths);
        if mode == ApprovalMode::DryRun
            || needs_review(effect, self.is_recipe_changed, are_paths_changed)
        {
            self.handle_review(action, effect, &paths, is_at_a_terminal)?;
        }
        merge_env_file(&mut self.recipe)?;
        ensure_boot_plans_fit(&self.bx, &self.recipe, effect)?;
        Ok(ApprovedRecipe {
            bx: self.bx,
            recipe: self.recipe,
            changed_recipe: match self.source {
                Source::File(file) | Source::Artifact(file) if self.is_recipe_changed => {
                    Some(file.text)
                }
                Source::Applied | Source::File(_) | Source::Artifact(_) => None,
            },
            changed_paths: are_paths_changed.then_some(paths),
            hashes: self.hashes,
        })
    }

    fn handle_review(
        &self,
        action: ReviewAction,
        effect: ApplyEffect,
        paths: &PinnedPaths,
        is_at_a_terminal: bool,
    ) -> Result<()> {
        let detours = mount::find_detours(&self.written, &self.recipe, self.bx.get_project_dir())?;
        let warnings = self.list_warnings(effect, paths);
        let consequence = effect.describe(&self.bx);
        let render_page = || -> Result<String> {
            let recipe = self.render_recipe(effect, &detours, is_at_a_terminal)?;
            Ok(format!("{recipe}{}", render_warnings(&warnings)))
        };
        match action {
            ReviewAction::Preview => eprint!("terra: {}", render_page()?),
            ReviewAction::Apply => {
                // Without a page, a mount's symlink target has no note beside it.
                let redirects: Vec<String> = detours
                    .iter()
                    .map(crate::render::describe_redirect)
                    .collect();
                eprintln!(
                    "terra: {}{}The trust flags approve this without asking: {consequence}.",
                    render_warnings(&warnings),
                    render_warnings(&redirects)
                );
            }
            ReviewAction::Ask => {
                eprintln!(
                    "terra: {}File approval flags: {}",
                    render_page()?,
                    self.hashes
                );
                anyhow::ensure!(
                    confirm(&format!("terra: {consequence}? [y/N] "))?,
                    "not applied - the box is unchanged"
                );
            }
            ReviewAction::Refuse => anyhow::bail!(
                "{}Terra needs approval to {consequence}.\n\
                 There is no terminal to ask on. Review the files, then pass {} to approve.",
                render_page()?,
                self.hashes
            ),
        }
        Ok(())
    }

    fn list_warnings(&self, effect: ApplyEffect, paths: &PinnedPaths) -> Vec<String> {
        let bx = &self.bx;
        let mut warnings = describe_path_warnings(bx, paths, self.previous_paths.as_ref());
        match effect {
            ApplyEffect::Setup => {
                warnings.push(format!(
                    "setup creates a new root filesystem for {bx}, deletes any existing one and \
                     runs the setup commands. `lifetime: box` volumes are kept."
                ));
                let emptied: Vec<&str> = self
                    .recipe
                    .volumes
                    .iter()
                    .filter(|volume| !volume.lifetime.survives_a_setup())
                    .map(|volume| volume.name.as_str())
                    .collect();
                if !emptied.is_empty() {
                    warnings.push(format!(
                        "setup deletes any data in these volumes: {}.",
                        emptied.join(", ")
                    ));
                }
            }
            ApplyEffect::Import => warnings.push(format!(
                "the artifact's root filesystem and volume images replace those of {bx} and boot \
                 as they are. This review does not cover what they contain."
            )),
            ApplyEffect::Update => {}
        }
        for sensitive in mount::find_sensitive_mounts(&self.recipe, effect.grant_phases()) {
            warnings.push(format!("{}.", sensitive.warning()));
        }
        warnings
    }

    fn render_recipe(
        &self,
        effect: ApplyEffect,
        detours: &[mount::Detour],
        is_at_a_terminal: bool,
    ) -> Result<String> {
        let bx = &self.bx;
        let mut page = match &self.source {
            Source::Applied => format!("reviewing {bx}'s saved recipe:\n"),
            Source::File(file) | Source::Artifact(file) => {
                format!(
                    "reviewing {} for {bx}:\n",
                    escape_printable_path(&file.from)
                )
            }
        };
        let mut shown = ShownRecipe::new(&self.written, detours)?;
        if !is_at_a_terminal {
            shown.hide_inline_env();
        }
        let skipped_setup = match effect {
            ApplyEffect::Setup => None,
            ApplyEffect::Update => Some(format!(
                "setup does not run: {bx} keeps its root filesystem"
            )),
            ApplyEffect::Import => Some(format!(
                "setup does not run: {bx} boots the imported root filesystem"
            )),
        };
        shown
            .notes
            .extend(skipped_setup.map(|text| Note::new("setup", text)));
        for line in shown.render_yaml().lines() {
            writeln!(page, "    {line}")?;
        }
        Ok(page)
    }
}

/// Setup and import replace disks, so even an unchanged recipe is put to the person.
const fn needs_review(
    effect: ApplyEffect,
    is_recipe_changed: bool,
    are_paths_changed: bool,
) -> bool {
    match effect {
        ApplyEffect::Setup | ApplyEffect::Import => true,
        ApplyEffect::Update => is_recipe_changed || are_paths_changed,
    }
}

fn describe_path_warnings(
    bx: &BoxRef,
    paths: &PinnedPaths,
    previous_paths: Option<&PinnedPaths>,
) -> Vec<String> {
    let mut warnings = Vec::new();
    let Some(previous) = previous_paths else {
        if bx.has_applied_recipe() {
            warnings.push(format!(
                "{} is missing. Review the host paths before approving.",
                state::PINNED_PATHS_FILE
            ));
        }
        return warnings;
    };
    for index in 0..previous.mounts.len().max(paths.mounts.len()) {
        let (old, new) = (previous.mounts.get(index), paths.mounts.get(index));
        if old != new {
            warnings.push(describe_path_change(
                &format!("workload.mounts[{index}]"),
                old,
                new,
            ));
        }
    }
    if previous.env_file != paths.env_file {
        warnings.push(describe_path_change(
            "env_file",
            previous.env_file.as_ref(),
            paths.env_file.as_ref(),
        ));
    }
    warnings
}

#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "quote paths and escape terminal controls and non-UTF-8 bytes"
)]
fn describe_path_change(at: &str, old: Option<&PathBuf>, new: Option<&PathBuf>) -> String {
    let display =
        |path: Option<&PathBuf>| path.map_or_else(|| "(none)".to_string(), |p| format!("{p:?}"));
    format!(
        "{at} target changed since the last approval: {} -> {}",
        display(old),
        display(new)
    )
}

#[derive(serde::Serialize)]
pub(crate) struct ShownRecipe {
    recipe: yaml_serde::Value,
    notes: Vec<Note>,
}

impl ShownRecipe {
    pub(crate) fn new(written: &Recipe, detours: &[mount::Detour]) -> Result<Self> {
        Ok(Self {
            notes: build_review_notes(written, detours),
            recipe: build_review_value(written).context("building the recipe for review")?,
        })
    }

    pub(crate) fn note_inline_env(&mut self, text: &str) {
        self.notes.push(Note::new("env", text));
    }

    fn hide_inline_env(&mut self) {
        if let Some(yaml_serde::Value::Mapping(env)) = self.recipe.get_mut("env") {
            for value in env.values_mut() {
                *value = yaml_serde::Value::String(REDACTED.to_string());
            }
            self.note_inline_env("Review hidden values in the source files before approving.");
        }
    }

    pub(crate) fn render_yaml(&self) -> String {
        render_review_yaml(&self.recipe, &self.notes)
    }
}

fn render_warnings(warnings: &[String]) -> String {
    let mut lines = String::new();
    for warning in warnings {
        let _ = writeln!(lines, "WARNING: {warning}");
    }
    lines
}

/// What applying a recipe does to the box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApplyEffect {
    Setup,
    Update,
    Import,
}

impl ApplyEffect {
    fn grant_phases(self) -> mount::GrantPhases {
        match self {
            Self::Setup => mount::GrantPhases::SetupAndWorkload,
            Self::Update | Self::Import => mount::GrantPhases::Workload,
        }
    }

    pub(crate) fn describe(self, bx: &BoxRef) -> String {
        match self {
            Self::Setup => format!("build {bx} from scratch with this recipe"),
            Self::Update => format!("apply this recipe to {bx} and keep its root"),
            Self::Import => format!("import this recipe into {bx}"),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum ReviewAction {
    Preview,
    Apply,
    Ask,
    Refuse,
}

fn decide_review_action(
    mode: ApprovalMode,
    trust: &TrustArgs,
    hashes: &FileHashes,
    is_at_a_terminal: bool,
) -> Result<ReviewAction, &'static str> {
    if trust.trust_manifest.is_some() && trust.trust_recipe.is_none() {
        return Err("--trust-manifest requires --trust-recipe");
    }
    if let Some(pin) = &trust.trust_manifest {
        let Some(hash) = &hashes.manifest_hash else {
            return Err("this box uses no terra.yaml entry - omit --trust-manifest");
        };
        if let Some(pin) = pin
            && pin != hash
        {
            return Err("--trust-manifest does not match terra.yaml - review the manifest again");
        }
    }
    if let Some(Some(pin)) = &trust.trust_recipe
        && pin != &hashes.recipe_hash
    {
        return Err("--trust-recipe does not match the recipe file - review the recipe again");
    }
    let is_every_file_trusted = trust.trust_recipe.is_some()
        && (hashes.manifest_hash.is_none() || trust.trust_manifest.is_some());
    Ok(match mode {
        ApprovalMode::DryRun => ReviewAction::Preview,
        ApprovalMode::Apply if is_every_file_trusted => ReviewAction::Apply,
        ApprovalMode::Apply if is_at_a_terminal => ReviewAction::Ask,
        ApprovalMode::Apply => ReviewAction::Refuse,
    })
}

pub(crate) fn confirm(prompt: &str) -> Result<bool> {
    eprint!("{prompt}");
    std::io::Write::flush(&mut std::io::stderr()).context("prompting")?;
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .context("reading the answer")?;
    Ok(answer_is_yes(&answer))
}

fn answer_is_yes(answer: &str) -> bool {
    let answer = answer.trim();
    answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes")
}

fn ensure_boot_plans_fit(bx: &BoxRef, recipe: &Recipe, effect: ApplyEffect) -> Result<()> {
    let modes: &[PlanMode] = match effect {
        ApplyEffect::Setup => &[PlanMode::Setup, PlanMode::Run],
        ApplyEffect::Update | ApplyEffect::Import => &[PlanMode::Run],
    };
    for &mode in modes {
        crate::vm::encode_boot_plan(
            &boot::BootSpec::new(recipe.clone(), bx.get_project_dir().to_path_buf(), mode),
            bx.get_name(),
        )?;
    }
    Ok(())
}

#[cfg(kani)]
mod proofs;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::cmd::setup::tests::{NO_TRUST, TRUST_ANY};
    use crate::recipe::{MAX_RECIPE_BYTES, resolve};

    /// Review and approve a recipe as `terra setup` does.
    pub(crate) fn approve_setup(
        target: ResolvedRecipe,
        trust_recipe: bool,
        is_at_a_terminal: bool,
    ) -> Result<ApprovedRecipe> {
        review_recipe(target)?.approve(
            ApprovalMode::Apply,
            if trust_recipe { &TRUST_ANY } else { &NO_TRUST },
            ApplyEffect::Setup,
            is_at_a_terminal,
        )
    }

    pub(crate) fn trust_hash(recipe_hash: &str) -> TrustArgs {
        TrustArgs {
            trust_recipe: Some(Some(recipe_hash.to_string())),
            ..NO_TRUST
        }
    }

    /// The hash a refusal printed after its last `--trust-recipe=`.
    pub(crate) fn printed_hash(refusal: &str) -> String {
        let (_, hash) = refusal
            .rsplit_once("--trust-recipe=")
            .unwrap_or_else(|| panic!("no hash in: {refusal}"));
        hash[..64].to_string()
    }

    #[test]
    fn an_interrupted_update_cannot_grant_new_permissions_to_an_old_target() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path();
        let link = project.join("link");
        let old = project.join("old");
        let new = project.join("new");
        for target in [&old, &new] {
            std::fs::create_dir(target).unwrap();
        }
        crate::sys::symlink_dir(&old, &link).unwrap();
        let recipe = "setup: {network: {enabled: false}}
workload: {network: {enabled: false}, mounts: ['./link:/share:ro']}
";
        let bx = crate::cmd::setup::tests::set_up_box(project, recipe);
        crate::sys::remove_directory_symlink(&link).unwrap();
        crate::sys::symlink_dir(&new, &link).unwrap();
        let edited = recipe.replace(":ro", ":rw");
        let target = ResolvedRecipe::from_text(&bx, &edited);
        let approved = review_recipe(target)
            .unwrap()
            .approve(ApprovalMode::Apply, &TRUST_ANY, ApplyEffect::Update, false)
            .unwrap();
        let staged = approved.prepare_update(&[]).unwrap();
        assert_eq!(staged.len(), 2);
        staged.into_iter().next().unwrap().commit().unwrap();
        assert_eq!(
            std::fs::read_to_string(bx.get_dir().join(state::RECIPE_FILE)).unwrap(),
            edited
        );
        crate::sys::remove_directory_symlink(&link).unwrap();
        crate::sys::symlink_dir(&old, &link).unwrap();
        let error = bx.load_applied_recipe().unwrap_err().to_string();
        assert!(error.contains("pinned-paths.yaml is missing"), "{error}");
    }

    #[test]
    fn a_path_warning_names_every_moved_target() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        let pin_paths = |share: &str, env_file: &str| {
            let text =
                format!("env_file: {env_file}\nworkload: {{mounts: ['{share}:/work:rw']}}\n");
            PinnedPaths::new(&yaml_serde::from_str(&text).unwrap())
        };
        let approved = pin_paths("/srv/a", "/srv/env-a");
        assert_eq!(
            describe_path_warnings(&bx, &pin_paths("/srv/b", "/srv/env-b"), Some(&approved)),
            [
                r#"workload.mounts[0] target changed since the last approval: "/srv/a" -> "/srv/b""#,
                r#"env_file target changed since the last approval: "/srv/env-a" -> "/srv/env-b""#,
            ]
        );
    }

    /// Keeping or importing the root runs no setup, so only the workload's
    /// mounts warn and a note under `setup:` says setup does not run; the
    /// setup section is still shown, since a later setup runs it.
    #[test]
    fn keeping_or_importing_the_root_grants_workload_access() {
        let home = crate::sys::TestHome::new();
        let ssh_dir = home.get_path().join(".ssh");
        std::fs::create_dir_all(&ssh_dir).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        let file = resolve::RecipeFile::new(
            dir.path().join("dev.yaml"),
            format!(
                "setup:\n  run: ['echo bake-root']\n  mounts:\n    - {}:/during-setup:rw\n\
                 workload:\n  mounts:\n    - {}:/during-workload:rw\n",
                ssh_dir.display(),
                ssh_dir.display()
            ),
        )
        .unwrap();
        for (effect, source) in [
            (ApplyEffect::Setup, resolve::Source::File(file.clone())),
            (ApplyEffect::Update, resolve::Source::File(file.clone())),
            (ApplyEffect::Import, resolve::Source::Artifact(file.clone())),
        ] {
            let target = ResolvedRecipe {
                bx: bx.clone(),
                source,
                manifest_hash: None,
            };
            let refusal = review_recipe(target)
                .unwrap()
                .approve(ApprovalMode::Apply, &NO_TRUST, effect, false)
                .unwrap_err()
                .to_string();
            let runs_setup = effect == ApplyEffect::Setup;
            assert!(refusal.contains("- \"echo bake-root\""), "{refusal}");
            assert!(refusal.contains(":/during-setup:rw"), "{refusal}");
            assert!(refusal.contains(":/during-workload:rw"), "{refusal}");
            assert!(refusal.contains("WARNING: workload mount"), "{refusal}");
            assert_eq!(
                refusal.contains("WARNING: setup mount"),
                runs_setup,
                "{refusal}"
            );
            assert_eq!(
                refusal.contains("    setup:  # setup does not run: "),
                !runs_setup,
                "{refusal}"
            );
            assert_eq!(
                refusal.contains("WARNING: setup creates a new root filesystem"),
                runs_setup,
                "{refusal}"
            );
            assert_eq!(
                refusal.contains("the artifact's root filesystem"),
                effect == ApplyEffect::Import,
                "{refusal}"
            );
        }
    }

    fn apply_to_box(bx: &BoxRef, recipe: &str) {
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        let paths = PinnedPaths::new(&Recipe::default());
        let staged = bx.stage_applied_recipe(Some(recipe), Some(&paths)).unwrap();
        staged.into_iter().try_for_each(StagedFile::commit).unwrap();
    }

    /// Every review shows the whole recipe, however small the edit. A refusal goes to logs, so it
    /// prints no value of `env`.
    #[test]
    fn a_refusal_shows_the_whole_recipe_without_env_values() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        let saved = "env: {TOKEN: old-secret}\nworkload: {run: serve}\n";
        apply_to_box(&bx, saved);
        let edited = format!("{}hw: {{cpus: 1}}\n", saved.replace("old", "new"));
        for effect in [ApplyEffect::Setup, ApplyEffect::Update] {
            let page = review_recipe(ResolvedRecipe::from_text(&bx, &edited))
                .unwrap()
                .approve(ApprovalMode::Apply, &NO_TRUST, effect, false)
                .unwrap_err()
                .to_string();
            for part in [
                "cpus: 1",
                "run: serve",
                "TOKEN: \"(redacted)\"",
                "--trust-recipe=",
            ] {
                assert!(page.contains(part), "{part}: {page}");
            }
            assert!(!page.contains("-secret"), "{page}");
        }
    }

    #[test]
    fn oversized_boot_plans_are_refused_after_dotenv_merge_before_preparation() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        for dotenv in [false, true] {
            let bx = BoxRef::resolve(dir.path(), if dotenv { "merged" } else { "recipe" }).unwrap();
            let recipe = if dotenv {
                let value = "x".repeat(600 << 10);
                std::fs::write(dir.path().join("large.env"), format!("EXTRA={value}")).unwrap();
                format!("env:\n  RECIPE: {value}\nenv_file: large.env\n")
            } else {
                format!(
                    "env:\n  RECIPE: {}\n",
                    "x".repeat(terra_protocol::MAX_PLAN_BYTES)
                )
            };
            assert!((recipe.len() as u64) < MAX_RECIPE_BYTES);
            let target = ResolvedRecipe::from_text(&bx, &recipe);
            let error = approve_setup(target, true, false).unwrap_err();
            assert!(error.to_string().contains("boot plan"), "{error:#}");
            assert!(!bx.get_dir().exists());
        }
    }

    /// An update and an import run no setup, so a setup plan that outgrew its limit, here through
    /// the `env_file`, must not stop them.
    #[test]
    fn an_oversized_setup_plan_blocks_only_a_setup() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        let half = "x".repeat(600 << 10);
        std::fs::write(dir.path().join("large.env"), format!("EXTRA={half}")).unwrap();
        let approve = |phase: &str, effect| {
            let recipe = format!("env_file: large.env\n{phase}");
            review_recipe(ResolvedRecipe::from_text(&bx, &recipe))?.approve(
                ApprovalMode::Apply,
                &TRUST_ANY,
                effect,
                false,
            )
        };
        let large_setup = format!("setup: {{run: [{half}]}}\n");
        let large_workload = format!("workload: {{run: {half}}}\n");
        approve(&large_setup, ApplyEffect::Setup).unwrap_err();
        for effect in [ApplyEffect::Update, ApplyEffect::Import] {
            approve(&large_setup, effect).unwrap();
            let error = approve(&large_workload, effect).unwrap_err().to_string();
            assert!(error.contains("boot plan"), "{error}");
        }
    }

    /// A file pin transfers across boxes, projects and actions, but even a comment changes it.
    #[test]
    fn every_changed_recipe_is_put_to_the_person() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        for project in [dir.path(), elsewhere.path()] {
            std::fs::create_dir(project.join("data")).unwrap();
        }
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        let sibling = BoxRef::resolve(dir.path(), "other").unwrap();
        let moved = BoxRef::resolve(elsewhere.path(), "dev").unwrap();
        let target = |text: &str| ResolvedRecipe::from_text(&bx, text);
        let reviewed = "env:\n  TOKEN: reviewed\nworkload:\n  mounts: [./data:/work:rw]\n";
        let approve_reviewed = |bx: &BoxRef, text: &str, effect, hash: &str| {
            review_recipe(ResolvedRecipe::from_text(bx, text))?.approve(
                ApprovalMode::Apply,
                &trust_hash(hash),
                effect,
                false,
            )
        };
        let refuse = |bx: &BoxRef, text: &str, hash: &str| {
            let refused = approve_reviewed(bx, text, ApplyEffect::Setup, hash)
                .expect_err("a hash must apply only what it was printed for")
                .to_string();
            assert!(
                refused.contains("--trust-recipe does not match"),
                "{refused}"
            );
        };

        let hash = printed_hash(
            &approve_setup(target(reviewed), false, false)
                .expect_err("a changed recipe must be put to the person")
                .to_string(),
        );
        refuse(&bx, &reviewed.replace("TOKEN", "OTHER"), &hash);
        refuse(&bx, &reviewed.replace(": reviewed", ": unseen"), &hash);
        refuse(&bx, &format!("# comment\n{reviewed}"), &hash);
        refuse(
            &bx,
            &format!("hw: {{cpus: 2}}\nsetup: {{workdir: /}}\n{reviewed}"),
            &hash,
        );
        for (bx, effect) in [
            (&sibling, ApplyEffect::Update),
            (&moved, ApplyEffect::Setup),
        ] {
            approve_reviewed(bx, reviewed, effect, &hash)
                .expect("the same recipe is the same review");
        }
        let approved = approve_reviewed(&bx, reviewed, ApplyEffect::Setup, &hash).unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        approved.apply(&[]).unwrap();
        let approve_applied = |effect| {
            let applied = bx.read_applied_recipe().unwrap();
            let target = target(reviewed);
            let (written, hashes) = target.read_for_review()?;
            RecipeReview::new(target, written, hashes, Some(&applied))?.approve(
                ApprovalMode::Apply,
                &NO_TRUST,
                effect,
                false,
            )
        };
        approve_applied(ApplyEffect::Update)
            .expect("an applied recipe should not be asked about again");
        approve_applied(ApplyEffect::Setup).expect_err("every setup must ask");
        approve_setup(target("env:\n  TOKEN: unreviewed\n"), true, false)
            .expect("bare --trust-recipe applies whatever recipe is there");
    }

    /// An `env_file` a writable mount reaches is refused before anything is
    /// asked, so a dry run and `--trust-recipe` refuse it too.
    #[test]
    fn a_dry_run_refuses_a_writable_env_file() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), "A=1\n").unwrap();
        let target = ResolvedRecipe::from_text(
            &BoxRef::resolve(dir.path(), "dev").unwrap(),
            "env_file: .env\nworkload: {mounts: ['.:/work:rw']}\n",
        );
        let error = review_recipe(target)
            .unwrap()
            .approve(ApprovalMode::DryRun, &TRUST_ANY, ApplyEffect::Setup, false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("writable mount"), "{error}");
    }

    /// A stale pin is refused even when the box already uses the recipe and nothing needs approval.
    #[test]
    fn a_reviewed_hash_must_match_an_applied_recipe() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        let text = "hw: {cpus: 3}\n";
        apply_to_box(&bx, text);
        let approve = |hash: &str| {
            review_recipe(ResolvedRecipe::from_applied(&bx))?.approve(
                ApprovalMode::Apply,
                &trust_hash(hash),
                ApplyEffect::Update,
                false,
            )
        };
        let refused = approve(&"0".repeat(64)).unwrap_err().to_string();
        assert!(
            refused.contains("--trust-recipe does not match"),
            "{refused}"
        );
        let applied = crate::recipe::hash_file(text);
        assert_eq!(approve(&applied).unwrap().hashes.recipe_hash, applied);
    }

    #[test]
    fn readwrite_sensitive_mounts_warn_on_applying() {
        let home = crate::sys::TestHome::new();
        let ssh_dir = home.get_path().join(".ssh");
        std::fs::create_dir_all(&ssh_dir).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();

        let bx = BoxRef::resolve(&project, "dev").unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();

        for phase in ["setup", "workload"] {
            let recipe = format!("{phase}:\n  mounts:\n    - {}:/ssh:rw\n", ssh_dir.display());
            let target = || ResolvedRecipe::from_text(&bx, &recipe);

            let err = approve_setup(target(), false, false)
                .expect_err("a changed recipe must be put to the person")
                .to_string();

            assert!(err.contains("shares sensitive host SSH keys"), "{err}");
            assert!(err.contains(&format!("WARNING: {phase} mount '")), "{err}");
            assert!(err.contains("(read-write)"), "{err}");
            assert!(err.contains("--trust-recipe"), "{err}");

            let approved = approve_setup(target(), true, false)
                .expect("--trust-recipe should apply with sensitive mount");
            assert!(approved.changed_recipe.is_some());
        }
    }

    /// What a typed answer means, on the one question that decides whether
    /// bytes a sandbox may have written become the box's applied recipe.
    ///
    /// Anything that is not a yes is a no - an answer this cannot read must
    /// never be the one that applies.
    #[test]
    fn only_a_yes_applies_and_a_bare_enter_refuses() {
        for yes in ["y", "Y", "yes", "Yes", "YES", " y \n", "yes\r\n"] {
            assert!(answer_is_yes(yes), "{yes:?} is a yes");
        }
        // `yep` and `ok` included, because a recipe is applied on a yes, not on
        // a not-quite-no.
        for no in [
            "", "\n", "  \n", "\r\n", "n", "N", "no", "No", "yep", "ok", "sure", "y es", "1",
        ] {
            assert!(!answer_is_yes(no), "{no:?} is not a yes");
        }
    }
}
