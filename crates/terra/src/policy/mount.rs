//! What a recipe may share with the sandbox.

use crate::recipe::MountMode;
use crate::recipe::{Mount, Recipe};
use crate::state;
use crate::state::BoxRef;
use anyhow::{Context as _, Result};
use std::path::{Component, Path, PathBuf};

use crate::sys::canonicalize_existing_prefix;

/// A protected path terra could not determine is left out of the guards, not
/// an error: an unset `$HOME` names no directory to protect.
fn find_existing_prefix<E>(path: Result<PathBuf, E>) -> Option<PathBuf> {
    path.ok().map(|p| canonicalize_existing_prefix(&p))
}

/// Refuse a mount that overlaps terra's own state or binary: a mount
/// containing `~/.terra` is a sandbox that can rewrite its own next boot.
/// Sharing the project directory itself is fine.
fn validate_mounts_against_terra_paths(mounts: &[Mount], bx: &BoxRef) -> Result<()> {
    struct Protected {
        path: PathBuf,
        what_shared: &'static str,
        refuse_even_readonly: bool,
    }

    let protected = [
        Some(Protected {
            path: canonicalize_existing_prefix(bx.get_dir()),
            what_shared: "this box's own state - its recipe, disk images and sockets",
            refuse_even_readonly: true,
        }),
        find_existing_prefix(state::get_terra_home_path()).map(|path| Protected {
            path,
            what_shared: "terra's own directory - the shared recipes, and where every box on \
                   this machine is kept",
            refuse_even_readonly: true,
        }),
        find_existing_prefix(state::get_box_home_path()).map(|path| Protected {
            path,
            what_shared: "every box on this machine - their recipes, disk images and sockets",
            refuse_even_readonly: true,
        }),
        find_existing_prefix(std::env::current_exe()).map(|path| Protected {
            path,
            what_shared: "the terra binary itself - re-executed by every interactive or \
                   detached run",
            refuse_even_readonly: false,
        }),
    ];

    for mount in mounts {
        let host = canonicalize_existing_prefix(&mount.host);
        for p in protected.iter().flatten() {
            if mount.mode == MountMode::ReadOnly && !p.refuse_even_readonly {
                continue;
            }
            if p.path.starts_with(&host) || host.starts_with(&p.path) {
                anyhow::bail!(
                    "mount '{}' would share {} with the sandbox.\n\
                     A guest that can write {} decides what its next boot mounts and \
                     what it may reach, so this is refused.\n\
                     (share a subdirectory instead - `./src:/src:rw` - or keep the \
                     whole box elsewhere: `terra --project <dir>`)",
                    crate::render::escape_printable_path(&mount.host),
                    p.what_shared,
                    crate::render::escape_printable_path(&p.path),
                );
            }
        }
    }
    Ok(())
}

pub(crate) fn resolve_setup_mounts(recipe: &mut Recipe, bx: &BoxRef) -> Result<()> {
    resolve_phase_mounts(&mut recipe.setup.mounts, bx)
}

pub(crate) fn resolve_workload_mounts(recipe: &mut Recipe, bx: &BoxRef) -> Result<()> {
    resolve_phase_mounts(&mut recipe.workload.mounts, bx)
}

pub(crate) fn resolve_mount_prefixes(mounts: &mut [Mount]) {
    for mount in mounts {
        mount.host = canonicalize_existing_prefix(&mount.host);
    }
}

fn resolve_phase_mounts(mounts: &mut [Mount], bx: &BoxRef) -> Result<()> {
    for mount in mounts.iter_mut() {
        mount.host = std::fs::canonicalize(&mount.host).with_context(|| {
            format!(
                "resolving mount host path '{}'",
                crate::render::escape_printable_path(&mount.host)
            )
        })?;
        anyhow::ensure!(
            mount.host.is_dir(),
            "mount host '{}' must be a directory",
            crate::render::escape_printable_path(&mount.host)
        );
    }
    refuse_overlapping_host_directories(mounts)?;
    validate_mounts_against_terra_paths(mounts, bx)
}

fn refuse_overlapping_host_directories(mounts: &[Mount]) -> Result<()> {
    for (index, mount) in mounts.iter().enumerate() {
        for earlier in &mounts[..index] {
            anyhow::ensure!(
                !mount.host.starts_with(&earlier.host) && !earlier.host.starts_with(&mount.host),
                "mounts {} and {} overlap on the host, so through the outer one the guest could \
                 move the inner one's directory aside before the next boot. Mount separate host \
                 directories.",
                crate::render::format_mount_line(earlier),
                crate::render::format_mount_line(mount),
            );
        }
    }
    Ok(())
}

/// Where a recipe's text puts a host path, reading `.`, `..` and `~` as text
/// from the real project directory and home.
fn locate_as_written(written: &Path, project_dir: &Path) -> Result<PathBuf> {
    let (base, rest) = if let Ok(rest) = written.strip_prefix("~") {
        (crate::sys::resolve_home_dir()?, rest)
    } else if written.is_absolute() {
        // From the top directory, which no guest can replace, so a system link
        // such as macOS's `/tmp` is no detour.
        let top = written
            .ancestors()
            .filter(|dir| dir.parent().is_some())
            .last()
            .unwrap_or(written);
        (top.to_path_buf(), written.strip_prefix(top)?)
    } else {
        (project_dir.to_path_buf(), written)
    };
    let mut as_written = canonicalize_existing_prefix(&base);
    for component in rest.components() {
        match component {
            Component::ParentDir => {
                as_written.pop();
            }
            Component::CurDir => {}
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                as_written.push(component);
            }
        }
    }
    Ok(as_written)
}

type PhaseMounts<'a> = (&'static str, &'a [Mount], &'a [Mount]);

fn pair_mounts_by_phase<'a>(
    written: &'a Recipe,
    granted: &'a Recipe,
) -> Result<[PhaseMounts<'a>; 2]> {
    let phases: [PhaseMounts; 2] = [
        ("setup", &written.setup.mounts, &granted.setup.mounts),
        (
            "workload",
            &written.workload.mounts,
            &granted.workload.mounts,
        ),
    ];
    for (phase, written_mounts, granted_mounts) in phases {
        anyhow::ensure!(
            written_mounts.len() == granted_mounts.len(),
            "cannot match {phase}.mounts: mount count changed during resolution"
        );
        for (mount, resolved) in written_mounts.iter().zip(granted_mounts) {
            anyhow::ensure!(
                mount.mode == resolved.mode
                    && (mount.guest == resolved.guest
                        || crate::recipe::normalize_guest_path(&mount.guest)? == resolved.guest),
                "cannot match {phase}.mounts: guest path or mode changed during resolution"
            );
        }
    }
    Ok(phases)
}

// ponytail: paths compare as text, so a case-insensitive Linux filesystem
// (casefold ext4, vfat) can alias `./Share` and `./share`; compare inodes if one matters.
pub(crate) fn refuse_writable_env_file(
    written: &Recipe,
    granted: &Recipe,
    project_dir: &Path,
) -> Result<()> {
    let (Some(file), Some(granted_file)) = (&written.env_file, &granted.env_file) else {
        return Ok(());
    };
    let file_as_written = locate_as_written(file, project_dir)?;
    let mounts = pair_mounts_by_phase(written, granted)?
        .into_iter()
        .flat_map(|(_, written_mounts, granted_mounts)| written_mounts.iter().zip(granted_mounts));
    for (mount, granted_mount) in mounts.filter(|(mount, _)| mount.mode == MountMode::ReadWrite) {
        if mount_reaches_env_file(
            &locate_as_written(&mount.host, project_dir)?,
            &granted_mount.host,
            &file_as_written,
            granted_file,
        ) {
            anyhow::bail!(
                "env_file {} is inside the writable mount {}, so the guest could rewrite the \
                 variables the box runs with. Move env_file out of that directory, or mount it :ro.",
                crate::render::escape_printable_path(file),
                crate::render::format_mount_line(mount)
            );
        }
    }
    Ok(())
}

fn mount_reaches_env_file(
    mount_as_written: &Path,
    granted_mount: &Path,
    file_as_written: &Path,
    granted_file: &Path,
) -> bool {
    file_as_written.starts_with(mount_as_written)
        || file_as_written.starts_with(granted_mount)
        || granted_file.starts_with(granted_mount)
}

#[cfg(kani)]
mod proofs;

/// A host path a symlink redirects, at its [`crate::render::Note`] path.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Detour {
    pub(crate) at: String,
    pub(crate) resolved: PathBuf,
}

pub(crate) fn find_detours(
    written: &Recipe,
    granted: &Recipe,
    project_dir: &Path,
) -> Result<Vec<Detour>> {
    let mut detours = Vec::new();
    for (phase, written_mounts, granted_mounts) in pair_mounts_by_phase(written, granted)? {
        for (index, (mount, granted_mount)) in written_mounts.iter().zip(granted_mounts).enumerate()
        {
            if locate_as_written(&mount.host, project_dir)? != granted_mount.host {
                detours.push(Detour {
                    at: format!("{phase}.mounts.{index}"),
                    resolved: granted_mount.host.clone(),
                });
            }
        }
    }
    if let (Some(file), Some(granted_file)) = (&written.env_file, &granted.env_file)
        && locate_as_written(file, project_dir)? != *granted_file
    {
        detours.push(Detour {
            at: "env_file".to_string(),
            resolved: granted_file.clone(),
        });
    }
    Ok(detours)
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SensitiveMount<'a> {
    pub phase: &'static str,
    pub host: &'a Path,
    pub mode: MountMode,
    pub category: &'static str,
}

impl SensitiveMount<'_> {
    pub(crate) fn warning(&self) -> String {
        let access = match self.mode {
            MountMode::ReadOnly => "read-only",
            MountMode::ReadWrite => "read-write",
        };
        format!(
            "{} mount '{}' shares sensitive host {} ({access}) with the sandbox",
            self.phase,
            crate::render::escape_printable_path(self.host),
            self.category
        )
    }
}

pub(crate) struct SensitiveTarget {
    pub path: PathBuf,
    pub category: &'static str,
}

fn sensitive_targets() -> Vec<SensitiveTarget> {
    let mut targets = Vec::new();
    if let Ok(home) = crate::sys::resolve_home_dir() {
        for (rel, category) in [
            (".ssh", "SSH keys and configuration"),
            (".aws", "AWS credentials"),
            (".gnupg", "GnuPG keys"),
            (".docker", "Docker credentials"),
            (".kube", "Kubernetes cluster credentials"),
            (".config/gcloud", "Google Cloud credentials"),
            (".azure", "Azure credentials"),
        ] {
            targets.push(SensitiveTarget {
                path: canonicalize_existing_prefix(&home.join(rel)),
                category,
            });
        }
    }
    for (path, category) in [
        ("/etc/shadow", "host shadow passwords"),
        ("/etc/sudoers", "host sudo rules"),
        ("/etc/sudoers.d", "host sudo rules"),
        ("/etc/pam.d", "host PAM authentication rules"),
    ] {
        targets.push(SensitiveTarget {
            path: canonicalize_existing_prefix(Path::new(path)),
            category,
        });
    }
    targets
}

fn find_sensitive_mounts_with_targets<'a>(
    resolved_mounts: impl IntoIterator<Item = (&'static str, &'a Path, MountMode)>,
    targets: &[SensitiveTarget],
) -> Vec<SensitiveMount<'a>> {
    let mut sensitive = Vec::new();
    for (phase, host, mode) in resolved_mounts {
        for target in targets {
            if host.starts_with(&target.path) || target.path.starts_with(host) {
                sensitive.push(SensitiveMount {
                    phase,
                    host,
                    mode,
                    category: target.category,
                });
                break;
            }
        }
    }
    sensitive
}

#[derive(Clone, Copy)]
pub(crate) enum GrantPhases {
    SetupAndWorkload,
    Workload,
}

/// Mounts in the selected phases must already be resolved.
pub(crate) fn find_sensitive_mounts(
    recipe: &Recipe,
    phases: GrantPhases,
) -> Vec<SensitiveMount<'_>> {
    let setup_mounts = match phases {
        GrantPhases::SetupAndWorkload => recipe.setup.mounts.as_slice(),
        GrantPhases::Workload => &[],
    };
    let mounts = setup_mounts
        .iter()
        .map(|mount| ("setup", mount.host.as_path(), mount.mode))
        .chain(
            recipe
                .workload
                .mounts
                .iter()
                .map(|mount| ("workload", mount.host.as_path(), mount.mode)),
        );
    find_sensitive_mounts_with_targets(mounts, &sensitive_targets())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recipe::{Mount, resolve_env_file};

    fn resolve_box_ref(project_dir: &Path) -> BoxRef {
        BoxRef::resolve(project_dir, "dev").unwrap()
    }

    fn build_mounts(host: &Path, mode: MountMode) -> Vec<Mount> {
        vec![Mount {
            host: host.to_path_buf(),
            guest: PathBuf::from("/work"),
            mode,
        }]
    }

    fn paths(mounts: &[Mount]) -> impl Iterator<Item = (&'static str, &Path, MountMode)> {
        mounts
            .iter()
            .map(|mount| ("workload", mount.host.as_path(), mount.mode))
    }

    /// A mount containing the box's own state lets the guest rewrite what its
    /// own next boot mounts and may reach.
    #[test]
    fn a_mount_containing_the_box_state_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let b = resolve_box_ref(dir.path());

        // The box's state directory, and its parent (`~/.terra/box/<slug>`).
        let err = validate_mounts_against_terra_paths(
            &build_mounts(b.get_dir(), MountMode::ReadWrite),
            &b,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("this box's own state"), "{err}");
        assert!(err.contains("--project"), "it should say what to do: {err}");
        assert!(
            validate_mounts_against_terra_paths(
                &build_mounts(b.get_dir().parent().unwrap(), MountMode::ReadWrite),
                &b
            )
            .is_err()
        );

        // The project directory does not contain the state (`~/.terra/box`),
        // so "sandbox my project" shares clean.
        assert!(
            validate_mounts_against_terra_paths(
                &build_mounts(dir.path(), MountMode::ReadWrite),
                &b
            )
            .is_ok()
        );
        assert!(validate_mounts_against_terra_paths(&[], &b).is_ok());
    }

    /// `~/.terra` covers shared recipes and every box's state, so mounts of
    /// the home directory are refused even outside this box's own state.
    #[test]
    fn a_mount_containing_terra_home_is_refused() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let b = resolve_box_ref(dir.path());
        let shared = state::ensure_terra_home().unwrap().join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        let err =
            validate_mounts_against_terra_paths(&build_mounts(&shared, MountMode::ReadWrite), &b)
                .unwrap_err()
                .to_string();
        assert!(err.contains("terra's own directory"), "{err}");
    }

    /// Reading the state alone already hands over live sockets and disk images.
    #[test]
    fn a_read_only_share_of_terra_state_is_still_refused() {
        let dir = tempfile::tempdir().unwrap();
        let b = resolve_box_ref(dir.path());
        assert!(
            validate_mounts_against_terra_paths(
                &build_mounts(b.get_dir(), MountMode::ReadOnly),
                &b
            )
            .is_err()
        );
    }

    /// None of the protected paths is guaranteed to exist when a recipe is
    /// checked: a box's state directory is created only after approval, and
    /// a first run has no `~/.terra` yet. The mount host resolves fully, so
    /// the protected path has to resolve as far as it can - otherwise a
    /// symlinked home would be compared under its unresolved spelling and
    /// slip past.
    #[test]
    fn a_protected_path_that_is_not_there_yet_resolves_the_parent_it_does_have() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("real-home");
        std::fs::create_dir_all(&home).unwrap();
        let linked = dir.path().join("home");
        crate::sys::symlink_dir(&home, &linked).unwrap();

        let resolved = std::fs::canonicalize(&home).unwrap();
        assert_eq!(
            canonicalize_existing_prefix(&linked.join(".terra")),
            resolved.join(".terra")
        );
        assert_eq!(
            canonicalize_existing_prefix(&linked.join(".terra/box/dev")),
            resolved.join(".terra/box/dev"),
            "a whole missing tail is kept, not dropped"
        );
        // Both spellings of a path that is not there answer alike, which is the
        // property the containment check rests on.
        assert_eq!(
            canonicalize_existing_prefix(&linked.join(".terra")),
            canonicalize_existing_prefix(&home.join(".terra"))
        );

        // …and the box's own state is refused before anything has created it.
        let b = resolve_box_ref(dir.path());
        assert!(!b.get_dir().exists());
        assert!(
            validate_mounts_against_terra_paths(
                &build_mounts(b.get_dir(), MountMode::ReadWrite),
                &b
            )
            .is_err()
        );
    }

    /// A symlink is the same share by another name: compared after resolution.
    #[test]
    fn a_symlink_to_a_protected_path_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("innocent");
        crate::sys::symlink_file(std::env::current_exe().unwrap(), &link).unwrap();
        let err = validate_mounts_against_terra_paths(
            &build_mounts(&link, MountMode::ReadWrite),
            &resolve_box_ref(dir.path()),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("the terra binary"), "{err}");
    }

    #[test]
    fn protected_mount_errors_escape_control_characters() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let bx = resolve_box_ref(dir.path());
        let host = bx.get_dir().join("data\x1b\x07");
        let error =
            validate_mounts_against_terra_paths(&build_mounts(&host, MountMode::ReadWrite), &bx)
                .unwrap_err()
                .to_string();
        assert!(error.contains("would share"), "{error}");
        assert!(!error.contains(['\x1b', '\x07']), "{error:?}");
    }

    #[test]
    fn changed_mount_and_env_file_targets_are_refused() {
        let _home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let safe = dir.path().join("safe");
        let private = dir.path().join("private");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&safe).unwrap();
        std::fs::create_dir_all(&private).unwrap();
        std::fs::write(safe.join("env"), "A=safe\n").unwrap();
        std::fs::write(private.join("env"), "A=private\n").unwrap();
        crate::sys::symlink_dir(&safe, project.join("share")).unwrap();
        crate::sys::symlink_file(safe.join("env"), project.join("env")).unwrap();
        let bx = resolve_box_ref(&project);
        std::fs::create_dir_all(bx.get_dir()).unwrap();

        let recipe = || Recipe {
            workload: crate::recipe::Workload {
                mounts: build_mounts(&project.join("share"), MountMode::ReadWrite),
                ..crate::recipe::Workload::default()
            },
            env_file: Some(project.join("env")),
            ..Recipe::default()
        };
        let mut approved = recipe();
        resolve_workload_mounts(&mut approved, &bx).unwrap();
        resolve_env_file(&mut approved).unwrap();
        std::fs::write(
            bx.get_dir().join(state::PINNED_PATHS_FILE),
            yaml_serde::to_string(&state::PinnedPaths::new(&approved, Some(Vec::new()))).unwrap(),
        )
        .unwrap();

        crate::sys::remove_directory_symlink(project.join("share")).unwrap();
        crate::sys::symlink_dir(&private, project.join("share")).unwrap();
        std::fs::remove_file(project.join("env")).unwrap();
        crate::sys::symlink_file(private.join("env"), project.join("env")).unwrap();
        let mut changed = recipe();
        resolve_workload_mounts(&mut changed, &bx).unwrap();
        resolve_env_file(&mut changed).unwrap();
        let error = bx
            .verify_workload_pins(&changed)
            .expect_err("a changed target must not be granted")
            .to_string();
        assert!(error.contains("moved since the last approval"), "{error}");
    }

    /// A guest that can write the terra binary picks what the next run does, as
    /// the launching user, before any sandbox exists.
    #[test]
    fn a_mount_containing_the_terra_binary_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let b = resolve_box_ref(dir.path());
        let exe = std::env::current_exe().unwrap();

        let err = validate_mounts_against_terra_paths(
            &build_mounts(exe.parent().unwrap(), MountMode::ReadWrite),
            &b,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("the terra binary"), "{err}");
        // Read-only cannot rewrite it, and reading it gives away nothing that
        // shipping the binary did not.
        assert!(
            validate_mounts_against_terra_paths(
                &build_mounts(exe.parent().unwrap(), MountMode::ReadOnly),
                &b
            )
            .is_ok()
        );
        for mode in [MountMode::ReadWrite, MountMode::ReadOnly] {
            let mut recipe = Recipe::default();
            recipe.setup.mounts = build_mounts(exe.parent().unwrap(), mode);
            assert_eq!(
                resolve_setup_mounts(&mut recipe, &b).is_ok(),
                mode == MountMode::ReadOnly
            );
        }
    }

    /// A guest that can write the `env_file` sets the variables the box runs
    /// with, so no `:rw` mount of either phase may reach it: as written, where
    /// the guest could swap a symlink inside the share, or as resolved.
    #[test]
    fn an_env_file_a_writable_mount_reaches_is_refused() {
        let _home = crate::sys::TestHome::new();
        let project = tempfile::tempdir().unwrap();
        let project = project.path();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(project.join("share")).unwrap();
        std::fs::write(project.join(".env"), "").unwrap();
        std::fs::write(outside.path().join("x.env"), "").unwrap();
        std::fs::write(project.join("share/in.env"), "").unwrap();
        crate::sys::symlink_dir(outside.path(), project.join("share/link")).unwrap();
        crate::sys::symlink_file(project.join("share/in.env"), project.join("linked.env")).unwrap();
        let bx = resolve_box_ref(project);
        let check = |text: &str| {
            let mut granted =
                crate::recipe::parse_recipe(text, project, Path::new("r.yaml")).unwrap();
            resolve_workload_mounts(&mut granted, &bx).unwrap();
            resolve_setup_mounts(&mut granted, &bx).unwrap();
            resolve_env_file(&mut granted).unwrap();
            refuse_writable_env_file(&yaml_serde::from_str(text).unwrap(), &granted, project)
        };
        for refused in [
            "env_file: .env\nworkload: {mounts: ['.:/work:rw']}",
            "env_file: .env\nsetup: {mounts: ['.:/work:rw']}",
            "env_file: ./share/link/x.env\nworkload: {mounts: ['./share:/s:rw']}",
            "env_file: ./linked.env\nworkload: {mounts: ['./share:/s:rw']}",
        ] {
            let error = check(refused).expect_err(refused).to_string();
            assert!(error.contains("is inside the writable mount"), "{error}");
        }
        crate::sys::symlink_dir(project.join("share"), project.join("linked-share")).unwrap();
        let real_share = std::fs::canonicalize(project.join("share")).unwrap();
        let through_link = format!(
            "env_file: {}\nworkload: {{mounts: ['./linked-share:/s:rw']}}",
            real_share.join("link/x.env").display()
        );
        let error = check(&through_link).expect_err(&through_link).to_string();
        assert!(error.contains("is inside the writable mount"), "{error}");
        for allowed in [
            "env_file: .env\nworkload: {mounts: ['.:/work:ro']}",
            "env_file: .env\nworkload: {mounts: ['./share:/s:rw']}",
        ] {
            check(allowed).expect(allowed);
        }
    }

    #[test]
    fn mount_policy_refuses_missing_or_reordered_mounts() {
        let project = tempfile::tempdir().unwrap();
        let written: Recipe = yaml_serde::from_str(
            "env_file: .env\nsetup: {mounts: ['./setup:/setup:rw']}\n\
             workload: {mounts: ['./a:/a:rw', './b:/b:rw']}",
        )
        .unwrap();
        let mut missing_setup = written.clone();
        let setup_mount = missing_setup.setup.mounts.pop().unwrap();
        missing_setup.workload.mounts.push(setup_mount);
        let mut reordered = written.clone();
        reordered.workload.mounts.reverse();

        for (phase, granted) in [("setup", missing_setup), ("workload", reordered)] {
            let expected = format!("cannot match {phase}.mounts");
            let env_error = refuse_writable_env_file(&written, &granted, project.path())
                .unwrap_err()
                .to_string();
            let detour_error = find_detours(&written, &granted, project.path())
                .unwrap_err()
                .to_string();
            assert!(env_error.contains(&expected), "{env_error}");
            assert!(detour_error.contains(&expected), "{detour_error}");
        }
    }

    /// One phase may not mount a host directory twice or one inside another, in any modes: through
    /// the outer mount the guest could rename the inner one's parent and pick what the next boot
    /// mounts. Separate directories, and the two phases between them, may share.
    #[test]
    fn mounts_that_share_host_directories_are_refused_in_one_phase() {
        let dir = tempfile::tempdir().unwrap();
        let outer = dir.path().canonicalize().unwrap();
        let inner = outer.join("a").join("inner");
        let sibling = outer.join("sibling");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        let mount = |host: &Path, guest: &str, mode| Mount {
            host: host.to_path_buf(),
            guest: PathBuf::from(guest),
            mode,
        };
        let modes = [MountMode::ReadOnly, MountMode::ReadWrite];
        for (first, second) in modes
            .into_iter()
            .flat_map(|first| modes.map(|second| (first, second)))
        {
            for (a, b) in [(&outer, &inner), (&inner, &outer), (&inner, &inner)] {
                let mounts = [mount(a, "/a", first), mount(b, "/b", second)];
                let error = refuse_overlapping_host_directories(&mounts)
                    .unwrap_err()
                    .to_string();
                assert!(error.contains("overlap on the host"), "{error}");
            }
        }
        let separate = [
            mount(&inner, "/a", MountMode::ReadWrite),
            mount(&sibling, "/b", MountMode::ReadOnly),
        ];
        assert!(refuse_overlapping_host_directories(&separate).is_ok());

        let bx = resolve_box_ref(dir.path());
        let recipe = |workload: String| -> Recipe {
            yaml_serde::from_str(&format!(
                "setup: {{mounts: ['{}:/setup:rw']}}\nworkload: {{mounts: [{workload}]}}",
                outer.display()
            ))
            .unwrap()
        };
        let mut across_phases = recipe(format!("'{}:/a:ro'", inner.display()));
        resolve_setup_mounts(&mut across_phases, &bx).unwrap();
        resolve_workload_mounts(&mut across_phases, &bx).unwrap();
        let mut within_a_phase = recipe(format!(
            "'{}:/a:rw', '{}:/b:ro'",
            outer.display(),
            inner.display()
        ));
        let error = resolve_workload_mounts(&mut within_a_phase, &bx)
            .unwrap_err()
            .to_string();
        assert!(error.contains("overlap on the host"), "{error}");
    }

    /// Only redirects below the project, home or top directory count.
    /// Use the path setup granted so a guest cannot race a later lookup.
    #[test]
    fn only_a_symlink_below_the_project_or_home_is_a_detour() {
        let home = crate::sys::TestHome::new();
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let target = std::fs::canonicalize(dir.path()).unwrap().join("target");
        let other = std::fs::canonicalize(dir.path()).unwrap().join("other");
        for path in [
            real.join("data"),
            target.join("inner"),
            other.clone(),
            home.get_path().join("data"),
        ] {
            std::fs::create_dir_all(path).unwrap();
        }
        let project = dir.path().join("project");
        crate::sys::symlink_dir(&real, &project).unwrap();
        crate::sys::symlink_dir(&target, real.join("share")).unwrap();
        crate::sys::symlink_dir(target.join("inner"), real.join("link")).unwrap();
        crate::sys::symlink_dir(&other, home.get_path().join("linked")).unwrap();
        let text = format!(
            "setup: {{mounts: ['./data:/d:ro', './link/x:/x:ro', './link/../x:/y:ro']}}\n\
             workload: {{mounts: ['./share:/s:rw', '~/data:/h:ro', '~/linked:/l:ro', \
             '{}/data:/a:ro']}}\n",
            project.display()
        );
        let written: Recipe = yaml_serde::from_str(&text).unwrap();
        let mut granted =
            crate::recipe::parse_recipe(&text, &project, Path::new("r.yaml")).unwrap();
        resolve_mount_prefixes(&mut granted.setup.mounts);
        resolve_workload_mounts(&mut granted, &BoxRef::resolve(&project, "dev").unwrap()).unwrap();
        let detours = || find_detours(&written, &granted, &project).unwrap();
        let detour = |at: &str, resolved: PathBuf| Detour {
            at: at.to_string(),
            resolved,
        };
        let all = [
            detour("setup.mounts.1", target.join("inner").join("x")),
            // Windows collapses `link/..` before following the symlink.
            #[cfg(unix)]
            detour("setup.mounts.2", target.join("x")),
            detour("workload.mounts.0", target.clone()),
            detour("workload.mounts.2", other),
            detour(
                "workload.mounts.3",
                std::fs::canonicalize(&real).unwrap().join("data"),
            ),
        ];
        assert_eq!(detours(), all);

        crate::sys::remove_directory_symlink(real.join("share")).unwrap();
        let moved = dir.path().join("moved");
        std::fs::rename(&target, &moved).unwrap();
        crate::sys::symlink_dir(&moved, &target).unwrap();
        assert_eq!(detours(), all);
    }

    #[test]
    fn sensitive_mounts_are_detected() {
        let dir = tempfile::tempdir().unwrap();
        let ssh_dir = dir.path().join(".ssh");
        std::fs::create_dir_all(&ssh_dir).unwrap();
        let ssh_dir = std::fs::canonicalize(ssh_dir).unwrap();
        let id_rsa = ssh_dir.join("id_rsa");
        std::fs::write(&id_rsa, "secret").unwrap();
        let project_dir = dir.path().join("project");
        std::fs::create_dir_all(&project_dir).unwrap();

        let targets = vec![
            SensitiveTarget {
                path: canonicalize_existing_prefix(&ssh_dir),
                category: "SSH keys and configuration",
            },
            SensitiveTarget {
                path: canonicalize_existing_prefix(Path::new("/etc/shadow")),
                category: "host shadow passwords",
            },
        ];

        let mounts = vec![
            Mount {
                host: ssh_dir.clone(),
                guest: PathBuf::from("/ssh"),
                mode: MountMode::ReadWrite,
            },
            Mount {
                host: id_rsa.clone(),
                guest: PathBuf::from("/key"),
                mode: MountMode::ReadOnly,
            },
            Mount {
                host: project_dir,
                guest: PathBuf::from("/src"),
                mode: MountMode::ReadWrite,
            },
        ];

        let sensitive = find_sensitive_mounts_with_targets(paths(&mounts), &targets);
        assert_eq!(sensitive.len(), 2);
        assert_eq!(sensitive[0].host, ssh_dir);
        assert_eq!(sensitive[0].mode, MountMode::ReadWrite);
        assert_eq!(sensitive[0].category, "SSH keys and configuration");

        assert_eq!(sensitive[1].host, id_rsa);
        assert_eq!(sensitive[1].mode, MountMode::ReadOnly);
        assert_eq!(sensitive[1].category, "SSH keys and configuration");
    }

    #[test]
    fn sensitive_mount_warnings_cover_the_requested_phases() {
        let home = crate::sys::TestHome::new();
        let ssh_dir = home.get_path().join(".ssh");
        std::fs::create_dir_all(&ssh_dir).unwrap();
        let ssh_dir = std::fs::canonicalize(ssh_dir).unwrap();
        let recipe = Recipe {
            setup: crate::recipe::Setup {
                mounts: vec![Mount {
                    host: ssh_dir.clone(),
                    guest: PathBuf::from("/setup"),
                    mode: MountMode::ReadWrite,
                }],
                ..crate::recipe::Setup::default()
            },
            workload: crate::recipe::Workload {
                mounts: vec![Mount {
                    host: ssh_dir.clone(),
                    guest: PathBuf::from("/workload"),
                    mode: MountMode::ReadOnly,
                }],
                ..crate::recipe::Workload::default()
            },
            ..Recipe::default()
        };
        let sensitive = find_sensitive_mounts(&recipe, GrantPhases::SetupAndWorkload);
        assert_eq!(sensitive.len(), 2);
        assert_eq!(sensitive[0].phase, "setup");
        assert_eq!(sensitive[0].host, ssh_dir);
        assert_eq!(sensitive[0].mode, MountMode::ReadWrite);
        assert_eq!(sensitive[1].phase, "workload");
        assert_eq!(sensitive[1].host, ssh_dir);
        assert_eq!(sensitive[1].mode, MountMode::ReadOnly);
        assert_eq!(
            find_sensitive_mounts(&recipe, GrantPhases::Workload),
            sensitive[1..]
        );
    }
}
