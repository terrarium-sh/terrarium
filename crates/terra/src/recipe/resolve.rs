//! Which box a BOX argument names, and the recipe its project has for it.

use super::vars::{Vars, render_vars};
use super::{
    MANIFEST_FILE, Manifest, ManifestBox, Recipe, check_recipe, hash_file, load_manifest,
    load_manifest_or_warn, parse_recipe, read_recipe_text, resolve_recipe_path,
};
use crate::state::{self, BoxRef};
use anyhow::{Context as _, Result, anyhow};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct RecipeFile {
    pub from: PathBuf,
    /// The file's text with its vars filled in.
    pub text: String,
    pub(crate) raw_hash: String,
    /// `text` parsed.
    pub(crate) recipe: Recipe,
}

impl RecipeFile {
    /// A file without vars to fill.
    pub(crate) fn new(from: PathBuf, text: String) -> Result<Self> {
        Ok(Self {
            recipe: parse_recipe(&text, &from)?,
            raw_hash: hash_file(&text),
            from,
            text,
        })
    }
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct FileHashes {
    pub(crate) recipe_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) manifest_hash: Option<String>,
}

impl std::fmt::Display for FileHashes {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "--trust-recipe={}", self.recipe_hash)?;
        if let Some(hash) = &self.manifest_hash {
            write!(out, " --trust-manifest={hash}")?;
        }
        Ok(())
    }
}

/// Where the recipe a target resolves to comes from.
#[derive(Debug)]
pub enum Source {
    Applied,
    File(RecipeFile),
    /// The recipe a storage artifact carries; `from` is the artifact.
    Artifact(RecipeFile),
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Existence {
    MustExist,
    MayBeMissing,
}

/// The box a BOX argument names - or the directory's only box.
pub fn resolve_box(arg: Option<&str>, project_dir: &Path, existence: Existence) -> Result<BoxRef> {
    let bx = match arg {
        Some(name) => resolve_named_box(name, project_dir)?,
        None => choose_only_box(project_dir, load_manifest_or_warn(project_dir).as_ref())?,
    };
    match existence {
        Existence::MustExist if !bx.has_applied_recipe() => Err(build_missing_box_error(&bx)),
        Existence::MustExist | Existence::MayBeMissing => Ok(bx),
    }
}

fn resolve_named_box(name: &str, project_dir: &Path) -> Result<BoxRef> {
    crate::name::validate_box_name(name)?;
    BoxRef::resolve(project_dir, name)
}

fn choose_only_box(project_dir: &Path, manifest: Option<&Manifest>) -> Result<BoxRef> {
    let project = crate::render::escape_printable_path(project_dir);
    match list_known_names(project_dir, manifest)?.as_slice() {
        [] => {
            let example = BoxRef::resolve(project_dir, "dev")?;
            Err(anyhow!(
                "no box in {project} - a box named dev needs {}. Then run `{}`",
                describe_recipe_source(&example, manifest),
                example.build_box_command("setup")
            ))
        }
        [one] => BoxRef::resolve(project_dir, one),
        many => Err(anyhow!(
            "{project} has several boxes - name one: {}",
            many.join(", ")
        )),
    }
}

/// A box, and the recipe to review for it.
#[derive(Debug)]
pub struct ResolvedRecipe {
    pub bx: BoxRef,
    pub source: Source,
    /// `None` when no `terra.yaml` entry chose the recipe.
    pub(crate) manifest_hash: Option<String>,
}

/// The box a BOX argument names, or the directory's only box, with its project's recipe. A box
/// whose project has none keeps its saved recipe.
///
/// The manifest is read once: a guest with write access to the project could change it between
/// reads.
pub fn resolve_project_recipe(arg: Option<&str>, project_dir: &Path) -> Result<ResolvedRecipe> {
    let manifest = load_manifest(project_dir).with_context(|| {
        format!("fix {MANIFEST_FILE} before reviewing or applying project recipes")
    })?;
    let bx = match arg {
        Some(name) => resolve_named_box(name, project_dir)?,
        None => choose_only_box(project_dir, manifest.as_ref())?,
    };
    let recipe = match &manifest {
        Some(manifest) => manifest
            .boxes
            .get(bx.get_name())
            .map(|entry| read_entry_recipe(&bx, entry))
            .transpose()?,
        None => read_standalone_recipe(&bx)?,
    };
    if let Some(recipe) = recipe {
        return Ok(ResolvedRecipe {
            bx,
            source: Source::File(recipe),
            manifest_hash: manifest.map(|manifest| manifest.raw_hash),
        });
    }
    let source = describe_recipe_source(&bx, manifest.as_ref());
    if bx.has_applied_recipe() {
        eprintln!("terra: using the saved recipe of {bx} - to edit it, the box needs {source}");
        return Ok(ResolvedRecipe {
            bx,
            source: Source::Applied,
            manifest_hash: None,
        });
    }
    // A typo'd `--project` must not read as a missing recipe.
    bx.ensure_project_dir_exists()?;
    Err(anyhow!(
        "no recipe for box '{}' in {} - it needs {source}. Then run `{}`",
        bx.get_name(),
        crate::render::escape_printable_path(bx.get_project_dir()),
        bx.build_box_command("setup")
    ))
}

fn read_entry_recipe(bx: &BoxRef, entry: &ManifestBox) -> Result<RecipeFile> {
    let project_dir = bx.get_project_dir();
    if let Some(recipe) = read_recipe(&entry.recipe_path, &entry.vars, project_dir)? {
        return Ok(recipe);
    }
    let tried = resolve_recipe_path(Path::new(&entry.recipe_path), project_dir)?;
    Err(anyhow!(
        "recipe not found: {}\n(box '{}' in {MANIFEST_FILE} points at '{}')",
        crate::render::escape_printable_path(&tried),
        bx.get_name(),
        crate::render::escape_printable(&entry.recipe_path)
    ))
}

fn read_standalone_recipe(bx: &BoxRef) -> Result<Option<RecipeFile>> {
    let project_dir = bx.get_project_dir();
    let file = crate::name::standalone_recipe_name(bx.get_name());
    let recipe = read_recipe(&file, &Vars::new(), project_dir)?;
    anyhow::ensure!(
        recipe.is_some() || !project_dir.join(&file).is_symlink(),
        "{file} in {} links to a missing file",
        crate::render::escape_printable_path(project_dir)
    );
    Ok(recipe)
}

/// Where a project keeps the recipe of `bx`.
fn describe_recipe_source(bx: &BoxRef, manifest: Option<&Manifest>) -> String {
    let name = bx.get_name();
    let filename = crate::name::standalone_recipe_name(name);
    match manifest {
        Some(_) => format!("an entry such as `{name}: ./{filename}` in {MANIFEST_FILE}"),
        None => format!("{filename} or a {MANIFEST_FILE} entry"),
    }
}

fn build_missing_box_error(bx: &BoxRef) -> anyhow::Error {
    anyhow!(
        "no box '{}' in {} - run `{}`",
        bx.get_name(),
        crate::render::escape_printable_path(bx.get_project_dir()),
        bx.build_box_command("setup")
    )
}

/// The names of every box of `project_dir`: those on disk, plus those the
/// manifest declares, sorted.
pub(crate) fn list_known_names(
    project_dir: &Path,
    manifest: Option<&Manifest>,
) -> Result<Vec<String>> {
    let mut names = state::list_existing_names(project_dir)?;
    names.extend(manifest.iter().flat_map(|m| m.boxes.keys().cloned()));
    names.sort();
    names.dedup();
    Ok(names)
}

/// The recipe file `reference` names, with its placeholders filled from `vars`.
pub(crate) fn read_recipe(
    reference: &str,
    vars: &Vars,
    source_dir: &Path,
) -> Result<Option<RecipeFile>> {
    let path = resolve_recipe_path(Path::new(reference), source_dir)?;
    match read_recipe_text(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        r => {
            let text = r.with_context(|| {
                format!("reading {}", crate::render::escape_printable_path(&path))
            })?;
            let filled = render_vars(&text, vars).with_context(|| {
                format!(
                    "failed to parse {}",
                    crate::render::escape_printable_path(&path)
                )
            })?;
            Ok(Some(match filled {
                Some((rendered, recipe)) => RecipeFile {
                    from: path,
                    raw_hash: hash_file(&text),
                    text: rendered,
                    recipe: check_recipe(recipe)?,
                },
                None => RecipeFile::new(path, text)?,
            }))
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::assert_matches;

    impl ResolvedRecipe {
        /// `text` as the `dev.yaml` of the box's project.
        pub(crate) fn from_text(bx: &BoxRef, text: &str) -> Self {
            let file = bx.get_project_dir().join("dev.yaml");
            Self {
                bx: bx.clone(),
                source: Source::File(RecipeFile::new(file, text.to_string()).unwrap()),
                manifest_hash: None,
            }
        }

        pub(crate) fn from_applied(bx: &BoxRef) -> Self {
            Self {
                bx: bx.clone(),
                source: Source::Applied,
                manifest_hash: None,
            }
        }
    }

    fn resolve_recipe_path(reference: &str, source_dir: &Path) -> Result<PathBuf> {
        crate::recipe::resolve_recipe_path(Path::new(reference), source_dir)
    }

    fn read_recipe(reference: &str, source_dir: &Path) -> Result<Option<RecipeFile>> {
        super::read_recipe(reference, &Vars::new(), source_dir)
    }

    fn write(dir: &Path, file: &str, text: &str) {
        std::fs::write(dir.join(file), text).unwrap();
    }

    fn finish_setup(dir: &Path, recipe: &str) -> BoxRef {
        let bx = BoxRef::resolve(dir, "dev").unwrap();
        bx.write_finished_setup(recipe);
        bx
    }

    fn file_of(source: Source) -> RecipeFile {
        match source {
            Source::File(file) => file,
            other => panic!("expected the project's recipe, got {other:?}"),
        }
    }

    fn error_of(dir: &Path) -> String {
        format!(
            "{:#}",
            resolve_project_recipe(Some("dev"), dir).expect_err("must not resolve")
        )
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_recipe_reference_errors_escape_terminal_controls() {
        let dir = tempfile::tempdir().unwrap();
        let name = "./bad\x1b]0;title\x07.yaml";
        std::fs::create_dir(dir.path().join(name)).unwrap();
        let error = format!("{:#}", read_recipe(name, dir.path()).unwrap_err());
        assert!(!error.contains(['\x1b', '\x07']), "{error:?}");
    }

    /// Windows permits the C1 control CSI (U+009B) in a filename but rejects ESC before lookup.
    #[test]
    fn missing_recipe_errors_escape_terminal_controls() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            MANIFEST_FILE,
            "boxes:\n  dev: \"./bad\\u009b31m.yaml\"\n",
        );
        let error = error_of(dir.path());
        assert!(error.contains("recipe not found"), "{error:?}");
        assert!(error.contains(r"bad\u{9b}31m.yaml"), "{error:?}");
        assert!(!error.contains('\u{9b}'), "{error:?}");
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

    #[test]
    fn a_bare_yaml_filename_is_a_path_in_a_manifest() {
        let project = tempfile::tempdir().unwrap();
        let p = resolve_recipe_path("ci.yaml", project.path()).unwrap();
        assert_eq!(p, project.path().join("ci.yaml"));
    }

    #[test]
    fn a_recipe_path_names_no_box_for_any_verb() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "ci.yaml", "hw:\n  cpus: 1\n");
        for path in ["ci.yaml", "./ci.yaml", "sub/ci.yaml"] {
            for result in [
                resolve_box(Some(path), dir.path(), Existence::MayBeMissing).map(|_| ()),
                resolve_project_recipe(Some(path), dir.path()).map(|_| ()),
            ] {
                let error = result.unwrap_err().to_string();
                assert!(error.contains("is a recipe file"), "{error}");
            }
        }
    }

    #[test]
    fn an_unnamed_box_is_the_only_one_or_an_error() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let resolve = || resolve_box(None, dir.path(), Existence::MayBeMissing);
        let error = resolve().unwrap_err().to_string();
        assert!(error.starts_with("no box in "), "{error}");
        assert!(error.contains("dev.yaml or a terra.yaml entry"), "{error}");

        write(dir.path(), MANIFEST_FILE, "boxes: {ci: ./ci.yaml}\n");
        assert_eq!(resolve().unwrap().get_name(), "ci");

        finish_setup(dir.path(), "{}");
        let error = resolve().unwrap_err().to_string();
        assert!(error.ends_with("name one: ci, dev"), "{error}");
    }

    #[test]
    fn without_a_manifest_only_the_boxs_own_yaml_file_is_read() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        for other in ["dev.yml", "terra.yml", "other.yaml", "recipe.yaml"] {
            write(dir.path(), other, "hw:\n  cpus: 9\n");
        }
        let error = error_of(dir.path());
        let bx = BoxRef::resolve(dir.path(), "dev").unwrap();
        assert_eq!(
            error,
            format!(
                "no recipe for box 'dev' in {} - it needs dev.yaml or a terra.yaml entry. Then run `{}`",
                dir.path().display(),
                bx.build_box_command("setup")
            )
        );
        finish_setup(dir.path(), "hw: {cpus: 1}");
        write(dir.path(), "dev.yaml", "hw:\n  cpus: 2\n");
        let resolved = resolve_project_recipe(Some("DEV"), dir.path()).unwrap();
        let file = file_of(resolved.source);
        assert_eq!(file.from, dir.path().join("dev.yaml"));
        assert!(file.text.contains("cpus: 2"));
    }

    /// With a manifest only its entries count, and the box's own file beside it is ignored.
    #[test]
    fn with_a_manifest_only_its_entry_is_read() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "dev.yaml", "hw:\n  cpus: 9\n");
        write(dir.path(), "entry.yaml", "hw:\n  cpus: 3\n");
        for manifest in ["boxes: {}\n", "boxes:\n  other: ./entry.yaml\n"] {
            write(dir.path(), MANIFEST_FILE, manifest);
            let error = error_of(dir.path());
            assert!(
                error.contains("an entry such as `dev: ./dev.yaml` in terra.yaml"),
                "{error}"
            );
            assert!(error.contains(&dir.path().display().to_string()), "{error}");
        }
        write(dir.path(), MANIFEST_FILE, "boxes:\n  dev: ./entry.yaml\n");
        finish_setup(dir.path(), "hw:\n  cpus: 1\n");
        let resolved = resolve_project_recipe(Some("dev"), dir.path()).unwrap();
        assert_eq!(file_of(resolved.source).from, dir.path().join("entry.yaml"));
    }

    #[test]
    fn without_a_project_recipe_the_saved_one_is_used() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        finish_setup(dir.path(), "hw:\n  cpus: 1\n");
        for manifest in [None, Some("boxes: {}\n")] {
            if let Some(manifest) = manifest {
                write(dir.path(), MANIFEST_FILE, manifest);
            }
            let resolved = resolve_project_recipe(Some("dev"), dir.path()).unwrap();
            assert_matches!(resolved.source, Source::Applied);
            assert_eq!(resolved.manifest_hash, None);
        }
    }

    #[test]
    fn a_dangling_entry_is_an_error_even_for_a_box_that_is_set_up() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), MANIFEST_FILE, "boxes:\n  dev: ./gone.yaml\n");
        write(dir.path(), "dev.yaml", "hw:\n  cpus: 9\n");
        for is_set_up in [false, true] {
            if is_set_up {
                finish_setup(dir.path(), "hw:\n  cpus: 1\n");
            }
            let error = error_of(dir.path());
            for part in [
                MANIFEST_FILE,
                "box 'dev'",
                "'./gone.yaml'",
                "recipe not found",
            ] {
                assert!(error.contains(part), "{part}: {error}");
            }
            assert!(
                error.contains(&dir.path().join("gone.yaml").display().to_string()),
                "a reference resolves beside the manifest: {error}"
            );
        }
    }

    /// A recipe that is there but cannot be used is never replaced by the saved one.
    #[test]
    fn an_unreadable_or_unparsable_recipe_is_its_own_error() {
        let _home = crate::sys::TestHome::new();
        for manifest in [None, Some("boxes:\n  dev: ./dev.yaml\n")] {
            let dir = tempfile::tempdir().unwrap();
            if let Some(manifest) = manifest {
                write(dir.path(), MANIFEST_FILE, manifest);
            }
            finish_setup(dir.path(), "hw:\n  cpus: 1\n");
            std::fs::create_dir(dir.path().join("dev.yaml")).unwrap();
            let error = error_of(dir.path());
            assert!(error.starts_with("reading "), "{error}");
            std::fs::remove_dir(dir.path().join("dev.yaml")).unwrap();
            write(dir.path(), "dev.yaml", "hw: [\n");
            let error = error_of(dir.path());
            assert!(error.contains("failed to parse"), "{error}");
            let recipe = dir.path().join("dev.yaml");
            std::fs::remove_file(&recipe).unwrap();
            crate::sys::symlink_file(dir.path().join("gone"), &recipe).unwrap();
            let error = error_of(dir.path());
            let problem = match manifest {
                None => "links to a missing file",
                Some(_) => "recipe not found",
            };
            assert!(error.contains(problem), "{error}");
        }
    }

    #[test]
    fn operating_on_a_box_resolves_lexically_unless_the_box_must_exist() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let bx = resolve_box(Some("dev"), dir.path(), Existence::MayBeMissing).unwrap();
        let err = resolve_box(Some("dev"), dir.path(), Existence::MustExist)
            .expect_err("a box nobody set up must not satisfy must_exist")
            .to_string();
        assert_eq!(
            err,
            format!(
                "no box 'dev' in {} - run `{}`",
                dir.path().display(),
                bx.build_box_command("setup")
            )
        );
    }

    #[test]
    fn a_missing_recipe_file_is_not_an_error_by_itself() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_recipe("./nope.yaml", dir.path()).unwrap().is_none());
        write(dir.path(), "here.yaml", "hw:\n  cpus: 1\n");
        let found = read_recipe("./here.yaml", dir.path()).unwrap().unwrap();
        assert_eq!(found.from, dir.path().join("here.yaml"));
        assert!(found.text.contains("cpus: 1"));
    }

    #[test]
    fn both_hashes_cover_the_exact_inputs_read_during_resolution() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let manifest = "boxes:\n  dev: {recipe: ./box.yaml, vars: {cpus: 4}}\n";
        let recipe = "vars: {cpus: 1}\nhw: {cpus: '${{ cpus }}'}\n";
        let manifest_path = dir.path().join("terra.yaml");
        let recipe_path = dir.path().join("box.yaml");
        std::fs::write(&manifest_path, manifest).unwrap();
        std::fs::write(&recipe_path, recipe).unwrap();
        let target = resolve_project_recipe(Some("dev"), dir.path()).unwrap();
        std::fs::write(&manifest_path, "boxes: {}\n").unwrap();
        std::fs::write(&recipe_path, "{}").unwrap();
        let (written, hashes) = target.read_for_review().unwrap();
        assert_eq!(written.hw.cpus, 4);
        assert_eq!(hashes.recipe_hash, hash_file(recipe));
        assert_eq!(hashes.manifest_hash, Some(hash_file(manifest)));
    }

    /// Two boxes share one recipe and differ only by their manifest vars.
    #[test]
    fn manifest_vars_fill_the_recipe_per_box() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::sys::TestHome::new();
        write(
            dir.path(),
            MANIFEST_FILE,
            "boxes:\n  small: ./box.yaml\n  big: {recipe: ./box.yaml, vars: {cpus: 4}}\n",
        );
        write(
            dir.path(),
            "box.yaml",
            "vars: {cpus: 1}\nhw: {cpus: '${{ cpus }}'}\n",
        );
        let cpus = |name| {
            let resolved = resolve_project_recipe(Some(name), dir.path()).unwrap();
            resolved.read_for_review().unwrap().0.hw.cpus
        };
        assert_eq!((cpus("small"), cpus("big")), (1, 4));
    }

    /// A broken or dangling manifest cannot take existing boxes away, and it never lets
    /// `<name>.yaml` stand in for an entry whose vars terra cannot read.
    #[test]
    fn a_broken_manifest_blocks_project_recipes_but_keeps_saved_boxes_available() {
        let _home = crate::sys::TestHome::new();
        for is_dangling in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            if is_dangling {
                crate::sys::symlink_file(dir.path().join("gone"), dir.path().join(MANIFEST_FILE))
                    .unwrap();
            } else {
                write(dir.path(), MANIFEST_FILE, "boxes: [not, a, map\n");
            }
            write(dir.path(), "dev.yaml", "hw:\n  cpus: 9\n");
            let error = error_of(dir.path());
            assert!(error.contains("fix terra.yaml"), "{error}");
            let error = resolve_box(None, dir.path(), Existence::MayBeMissing)
                .unwrap_err()
                .to_string();
            assert!(error.contains("needs an entry"), "{error}");

            finish_setup(dir.path(), "hw:\n  cpus: 1\n");
            assert!(resolve_box(Some("dev"), dir.path(), Existence::MustExist).is_ok());
            assert!(
                resolve_box(None, dir.path(), Existence::MustExist).is_ok(),
                "and by default"
            );
            assert!(error_of(dir.path()).contains("fix terra.yaml"));
        }
    }
}
