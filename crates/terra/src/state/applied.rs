//! A box's applied recipe: the recipe it was set up from, and the host paths that recipe was approved for.

use super::BoxRef;
use crate::recipe::{Recipe, mount_host_paths, read_recipe_text};
use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// The one user-authored file in a box's state dir.
pub const RECIPE_FILE: &str = "recipe.yaml";

pub const PINNED_PATHS_FILE: &str = "pinned-paths.yaml";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct PinnedPaths {
    /// `None` when no setup approval is recorded on this host: an imported box, or pins rewritten after loss.
    #[serde(default)]
    pub(crate) setup_mounts: Option<Vec<PathBuf>>,
    pub(crate) mounts: Vec<PathBuf>,
    pub(crate) env_file: Option<PathBuf>,
}

impl PinnedPaths {
    pub(crate) fn new(recipe: &Recipe, setup_mounts: Option<Vec<PathBuf>>) -> Self {
        Self {
            setup_mounts,
            mounts: mount_host_paths(&recipe.workload.mounts).cloned().collect(),
            env_file: recipe.env_file.clone(),
        }
    }

    pub(crate) fn for_setup(recipe: &Recipe) -> Self {
        Self::new(
            recipe,
            Some(mount_host_paths(&recipe.setup.mounts).cloned().collect()),
        )
    }

    pub(crate) fn for_kept_root(recipe: &Recipe, existing: Option<&Self>) -> Self {
        let setup_mounts = existing.and_then(|pins| pins.setup_mounts.clone());
        Self::new(recipe, setup_mounts)
    }

    fn matches_workload(&self, recipe: &Recipe) -> bool {
        self.env_file == recipe.env_file
            && mount_host_paths(&recipe.workload.mounts).eq(&self.mounts)
    }
}

impl BoxRef {
    pub(crate) fn has_applied_recipe(&self) -> bool {
        self.get_dir().join(RECIPE_FILE).exists()
    }

    pub(crate) fn load_applied_recipe(&self) -> Result<Recipe> {
        crate::recipe::load_path(&self.get_dir().join(RECIPE_FILE), self.get_project_dir())
            .with_context(|| self.applied_recipe_context())
    }

    pub(crate) fn applied_recipe_context(&self) -> String {
        let manifest = crate::recipe::load_manifest_or_warn(self.get_project_dir());
        let setup = crate::recipe::resolve::describe_setup(
            self.get_name(),
            "<recipe-path>",
            manifest.as_ref(),
        );
        format!("reading {self}'s applied recipe; update the source recipe, then {setup}")
    }

    pub(crate) fn load_pinned_paths(&self) -> Result<Option<PinnedPaths>> {
        let path = self.get_dir().join(PINNED_PATHS_FILE);
        match read_recipe_text(&path) {
            Ok(text) => yaml_serde::from_str(&text)
                .map(Some)
                .with_context(|| format!("reading {}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub(crate) fn verify_workload_pins(&self, recipe: &Recipe) -> Result<()> {
        let pinned = self.load_pinned_paths()?.with_context(|| {
            format!(
                "{PINNED_PATHS_FILE} is missing - run `terra {} setup` to approve the host paths",
                self.get_name()
            )
        })?;
        anyhow::ensure!(
            pinned.matches_workload(recipe),
            "a share or env_file moved since the last setup - run `terra {} setup` again",
            self.get_name()
        );
        Ok(())
    }
}

/// Write the applied recipe files that change into `dir`, and name them.
pub(crate) fn write_applied_recipe(
    dir: &Path,
    recipe: Option<&str>,
    pinned_paths: Option<&PinnedPaths>,
) -> Result<Vec<&'static str>> {
    let mut written = Vec::new();
    if let Some(text) = recipe {
        let path = dir.join(RECIPE_FILE);
        crate::vm::image::staged_write(&path, |out| {
            out.write_all(text.as_bytes())
                .with_context(|| format!("recording {}", path.display()))
        })?;
        written.push(RECIPE_FILE);
    }
    if let Some(paths) = pinned_paths {
        let path = dir.join(PINNED_PATHS_FILE);
        crate::vm::image::staged_write(&path, |out| {
            yaml_serde::to_writer(&mut *out, paths).context("serializing pinned paths")
        })?;
        written.push(PINNED_PATHS_FILE);
    }
    Ok(written)
}
