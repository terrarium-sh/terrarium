//! How far a box's setup got, and the state `terra ls` reports for it.
use super::{BoxRef, Holder, RECIPE_FILE, ROOTFS_FILE};
use crate::recipe::MountMode;
use crate::recipe::{Components, Hw, Mount, Network, Recipe, Workload};
use anyhow::{Context, Result};
use sha2::{Digest as _, Sha256};
use std::path::{Path, PathBuf};

pub(crate) const SETUP_STAMP: &str = "setup-finished";

/// A field written with the value it has when left out (`cpus: 2`) digests
/// like one left out, and comments or layout do not count; text that is not a
/// recipe digests as its own bytes.
pub(crate) fn digest_parsed_recipe(text: &str) -> Vec<u8> {
    digest_recipe(text, crate::recipe::trim_sudo_commands)
}

/// Hash the recipe fields that determine whether setup can reuse the baked root.
#[must_use]
pub fn digest_setup_boot_inputs(text: &str) -> Vec<u8> {
    digest_recipe(text, clear_run_only_fields)
}

/// Reset what does not shape the root filesystem, so changing it keeps the baked root.
/// `hw.cpus` and `hw.mem_mib` stay because setup can read them, `setup.network`
/// stays because setup runs under it, and volumes stay whole because setup
/// writes into them. A runtime mount's guest path and `workload.workdir` stay
/// because setup creates those directories in the image.
fn clear_run_only_fields(recipe: &mut Recipe) {
    let Recipe {
        hw,
        components,
        volumes: _,
        env: _,
        env_file: _,
        setup: _,
        workload,
    } = recipe;
    let Hw {
        cpus: _,
        mem_mib: _,
        rootfs_mib: _,
        rootfs_readonly,
    } = hw;
    *rootfs_readonly = false;
    *components = Components::default();
    let Workload {
        workdir: _,
        mounts,
        network,
        on_start,
        pre_stop,
        daemons,
        sudo,
        run,
    } = workload;
    for mount in mounts {
        let Mount {
            host,
            guest: _,
            mode,
        } = mount;
        *host = PathBuf::new();
        *mode = MountMode::ReadWrite;
    }
    *network = Network::default();
    sudo.clear();
    *run = None;
    on_start.clear();
    pre_stop.clear();
    daemons.clear();
}

fn digest_recipe(text: &str, prepare: fn(&mut Recipe)) -> Vec<u8> {
    let canonical = crate::recipe::read_recipe_yaml::<Recipe>(text)
        .ok()
        .and_then(|mut recipe| {
            crate::recipe::clear_default_workdirs(&mut recipe);
            prepare(&mut recipe);
            // JSON sorts the keys; see the_recipe_digests_stay_what_earlier_terras_wrote.
            let value = crate::recipe::to_value_without_defaults(&recipe).ok()?;
            serde_json::to_vec(&serde_json::to_value(value).ok()?).ok()
        });
    let digest = match canonical {
        Some(canonical) => Sha256::digest(canonical),
        None => Sha256::digest([UNPARSED_TEXT_DOMAIN, text.as_bytes()].concat()),
    };
    digest.to_vec()
}

/// Keeps the digest of text that is not a recipe from equaling a stamp an
/// older terra wrote as the SHA-256 of the raw text, so a box whose applied
/// recipe this terra cannot read reports `needs_setup`, not `stopped`.
const UNPARSED_TEXT_DOMAIN: &[u8] = b"terra:unparsed-recipe\0";

/// How far a box's setup got. A non-empty setup stamp means the root image
/// finished a bake; its contents are the digest of the applied recipe it is set up for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoxSetupState {
    Missing,
    /// The bake never finished; setup replaces the root.
    Unbaked,
    /// Baked, but set up for another applied recipe; setup rebuilds the root.
    Stale,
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
    /// A root image exists, but is not set up for the applied recipe.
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

fn is_stamp_for(stamp: &[u8], recipe_text: &str) -> bool {
    stamp == digest_setup_boot_inputs(recipe_text)
}

impl BoxRef {
    pub fn get_setup_state(&self) -> Result<BoxSetupState> {
        if !self.dir.join(ROOTFS_FILE).exists() {
            return Ok(BoxSetupState::Missing);
        }
        let stamp = match std::fs::read(self.dir.join(SETUP_STAMP)) {
            Ok(stamp) if !stamp.is_empty() => stamp,
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(error).with_context(|| format!("reading {SETUP_STAMP}"));
            }
            _ => return Ok(BoxSetupState::Unbaked),
        };
        Ok(match self.read_applied_recipe_text() {
            Some(applied) if is_stamp_for(&stamp, &applied) => BoxSetupState::SetUp,
            _ => BoxSetupState::Stale,
        })
    }

    /// Whether the root image was baked for what `text` gives a setup boot;
    /// `Ok(false)` also for a root that never finished baking.
    pub(crate) fn is_root_baked_for(&self, text: &str) -> Result<bool> {
        match std::fs::read(self.dir.join(SETUP_STAMP)) {
            Ok(stamp) => Ok(!stamp.is_empty() && is_stamp_for(&stamp, text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error).with_context(|| format!("reading {SETUP_STAMP}")),
        }
    }

    /// Whether `text` says what the box's applied recipe says.
    pub(crate) fn is_recipe_applied(&self, text: &str) -> bool {
        self.read_applied_recipe_text()
            .is_some_and(|applied| digest_parsed_recipe(text) == digest_parsed_recipe(&applied))
    }

    /// `None` when the applied recipe is missing or unreadable, which matches no stamp.
    fn read_applied_recipe_text(&self) -> Option<String> {
        crate::recipe::read_recipe_text(&self.dir.join(RECIPE_FILE)).ok()
    }

    /// An unreadable stamp reads as not set up, so a boot is refused.
    pub fn is_set_up(&self) -> bool {
        matches!(self.get_setup_state(), Ok(BoxSetupState::SetUp))
    }

    pub fn write_setup_stamp(&self) -> Result<()> {
        use std::io::Write as _;

        let recipe_path = self.dir.join(RECIPE_FILE);
        let recipe = std::fs::read_to_string(&recipe_path)
            .with_context(|| format!("reading {}", recipe_path.display()))?;
        let digest = digest_setup_boot_inputs(&recipe);
        let stamp = self.dir.join(SETUP_STAMP);
        crate::vm::image::staged_write(&stamp, |out| {
            out.write_all(&digest)
                .with_context(|| format!("recording {}", stamp.display()))
        })
    }

    pub fn remove_setup_stamp(&self) -> Result<()> {
        let stamp = self.dir.join(SETUP_STAMP);
        match std::fs::remove_file(&stamp) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(error).with_context(|| format!("removing {}", stamp.display()))
            }
            _ => Ok(()),
        }
    }

    pub fn get_state(&self) -> Result<BoxState> {
        Ok(match self.get_holder()? {
            Holder::Running => BoxState::Running,
            Holder::SettingUp => BoxState::SettingUp,
            // "Stopped" would invite booting a box whose project directory is gone.
            Holder::Free if is_project_dir_gone(&self.project_dir) => BoxState::Gone,
            Holder::Free => match self.get_setup_state()? {
                BoxSetupState::SetUp => BoxState::Stopped,
                BoxSetupState::Unbaked | BoxSetupState::Stale => BoxState::NeedsSetup,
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

    use crate::state::{RECIPE_FILE, resolve_box_ref, wait_until_free};
    use crate::sys::TestHome;
    use std::assert_matches;

    /// A serialization change must not invalidate existing setup stamps.
    #[test]
    fn the_recipe_digests_stay_what_earlier_terras_wrote() {
        let recipe = "
hw: {cpus: 2, mem_mib: 2048, rootfs_mib: 4096, rootfs_readonly: true}
components: {memory_mib: 32}
volumes:
  - {name: data, guest: /data, size_mib: 64}
  - {name: up, rootfs_overlay: true, size_mib: 8, lifetime: boot}
env: {A: one, B: two}
env_file: ./secrets.env
setup:
  run: [apk add git]
  workdir: /src
  mounts: [./deps:/src:ro]
  network:
    enabled: true
    mode: allowlist
    allow: [a.test:443]
    hosts: [{name: db, addr: 10.0.0.5}]
    ports: ['9000:80']
workload:
  workdir: /work
  mounts: [./src:/work:rw]
  network: {mode: unrestricted-public, allow: [b.test], ports: ['3000']}
  on_start: [chown terri /work]
  pre_stop: [sync]
  daemons: [serve]
  sudo: [apk]
  run: npm run dev
";
        let hex = |digest: Vec<u8>| {
            use std::fmt::Write as _;
            let mut out = String::new();
            for byte in digest {
                write!(out, "{byte:02x}").unwrap();
            }
            out
        };
        assert_eq!(
            hex(digest_parsed_recipe(recipe)),
            "9071d8278b16b25229d8719a9b96668f534dd037103384ea3b70b3a8bf5a69f8"
        );
        assert_eq!(
            hex(digest_setup_boot_inputs(recipe)),
            "f0b4f1f692832f582b8f20fdf60afcb6a3b27f287623ae9b1c4bffb34b796a11"
        );
        let without_default_cpus = recipe.replace("cpus: 2, ", "");
        assert_eq!(
            digest_parsed_recipe(&without_default_cpus),
            digest_parsed_recipe(recipe)
        );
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

    /// The applied copy of a recipe filled from vars digests like the same
    /// recipe written by hand, so filling neither rebuilds a box nor shows it as changed.
    #[test]
    fn a_filled_recipe_digests_like_one_written_by_hand() {
        let filled = crate::recipe::vars::render_vars(
            "vars: {n: 3, word: hi}\nhw: {cpus: '${{ n }}'}\nworkload: {run: 'echo ${{ word }}'}\n",
            &crate::recipe::vars::Vars::new(),
        )
        .unwrap();
        for digest in [digest_parsed_recipe, digest_setup_boot_inputs] {
            assert_eq!(
                digest(&filled),
                digest("hw: {cpus: 3}\nworkload: {run: echo hi}\n")
            );
        }
    }

    #[test]
    fn explicit_default_workdirs_keep_the_recipe_and_root() {
        for digest in [digest_parsed_recipe, digest_setup_boot_inputs] {
            for recipe in [
                "setup: {workdir: /}",
                "workload: {workdir: /home/terri}",
                "setup: {workdir: /}\nworkload: {workdir: /home/terri}",
            ] {
                assert_eq!(digest("{}"), digest(recipe), "{recipe}");
            }
        }
    }

    /// Setup commands, their working directory and mounts are setup inputs; a
    /// runtime mount's host and access are not, but its destination is because
    /// setup creates it in the image. A volume's lifetime matters because setup
    /// writes into the volume.
    #[test]
    fn setup_inputs_and_baked_destinations_shape_the_root() {
        let base = "{}";
        for changed in [
            "setup: {run: [echo hi]}",
            "setup: {workdir: /srv}",
            "workload: {workdir: /work}",
            "workload: {mounts: [./a:/work:rw]}",
            "volumes: [{name: v, guest: /v, size_mib: 8, lifetime: boot}]",
        ] {
            assert_ne!(
                digest_setup_boot_inputs(base),
                digest_setup_boot_inputs(changed)
            );
        }

        let setup = digest_setup_boot_inputs("setup: {mounts: [./a:/setup:rw]}");
        assert_ne!(
            setup,
            digest_setup_boot_inputs("setup: {mounts: [./b:/setup:rw]}"),
            "setup mount source shapes the root"
        );
        assert_ne!(
            setup,
            digest_setup_boot_inputs("setup: {mounts: [./a:/setup:ro]}"),
            "setup mount access shapes the root"
        );
        let work = digest_setup_boot_inputs("workload: {mounts: [./a:/work:rw]}");
        assert_eq!(
            work,
            digest_setup_boot_inputs("workload: {mounts: [./b:/work:ro]}"),
            "a runtime mount's source and access do not shape the root"
        );
        assert_ne!(
            work,
            digest_setup_boot_inputs("workload: {mounts: [./a:/data:rw]}")
        );

        assert_eq!(
            digest_setup_boot_inputs("{}"),
            digest_setup_boot_inputs("setup: {}\nworkload: {}\n"),
            "default-equivalent spellings are one recipe"
        );
        assert_eq!(
            digest_setup_boot_inputs("setup: {run: [true]}"),
            digest_setup_boot_inputs("# layout\nsetup:\n  run:\n    - 'true'\n"),
            "formatting is not a change"
        );
    }

    /// An applied recipe this terra cannot parse never matches a stamp an older
    /// terra wrote as the SHA-256 of the raw text, so the box reports
    /// `needs_setup` instead of `stopped` while recipe-dependent operations remain refused.
    #[test]
    fn an_unparseable_recipe_does_not_match_a_legacy_raw_text_stamp() {
        let text = "entrypoint: [sh]\n";
        assert!(yaml_serde::from_str::<Recipe>(text).is_err());
        assert_ne!(
            digest_setup_boot_inputs(text),
            Sha256::digest(text.as_bytes()).to_vec()
        );
        assert_eq!(
            digest_setup_boot_inputs(text),
            digest_setup_boot_inputs(text)
        );
    }

    /// A missing or empty stamp is an unfinished bake, and a stamp for another
    /// applied recipe is a root baked for that recipe; setup replaces both. A
    /// stamp follows the parsed recipe, not its comments, layout or spelled-out
    /// defaults.
    #[test]
    fn the_setup_state_reads_the_image_and_its_stamp() {
        let _home = TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let b = resolve_box_ref(dir.path());
        std::fs::create_dir_all(b.get_dir()).unwrap();
        let stamp = b.get_dir().join(SETUP_STAMP);

        assert_matches!(b.get_setup_state().unwrap(), BoxSetupState::Missing);
        std::fs::write(b.get_dir().join(ROOTFS_FILE), b"image").unwrap();
        assert_matches!(b.get_setup_state().unwrap(), BoxSetupState::Unbaked);
        std::fs::write(&stamp, b"").unwrap();
        assert_matches!(b.get_setup_state().unwrap(), BoxSetupState::Unbaked);
        std::fs::write(b.get_dir().join(RECIPE_FILE), "{}").unwrap();
        b.write_setup_stamp().unwrap();
        assert_matches!(b.get_setup_state().unwrap(), BoxSetupState::SetUp);
        std::fs::write(b.get_dir().join(RECIPE_FILE), "# a comment\n{ }\n").unwrap();
        assert_matches!(b.get_setup_state().unwrap(), BoxSetupState::SetUp);
        std::fs::write(b.get_dir().join(RECIPE_FILE), "hw: {cpus: 5}\n").unwrap();
        assert_matches!(b.get_setup_state().unwrap(), BoxSetupState::Stale);
        assert!(b.is_recipe_applied("# edited\nhw:\n  cpus: 5\n"));
        assert!(!b.is_recipe_applied("hw: {cpus: 3}\n"));
        std::fs::write(b.get_dir().join(RECIPE_FILE), "{}").unwrap();
        let default_cpus = Recipe::default().hw.cpus;
        assert!(b.is_recipe_applied(&format!("hw: {{cpus: {default_cpus}}}\n")));
        b.write_setup_stamp().unwrap();
        std::fs::remove_file(b.get_dir().join(RECIPE_FILE)).unwrap();
        assert_matches!(
            b.get_setup_state().unwrap(),
            BoxSetupState::Stale,
            "a missing applied recipe read as the empty recipe the stamp was baked for"
        );
        assert!(!b.is_recipe_applied("{}"));
        std::fs::remove_file(&stamp).unwrap();
        std::fs::create_dir(&stamp).unwrap();
        assert!(
            b.get_setup_state().is_err(),
            "an unreadable stamp read as unbaked"
        );
        assert!(!b.is_set_up());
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
        let marked = BoxRef::mark_setting_up(&lock).unwrap();
        assert_matches!(b.get_state().unwrap(), BoxState::SettingUp);
        assert_eq!(b.get_state().unwrap().to_string(), "setting_up");
        drop(marked);
        drop(lock);

        // A working tree that is gone outranks the filesystem still being there.
        drop(dir);
        wait_until_free(&b);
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
