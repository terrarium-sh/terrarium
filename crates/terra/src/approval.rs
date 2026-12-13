//! Review and approve a recipe and its host paths before setup or import.

use crate::policy::mount;
use crate::recipe::resolve::{self, ResolvedRecipe};
use crate::recipe::{Recipe, build_review_value, merge_env_file};
use crate::render::{Note, build_review_notes, escape_printable_path, render_review_yaml};
use crate::state::{self, BoxRef};
use crate::vm::boot;
use anyhow::{Context, Result};
use sha2::{Digest as _, Sha256};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

const REVIEW_HASH_HEX_LEN: usize = 64;

pub(crate) enum Approval {
    Apply { trust: RecipeTrust },
    DryRun { trust: RecipeTrust },
}

pub(crate) fn parse_review_hash(written: &str) -> Result<String, String> {
    if written.len() == REVIEW_HASH_HEX_LEN && written.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        Ok(written.to_ascii_lowercase())
    } else {
        Err(format!(
            "expected the {REVIEW_HASH_HEX_LEN} hex digits printed by a refusal or `terra <box> show`"
        ))
    }
}

#[derive(Clone)]
pub(crate) enum RecipeTrust {
    Absent,
    AnyRecipe,
    Reviewed(String),
}

impl From<Option<Option<String>>> for RecipeTrust {
    fn from(flag: Option<Option<String>>) -> Self {
        match flag {
            None => Self::Absent,
            Some(None) => Self::AnyRecipe,
            Some(Some(hash)) => Self::Reviewed(hash),
        }
    }
}

#[derive(Debug)]
pub(crate) struct ApprovedRecipe {
    pub(crate) bx: BoxRef,
    pub(crate) recipe: Recipe,
    pub(crate) changed_recipe: Option<resolve::RecipeFile>,
    pub(crate) pinned_paths: Option<state::PinnedPaths>,
    pub(crate) review_hash: String,
}

impl ApprovedRecipe {
    /// Write the applied recipe files this approval changes into `dir`, and name them.
    pub(crate) fn write_applied_recipe(&self, dir: &Path) -> Result<Vec<&'static str>> {
        state::write_applied_recipe(
            dir,
            self.changed_recipe.as_ref().map(|file| file.text.as_str()),
            self.pinned_paths.as_ref(),
        )
    }
}

/// A loaded recipe and how it differs from what the box has applied, before
/// anyone is asked about it.
pub(crate) struct RecipeReview {
    bx: BoxRef,
    written: Recipe,
    recipe: Recipe,
    previous_paths: Option<state::PinnedPaths>,
    changed_recipe: Option<ChangedRecipe>,
}

pub(crate) fn review_recipe(target: ResolvedRecipe) -> Result<RecipeReview> {
    let written = target.read_written_recipe()?;
    let recipe = target.resolve_workload_paths(written.clone())?;
    let ResolvedRecipe { bx, source, .. } = target;
    let previous_paths = bx.load_pinned_paths()?;
    let changed_recipe = find_changed_recipe(&bx, source);
    Ok(RecipeReview {
        bx,
        written,
        recipe,
        previous_paths,
        changed_recipe,
    })
}

impl RecipeReview {
    pub(crate) fn get_box(&self) -> &BoxRef {
        &self.bx
    }

    pub(crate) fn get_changed_text(&self) -> Option<&str> {
        self.changed_recipe
            .as_ref()
            .map(|changed| changed.file.text.as_str())
    }

    pub(crate) fn approve(
        self,
        approval: &Approval,
        effect: ApplyEffect,
        is_at_a_terminal: bool,
    ) -> Result<ApprovedRecipe> {
        let RecipeReview {
            bx,
            written,
            mut recipe,
            previous_paths,
            changed_recipe,
        } = self;
        match effect.grant_phases() {
            mount::GrantPhases::SetupAndWorkload => mount::resolve_setup_mounts(&mut recipe, &bx)?,
            mount::GrantPhases::Workload => {
                mount::resolve_mount_prefixes(&mut recipe.setup.mounts);
            }
        }
        let paths = match effect {
            ApplyEffect::Create | ApplyEffect::Rebuild => state::PinnedPaths::for_setup(&recipe),
            ApplyEffect::Update | ApplyEffect::PinPaths => {
                state::PinnedPaths::for_kept_root(&recipe, previous_paths.as_ref())
            }
            ApplyEffect::Import => state::PinnedPaths::new(&recipe, None),
        };
        mount::refuse_writable_env_file(&written, &recipe, bx.get_project_dir())?;
        let mut warnings = describe_path_warnings(&bx, &paths, previous_paths.as_ref());
        let mut shown = ShownRecipe::new(&written, &recipe, bx.get_project_dir())?;
        let action = decide_review_action(approval, &shown.review_hash, is_at_a_terminal);
        if changed_recipe.is_some() || !warnings.is_empty() {
            if !is_at_a_terminal
                && matches!(
                    action,
                    ApplyAction::RefuseUnasked | ApplyAction::RefuseAnotherReview
                )
            {
                shown.hide_inline_env();
            }
            shown.notes.extend(describe_skipped_setup(&bx, effect));
            append_apply_warnings(&mut warnings, changed_recipe.as_ref(), &recipe, effect);
            let page = ApprovalPage {
                bx: &bx,
                effect,
                changed_recipe: changed_recipe.as_ref(),
                review: &shown,
                warnings,
            };
            handle_review(action, &page)?;
        } else if action == ApplyAction::RefuseAnotherReview {
            let review_hash = &shown.review_hash;
            let project = crate::render::quote_shell_word(bx.get_project_dir());
            anyhow::bail!(
                "--trust-recipe names another review: {bx}'s recipe is unchanged. \
                 Check the hash and any symlink redirects, including those in setup mounts. \
                 Review it with `terra --project {project} {} show`. \
                 --trust-recipe={review_hash} matches it.",
                bx.get_name()
            );
        }
        let pinned_paths = (previous_paths.as_ref() != Some(&paths)).then_some(paths);
        merge_env_file(&mut recipe)?;
        ensure_boot_plan_fits(&bx, &recipe)?;
        Ok(ApprovedRecipe {
            bx,
            recipe,
            changed_recipe: changed_recipe.map(|changed| changed.file),
            pinned_paths,
            review_hash: shown.review_hash,
        })
    }
}

fn describe_skipped_setup(bx: &BoxRef, effect: ApplyEffect) -> Option<Note> {
    let text = match effect {
        ApplyEffect::Create | ApplyEffect::Rebuild => return None,
        ApplyEffect::Update | ApplyEffect::PinPaths => {
            format!("setup does not run: {bx} keeps its root filesystem")
        }
        ApplyEffect::Import => {
            format!("setup does not run: {bx} boots the imported root filesystem")
        }
    };
    Some(Note::new("setup", text))
}

fn describe_path_warnings(
    bx: &BoxRef,
    paths: &state::PinnedPaths,
    previous_paths: Option<&state::PinnedPaths>,
) -> Vec<String> {
    let mut warnings = Vec::new();
    let Some(applied) = previous_paths else {
        if bx.has_applied_recipe() {
            warnings.push(format!(
                "WARNING: {} is missing. Review the host paths before approving.",
                state::PINNED_PATHS_FILE
            ));
        }
        return warnings;
    };
    if let Some(setup) = &paths.setup_mounts {
        match &applied.setup_mounts {
            None => warnings.push(
                "WARNING: no setup approval is recorded for it on this host. Review its setup before approving."
                    .to_string(),
            ),
            Some(previous) if !setup.is_empty() => {
                warn_mount_changes(&mut warnings, "setup", previous, setup);
            }
            Some(_) => {}
        }
    }
    warn_mount_changes(&mut warnings, "workload", &applied.mounts, &paths.mounts);
    if applied.env_file != paths.env_file {
        warnings.push(describe_path_change(
            "env_file",
            applied.env_file.as_ref(),
            paths.env_file.as_ref(),
        ));
    }
    warnings
}

fn warn_mount_changes(warnings: &mut Vec<String>, phase: &str, old: &[PathBuf], new: &[PathBuf]) {
    for index in 0..old.len().max(new.len()) {
        let previous = old.get(index);
        let current = new.get(index);
        if previous != current {
            warnings.push(describe_path_change(
                &format!("{phase}.mounts[{index}]"),
                previous,
                current,
            ));
        }
    }
}

#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "quote paths and escape terminal controls and non-UTF-8 bytes"
)]
fn describe_path_change(at: &str, old: Option<&PathBuf>, new: Option<&PathBuf>) -> String {
    let display =
        |path: Option<&PathBuf>| path.map_or_else(|| "(none)".to_string(), |p| format!("{p:?}"));
    format!(
        "WARNING: {at} target changed since the last setup: {} -> {}",
        display(old),
        display(new)
    )
}

/// A recipe that differs from the applied recipe, and what brought it to setup.
struct ChangedRecipe {
    file: resolve::RecipeFile,
    carrier: RecipeCarrier,
}

/// What brought a recipe to setup, which the page names.
#[derive(Clone, Copy)]
enum RecipeCarrier {
    File,
    Manifest,
    StorageArtifact,
}

fn find_changed_recipe(bx: &BoxRef, source: resolve::Source) -> Option<ChangedRecipe> {
    let (file, carrier) = match source {
        resolve::Source::Applied => return None,
        resolve::Source::File(file) => (file, RecipeCarrier::File),
        resolve::Source::Manifest(file) => (file, RecipeCarrier::Manifest),
        resolve::Source::Artifact(file) => (file, RecipeCarrier::StorageArtifact),
    };
    // An import always asks, so running it without --trust-recipe always shows the recipe.
    let is_changed =
        matches!(carrier, RecipeCarrier::StorageArtifact) || !bx.is_recipe_applied(&file.text);
    is_changed.then_some(ChangedRecipe { file, carrier })
}

#[derive(serde::Serialize)]
pub(crate) struct ShownRecipe {
    recipe: yaml_serde::Value,
    notes: Vec<Note>,
    pub(crate) review_hash: String,
}

impl ShownRecipe {
    /// `written` as a review shows it; detours are judged by `granted`, the paths setup grants.
    pub(crate) fn new(written: &Recipe, granted: &Recipe, project_dir: &Path) -> Result<Self> {
        let detours = mount::find_detours(written, granted, project_dir)?;
        let recipe = build_review_value(written).context("building the recipe for review")?;
        Ok(Self {
            review_hash: hash_review(&recipe, &detours)?,
            notes: build_review_notes(written, &detours),
            recipe,
        })
    }

    pub(crate) fn note_inline_env(&mut self, text: &str) {
        self.notes.push(Note::new("env", text));
    }

    fn hide_inline_env(&mut self) {
        if let Some(yaml_serde::Value::Mapping(env)) = self.recipe.get_mut("env") {
            for value in env.values_mut() {
                *value = yaml_serde::Value::String("(redacted)".to_string());
            }
            self.note_inline_env(
                "Values hidden here count toward the hash. Review them before approving.",
            );
        }
    }

    pub(crate) fn render_yaml(&self) -> String {
        render_review_yaml(&self.recipe, &self.notes)
    }
}

fn hash_review(review: &yaml_serde::Value, detours: &[mount::Detour]) -> Result<String> {
    // Hashed as JSON for its sorted keys: a pinned hash should not depend on the
    // order of the recipe's fields.
    let review = serde_json::to_value(review).context("hashing the recipe for review")?;
    let detours: Vec<(&str, &[u8])> = detours
        .iter()
        .map(|detour| {
            (
                detour.at.as_str(),
                detour.resolved.as_os_str().as_encoded_bytes(),
            )
        })
        .collect();
    let reviewed =
        serde_json::to_vec(&(review, detours)).context("hashing the recipe for review")?;
    let mut hex = String::with_capacity(REVIEW_HASH_HEX_LEN);
    for byte in Sha256::digest(reviewed) {
        write!(hex, "{byte:02x}")?;
    }
    Ok(hex)
}

fn build_apply_lead(
    bx: &BoxRef,
    changed_recipe: Option<&ChangedRecipe>,
    effect: ApplyEffect,
) -> String {
    if let Some(changed) = changed_recipe {
        let from = &changed.file.from;
        let source = match changed.carrier {
            RecipeCarrier::Manifest => resolve::describe_manifest_entry(bx.get_name(), from),
            RecipeCarrier::File | RecipeCarrier::StorageArtifact => escape_printable_path(from),
        };
        return format!("applying {source} to {bx}");
    }
    match effect {
        ApplyEffect::PinPaths => format!("updating {bx}'s share and env_file paths"),
        ApplyEffect::Create | ApplyEffect::Rebuild | ApplyEffect::Update | ApplyEffect::Import => {
            format!("applying {bx}'s recipe again")
        }
    }
}

fn append_apply_warnings(
    warnings: &mut Vec<String>,
    changed_recipe: Option<&ChangedRecipe>,
    recipe: &Recipe,
    effect: ApplyEffect,
) {
    for sensitive in mount::find_sensitive_mounts(recipe, effect.grant_phases()) {
        warnings.push(format!("WARNING: {}.", sensitive.warning()));
    }
    if let Some(ChangedRecipe {
        file,
        carrier: RecipeCarrier::StorageArtifact,
    }) = changed_recipe
    {
        warnings.push(format!(
            "WARNING: {} was written by whoever exported it; its root filesystem and \
             volume images boot as they are and are not part of this review.",
            escape_printable_path(&file.from)
        ));
    }
}

/// What a yes does to the box, which the question names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApplyEffect {
    Create,
    Rebuild,
    Update,
    PinPaths,
    Import,
}

impl ApplyEffect {
    fn grant_phases(self) -> mount::GrantPhases {
        match self {
            Self::Create | Self::Rebuild => mount::GrantPhases::SetupAndWorkload,
            Self::Update | Self::PinPaths | Self::Import => mount::GrantPhases::Workload,
        }
    }
}

struct ApprovalPage<'a> {
    bx: &'a BoxRef,
    effect: ApplyEffect,
    changed_recipe: Option<&'a ChangedRecipe>,
    review: &'a ShownRecipe,
    warnings: Vec<String>,
}

impl ApprovalPage<'_> {
    fn render(&self) -> String {
        let lead = build_apply_lead(self.bx, self.changed_recipe, self.effect);
        let mut page = format!("{lead}:\n");
        for line in self.review.render_yaml().lines() {
            let _ = writeln!(page, "    {line}");
        }
        for warning in &self.warnings {
            let _ = writeln!(page, "{warning}");
        }
        if self.effect == ApplyEffect::Rebuild {
            let _ = writeln!(
                page,
                "Rebuilding replaces {}'s root filesystem and runs setup commands again; \
                 box volumes are kept.",
                self.bx
            );
        }
        page
    }

    /// What a refusal prints where nobody can be asked: the page, with the
    /// action the question would name spelled out.
    fn render_unasked(&self) -> String {
        format!(
            "{}Terra needs approval to {}.\n",
            self.render(),
            self.describe_action()
        )
    }

    fn describe_action(&self) -> String {
        let bx = self.bx;
        match self.effect {
            ApplyEffect::Create => format!("create {bx} with this recipe"),
            ApplyEffect::Rebuild => format!("rebuild {bx} with this recipe"),
            ApplyEffect::Update => format!("apply this recipe to {bx}"),
            ApplyEffect::PinPaths => format!("use the new paths for {bx}"),
            ApplyEffect::Import => format!("import this recipe into {bx}"),
        }
    }

    fn question(&self) -> String {
        format!("terra: {}? [y/N] ", self.describe_action())
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum ApplyAction {
    WarnAndApply,
    Ask,
    ReportOnly,
    ReportQuestion,
    RefuseUnasked,
    RefuseAnotherReview,
}

fn decide_review_action(
    approval: &Approval,
    review_hash: &str,
    is_at_a_terminal: bool,
) -> ApplyAction {
    let (Approval::Apply { trust } | Approval::DryRun { trust }) = approval;
    match trust {
        RecipeTrust::Reviewed(hash) if hash != review_hash => ApplyAction::RefuseAnotherReview,
        RecipeTrust::AnyRecipe | RecipeTrust::Reviewed(_) => match approval {
            Approval::Apply { .. } => ApplyAction::WarnAndApply,
            Approval::DryRun { .. } => ApplyAction::ReportOnly,
        },
        RecipeTrust::Absent if !is_at_a_terminal => ApplyAction::RefuseUnasked,
        RecipeTrust::Absent => match approval {
            Approval::Apply { .. } => ApplyAction::Ask,
            Approval::DryRun { .. } => ApplyAction::ReportQuestion,
        },
    }
}

fn handle_review(action: ApplyAction, page: &ApprovalPage<'_>) -> Result<()> {
    let review_hash = &page.review.review_hash;
    match action {
        ApplyAction::WarnAndApply | ApplyAction::ReportOnly => {
            if !page.warnings.is_empty() {
                eprintln!("terra: {}", page.warnings.join("\n"));
            }
            if action == ApplyAction::WarnAndApply {
                eprintln!(
                    "terra: --trust-recipe approves this run without asking: it will {}.",
                    page.describe_action()
                );
            }
            Ok(())
        }
        ApplyAction::ReportQuestion => {
            eprint!("terra: {}", page.render());
            eprintln!(
                "terra: --dry-run: setup asks before applying this; \
                 --trust-recipe={review_hash} approves it without asking."
            );
            Ok(())
        }
        ApplyAction::RefuseUnasked => anyhow::bail!(
            "{}\
             There is no terminal to ask on. Review the recipe, then pass \
             --trust-recipe={review_hash} to approve it.",
            page.render_unasked()
        ),
        ApplyAction::RefuseAnotherReview => anyhow::bail!(
            "{}\
             --trust-recipe names another review: the recipe or a path a symlink \
             redirects differs from that one, or the hash was mistyped. Review \
             this one, then pass --trust-recipe={review_hash} to approve it.",
            page.render_unasked()
        ),
        ApplyAction::Ask => {
            // stderr: a question on stdout would vanish into `terra setup >
            // log` and read as a hang.
            eprintln!("terra: {}Review hash: {review_hash}", page.render());
            anyhow::ensure!(
                confirm(&page.question())?,
                "not applied - the box is unchanged"
            );
            Ok(())
        }
    }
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

fn ensure_boot_plan_fits(bx: &BoxRef, recipe: &Recipe) -> Result<()> {
    for mode in [
        terra_protocol::PlanMode::Setup,
        terra_protocol::PlanMode::Run,
    ] {
        crate::vm::encode_boot_plan(
            &boot::BootSpec {
                recipe: recipe.clone(),
                project_dir: bx.get_project_dir().to_path_buf(),
                root: false,
                mode,
                foreground: false,
                host_publishes_pid: false,
                network_broker: None,
            },
            bx.get_name(),
        )?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::recipe::{MANIFEST_FILE, MAX_RECIPE_BYTES};

    /// Review and approve a recipe as `terra setup --rebuild` does, as tests drive it.
    pub(crate) fn approve_as_rebuild(
        target: ResolvedRecipe,
        trust_recipe: bool,
        is_at_a_terminal: bool,
    ) -> Result<ApprovedRecipe> {
        review_recipe(target)?.approve(
            &Approval::Apply {
                trust: trust_recipe.then_some(None).into(),
            },
            ApplyEffect::Rebuild,
            is_at_a_terminal,
        )
    }

    /// The hash a refusal printed after its last `--trust-recipe=`.
    pub(crate) fn printed_hash(refusal: &str) -> String {
        let (_, hash) = refusal
            .rsplit_once("--trust-recipe=")
            .unwrap_or_else(|| panic!("no hash in: {refusal}"));
        hash[..64].to_string()
    }

    /// An unrecorded setup approval must not hide a retargeted workload
    /// share: the page names both reasons to review.
    #[test]
    fn a_path_warning_names_every_reason_to_review() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        let recipe = |share: &str| -> Recipe {
            yaml_serde::from_str(&format!("workload: {{mounts: ['{share}:/work:rw']}}")).unwrap()
        };
        let imported = state::PinnedPaths::new(&recipe("/srv/a"), None);
        let retargeted = recipe("/srv/b");
        let rebuild = state::PinnedPaths::for_setup(&retargeted);
        let warning = describe_path_warnings(&bx, &rebuild, Some(&imported)).join("\n");
        assert!(
            warning.contains("no setup approval is recorded"),
            "{warning}"
        );
        assert!(
            warning.contains(
                r#"workload.mounts[0] target changed since the last setup: "/srv/a" -> "/srv/b""#
            ),
            "{warning}"
        );
    }

    /// Only a rebuild warns that the root filesystem goes, and the question
    /// names what a yes does.
    #[test]
    fn only_a_rebuild_page_says_the_root_is_replaced() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        let review = ShownRecipe {
            recipe: yaml_serde::from_str("hw: {}").unwrap(),
            notes: Vec::new(),
            review_hash: String::new(),
        };
        let page = |effect| ApprovalPage {
            bx: &bx,
            effect,
            changed_recipe: None,
            review: &review,
            warnings: Vec::new(),
        };
        let rebuild = page(ApplyEffect::Rebuild);
        assert!(
            rebuild.render().contains("    hw: {}\nRebuilding replaces"),
            "{}",
            rebuild.render()
        );
        assert!(rebuild.question().contains("rebuild"));
        for effect in [
            ApplyEffect::Create,
            ApplyEffect::Update,
            ApplyEffect::PinPaths,
            ApplyEffect::Import,
        ] {
            let page = page(effect);
            assert!(!page.render().contains("Rebuilding"), "{effect:?}");
            assert!(!page.question().contains("rebuild"), "{effect:?}");
        }
    }

    /// Keeping or importing the root runs no setup, so only the workload's
    /// mounts warn and a note under `setup:` says setup does not run; the
    /// setup section is still shown, since a later rebuild runs it.
    #[test]
    fn keeping_or_importing_the_root_grants_workload_access() {
        let home = crate::sys::TestHome::new();
        let ssh_dir = home.get_path().join(".ssh");
        std::fs::create_dir_all(&ssh_dir).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        let file = resolve::RecipeFile {
            from: dir.path().join("dev.yaml"),
            text: format!(
                "setup:\n  run: ['echo bake-root']\n  mounts:\n    - {}:/during-setup:rw\n\
                 workload:\n  mounts:\n    - {}:/during-workload:rw\n",
                ssh_dir.display(),
                ssh_dir.display()
            ),
        };
        for (effect, source) in [
            (ApplyEffect::Rebuild, resolve::Source::File(file.clone())),
            (ApplyEffect::Update, resolve::Source::File(file.clone())),
            (ApplyEffect::PinPaths, resolve::Source::File(file.clone())),
            (ApplyEffect::Import, resolve::Source::Artifact(file.clone())),
        ] {
            let target = ResolvedRecipe {
                bx: bx.clone(),
                source,
                manifest: None,
            };
            let refusal = review_recipe(target)
                .unwrap()
                .approve(
                    &Approval::Apply {
                        trust: RecipeTrust::Absent,
                    },
                    effect,
                    false,
                )
                .unwrap_err()
                .to_string();
            let runs_setup = effect == ApplyEffect::Rebuild;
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
                refusal.contains("whoever exported it"),
                effect == ApplyEffect::Import,
                "{refusal}"
            );
        }
    }

    /// A manifest entry selects the recipe it gives, so the page names terra.yaml.
    #[test]
    fn applying_a_manifest_entry_names_terra_yaml() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        let changed = |carrier| ChangedRecipe {
            file: resolve::RecipeFile {
                from: dir.path().join("dev.yaml"),
                text: String::new(),
            },
            carrier,
        };
        let lead = |carrier| build_apply_lead(&bx, Some(&changed(carrier)), ApplyEffect::Update);
        assert!(
            lead(RecipeCarrier::Manifest).starts_with("applying terra.yaml's dev entry ("),
            "{}",
            lead(RecipeCarrier::Manifest)
        );
        assert!(!lead(RecipeCarrier::File).contains(MANIFEST_FILE));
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
            let target = ResolvedRecipe {
                bx: bx.clone(),
                source: resolve::Source::File(resolve::RecipeFile {
                    from: dir.path().join("large.yaml"),
                    text: recipe,
                }),
                manifest: None,
            };
            let error = approve_as_rebuild(target, true, false).unwrap_err();
            assert!(error.to_string().contains("boot plan"), "{error:#}");
            assert!(!bx.get_dir().exists());
        }
    }

    /// A pin transfers across boxes, projects and actions when the recipe
    /// and its reviewed symlink targets stay the same.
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
        let target_in = |bx: &BoxRef, text: &str| ResolvedRecipe {
            bx: bx.clone(),
            source: resolve::Source::File(resolve::RecipeFile {
                from: bx.get_project_dir().join("dev.yaml"),
                text: text.to_string(),
            }),
            manifest: None,
        };
        let target = |text: &str| target_in(&bx, text);
        let reviewed = "env:\n  TOKEN: reviewed\nworkload:\n  mounts: [./data:/work:rw]\n";
        let approve_reviewed = |bx: &BoxRef, text: &str, effect, hash: &str| {
            review_recipe(target_in(bx, text))?.approve(
                &Approval::Apply {
                    trust: RecipeTrust::Reviewed(hash.to_string()),
                },
                effect,
                false,
            )
        };
        let refuse = |bx: &BoxRef, text: &str, hash: &str| {
            let refused = approve_reviewed(bx, text, ApplyEffect::Rebuild, hash)
                .expect_err("a hash must apply only what it was printed for")
                .to_string();
            assert!(refused.contains("another review"), "{refused}");
            assert_ne!(printed_hash(&refused), hash);
        };

        let hash = printed_hash(
            &approve_as_rebuild(target(reviewed), false, false)
                .expect_err("a changed recipe must be put to the person")
                .to_string(),
        );
        // Another `env:` name or value is another review...
        refuse(&bx, &reviewed.replace("TOKEN", "OTHER"), &hash);
        refuse(&bx, &reviewed.replace(": reviewed", ": unseen"), &hash);
        // ...but another box, project or action is not, and nor is a default
        // written out.
        for (bx, effect) in [
            (&sibling, ApplyEffect::Update),
            (&moved, ApplyEffect::Rebuild),
        ] {
            approve_reviewed(bx, reviewed, effect, &hash)
                .expect("the same recipe is the same review");
        }
        approve_reviewed(
            &bx,
            &format!("hw: {{cpus: 2}}\nsetup: {{workdir: /}}\n{reviewed}"),
            ApplyEffect::Rebuild,
            &hash,
        )
        .expect("a default written out is the same review");

        let approved = approve_reviewed(&bx, reviewed, ApplyEffect::Rebuild, &hash).unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        approved.write_applied_recipe(bx.get_dir()).unwrap();
        approve_as_rebuild(target(reviewed), false, false)
            .expect("an applied recipe should not be asked about again");
        approve_as_rebuild(target("env:\n  TOKEN: unreviewed\n"), true, false)
            .expect("bare --trust-recipe applies whatever recipe is there");
    }

    /// An `env_file` a writable mount reaches is refused before anything is
    /// asked, so a dry run and `--trust-recipe` refuse it too.
    #[test]
    fn a_dry_run_refuses_a_writable_env_file() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), "A=1\n").unwrap();
        let target = ResolvedRecipe {
            bx: BoxRef::resolve(dir.path(), "dev").unwrap(),
            source: resolve::Source::File(resolve::RecipeFile {
                from: dir.path().join("dev.yaml"),
                text: "env_file: .env\nworkload: {mounts: ['.:/work:rw']}\n".to_string(),
            }),
            manifest: None,
        };
        let error = review_recipe(target)
            .unwrap()
            .approve(
                &Approval::DryRun {
                    trust: RecipeTrust::AnyRecipe,
                },
                ApplyEffect::Create,
                false,
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("writable mount"), "{error}");
    }

    /// A pinned `--trust-recipe=HASH` keeps matching across terra versions
    /// unless a filled-in default changes: a serialization change that would
    /// move every pinned hash fails here instead. A detour through a path that
    /// is not UTF-8 hashes too, or such a project could not be set up.
    #[test]
    fn the_review_hash_stays_what_was_pinned() {
        let recipe: Recipe = yaml_serde::from_str(
            "env: {A: b}\nworkload: {run: serve, mounts: [./data:/work:rw]}\n",
        )
        .unwrap();
        let review = build_review_value(&recipe).unwrap();
        let detour = |resolved: PathBuf| mount::Detour {
            at: "workload.mounts.0".to_string(),
            resolved,
        };
        assert_eq!(
            hash_review(&review, &[detour("/mnt/data".into())]).unwrap(),
            "1ab3b0470174be89cc25654bf3f7e5bc4557fc30768b1f90b473fe7325942d7a"
        );
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let not_utf8 = std::ffi::OsStr::from_bytes(b"/mnt/\xff");
            hash_review(&review, &[detour(not_utf8.into())]).unwrap();
        }
    }

    /// `--trust-recipe=HASH` asserts what the box ends up with, so it refuses
    /// a hash of another recipe even where the applied one is unchanged and
    /// nothing would be asked, in one line rather than the whole page.
    #[test]
    fn a_reviewed_hash_must_match_an_applied_recipe() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        let pins = state::PinnedPaths::new(&Recipe::default(), Some(Vec::new()));
        state::write_applied_recipe(bx.get_dir(), Some("hw: {cpus: 3}\n"), Some(&pins)).unwrap();
        let approve = |hash: &str| {
            let target = ResolvedRecipe {
                bx: bx.clone(),
                source: resolve::Source::Applied,
                manifest: None,
            };
            review_recipe(target)?.approve(
                &Approval::DryRun {
                    trust: RecipeTrust::Reviewed(hash.to_string()),
                },
                ApplyEffect::PinPaths,
                false,
            )
        };
        let refused = approve(&"0".repeat(64)).unwrap_err().to_string();
        assert!(refused.contains("is unchanged"), "{refused}");
        let project = crate::render::quote_shell_word(dir.path());
        assert!(
            refused.contains(&format!("terra --project {project} dev show")),
            "{refused}"
        );
        assert!(!refused.contains("hw:"), "{refused}");
        let applied = printed_hash(&refused);
        assert_eq!(approve(&applied).unwrap().review_hash, applied);
    }

    /// A share symlink retargeted after review is another review though the
    /// text is the same: its detour is part of the hash, or a hash would
    /// approve a host directory nobody saw.
    #[test]
    fn a_retargeted_share_is_another_review() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        for path in [&project, &dir.path().join("a"), &dir.path().join("b")] {
            std::fs::create_dir_all(path).unwrap();
        }
        let share = project.join("share");
        crate::sys::symlink_dir(dir.path().join("a"), &share).unwrap();
        let bx = BoxRef::resolve(&project, "dev").unwrap();
        let approve = |trust| {
            review_recipe(ResolvedRecipe {
                bx: bx.clone(),
                source: resolve::Source::File(resolve::RecipeFile {
                    from: project.join("dev.yaml"),
                    text: "workload:\n  mounts:\n    - ./share:/work:rw\n".to_string(),
                }),
                manifest: None,
            })?
            .approve(&Approval::Apply { trust }, ApplyEffect::Rebuild, false)
        };

        let refusal = approve(RecipeTrust::Absent).unwrap_err().to_string();
        let hash = printed_hash(&refusal);
        crate::sys::remove_directory_symlink(&share).unwrap();
        crate::sys::symlink_dir(dir.path().join("b"), &share).unwrap();
        let refused = approve(RecipeTrust::Reviewed(hash))
            .expect_err("a hash must not follow a retargeted share")
            .to_string();
        assert!(refused.contains("another review"), "{refused}");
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
            let recipe_path = project.join("recipe.yaml");
            let recipe_text = format!("{phase}:\n  mounts:\n    - {}:/ssh:rw\n", ssh_dir.display());
            std::fs::write(&recipe_path, &recipe_text).unwrap();

            let target = || ResolvedRecipe {
                bx: bx.clone(),
                source: resolve::Source::File(resolve::RecipeFile {
                    from: recipe_path.clone(),
                    text: recipe_text.clone(),
                }),
                manifest: None,
            };

            let err = approve_as_rebuild(target(), false, false)
                .expect_err("a changed recipe must be put to the person")
                .to_string();

            assert!(err.contains("shares sensitive host SSH keys"), "{err}");
            assert!(err.contains(&format!("WARNING: {phase} mount '")), "{err}");
            assert!(err.contains("(read-write)"), "{err}");
            assert!(err.contains("--trust-recipe"), "{err}");

            let approved = approve_as_rebuild(target(), true, false)
                .expect("--trust-recipe should apply with sensitive mount");
            assert!(approved.changed_recipe.is_some());
        }
    }

    /// A dry run must refuse the same unapproved changes as setup.
    #[test]
    fn review_actions_follow_trust_and_terminal_availability() {
        let shown = "1".repeat(64);
        let other = || RecipeTrust::Reviewed("2".repeat(64));
        let apply = |trust| Approval::Apply { trust };
        let dry_run = |trust| Approval::DryRun { trust };
        for is_at_a_terminal in [false, true] {
            for trust in [RecipeTrust::AnyRecipe, RecipeTrust::Reviewed(shown.clone())] {
                assert_eq!(
                    decide_review_action(&apply(trust.clone()), &shown, is_at_a_terminal),
                    ApplyAction::WarnAndApply
                );
                assert_eq!(
                    decide_review_action(&dry_run(trust), &shown, is_at_a_terminal),
                    ApplyAction::ReportOnly
                );
            }
            // A hash of another page is refused even where a person could be asked:
            // what it vouches for is not what would be applied.
            for approval in [apply(other()), dry_run(other())] {
                assert_eq!(
                    decide_review_action(&approval, &shown, is_at_a_terminal),
                    ApplyAction::RefuseAnotherReview
                );
            }
        }
        assert_eq!(
            decide_review_action(&apply(RecipeTrust::Absent), &shown, true),
            ApplyAction::Ask
        );
        assert_eq!(
            decide_review_action(&apply(RecipeTrust::Absent), &shown, false),
            ApplyAction::RefuseUnasked
        );
        assert_eq!(
            decide_review_action(&dry_run(RecipeTrust::Absent), &shown, true),
            ApplyAction::ReportQuestion
        );
        assert_eq!(
            decide_review_action(&dry_run(RecipeTrust::Absent), &shown, false),
            ApplyAction::RefuseUnasked
        );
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
