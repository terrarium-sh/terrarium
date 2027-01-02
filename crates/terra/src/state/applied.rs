//! A box's applied recipe: the recipe it was set up from, and the host paths that recipe was approved for.

use super::BoxRef;
use crate::recipe::{Recipe, parse_recipe, read_recipe_text};
use crate::render::escape_printable_path;
use crate::staging::{StagedFile, stage_file};
use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use std::io::Write as _;
use std::path::PathBuf;

/// The one user-authored file in a box's state dir.
pub const RECIPE_FILE: &str = "recipe.yaml";

pub const PINNED_PATHS_FILE: &str = "pinned-paths.yaml";

pub(crate) struct AppliedRecipeFile {
    pub(crate) text: String,
    pub(crate) recipe: Recipe,
}

/// The host paths a boot shares. Setup mounts are not here: every setup asks about them again.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct PinnedPaths {
    pub(crate) mounts: Vec<PathBuf>,
    pub(crate) env_file: Option<PathBuf>,
}

impl PinnedPaths {
    /// `recipe` must have its workload paths resolved.
    pub(crate) fn new(recipe: &Recipe) -> Self {
        Self {
            mounts: recipe
                .workload
                .mounts
                .iter()
                .map(|mount| mount.host.clone())
                .collect(),
            env_file: recipe.env_file.clone(),
        }
    }
}

impl BoxRef {
    pub(crate) fn has_applied_recipe(&self) -> bool {
        self.get_dir().join(RECIPE_FILE).exists()
    }

    pub(crate) fn read_applied_recipe(&self) -> Result<Recipe> {
        self.read_applied_recipe_file()
            .map(|file| file.recipe)
            .with_context(|| format!("reading {self}'s applied recipe"))
    }

    pub(crate) fn read_applied_recipe_file(&self) -> Result<AppliedRecipeFile> {
        let path = self.get_dir().join(RECIPE_FILE);
        let text = read_recipe_text(&path)
            .with_context(|| format!("reading {}", escape_printable_path(&path)))?;
        let recipe = parse_recipe(&text, &path)?;
        Ok(AppliedRecipeFile { text, recipe })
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
                "{PINNED_PATHS_FILE} is missing - run `{}` to approve the host paths",
                self.build_box_command("reconfigure")
            )
        })?;
        anyhow::ensure!(
            pinned == PinnedPaths::new(recipe),
            "a share or env_file moved since the last approval - run `{}` to approve it",
            self.build_box_command("reconfigure")
        );
        Ok(())
    }

    pub(crate) fn stage_applied_recipe(
        &self,
        recipe: Option<&str>,
        pinned_paths: Option<&PinnedPaths>,
    ) -> Result<Vec<StagedFile>> {
        let recipe = recipe.map(|text| {
            stage_file(&self.get_dir().join(RECIPE_FILE), |out| {
                out.write_all(text.as_bytes())
                    .context("recording the recipe")
            })
        });
        let pinned_paths = pinned_paths.map(|paths| {
            stage_file(&self.get_dir().join(PINNED_PATHS_FILE), |out| {
                yaml_serde::to_writer(out, paths).context("serializing pinned paths")
            })
        });
        recipe.into_iter().chain(pinned_paths).collect()
    }
}
