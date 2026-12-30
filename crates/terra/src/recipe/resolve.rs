//! Which box a BOX argument means, and which recipe file it points at. The one
//! place `terra.yaml` is read per resolution - it commonly sits in a share a
//! guest can write, so a second read could see a different manifest.

use super::vars::{Vars, render_vars};
use super::{
    MANIFEST_FILE, Manifest, load_manifest_or_warn, read_recipe_text, resolve_recipe_path,
};
use crate::state::{self, BoxRef};
use anyhow::{Context as _, Result, anyhow};
use std::path::{Path, PathBuf};

/// What one BOX argument denotes: a bare word names a box, a path names a
/// recipe file.
#[derive(Debug)]
pub enum BoxArg {
    Name(String),
    RecipePath(String),
}

impl BoxArg {
    pub fn parse(arg: &str) -> Result<Self> {
        if !is_path(arg) {
            crate::name::validate_box_name(arg)?;
            return Ok(Self::Name(arg.to_string()));
        }
        let recipe_path = Self::RecipePath(arg.to_string());
        crate::name::validate_box_name(&recipe_path.box_name())
            .with_context(|| format!("resolving '{}'", crate::render::escape_printable(arg)))?;
        Ok(recipe_path)
    }

    /// A recipe path names the box after its file's stem.
    pub fn box_name(&self) -> String {
        match self {
            Self::Name(name) => name.clone(),
            Self::RecipePath(path) => Path::new(path)
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RecipeFile {
    pub from: PathBuf,
    pub text: String,
}

/// Where the recipe a target resolves to comes from.
#[derive(Debug)]
pub enum Source {
    Applied,
    File(RecipeFile),
    Manifest(RecipeFile),
    /// The recipe a storage artifact carries; `from` is the artifact.
    Artifact(RecipeFile),
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Existence {
    MustExist,
    MayBeMissing,
}

/// The box a BOX argument names - or the directory's only box. A recipe path
/// is refused.
pub fn resolve_box(arg: Option<&str>, project_dir: &Path, existence: Existence) -> Result<BoxRef> {
    let manifest = load_manifest_or_warn(project_dir);
    let arg = arg.map(BoxArg::parse).transpose()?;
    let name = match &arg {
        Some(arg) => arg.box_name(),
        None => choose_default_box_name(project_dir, manifest.as_ref())?,
    };
    let bx = BoxRef::resolve(project_dir, &name)?;
    if let Some(BoxArg::RecipePath(path)) = &arg {
        accept_recipe_path(path, bx.get_name(), manifest.as_ref(), None)?;
    }
    match existence {
        Existence::MustExist if !bx.has_pending_replacement() && !bx.has_applied_recipe() => Err(
            build_missing_box_error(project_dir, Some(bx.get_name()), manifest.as_ref()),
        ),
        Existence::MustExist | Existence::MayBeMissing => Ok(bx),
    }
}

/// Where a verb takes a box's recipe from.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Purpose<'a> {
    /// What a boot runs: the applied recipe of a box that must exist, named by name.
    Boot,
    /// What `show` reads: a typed path where there is no manifest, else the applied
    /// recipe, else the manifest's entry.
    Read { cwd: &'a Path },
    /// What `setup` and `reconfigure` apply: a typed path where there is no manifest, else the
    /// manifest's entry, else the applied recipe.
    Apply { cwd: &'a Path },
}

/// A box's recipe, and the box it is for.
#[derive(Debug)]
pub struct ResolvedRecipe {
    pub bx: BoxRef,
    pub source: Source,
    pub manifest: Option<Manifest>,
}

impl ResolvedRecipe {
    pub(crate) fn report_manifest_change(&self, command: &str) {
        match self.describe_manifest_change(command) {
            Ok(None) => {}
            Ok(Some(change)) => eprintln!("terra: note: {change}."),
            Err(error) => eprintln!(
                "terra: warning: cannot apply {MANIFEST_FILE}'s {} entry - {}",
                self.bx.get_name(),
                crate::render::render_error(&error)
            ),
        }
    }

    fn describe_manifest_change(&self, command: &str) -> Result<Option<String>> {
        let name = self.bx.get_name();
        let entry = self.manifest.as_ref().and_then(|m| m.boxes.get(name));
        let (Source::Applied, Some(entry)) = (&self.source, entry) else {
            return Ok(None);
        };
        let project_dir = self.bx.get_project_dir();
        let recipe = read_recipe(&entry.recipe_path, &entry.vars, project_dir)?
            .ok_or_else(|| build_missing_recipe_error(name, &entry.recipe_path, project_dir))?;
        let advice = self.bx.describe_how_to_apply(&recipe.text, command)?;
        Ok(advice.map(|advice| {
            let entry = describe_manifest_entry(name, &recipe.from);
            format!("{entry} has changed. Using {name}'s saved recipe. {advice}")
        }))
    }
}

/// How box `name` is set up from `recipe_path`: through its manifest entry, after
/// adding one, or by the path itself in a project without a manifest.
fn describe_setup(name: &str, recipe_path: &str, manifest: Option<&Manifest>) -> String {
    match manifest {
        Some(manifest) if manifest.boxes.contains_key(name) => format!("run `terra {name} setup`"),
        Some(_) => format!(
            "add `{name}: {recipe_path}` to {MANIFEST_FILE}'s boxes and run `terra {name} setup`"
        ),
        None => format!("run `terra {recipe_path} setup`"),
    }
}

pub(crate) fn describe_manifest_entry(box_name: &str, recipe: &Path) -> String {
    format!(
        "{MANIFEST_FILE}'s {box_name} entry ({})",
        crate::render::escape_printable_path(recipe)
    )
}

/// The recipe a BOX argument - or none, for the directory's only box - resolves
/// to for `purpose`.
pub fn resolve_recipe(
    arg: Option<&str>,
    project_dir: &Path,
    purpose: Purpose<'_>,
) -> Result<ResolvedRecipe> {
    let manifest = load_manifest_or_warn(project_dir);
    let arg = arg.map(BoxArg::parse).transpose()?;
    let name = match &arg {
        Some(arg) => arg.box_name(),
        None => choose_default_box_name(project_dir, manifest.as_ref())?,
    };
    let bx = BoxRef::resolve(project_dir, &name)?;
    let source = match arg {
        Some(BoxArg::RecipePath(path)) => {
            let cwd = match purpose {
                Purpose::Read { cwd } | Purpose::Apply { cwd } => Some(cwd),
                Purpose::Boot => None,
            };
            let cwd = accept_recipe_path(&path, bx.get_name(), manifest.as_ref(), cwd)?;
            let recipe = read_recipe(&path, &Vars::new(), cwd)?;
            Source::File(recipe.ok_or_else(|| build_missing_recipe_error(&path, &path, cwd))?)
        }
        Some(BoxArg::Name(_)) | None => choose_named_source(&bx, manifest.as_ref(), purpose)?,
    };
    Ok(ResolvedRecipe {
        bx,
        source,
        manifest,
    })
}

/// The directory a recipe path resolves from, `cwd` where the verb reads a path
/// and `None` where it takes only a name. A project with a manifest names its
/// boxes there, so a box has one source: a path beside an entry would apply the
/// file without the entry's vars.
fn accept_recipe_path<'a>(
    path: &str,
    name: &str,
    manifest: Option<&Manifest>,
    cwd: Option<&'a Path>,
) -> Result<&'a Path> {
    let path = crate::render::escape_printable(path);
    let setup = describe_setup(name, &path, manifest);
    match (manifest, cwd) {
        (None, Some(cwd)) => Ok(cwd),
        (None, None) => Err(anyhow!(
            "'{path}' is a recipe path - this command takes a box name such as '{name}'. To apply the file, {setup}"
        )),
        (Some(manifest), _) if manifest.boxes.contains_key(name) => Err(anyhow!(
            "{MANIFEST_FILE} names this project's boxes ({}) - use '{name}' instead of '{path}'",
            manifest.join_box_names()
        )),
        (Some(manifest), _) if manifest.boxes.is_empty() => Err(anyhow!(
            "'{path}' is a recipe path, but this project has a {MANIFEST_FILE}, which declares \
             no boxes yet - {setup}"
        )),
        (Some(manifest), _) => Err(anyhow!(
            "'{path}' is a recipe path, but {MANIFEST_FILE} names this project's boxes ({}) - \
             use one of those names, or {setup}",
            manifest.join_box_names()
        )),
    }
}

fn choose_named_source(
    bx: &BoxRef,
    manifest: Option<&Manifest>,
    purpose: Purpose<'_>,
) -> Result<Source> {
    // Setup and boot lock the box before reading a recovered recipe.
    let has_applied_source = (!matches!(purpose, Purpose::Read { .. })
        && bx.has_pending_replacement())
        || bx.has_applied_recipe();
    let project_dir = bx.get_project_dir();
    match purpose {
        Purpose::Boot if !has_applied_source => Err(build_missing_box_error(
            project_dir,
            Some(bx.get_name()),
            manifest,
        )),
        Purpose::Boot => Ok(Source::Applied),
        Purpose::Read { .. } if has_applied_source => Ok(Source::Applied),
        Purpose::Read { .. } | Purpose::Apply { .. } => {
            let name = bx.get_name();
            let Some(entry) = manifest.and_then(|m| m.boxes.get(name)) else {
                return match (has_applied_source, manifest) {
                    (true, _) => Ok(Source::Applied),
                    (false, Some(_)) => {
                        Err(build_missing_box_error(project_dir, Some(name), manifest))
                    }
                    (false, None) => Err(build_missing_recipe_error(name, name, project_dir)),
                };
            };
            if let Some(recipe) = read_recipe(&entry.recipe_path, &entry.vars, project_dir)? {
                return Ok(Source::Manifest(recipe));
            }
            let missing =
                build_missing_recipe_error(bx.get_name(), &entry.recipe_path, project_dir);
            if has_applied_source {
                // The box is set up; only the manifest's reference is wrong, so the
                // "never been set up" lead would lie.
                Err(missing)
            } else {
                Err(missing.context(
                    build_missing_box_error(project_dir, Some(bx.get_name()), manifest).to_string(),
                ))
            }
        }
    }
}

pub(crate) fn choose_default_box_name(
    project_dir: &Path,
    manifest: Option<&Manifest>,
) -> Result<String> {
    let existing = state::list_existing_names(project_dir)?;
    let names = list_known_names_with(&existing, manifest);
    match names.as_slice() {
        [] => Err(build_missing_box_error(project_dir, None, manifest)),
        [one] => Ok(one.clone()),
        // Several declared, none set up: they are declarations, and the error
        // for that names the manifest they came from.
        _ if existing.is_empty() => Err(build_missing_box_error(project_dir, None, manifest)),
        many => anyhow::bail!(
            "{} has several boxes - name one: {}",
            project_dir.display(),
            many.join(", ")
        ),
    }
}

/// The names of every box of `project_dir`: those on disk, plus those the
/// manifest declares, sorted.
pub(crate) fn list_known_names(
    project_dir: &Path,
    manifest: Option<&Manifest>,
) -> Result<Vec<String>> {
    let existing = state::list_existing_names(project_dir)?;
    Ok(list_known_names_with(&existing, manifest))
}

fn list_known_names_with(existing: &[String], manifest: Option<&Manifest>) -> Vec<String> {
    let mut names = existing.to_vec();
    names.extend(manifest.iter().flat_map(|m| m.boxes.keys().cloned()));
    names.sort();
    names.dedup();
    names
}

/// "This directory has no such box" - the one error for it, with the manifest
/// named when it declares what the directory has.
#[must_use]
fn build_missing_box_error(
    project_dir: &Path,
    name: Option<&str>,
    manifest: Option<&Manifest>,
) -> anyhow::Error {
    let setup = |n| describe_setup(n, &format!("./{n}.yaml"), manifest);
    let hint = match (name, manifest) {
        (Some(n), Some(m)) if m.boxes.contains_key(n) => format!(
            "{MANIFEST_FILE} declares it, but it has never been set up - {}",
            setup(n)
        ),
        (Some(n), _) => setup(n),
        (None, Some(m)) if !m.boxes.is_empty() => format!(
            "{MANIFEST_FILE} declares {}, and none is set up yet: `terra <box> setup`",
            m.join_box_names()
        ),
        (None, Some(_)) => {
            format!("add one to {MANIFEST_FILE}, then `terra <box> setup` makes it")
        }
        (None, None) => {
            format!("`terra <box> setup` makes one, from {MANIFEST_FILE} or a recipe path")
        }
    };
    match name {
        Some(n) => anyhow!("no box '{n}' in {} - {hint}", project_dir.display()),
        None => anyhow!("no box in {} - {hint}", project_dir.display()),
    }
}

/// The recipe file `reference` names, with its placeholders filled from `vars`.
pub(crate) fn read_recipe(
    reference: &str,
    vars: &Vars,
    source_dir: &Path,
) -> Result<Option<RecipeFile>> {
    if !is_path(reference) {
        return Ok(None);
    }
    let path = resolve_recipe_path(Path::new(reference), source_dir)?;
    match read_recipe_text(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        r => {
            let text = r.with_context(|| {
                format!("reading {}", crate::render::escape_printable_path(&path))
            })?;
            let text = render_vars(&text, vars).with_context(|| {
                format!(
                    "failed to parse {}",
                    crate::render::escape_printable_path(&path)
                )
            })?;
            Ok(Some(RecipeFile { from: path, text }))
        }
    }
}

/// The one error for a recipe that is not there.
#[must_use]
pub(crate) fn build_missing_recipe_error(
    arg: &str,
    reference: &str,
    source_dir: &Path,
) -> anyhow::Error {
    if !is_path(reference) {
        return anyhow!(
            "no recipe for '{arg}': a bare word names a box, and a recipe file is \
             named by path\n(`terra ./{arg}.yaml setup`, or a {MANIFEST_FILE} entry)"
        );
    }
    let tried = match resolve_recipe_path(Path::new(reference), source_dir) {
        Ok(p) => p.display().to_string(),
        Err(e) => return e,
    };
    let tried = crate::render::escape_printable(&tried);
    let reference = crate::render::escape_printable(reference);
    let arg = crate::render::escape_printable(arg);
    if reference == arg {
        anyhow!("recipe not found: {tried} (terra {reference} setup reads and applies the file)")
    } else {
        anyhow!(
            "recipe not found: {tried}\n\
             (box '{arg}' in {MANIFEST_FILE} points at '{reference}')"
        )
    }
}

#[must_use]
pub(crate) fn is_path(arg: &str) -> bool {
    arg.starts_with(['.', '/', '~'])
        || arg.contains(std::path::is_separator)
        || Path::new(arg)
            .extension()
            .is_some_and(crate::name::is_recipe_ext)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;

    fn resolve_recipe_path(reference: &str, source_dir: &Path) -> Result<PathBuf> {
        crate::recipe::resolve_recipe_path(Path::new(reference), source_dir)
    }

    fn read_recipe(reference: &str, source_dir: &Path) -> Result<Option<RecipeFile>> {
        super::read_recipe(reference, &Vars::new(), source_dir)
    }

    /// A bare word is a box, never a file: there is no directory of profiles it
    /// could resolve into, so a recipe reaches terra by path alone.
    #[cfg(unix)]
    #[test]
    fn unreadable_recipe_reference_errors_escape_terminal_controls() {
        let dir = tempfile::tempdir().unwrap();
        let name = "./bad\x1b]0;title\x07.yaml";
        std::fs::create_dir(dir.path().join(name)).unwrap();
        let error = format!("{:#}", read_recipe(name, dir.path()).unwrap_err());
        assert!(!error.contains(['\x1b', '\x07']), "{error:?}");
    }

    #[test]
    fn recipe_path_arguments_escape_terminal_controls() {
        let error = accept_recipe_path("./\x1b[31m/dev.yaml", "dev", None, None)
            .unwrap_err()
            .to_string();
        assert!(!error.contains('\x1b'), "{error:?}");
        let error = format!(
            "{:#}",
            BoxArg::parse("./\x1b[31m/bad name.yaml").unwrap_err()
        );
        assert!(!error.contains('\x1b'), "{error:?}");
    }

    #[test]
    fn missing_recipe_errors_escape_terminal_controls() {
        let error =
            build_missing_recipe_error("dev", "./bad\x1b]0;title\x07.yaml", Path::new("/project"))
                .to_string();
        assert!(!error.contains(['\x1b', '\x07']), "{error:?}");
    }

    #[test]
    fn a_bare_word_names_no_recipe_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("example.yaml"), "hw:\n  cpus: 1\n").unwrap();
        assert_matches!(BoxArg::parse("example").unwrap(), BoxArg::Name(n) if n == "example");
        assert!(read_recipe("example", dir.path()).unwrap().is_none());
        let err = build_missing_recipe_error("example", "example", dir.path()).to_string();
        assert!(err.contains("named by path"), "{err}");
        assert!(
            err.contains("terra ./example.yaml setup"),
            "the fix is spelled out: {err}"
        );
    }

    #[test]
    fn dotted_path_is_local() {
        let project = tempfile::tempdir().unwrap();
        let p = resolve_recipe_path("./example.yaml", project.path()).unwrap();
        assert_eq!(p, project.path().join("example.yaml"));
    }

    #[test]
    fn absolute_path_is_kept() {
        let directory = tempfile::tempdir().unwrap();
        let recipe = directory.path().join("x.yaml");
        let project = directory.path().join("project");
        let p = resolve_recipe_path(recipe.to_str().unwrap(), &project).unwrap();
        assert_eq!(p, recipe);
    }

    #[test]
    fn tilde_expands() {
        let p = resolve_recipe_path("~/.terra/x.yaml", Path::new("/proj")).unwrap();
        assert_eq!(p, std::env::home_dir().unwrap().join(".terra/x.yaml"));
    }

    /// A bare `ci.yaml` means the file in front of you - the spelling *is* a
    /// recipe filename, and [`crate::name::validate_box_name`] refuses it as a
    /// name for the same reason.
    #[test]
    fn a_bare_yaml_filename_is_a_path() {
        let project = tempfile::tempdir().unwrap();
        for file in ["ci.yaml", "ci.yml"] {
            assert!(is_path(file), "{file}");
            let p = resolve_recipe_path(file, project.path()).unwrap();
            assert_eq!(p, project.path().join(file));
        }
        assert!(!is_path("ci"));
        assert!(!is_path("ci.v2"), "an extension that is not a recipe's");
        let arg = BoxArg::parse("ci.yaml").unwrap();
        assert_matches!(arg, BoxArg::RecipePath(_));
        assert_eq!(arg.box_name(), "ci");
    }

    /// A path whose stem is not a valid box name is refused with the rule and
    /// the argument it came from - never quietly rewritten into a name nobody
    /// typed (`My Recipe.yaml` used to become a box called `My_Recipe`).
    #[test]
    fn a_stem_that_is_not_a_name_is_refused_not_munged() {
        assert_eq!(BoxArg::parse("./ci.v2.yaml").unwrap().box_name(), "ci.v2");
        for bad in [
            "./My Recipe.yaml",
            "./.hidden.yaml",
            "./é.yaml",
            "./-x.yaml",
        ] {
            let err = format!("{:#}", BoxArg::parse(bad).unwrap_err());
            assert!(err.contains("cannot name a box"), "{bad}: {err}");
            assert!(err.contains(bad), "the argument it came from: {err}");
        }
    }

    /// A manifest entry wins over the applied recipe for `terra setup`, so one
    /// name is one box in every clone of the project - and a name the manifest
    /// does not declare never reads a file at all.
    #[test]
    fn the_manifest_chooses_what_a_name_resolves_to() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(MANIFEST_FILE),
            "boxes:\n  dev: ./dev-recipe.yaml\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("dev-recipe.yaml"), "hw:\n  cpus: 1\n").unwrap();

        let t = resolve_recipe(Some("dev"), dir.path(), Purpose::Read { cwd: dir.path() }).unwrap();
        let Source::Manifest(r) = &t.source else {
            panic!("the manifest chose this recipe, so the source must say so")
        };
        assert_eq!(r.from, dir.path().join("dev-recipe.yaml"));

        let e = resolve_recipe(Some("other"), dir.path(), Purpose::Read { cwd: dir.path() })
            .unwrap_err();
        assert!(e.to_string().contains("other: ./other.yaml"), "{e}");
    }

    /// A `terra.yaml` reference is the manifest's, so it resolves beside the
    /// manifest - never against the shell's directory, which would give
    /// `terra --project` a different recipe per caller and make one name mean
    /// two files. The same rule a relative `workload.mounts[].host` follows.
    #[test]
    fn a_manifest_reference_resolves_against_the_project_not_the_shell() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(project.join(MANIFEST_FILE), "boxes:\n  dev: ./dev.yaml\n").unwrap();
        std::fs::write(project.join("dev.yaml"), "hw:\n  cpus: 3\n").unwrap();
        std::fs::write(elsewhere.join("dev.yaml"), "hw:\n  cpus: 9\n").unwrap();

        let t = resolve_recipe(Some("dev"), &project, Purpose::Read { cwd: &elsewhere }).unwrap();
        let Source::Manifest(r) = &t.source else {
            panic!("the manifest chose this recipe, so the source must say so")
        };
        assert_eq!(r.from, project.join("dev.yaml"));
        assert!(
            r.text.contains("cpus: 3"),
            "the shell's directory supplied the recipe: {}",
            r.text
        );

        std::fs::write(
            project.join(MANIFEST_FILE),
            "boxes:\n  dev: ./only-here.yaml\n",
        )
        .unwrap();
        std::fs::write(elsewhere.join("only-here.yaml"), "hw:\n  cpus: 9\n").unwrap();
        let e = resolve_recipe(Some("dev"), &project, Purpose::Read { cwd: &elsewhere })
            .expect_err("a reference pointing nowhere in the project must not resolve");
        let msg = format!("{e:#}");
        assert!(msg.contains("recipe not found"), "{msg}");
        assert!(
            msg.contains(&project.display().to_string()),
            "the path it looked for is the project's: {msg}"
        );
        assert!(
            !msg.contains(&elsewhere.display().to_string()),
            "it looked in the shell's directory: {msg}"
        );
    }

    /// Which resolutions read a recipe path typed on the command line, and
    /// which refuse one. `setup` applies one and `show` prints one, so both read
    /// the file. The verbs that operate on an existing box - a boot included -
    /// read no recipe at all, and for them the fix is spelled out rather than
    /// the path being quietly taken for a name.
    #[test]
    fn a_recipe_path_is_read_only_where_there_is_a_shell_directory_for_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ci.yaml"), "hw:\n  cpus: 1\n").unwrap();

        let e = resolve_box(Some("./ci.yaml"), dir.path(), Existence::MustExist).unwrap_err();
        assert!(format!("{e:#}").contains("box name"), "{e:#}");

        // The two that carry the shell's directory read the file it names.
        let t = resolve_recipe(
            Some("./ci.yaml"),
            dir.path(),
            Purpose::Read { cwd: dir.path() },
        )
        .unwrap();
        let Source::File(r) = &t.source else {
            panic!("a typed path is the recipe, whatever the box has applied")
        };
        assert_eq!(r.from, dir.path().join("ci.yaml"));
        assert_eq!(t.bx.get_name(), "ci", "the box takes the file's stem");
    }

    /// The operate verbs read no recipe. `rm` addresses what is not there
    /// without complaint; the verbs that need a box get "no box", not "not
    /// running", for a name nobody set up.
    #[test]
    fn operating_on_a_box_resolves_lexically_unless_the_box_must_exist() {
        let dir = tempfile::tempdir().unwrap();
        assert!(resolve_box(Some("dev"), dir.path(), Existence::MayBeMissing).is_ok());
        let err = resolve_box(Some("dev"), dir.path(), Existence::MustExist)
            .expect_err("a box nobody set up must not satisfy must_exist")
            .to_string();
        assert!(err.contains("no box 'dev'"), "{err}");
    }

    /// A missing recipe is `Ok(None)`, not an error: a box that is already set
    /// up answers from its own copy. The error, when the caller does want one,
    /// says which file was looked for and who asked for it.
    #[test]
    fn a_missing_recipe_is_reported_but_not_an_error_by_itself() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_recipe("./nope.yaml", dir.path()).unwrap().is_none());

        let plain =
            build_missing_recipe_error("./nope.yaml", "./nope.yaml", dir.path()).to_string();
        assert!(plain.contains("recipe not found"), "{plain}");
        assert!(!plain.contains(MANIFEST_FILE), "{plain}");

        let via_manifest = build_missing_recipe_error("dev", "./gone.yaml", dir.path()).to_string();
        assert!(via_manifest.contains("recipe not found"), "{via_manifest}");
        assert!(via_manifest.contains(MANIFEST_FILE), "{via_manifest}");

        std::fs::write(dir.path().join("here.yaml"), "hw:\n  cpus: 1\n").unwrap();
        let found = read_recipe("./here.yaml", dir.path()).unwrap().unwrap();
        assert_eq!(found.from, dir.path().join("here.yaml"));
        assert!(found.text.contains("cpus: 1"));
    }

    /// The bare form funnels every purpose failure into "no box" - but the
    /// real cause rides underneath as context, not thrown away: an unreadable
    /// recipe and a box that was never set up need different fixes.
    #[test]
    fn start_target_keeps_the_real_error_underneath_the_no_box_lead() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(MANIFEST_FILE),
            "boxes:\n  dev: ./gone.yaml\n",
        )
        .unwrap();
        let chain = format!(
            "{:#}",
            resolve_recipe(Some("dev"), dir.path(), Purpose::Read { cwd: dir.path() }).unwrap_err()
        );
        assert!(chain.contains("no box 'dev'"), "{chain}");
        assert!(chain.contains("never been set up"), "{chain}");
        assert!(
            chain.contains("recipe not found") && chain.contains("gone.yaml"),
            "the cause was discarded: {chain}"
        );
    }

    /// A reading says when the manifest names a recipe other than the applied recipe.
    /// `terra show` answers about what a boot runs - the applied recipe - while the very
    /// next `terra setup` applies what the manifest names, so the review between
    /// the two used to show neither the recipe that would win nor that there
    /// was a second one at all.
    #[test]
    fn a_reading_says_when_the_manifest_would_apply_something_else() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::sys::TestHome::new();
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        std::fs::write(bx.get_dir().join(state::RECIPE_FILE), "hw:\n  cpus: 1\n").unwrap();
        std::fs::write(
            dir.path().join(MANIFEST_FILE),
            "boxes:\n  dev: ./dev.yaml\n",
        )
        .unwrap();

        // The same recipe by both routes is no divergence: an applied recipe the manifest
        // agrees with is what a settled project looks like.
        std::fs::write(dir.path().join("dev.yaml"), "hw:\n  cpus: 1\n").unwrap();
        let agreed =
            resolve_recipe(Some("dev"), dir.path(), Purpose::Read { cwd: dir.path() }).unwrap();
        assert_matches!(agreed.source, Source::Applied);
        assert_eq!(agreed.describe_manifest_change("terra dev").unwrap(), None);

        // …and an edited manifest is named, with the file that would win.
        std::fs::write(dir.path().join("dev.yaml"), "hw:\n  cpus: 8\n").unwrap();
        let diverged =
            resolve_recipe(Some("dev"), dir.path(), Purpose::Read { cwd: dir.path() }).unwrap();
        assert_matches!(
            diverged.source,
            Source::Applied,
            "the applied recipe is still what a boot runs"
        );
        let change = diverged
            .describe_manifest_change("terra dev")
            .unwrap()
            .expect("the recipe `terra setup` would apply instead goes unreported");
        assert!(change.contains("dev.yaml"), "{change}");
    }

    /// Two boxes share one recipe and differ only by their manifest vars, and a
    /// changed var is reported like an edited recipe.
    #[test]
    fn manifest_vars_fill_the_recipe_per_box() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::sys::TestHome::new();
        let manifest = |cpus: u8| {
            format!(
                "boxes:\n  small: ./box.yaml\n  \
                 big: {{recipe: ./box.yaml, vars: {{cpus: {cpus}}}}}\n"
            )
        };
        std::fs::write(dir.path().join(MANIFEST_FILE), manifest(4)).unwrap();
        std::fs::write(
            dir.path().join("box.yaml"),
            "vars: {cpus: 1}\nhw: {cpus: '${{ cpus }}'}\n",
        )
        .unwrap();
        let resolve = |name, purpose| resolve_recipe(Some(name), dir.path(), purpose).unwrap();
        let apply = Purpose::Apply { cwd: dir.path() };
        let cpus = |name| resolve(name, apply).read_written_recipe().unwrap().hw.cpus;
        assert_eq!((cpus("small"), cpus("big")), (1, 4));

        let Source::Manifest(applied) = resolve("big", apply).source else {
            panic!("the manifest chose this recipe")
        };
        let big = BoxRef::resolve(dir.path(), "big").unwrap();
        std::fs::create_dir_all(big.get_dir()).unwrap();
        std::fs::write(big.get_dir().join(state::RECIPE_FILE), applied.text).unwrap();
        let read = Purpose::Read { cwd: dir.path() };
        let describe_change = || resolve("big", read).describe_manifest_change("terra big");
        assert_eq!(describe_change().unwrap(), None);
        std::fs::write(dir.path().join(MANIFEST_FILE), manifest(8)).unwrap();
        assert!(describe_change().unwrap().unwrap().contains("box.yaml"));
    }

    /// A project with a manifest names its boxes there: a name uses its entry, or
    /// the applied recipe of a box the manifest does not declare, and a path is
    /// refused whatever the manifest declares. Without a manifest, a path applies.
    #[test]
    fn setup_takes_names_with_a_manifest_and_paths_without_one() {
        let _home = crate::sys::TestHome::new();
        for manifest in [
            Some("boxes:\n  other: ./other.yaml\n"),
            None,
            Some("boxes:\n  dev: ./other.yaml\n"),
            Some("boxes:\n  dev: ./missing.yaml\n"),
            Some("boxes:\n  dev: ./dev.yaml\n"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
            std::fs::create_dir_all(bx.get_dir()).unwrap();
            std::fs::write(bx.get_dir().join(state::RECIPE_FILE), "hw:\n  cpus: 1\n").unwrap();
            std::fs::write(dir.path().join("dev.yaml"), "hw:\n  cpus: 2\n").unwrap();
            std::fs::write(dir.path().join("other.yaml"), "hw:\n  cpus: 8\n").unwrap();
            let apply =
                |name| resolve_recipe(Some(name), dir.path(), Purpose::Apply { cwd: dir.path() });
            let show =
                |name| resolve_recipe(Some(name), dir.path(), Purpose::Read { cwd: dir.path() });
            if let Some(text) = manifest {
                std::fs::write(dir.path().join(MANIFEST_FILE), text).unwrap();
            }
            let boot_refusal = resolve_recipe(Some("./dev.yaml"), dir.path(), Purpose::Boot)
                .unwrap_err()
                .to_string();
            assert_eq!(
                boot_refusal.contains("`terra ./dev.yaml setup`"),
                manifest.is_none(),
                "{boot_refusal}"
            );
            for path in ["dev.yaml", "./dev.yaml"] {
                if let Some(text) = manifest {
                    // The file's stem names no declared box in the `other` manifest.
                    let declared = if text.contains("other:") {
                        "other"
                    } else {
                        "dev"
                    };
                    let refused = apply(path).unwrap_err().to_string();
                    assert!(
                        refused.contains(&format!("boxes ({declared})")),
                        "{refused}"
                    );
                    assert_eq!(show(path).unwrap_err().to_string(), refused);
                    continue;
                }
                let target = apply(path).unwrap();
                assert_eq!(target.bx.get_name(), "dev");
                let Source::File(recipe) = target.source else {
                    panic!("a path must win over the applied recipe")
                };
                assert_eq!(recipe.from, dir.path().join("dev.yaml"));
                assert!(recipe.text.contains("cpus: 2"));
            }
            match manifest {
                None | Some("boxes:\n  other: ./other.yaml\n") => {
                    assert_matches!(apply("dev").unwrap().source, Source::Applied);
                }
                Some("boxes:\n  dev: ./other.yaml\n") => {
                    let Source::Manifest(recipe) = apply("dev").unwrap().source else {
                        panic!("a bare name must use its manifest entry")
                    };
                    assert_eq!(recipe.from, dir.path().join("other.yaml"));
                    assert!(recipe.text.contains("cpus: 8"));
                }
                Some("boxes:\n  dev: ./dev.yaml\n") => {
                    assert_matches!(apply("dev").unwrap().source, Source::Manifest(_));
                }
                Some(_) => assert!(apply("dev").is_err()),
            }
        }
    }

    #[test]
    fn a_new_box_without_an_entry_requires_an_explicit_recipe_path() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::sys::TestHome::new();
        std::fs::write(dir.path().join("dev.yaml"), "hw:\n  cpus: 1\n").unwrap();
        let apply =
            |name| resolve_recipe(Some(name), dir.path(), Purpose::Apply { cwd: dir.path() });
        let error = apply("dev").unwrap_err().to_string();
        assert!(error.contains("terra ./dev.yaml setup"), "{error}");
        assert_matches!(apply("./dev.yaml").unwrap().source, Source::File(_));
    }

    /// With a manifest, every command refuses a recipe path with the same error,
    /// naming the entry that would declare it, whether the manifest lists boxes
    /// or none yet. A declared box points to the name without suggesting a rebuild.
    #[test]
    fn a_recipe_path_beside_a_manifest_names_the_entry_to_add() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::sys::TestHome::new();
        std::fs::write(dir.path().join("ci.yaml"), "hw:\n  cpus: 1\n").unwrap();
        let errors = || {
            let cwd = dir.path();
            let resolve = |purpose| {
                resolve_recipe(Some("./ci.yaml"), cwd, purpose)
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            };
            let named = resolve_box(Some("./ci.yaml"), cwd, Existence::MayBeMissing)
                .map(|_| ())
                .map_err(|error| error.to_string());
            [
                resolve(Purpose::Apply { cwd }),
                resolve(Purpose::Read { cwd }),
                resolve(Purpose::Boot),
                named,
            ]
        };
        let [apply, read, boot, named] = errors();
        assert!(apply.is_ok() && read.is_ok(), "{apply:?} {read:?}");
        for error in [boot, named] {
            assert!(error.unwrap_err().contains("this command takes a box name"));
        }
        for (manifest, expected) in [
            (
                "boxes: {}\n",
                "declares no boxes yet - add `ci: ./ci.yaml` to terra.yaml's boxes and run \
                 `terra ci setup`",
            ),
            (
                "boxes: {dev: ./dev.yaml}\n",
                "boxes (dev) - use one of those names, or add `ci: ./ci.yaml` to terra.yaml's \
                 boxes and run `terra ci setup`",
            ),
        ] {
            std::fs::write(dir.path().join(MANIFEST_FILE), manifest).unwrap();
            for error in errors() {
                let error = error.unwrap_err();
                assert!(error.contains(expected), "{manifest}: {error}");
            }
        }
        std::fs::write(dir.path().join(MANIFEST_FILE), "boxes: {ci: ./ci.yaml}\n").unwrap();
        let error = resolve_recipe(Some("./CI.yaml"), dir.path(), Purpose::Boot).unwrap_err();
        assert!(
            error
                .to_string()
                .ends_with("use 'ci' instead of './CI.yaml'"),
            "a case variant of a declared box points at that box: {error}"
        );
    }

    /// A broken manifest cannot take existing boxes away: operations and setup
    /// still resolve their applied recipes, while manifest loading warns about the error.
    #[test]
    fn a_broken_manifest_does_not_take_the_box_away() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(MANIFEST_FILE), "boxes: [not, a, map\n").unwrap();
        let _home = crate::sys::TestHome::new();
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        std::fs::write(bx.get_dir().join(state::RECIPE_FILE), "hw:\n  cpus: 1\n").unwrap();

        assert!(resolve_box(Some("dev"), dir.path(), Existence::MustExist).is_ok());
        assert!(
            resolve_box(None, dir.path(), Existence::MustExist).is_ok(),
            "and by default"
        );

        let started =
            resolve_recipe(Some("dev"), dir.path(), Purpose::Read { cwd: dir.path() }).unwrap();
        assert_matches!(started.source, Source::Applied);

        // `setup` also tolerates a broken manifest when an applied recipe exists: the
        // lenient `load_manifest_or_warn` reads it as nothing, so the applied recipe wins
        // by default. A broken manifest with no applied recipe still surfaces as
        // no recipe rather than `failed to parse`.
        let t =
            resolve_recipe(Some("dev"), dir.path(), Purpose::Apply { cwd: dir.path() }).unwrap();
        assert_matches!(t.source, Source::Applied);
    }

    /// A manifest reference pointing nowhere is the setup verb's to blame, not
    /// the box's: `setup` re-reads the manifest over an existing applied recipe, so a
    /// dangling entry must fail it - naming `terra.yaml` - and the "never been
    /// set up" lead, which an applied box would make a lie, stays off.
    #[test]
    fn setup_blames_the_manifest_for_a_dangling_reference_to_an_applied_box() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::sys::TestHome::new();
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        std::fs::write(bx.get_dir().join(state::RECIPE_FILE), "hw:\n  cpus: 1\n").unwrap();
        std::fs::write(
            dir.path().join(MANIFEST_FILE),
            "boxes:\n  dev: ./gone.yaml\n",
        )
        .unwrap();

        let err = format!(
            "{:#}",
            resolve_recipe(Some("dev"), dir.path(), Purpose::Apply { cwd: dir.path() })
                .expect_err("a dangling manifest reference must fail setup")
        );
        assert!(err.contains(MANIFEST_FILE), "{err}");
        assert!(err.contains("gone.yaml"), "{err}");
        assert!(!err.contains("never been set up"), "{err}");
    }

    /// The "no box" lead is for a recipe that is *missing*: one that is there
    /// but unreadable must surface as its own error, because "never been set
    /// up - `terra dev setup`" prescribes a command that fails the same way.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_recipe_is_its_own_error_not_a_missing_box() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(MANIFEST_FILE),
            "boxes:\n  dev: ./locked.yaml\n",
        )
        .unwrap();
        let locked = dir.path().join("locked.yaml");
        std::fs::write(&locked, "hw:\n  cpus: 1\n").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_to_string(&locked).is_ok() {
            return; // root reads through 0o000, so there is nothing to pin here
        }
        let chain = format!(
            "{:#}",
            resolve_recipe(Some("dev"), dir.path(), Purpose::Read { cwd: dir.path() }).unwrap_err()
        );
        assert!(chain.contains("reading"), "{chain}");
        assert!(
            !chain.contains("never been set up"),
            "an unreadable recipe was misreported as a box that was never set up: {chain}"
        );
    }
}
