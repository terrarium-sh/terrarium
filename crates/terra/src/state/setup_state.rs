//! How far a box's setup got, and the state `terra ls` reports for it.
use super::{BoxRef, Holder, RECIPE_FILE, ROOTFS_FILE};
use crate::recipe::{self, Mount, Recipe, Setup, Volume, VolumeLifetime, Workload};
use crate::vm::image::ImageGrowth;
use anyhow::{Context, Result};
use std::path::Path;

pub(crate) const SETUP_STAMP: &str = "setup-finished";

fn parse_normalized_recipe(text: &str) -> Result<Recipe> {
    let mut recipe = recipe::read_recipe_yaml(text)?;
    recipe::normalize_guest_settings(&mut recipe)?;
    Ok(recipe)
}

fn list_changed_setup_inputs(applied: &Recipe, wanted: &Recipe) -> Vec<&'static str> {
    let Recipe {
        hw: _,
        components: _,
        volumes,
        env,
        env_file,
        setup:
            Setup {
                run,
                workdir: setup_workdir,
                mounts: setup_mounts,
                network,
            },
        workload:
            Workload {
                workdir,
                mounts,
                network: _,
                on_start: _,
                pre_stop: _,
                daemons: _,
                sudo: _,
                run: _,
            },
    } = applied;
    [
        ("`setup.run`", *run != wanted.setup.run),
        ("`setup.workdir`", *setup_workdir != wanted.setup.workdir),
        ("`setup.mounts`", *setup_mounts != wanted.setup.mounts),
        ("`setup.network`", *network != wanted.setup.network),
        ("`env`", *env != wanted.env),
        ("`env_file`", *env_file != wanted.env_file),
        ("`workload.workdir`", *workdir != wanted.workload.workdir),
        (
            "`workload.mounts` guest paths",
            !list_guest_paths(mounts).eq(list_guest_paths(&wanted.workload.mounts)),
        ),
        (
            "`volumes`",
            !list_volumes_without_sizes(volumes).eq(list_volumes_without_sizes(&wanted.volumes)),
        ),
    ]
    .into_iter()
    .filter_map(|(input, is_changed)| is_changed.then_some(input))
    .collect()
}

fn list_guest_paths(mounts: &[Mount]) -> impl Iterator<Item = &Path> {
    mounts.iter().map(|mount| mount.guest.as_path())
}

fn list_volumes_without_sizes(volumes: &[Volume]) -> impl Iterator<Item = impl PartialEq> {
    volumes.iter().map(
        |Volume {
             name,
             guest,
             rootfs_overlay,
             size_mib: _,
             lifetime,
         }| (name, guest, rootfs_overlay, lifetime),
    )
}

/// How far a box's setup got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoxSetupState {
    Missing,
    /// The last setup did not finish; the next one builds a new root.
    NeedsSetup,
    SetUp,
}

/// Whether a box has a guest filesystem, and whether a terra is holding it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
#[value(rename_all = "snake_case")]
pub enum BoxState {
    Running,
    SettingUp,
    Stopped,
    /// A root image exists, but its setup did not finish.
    NeedsSetup,
    NotCreated,
    /// State remains, but the project directory is gone.
    Gone,
}

impl std::fmt::Display for BoxState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `pad`, not `write_str`: only `pad` honors the width the listing
        // asks for.
        f.pad(match self {
            BoxState::Running => "running",
            BoxState::SettingUp => "setting_up",
            BoxState::Stopped => "stopped",
            BoxState::NeedsSetup => "needs_setup",
            BoxState::NotCreated => "not_created",
            BoxState::Gone => "gone",
        })
    }
}

impl BoxRef {
    pub fn get_setup_state(&self) -> Result<BoxSetupState> {
        let root = self.dir.join(ROOTFS_FILE);
        if !root
            .try_exists()
            .with_context(|| format!("checking {}", root.display()))?
        {
            return Ok(BoxSetupState::Missing);
        }
        let stamp = self.dir.join(SETUP_STAMP);
        let is_finished = stamp
            .try_exists()
            .with_context(|| format!("checking {}", stamp.display()))?;
        Ok(if is_finished {
            BoxSetupState::SetUp
        } else {
            BoxSetupState::NeedsSetup
        })
    }

    pub(crate) fn plan_box_volume_growth(&self, volumes: &[Volume]) -> Result<Vec<ImageGrowth>> {
        let mut growth = Vec::new();
        for volume in volumes {
            if volume.lifetime.survives_a_setup() {
                growth.extend(ImageGrowth::plan_volume(
                    self,
                    volume,
                    "choose a new volume name",
                )?);
            }
        }
        Ok(growth)
    }

    pub(crate) fn plan_reconfigure(
        &self,
        wanted: &Recipe,
        command: &str,
    ) -> Result<Vec<ImageGrowth>> {
        let run_setup = format!("run `{command} setup`");
        let applied = self.read_normalized_recipe()?;
        let mut growth = self.plan_box_volume_growth(&wanted.volumes)?;
        let changed_inputs = list_changed_setup_inputs(&applied, wanted);
        anyhow::ensure!(
            changed_inputs.is_empty(),
            "{} changed - {run_setup} to rebuild the root",
            changed_inputs.join(", ")
        );
        let recreate = format!("{run_setup} to recreate it");
        let root = self.dir.join(ROOTFS_FILE);
        growth.extend(ImageGrowth::plan(
            root,
            "`hw.rootfs_mib`",
            wanted.hw.rootfs_mib,
            &recreate,
        )?);
        for volume in &wanted.volumes {
            if volume.lifetime == VolumeLifetime::Setup {
                growth.extend(ImageGrowth::plan_volume(self, volume, &recreate)?);
            }
        }
        Ok(growth)
    }

    /// `Ok(None)` when `text` is the applied recipe.
    pub(crate) fn describe_how_to_apply(
        &self,
        text: &str,
        command: &str,
    ) -> Result<Option<String>> {
        let wanted = parse_normalized_recipe(text)?;
        if self.read_normalized_recipe()? == wanted {
            return Ok(None);
        }
        recipe::validate(&wanted)?;
        Ok(Some(if !self.is_set_up() {
            format!("Run `{command} setup` to apply the change")
        } else if let Err(refusal) = self.plan_reconfigure(&wanted, command) {
            format!("{refusal:#}")
        } else {
            format!("Run `{command} reconfigure` to apply the change in place")
        }))
    }

    pub(crate) fn matches_applied_recipe(&self, written: &Recipe) -> bool {
        self.read_normalized_recipe()
            .is_ok_and(|applied| applied == *written)
    }

    fn read_normalized_recipe(&self) -> Result<Recipe> {
        recipe::read_recipe_text(&self.dir.join(RECIPE_FILE))
            .map_err(anyhow::Error::from)
            .and_then(|text| parse_normalized_recipe(&text))
            .with_context(|| format!("reading {self}'s applied recipe"))
    }

    pub fn is_set_up(&self) -> bool {
        matches!(self.get_setup_state(), Ok(BoxSetupState::SetUp))
    }

    pub fn write_setup_stamp(&self) -> Result<()> {
        crate::vm::image::staged_write(&self.dir.join(SETUP_STAMP), |_| Ok(()))
    }

    pub fn remove_setup_stamp(&self) -> Result<()> {
        let stamp = self.dir.join(SETUP_STAMP);
        crate::sys::remove_file_if_present(&stamp)
            .with_context(|| format!("removing {}", stamp.display()))
    }

    pub fn get_state(&self) -> Result<BoxState> {
        Ok(match self.get_holder()? {
            Holder::Running => BoxState::Running,
            Holder::SettingUp => BoxState::SettingUp,
            // "Stopped" would invite booting a box whose project directory is gone.
            Holder::Free if is_project_dir_gone(&self.project_dir) => BoxState::Gone,
            Holder::Free => match self.get_setup_state()? {
                BoxSetupState::SetUp => BoxState::Stopped,
                BoxSetupState::NeedsSetup => BoxState::NeedsSetup,
                BoxSetupState::Missing => BoxState::NotCreated,
            },
        })
    }
}

pub(crate) fn is_project_dir_gone(project_dir: &Path) -> bool {
    match std::fs::metadata(project_dir) {
        Ok(metadata) => !metadata.is_dir(),
        Err(error) => matches!(
            error.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{RECIPE_FILE, resolve_box_ref};
    use crate::sys::TestHome;
    use std::assert_matches;
    use std::time::{Duration, Instant};

    impl BoxRef {
        pub(crate) fn is_recipe_applied(&self, text: &str) -> bool {
            self.matches_applied_recipe(&normalize(text))
        }
    }

    fn normalize(text: &str) -> Recipe {
        parse_normalized_recipe(text).unwrap()
    }

    fn needs_new_root(baked: &str, wanted: &str) -> bool {
        !list_changed_setup_inputs(&normalize(baked), &normalize(wanted)).is_empty()
    }

    /// Every state is one word. `terra ls --tsv` is read by scripts that split
    /// on whitespace, where a state spelled `not created` shifts every field
    /// after it - and the human listing shares this spelling, so neither can
    /// drift from what the other promises.
    #[test]
    fn every_box_state_is_a_single_word() {
        use clap::ValueEnum as _;
        for state in BoxState::value_variants() {
            let word = state.to_string();
            assert_ne!(word, "");
            assert!(
                !word.chars().any(char::is_whitespace),
                "{word:?} is not a single word"
            );
        }
    }

    #[test]
    fn box_state_serializes_to_snake_case() {
        assert_eq!(
            serde_json::to_string(&BoxState::Running).unwrap(),
            "\"running\""
        );
        assert_eq!(
            serde_json::to_string(&BoxState::SettingUp).unwrap(),
            "\"setting_up\""
        );
        assert_eq!(
            serde_json::to_string(&BoxState::Stopped).unwrap(),
            "\"stopped\""
        );
        assert_eq!(
            serde_json::to_string(&BoxState::NotCreated).unwrap(),
            "\"not_created\""
        );
        assert_eq!(
            serde_json::to_string(&BoxState::NeedsSetup).unwrap(),
            "\"needs_setup\""
        );
        assert_eq!(serde_json::to_string(&BoxState::Gone).unwrap(), "\"gone\"");
    }

    /// The applied copy of a recipe filled from vars equals the same
    /// recipe written by hand, so filling neither rebuilds a box nor shows it as changed.
    #[test]
    fn a_filled_recipe_equals_one_written_by_hand() {
        let filled = crate::recipe::vars::render_vars(
            "vars: {n: 3, word: hi}\nhw: {cpus: '${{ n }}'}\nworkload: {run: 'echo ${{ word }}'}\n",
            &crate::recipe::vars::Vars::new(),
        )
        .unwrap();
        assert_eq!(
            normalize(&filled),
            normalize("hw: {cpus: 3}\nworkload: {run: echo hi}\n")
        );
    }

    #[test]
    fn explicit_default_workdirs_keep_the_recipe_and_root() {
        for recipe in [
            "setup: {workdir: /}",
            "workload: {workdir: /home/terri}",
            "setup: {workdir: /}\nworkload: {workdir: /home/terri}",
        ] {
            assert_eq!(normalize("{}"), normalize(recipe), "{recipe}");
        }
    }

    /// Setup commands, their working directory and mounts are setup inputs; a
    /// runtime mount's host and access are not, but its destination is because
    /// setup creates it in the image. A volume's lifetime matters because setup
    /// writes into the volume; its size does not, because an image grows in place.
    #[test]
    fn setup_inputs_and_baked_destinations_shape_the_root() {
        for changed in [
            "setup: {run: [echo hi]}",
            "setup: {workdir: /srv}",
            "workload: {workdir: /work}",
            "workload: {mounts: [./a:/work:rw]}",
            "volumes: [{name: v, guest: /v, size_mib: 8, lifetime: boot}]",
        ] {
            assert!(needs_new_root("{}", changed), "{changed}");
        }

        let setup = "setup: {mounts: [./a:/setup:rw]}";
        assert!(needs_new_root(setup, "setup: {mounts: [./b:/setup:rw]}"));
        assert!(needs_new_root(setup, "setup: {mounts: [./a:/setup:ro]}"));
        let work = "workload: {mounts: [./a:/work:rw]}";
        assert!(!needs_new_root(work, "workload: {mounts: [./b:/work:ro]}"));
        assert!(needs_new_root(work, "workload: {mounts: [./a:/data:rw]}"));

        let volume = "volumes: [{name: v, guest: /v, size_mib: 8}]";
        for size_mib in [1, 16] {
            let resized = volume.replace('8', &size_mib.to_string());
            assert!(!needs_new_root(volume, &resized), "{resized}");
        }
        assert!(needs_new_root(volume, &volume.replace("/v", "/w")));
        let recreated = volume.replace("8}", "8, lifetime: setup}");
        assert!(needs_new_root(volume, &recreated));

        for (baked, same) in [
            ("{}", "setup: {}\nworkload: {}\n"),
            (
                "setup: {run: [true]}",
                "# layout\nsetup:\n  run:\n    - 'true'\n",
            ),
            (work, "workload: {mounts: ['./a:/srv/../work/:rw']}"),
        ] {
            assert!(!needs_new_root(baked, same), "{same}");
        }
    }

    /// Replacing a finished root requires approval even if its recipe was edited or lost.
    #[test]
    fn the_setup_state_reads_the_image_and_its_stamp() {
        let _home = TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let b = resolve_box_ref(dir.path());
        std::fs::create_dir_all(b.get_dir()).unwrap();
        let recipe = b.get_dir().join(RECIPE_FILE);

        assert_matches!(b.get_setup_state().unwrap(), BoxSetupState::Missing);
        b.write_setup_stamp().unwrap();
        assert_matches!(b.get_setup_state().unwrap(), BoxSetupState::Missing);
        std::fs::write(b.get_dir().join(ROOTFS_FILE), b"image").unwrap();
        assert_matches!(b.get_setup_state().unwrap(), BoxSetupState::SetUp);
        b.remove_setup_stamp().unwrap();
        assert_matches!(b.get_setup_state().unwrap(), BoxSetupState::NeedsSetup);
        assert!(!b.is_set_up());

        b.write_setup_stamp().unwrap();
        assert!(!b.is_recipe_applied("{}"), "a missing recipe is no recipe");
        std::fs::write(&recipe, "env: {A: one}\n").unwrap();
        assert!(b.is_recipe_applied("# edited\nenv:\n  A: one\n"));
        assert!(!b.is_recipe_applied("env: {A: two}\n"));
        std::fs::write(&recipe, "{}").unwrap();
        let default_cpus = Recipe::default().hw.cpus;
        assert!(b.is_recipe_applied(&format!("hw: {{cpus: {default_cpus}}}\n")));
        assert!(b.is_set_up());
    }

    /// With nothing to compare against, `reconfigure` cannot tell what changed.
    #[test]
    fn an_unreadable_applied_recipe_is_not_reconfigured() {
        let _home = TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let b = resolve_box_ref(dir.path());
        std::fs::create_dir_all(b.get_dir()).unwrap();
        std::fs::write(b.get_dir().join(ROOTFS_FILE), b"").unwrap();
        b.write_setup_stamp().unwrap();
        for recipe in [None, Some("hw: [")] {
            if let Some(text) = recipe {
                std::fs::write(b.get_dir().join(RECIPE_FILE), text).unwrap();
            }
            let Err(error) = b.plan_reconfigure(&Recipe::default(), "terra dev") else {
                panic!("{recipe:?} was reconfigured")
            };
            assert!(error.to_string().contains("applied recipe"), "{error:#}");
            assert!(b.describe_how_to_apply("{}", "terra dev").is_err());
        }
    }

    /// Every state a caller can meet is one of [`Holder`]'s, and only a box
    /// nobody holds falls through to what is on disk. `terra ls` reported a box
    /// mid-`terra setup` as plain `running`, which reads as a box there is
    /// something to talk to in.
    #[test]
    fn a_box_being_set_up_is_its_own_state_not_running() {
        let _home = TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let b = resolve_box_ref(dir.path());
        std::fs::create_dir_all(b.get_dir()).unwrap();

        assert_matches!(b.get_state().unwrap(), BoxState::NotCreated);
        std::fs::write(b.get_dir().join(ROOTFS_FILE), b"image").unwrap();
        // An image setup's VM never finished is not a box a boot accepts.
        assert_matches!(b.get_state().unwrap(), BoxState::NeedsSetup);
        std::fs::write(b.get_dir().join(RECIPE_FILE), "{}").unwrap();
        b.write_setup_stamp().unwrap();
        assert_matches!(b.get_state().unwrap(), BoxState::Stopped);

        let lock = b.lock_run().unwrap();
        assert_matches!(b.get_state().unwrap(), BoxState::Running);
        BoxRef::mark_setting_up(&lock).unwrap();
        assert_matches!(b.get_state().unwrap(), BoxState::SettingUp);
        assert_eq!(b.get_state().unwrap().to_string(), "setting_up");
        drop(lock);

        // A working tree that is gone outranks the filesystem still being there.
        drop(dir);
        assert!(
            b.wait_until_free(Instant::now() + Duration::from_secs(5))
                .unwrap()
        );
        assert_matches!(
            b.get_state().unwrap(),
            BoxState::Gone,
            "state was {} (holder {:?})",
            b.get_state().unwrap(),
            b.get_holder().unwrap()
        );
    }

    /// A project directory behind a parent terra cannot search is still there,
    /// so `prune` must not take its boxes and locking must not refuse them -
    /// a box prune keeps but no command can lock would be stuck. Root searches
    /// any directory, so the test proves nothing there.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_project_dir_is_not_gone() {
        use std::os::unix::fs::PermissionsExt as _;
        if crate::sys::is_host_root() {
            return;
        }
        let _home = TestHome::new();
        let parent = tempfile::tempdir().unwrap();
        let project = parent.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let b = resolve_box_ref(&project);
        std::fs::create_dir_all(b.get_dir()).unwrap();
        std::fs::set_permissions(parent.path(), std::fs::Permissions::from_mode(0o000)).unwrap();
        let state = b.get_state();
        let is_lockable = b.ensure_project_dir_exists().is_ok();
        std::fs::set_permissions(parent.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_ne!(state.unwrap(), BoxState::Gone);
        assert!(is_lockable);
    }

    /// A file where the project directory was is gone too: no box can boot from it.
    #[test]
    fn a_file_in_place_of_the_project_dir_is_gone() {
        let _home = TestHome::new();
        let parent = tempfile::tempdir().unwrap();
        let project = parent.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let b = resolve_box_ref(&project);
        std::fs::create_dir_all(b.get_dir()).unwrap();
        std::fs::remove_dir(&project).unwrap();
        std::fs::write(&project, "").unwrap();
        assert_eq!(b.get_state().unwrap(), BoxState::Gone);
    }
}
