//! Reading a box's recipe, with its host paths resolved.

use super::resolve::{FileHashes, RecipeFile, ResolvedRecipe, Source};
use super::{Recipe, hash_file, merge_env_file, resolve_env_file, resolve_host_paths};
use crate::policy::mount;
use crate::state::BoxRef;
use anyhow::Result;
use std::path::PathBuf;

pub(crate) struct LoadedRecipe {
    pub(crate) bx: BoxRef,
    pub(crate) written: Recipe,
    pub(crate) hashes: FileHashes,
    pub(crate) file: Option<ExternalRecipeFile>,
}

pub(crate) struct ExternalRecipeFile {
    pub(crate) from: PathBuf,
    pub(crate) text: String,
}

impl ResolvedRecipe {
    pub(crate) fn load(self) -> Result<LoadedRecipe> {
        let Self {
            bx,
            source,
            manifest_hash,
        } = self;
        let (written, recipe_hash, file) = match source {
            Source::Applied => {
                let applied = bx.read_applied_recipe_file()?;
                (applied.recipe, hash_file(&applied.text), None)
            }
            Source::File(file) | Source::Artifact(file) => {
                let RecipeFile {
                    from,
                    text,
                    raw_hash,
                    recipe,
                } = file;
                (recipe, raw_hash, Some(ExternalRecipeFile { from, text }))
            }
        };
        Ok(LoadedRecipe {
            bx,
            written,
            hashes: FileHashes {
                recipe_hash,
                manifest_hash,
            },
            file,
        })
    }
}

impl LoadedRecipe {
    /// With no external file, `written` already contains the applied recipe.
    pub(crate) fn read_applied_recipe_if_external(&self) -> Result<Option<Recipe>> {
        self.file
            .as_ref()
            .map(|_| self.bx.read_applied_recipe())
            .transpose()
    }
}

impl BoxRef {
    /// The recipe a boot runs: its host paths are the approved ones and its `env_file` is merged.
    pub(crate) fn load_applied_recipe(&self) -> Result<Recipe> {
        let mut recipe = self.resolve_applied_paths(self.read_applied_recipe()?)?;
        merge_env_file(&mut recipe)?;
        Ok(recipe)
    }

    pub(crate) fn resolve_applied_paths(&self, written: Recipe) -> Result<Recipe> {
        let recipe = self.resolve_workload_paths(written)?;
        self.verify_workload_pins(&recipe)?;
        Ok(recipe)
    }

    pub(crate) fn resolve_workload_paths(&self, written: Recipe) -> Result<Recipe> {
        self.ensure_sockets_fit()?;
        crate::sys::validate_host_root()?;
        let mut recipe = resolve_host_paths(written, self.get_project_dir())?;
        mount::resolve_workload_mounts(&mut recipe, self)?;
        resolve_env_file(&mut recipe)?;
        Ok(recipe)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state;

    /// Every setup asks about its sources again, but normal boots need only
    /// the workload sources and must still refuse a changed workload target.
    #[test]
    fn workload_loading_ignores_removed_or_retargeted_setup_sources() {
        let _home = crate::sys::TestHome::new();
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path().join("project");
        let setup_source = directory.path().join("setup");
        let workload_source = directory.path().join("workload");
        let replacement = directory.path().join("replacement");
        for path in [&project, &setup_source, &workload_source, &replacement] {
            std::fs::create_dir(path).unwrap();
        }
        crate::sys::symlink_dir(&setup_source, project.join("setup")).unwrap();
        crate::sys::symlink_dir(&workload_source, project.join("workload")).unwrap();
        let bx = BoxRef::resolve(&project, "dev").unwrap();
        std::fs::create_dir_all(bx.get_dir()).unwrap();
        let text = "setup: {network: {enabled: false}, mounts: [./setup:/setup:rw]}\n\
                    workload: {network: {enabled: false}, mounts: [./workload:/work:rw]}\n";
        std::fs::write(bx.get_dir().join(state::RECIPE_FILE), text).unwrap();
        let approve_build = || {
            let target = ResolvedRecipe::from_applied(&bx);
            crate::approval::tests::approve_setup(target, true, false)
        };
        approve_build().unwrap().apply(&[]).unwrap();

        crate::sys::remove_directory_symlink(project.join("setup")).unwrap();
        std::fs::remove_dir(&setup_source).unwrap();
        bx.load_applied_recipe().unwrap();
        assert_eq!(
            crate::cmd::show::run(&crate::cli::ShowArgs::default(), Some("dev"), &project,)
                .unwrap(),
            std::process::ExitCode::SUCCESS
        );
        assert!(approve_build().is_err());

        crate::sys::symlink_dir(&replacement, project.join("setup")).unwrap();
        let workload_recipe = bx.load_applied_recipe().unwrap();
        assert_eq!(workload_recipe.setup.mounts[0].host, project.join("setup"));
        assert_eq!(
            approve_build().unwrap().recipe.setup.mounts[0].host,
            std::fs::canonicalize(&replacement).unwrap()
        );

        crate::sys::remove_directory_symlink(project.join("workload")).unwrap();
        crate::sys::symlink_dir(&replacement, project.join("workload")).unwrap();
        let error = bx.load_applied_recipe().unwrap_err();
        assert!(error.to_string().contains("moved since the last approval"));
    }

    /// What is compared, reviewed and hashed is one version of the saved recipe, even for
    /// `show --diff`, which takes no lock.
    #[test]
    #[cfg(target_os = "linux")]
    fn comparing_with_the_saved_recipe_opens_it_once() {
        use rustix::fs::inotify;

        let _home = crate::sys::TestHome::new();
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path();
        let bx = crate::cmd::setup::tests::set_up_box(project, "hw: {cpus: 1}\n");
        let watch = inotify::init(inotify::CreateFlags::NONBLOCK).unwrap();
        // Two opens in a row would be reported as one, so the closes between them are watched too.
        let flags = inotify::WatchFlags::OPEN | inotify::WatchFlags::CLOSE_NOWRITE;
        inotify::add_watch(&watch, bx.get_dir().join(state::RECIPE_FILE), flags).unwrap();
        let count_opens = || {
            let mut buffer = [std::mem::MaybeUninit::uninit(); 4096];
            let mut events = inotify::Reader::new(&watch, &mut buffer);
            std::iter::from_fn(|| events.next().ok().map(|event| event.events()))
                .filter(|events| events.contains(inotify::ReadFlags::OPEN))
                .count()
        };

        let show_diff = crate::cli::ShowArgs {
            diff: true,
            ..Default::default()
        };
        let no_trust = crate::cli::TrustArgs::default();
        for has_project_recipe in [true, false] {
            if !has_project_recipe {
                std::fs::remove_file(project.join("dev.yaml")).unwrap();
            }
            let shown = crate::cmd::show::run(&show_diff, Some("dev"), project);
            assert_eq!(shown.unwrap(), std::process::ExitCode::SUCCESS);
            assert_eq!(count_opens(), 1, "show --diff, {has_project_recipe}");
            let updated = crate::cmd::reconfigure::run(&no_trust, Some("dev"), project, false);
            assert_eq!(updated.unwrap(), std::process::ExitCode::SUCCESS);
            assert_eq!(count_opens(), 1, "reconfigure, {has_project_recipe}");
        }
    }
}
