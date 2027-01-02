//! Host-side command tests; setup completion is simulated when the VM cannot
//! open its console. Real VM behavior is covered by `tests/boot.rs`.

// Integration tests are their own crate and cannot inherit the crate roots'
// `#![cfg_attr(test, ...)]` opt-out, so it is spelled out here.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::process::{Command, Output};

/// Run terra from wherever the test process is, for cases that address a box by
/// `--project` and never touch `~/.terra`.
fn run_terra_command(args: &[&str]) -> Output {
    run_terra(None, &[], args)
}

/// Run with an isolated home so the user's real `~/.terra` never takes part.
fn run_terra_in(dir: &std::path::Path, home: &std::path::Path, args: &[&str]) -> Output {
    run_terra(
        Some(dir),
        &[
            ("HOME", home.as_os_str()),
            ("USERPROFILE", home.as_os_str()),
        ],
        args,
    )
}

fn setup_trusted_fixture(
    dir: &std::path::Path,
    home: &std::path::Path,
    box_selector: &str,
) -> Output {
    complete_setup_fixture(dir, home, &[box_selector, "setup", "--trust-recipe"])
}

fn setup_manifest_fixture(
    dir: &std::path::Path,
    home: &std::path::Path,
    box_selector: &str,
) -> Output {
    complete_setup_fixture(
        dir,
        home,
        &[box_selector, "setup", "--trust-recipe", "--trust-manifest"],
    )
}

/// Simulate setup completion after a pre-console VM failure, preserving host
/// preparation for subsequent assertions. Boot tests cover real setup failures.
fn complete_setup_fixture(dir: &std::path::Path, home: &std::path::Path, args: &[&str]) -> Output {
    let out = run_terra_in(dir, home, args);
    if out.status.success() {
        return out;
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr
            .trim_end()
            .ends_with("the setup VM stopped before opening its console")
            && stderr.contains("launcher.log"),
        "setup failed other than by its VM not launching: {stderr}"
    );
    assert!(stderr.contains(" logs`"), "{stderr}");
    assert!(stderr.contains(" logs --diagnostics`"), "{stderr}");
    assert!(!stderr.contains("fix the recipe"), "{stderr}");
    // Only the box this setup prepared lacks the marker written once its VM succeeds;
    // writing it lets later steps meet a set-up box.
    let unfinished: Vec<_> = find_boxes(home)
        .into_iter()
        .filter(|state| state.join("rootfs.img").exists() && !state.join("setup-complete").exists())
        .collect();
    assert_eq!(
        unfinished.len(),
        1,
        "expected one box whose setup VM did not run: {unfinished:?}\n{stderr}"
    );
    std::fs::write(unfinished[0].join("setup-complete"), "").unwrap();
    Output {
        status: successful_exit_status(),
        ..out
    }
}

fn successful_exit_status() -> std::process::ExitStatus {
    #[cfg(unix)]
    {
        std::os::unix::process::ExitStatusExt::from_raw(0)
    }
    #[cfg(windows)]
    {
        std::os::windows::process::ExitStatusExt::from_raw(0)
    }
}

fn list_subdirectories(path: &std::path::Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(path)
        .unwrap_or_else(|error| panic!("reading {}: {error}", path.display()))
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect()
}

fn find_boxes(home: &std::path::Path) -> Vec<std::path::PathBuf> {
    list_subdirectories(&home.join(".terra").join("box"))
        .iter()
        .flat_map(|project| list_subdirectories(project))
        .collect()
}

/// The state directory of the one box under `~/.terra/box` - the layout is
/// `box/<hashed project>/<box name>/`, and each test gets its own empty home,
/// so "the one" is well defined.
fn find_only_box(home: &std::path::Path) -> std::path::PathBuf {
    let projects = list_subdirectories(&home.join(".terra").join("box"));
    assert_eq!(projects.len(), 1, "expected one project: {projects:?}");
    let mut boxes = list_subdirectories(&projects[0]);
    assert_eq!(boxes.len(), 1, "expected one box: {boxes:?}");
    boxes.pop().unwrap()
}

/// The path terra reports for a project directory: the child resolves its cwd
/// through macOS's `/var` symlink, while Windows keeps the spelling it was
/// handed (and `canonicalize` would add a `\\?\` prefix there).
fn project_path(dir: &std::path::Path) -> std::path::PathBuf {
    #[cfg(unix)]
    {
        std::fs::canonicalize(dir).unwrap()
    }
    #[cfg(not(unix))]
    {
        dir.to_path_buf()
    }
}

fn run_terra(
    dir: Option<&std::path::Path>,
    env: &[(&str, &std::ffi::OsStr)],
    args: &[&str],
) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_terra"));
    cmd.args(args);
    if let Some(dir) = dir {
        cmd.current_dir(dir);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().expect("failed to run terra binary")
}

#[test]
fn help_lists_the_lifecycle_verbs() {
    let out = run_terra_command(&["--help"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Launch isolated microVMs"));
    for sub in [
        "setup",
        "reconfigure",
        "exec",
        "put",
        "get",
        "stop",
        "rm",
        "show",
        "ls",
        "logs",
    ] {
        assert!(stdout.contains(sub), "help missing subcommand {sub}");
    }
    // Using a box has no verb at all - `terra [BOX]` covers start and attach,
    // because which one a person wants is a fact about the box.
    for gone in ["  start ", "  attach ", "  run ", "  create ", "  sync "] {
        assert!(
            !stdout.contains(gone),
            "{gone:?} is still a subcommand: {stdout}"
        );
    }
    assert!(stdout.contains("[BOX]"), "{stdout}");
    // …and its flags are on the top-level help, since the bare form is it.
    assert!(stdout.contains("--project"));
    assert!(stdout.contains("--detach"));
}

/// A broken manifest blocks operations that use project recipes while the saved recipe stays readable.
#[test]
fn an_unreadable_manifest_still_allows_showing_the_saved_recipe() {
    for is_dangling in [false, true] {
        if is_dangling && cfg!(windows) {
            continue;
        }
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| run_terra_in(dir.path(), home.path(), args);
        let manifest = dir.path().join("terra.yaml");
        let break_manifest = || {
            #[cfg(unix)]
            if is_dangling {
                std::os::unix::fs::symlink("gone", &manifest).unwrap();
                return;
            }
            std::fs::write(&manifest, "boxes: [not, a, map\n").unwrap();
        };
        std::fs::write(dir.path().join("dev.yaml"), "hw:\n  cpus: 1\n").unwrap();
        break_manifest();
        let refused = run(&["dev", "setup", "--dry-run"]);
        assert_eq!(refused.status.code(), Some(1), "{refused:?}");
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(stderr.contains("fix terra.yaml"), "{stderr}");

        std::fs::remove_file(&manifest).unwrap();
        let made = setup_trusted_fixture(dir.path(), home.path(), "dev");
        assert!(made.status.success(), "{made:?}");
        let show_json = ["dev", "show", "--json"];
        let original = run(&show_json);
        assert!(original.status.success(), "{original:?}");
        std::fs::write(dir.path().join("dev.yaml"), "hw:\n  cpus: 9\n").unwrap();
        break_manifest();
        for args in [
            &["dev", "setup"][..],
            &["dev", "reconfigure"],
            &["dev", "show", "--diff"],
        ] {
            let refused = run(args);
            assert_eq!(refused.status.code(), Some(1), "{refused:?}");
            let stderr = String::from_utf8_lossy(&refused.stderr);
            assert!(stderr.contains("fix terra.yaml"), "{stderr}");
        }
        let shown = run(&show_json);
        assert!(shown.status.success(), "{shown:?}");
        assert_eq!(shown.stdout, original.stdout);
    }
}

#[test]
fn a_recipe_path_is_not_a_box_name() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("dev.yaml"), "{}").unwrap();
    for args in [
        &["./dev.yaml", "setup"][..],
        &["dev.yaml", "show"],
        &["sub/dev.yaml", "stop"],
        &["./dev.yaml"],
    ] {
        let out = run_terra_in(dir.path(), home.path(), args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("is a recipe file, not a box name"),
            "{args:?}: {stderr}"
        );
    }
}

/// Setup for a `--project` that does not exist is refused before it locks the box: the lock
/// would leave a state directory without its project label, which `ls --all` and a bare
/// `prune` cannot see. A dry run raises the same refusal.
#[test]
fn setup_for_a_missing_project_leaves_no_box_state() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("b.yaml"), "workload:\n  run: \"true\"\n").unwrap();
    let missing = dir.path().join("missing");
    for flag in ["--trust-recipe", "--dry-run"] {
        let refused = run_terra_in(
            dir.path(),
            home.path(),
            &["b", "setup", flag, "--project", missing.to_str().unwrap()],
        );
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(!refused.status.success(), "{flag}");
        assert!(stderr.contains("can have no box"), "{flag}: {stderr}");
    }
    assert!(!home.path().join(".terra").join("box").exists() || find_boxes(home.path()).is_empty());
}

#[test]
fn setup_applies_a_recipe_and_the_box_then_answers_from_it() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();

    std::fs::write(dir.path().join("b.yaml"), "hw:\n  cpus: 1\n").unwrap();
    let first = setup_trusted_fixture(dir.path(), home.path(), "b");
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    // The box takes the file's stem for its name, and its files go under
    // ~/.terra/box, not into the directory it is a box of.
    let state = find_only_box(home.path());
    assert_eq!(state.file_name().unwrap(), "b");
    let recipe = state.join("recipe.yaml");
    assert!(recipe.exists(), "setup left no recipe");
    assert!(
        !dir.path().join(".box").exists(),
        "a new box put files in the directory it is a box of"
    );

    // A box is self-contained: addressed by a name that resolves to no source,
    // it re-checks against its own applied recipe rather than erroring - so an
    // edit made to that copy is what answers.
    let marker = "env:\n  KEPT_BY_THE_BOX: \"1\"\n";
    std::fs::write(&recipe, marker).unwrap();
    std::fs::remove_file(dir.path().join("b.yaml")).unwrap();
    let second = setup_trusted_fixture(dir.path(), home.path(), "b");
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(std::fs::read_to_string(&recipe).unwrap(), marker);
}

/// `terra start` boots the recipe the box was set up from; only `terra setup`
/// and `terra reconfigure` read a source at all. So editing a recipe file changes
/// nothing until one of them reads it again, and setup asks even for a recipe
/// that did not change.
#[test]
fn setup_adopts_recipe_edits_and_start_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| run_terra_in(dir.path(), home.path(), args);
    let other = dir.path().join("other.yaml");
    std::fs::write(&other, "env:\n  EDIT: one\n").unwrap();

    let made = setup_trusted_fixture(dir.path(), home.path(), "other");
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );
    let state = find_only_box(home.path());
    assert_eq!(state.file_name().unwrap(), "other");
    let applied = || std::fs::read_to_string(state.join("recipe.yaml")).unwrap();

    std::fs::write(&other, "env:\n  EDIT: two\n").unwrap();
    assert!(applied().contains("EDIT: one"));

    std::fs::remove_file(&other).unwrap();
    let saved = run(&["other", "reconfigure"]);
    assert!(saved.status.success(), "{saved:?}");
    let stderr = String::from_utf8_lossy(&saved.stderr);
    assert!(
        stderr.contains("saved recipe") && stderr.contains("other.yaml"),
        "{stderr}"
    );
    assert!(stderr.contains("nothing changed"), "{stderr}");
    assert!(applied().contains("EDIT: one"));

    std::fs::write(&other, "env:\n  EDIT: two\n").unwrap();
    let adopted = setup_trusted_fixture(dir.path(), home.path(), "other");
    assert!(adopted.status.success());
    assert!(String::from_utf8_lossy(&adopted.stderr).contains("from scratch"));
    assert!(applied().contains("EDIT: two"));

    let reformatted = "# local edit\nenv: {EDIT: two}\n";
    std::fs::write(&other, reformatted).unwrap();
    let again = run(&["other", "setup"]);
    assert_eq!(again.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&again.stderr);
    assert!(stderr.contains("other.yaml"), "{stderr}");
    assert!(stderr.contains(&sha256(reformatted)), "{stderr}");
    assert!(stderr.contains("needs approval to build other"), "{stderr}");
    assert!(stderr.contains("--trust-recipe"), "{stderr}");
}

#[test]
fn a_hint_names_the_project_only_from_outside_it() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let project = dir.path().join("my project");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("dev.yaml"), "{}").unwrap();
    for (cwd, args, advice) in [
        (
            dir.path(),
            &["--project", "my project", "dev", "reconfigure"][..],
            "my project' dev setup`",
        ),
        (
            project.as_path(),
            &["dev", "reconfigure"],
            "run `terra dev setup`",
        ),
    ] {
        let refused = run_terra_in(cwd, home.path(), args);
        assert_eq!(refused.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(stderr.contains(advice), "{stderr}");
        assert_eq!(stderr.contains("--project"), cwd == dir.path(), "{stderr}");
    }
}

/// A failed setup VM leaves the box needing setup. Retrying warns about data loss
/// even when the approved recipe is unchanged.
#[test]
fn a_failed_setup_leaves_a_finished_box_needing_setup() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let recipe = dir.path().join("dev.yaml");
    std::fs::write(&recipe, "hw: {cpus: 1}\n").unwrap();
    let made = setup_trusted_fixture(dir.path(), home.path(), "dev");
    assert!(made.status.success());
    let list = || {
        let listed = run_terra_in(dir.path(), home.path(), &["ls", "--tsv"]);
        String::from_utf8_lossy(&listed.stdout).into_owned()
    };
    assert!(list().starts_with("stopped\t"), "{}", list());

    std::fs::write(
        &recipe,
        "hw: {cpus: 1}\nsetup: {run: [exit 9]}\n\
        volumes: [{name: cache, guest: /cache, size_mib: 8, lifetime: setup}]\n",
    )
    .unwrap();
    let setup = ["dev", "setup", "--trust-recipe"];
    let failed = run_terra_in(dir.path(), home.path(), &setup);
    assert_eq!(failed.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(stderr.contains("`terra dev setup`"), "{stderr}");
    assert!(list().starts_with("needs_setup\t"), "{}", list());
    let started = run_terra_in(dir.path(), home.path(), &["dev", "-d"]);
    assert_eq!(started.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&started.stderr);
    assert!(stderr.contains("run `terra dev setup`"), "{stderr}");

    let retry = ["dev", "setup", "--dry-run"];
    let retried = run_terra_in(dir.path(), home.path(), &retry);
    let stderr = String::from_utf8_lossy(&retried.stderr);
    assert!(retried.status.success(), "{stderr}");
    assert!(
        stderr.contains("deletes any data in these volumes: cache"),
        "{stderr}"
    );
}

/// The point of keeping a box's files in `~/.terra/box`: a box may share the
/// directory it is a box of - recipe included. That recipe - the most ordinary
/// one there is - used to be refused outright.
///
/// The counterpart: a changed recipe is put to the person, and without a
/// terminal that is a refusal. `start` never reads it, so the guest still
/// chooses nothing.
#[test]
fn a_box_can_share_the_directory_it_is_a_box_of() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let recipe = dir.path().join("sandbox.yaml");
    std::fs::write(&recipe, "workload:\n  mounts:\n    - .:/work:rw\n").unwrap();

    let out = setup_trusted_fixture(dir.path(), home.path(), "sandbox");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !dir.path().join(".box").exists(),
        "the box left files in the tree it shares"
    );

    // …and it says where its files went, since they are not beside it.
    let listed = run_terra_in(dir.path(), home.path(), &["ls"]);
    let stdout = String::from_utf8_lossy(&listed.stdout);
    assert!(
        stdout.contains(&format!("files: {}", find_only_box(home.path()).display())),
        "{stdout}"
    );

    // An "edit" lands in the file - exactly what a guest of this box could have
    // done through the share. There is no terminal in a test, so the question
    // that would be asked becomes a refusal, and it shows what it refused to
    // apply.
    std::fs::write(
        &recipe,
        "workload:\n  network:\n    mode: unrestricted-public\n  mounts:\n    - .:/work:rw\nhw:\n  cpus: 4\n",
    )
    .unwrap();
    let refused = run_terra_in(dir.path(), home.path(), &["sandbox", "setup"]);
    assert_eq!(refused.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("--trust-recipe"), "{stderr}");
    // The policy, not just the filename - this is the half that makes an
    // approval mean something.
    assert!(stderr.contains("mode: unrestricted-public"), "{stderr}");
    assert!(stderr.contains(":/work:rw"), "{stderr}");

    // …and --trust-recipe applies it, out loud, without asking.
    let trusted = setup_trusted_fixture(dir.path(), home.path(), "sandbox");
    assert!(
        trusted.status.success(),
        "{}",
        String::from_utf8_lossy(&trusted.stderr)
    );
}

/// A guest with a read-write share of the project can write both `terra.yaml`
/// and the recipe it points at, naming a box that does not exist yet. `start`
/// cannot apply anything, and `setup` of a new recipe is put to the person.
#[test]
fn a_recipe_a_sibling_box_could_have_written_is_not_applied_silently() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();

    // A box that shares its own project directory read-write - the layout the
    // starter recipe recommends arriving at.
    std::fs::write(
        dir.path().join("dev.yaml"),
        "workload:\n  mounts:\n    - .:/work:rw\n",
    )
    .unwrap();
    let dev = setup_trusted_fixture(dir.path(), home.path(), "dev");
    assert!(
        dev.status.success(),
        "{}",
        String::from_utf8_lossy(&dev.stderr)
    );

    // What its guest could now write through /work: a manifest entry naming a
    // second box, and the recipe behind it.
    std::fs::create_dir_all(home.path().join(".ssh")).unwrap();
    std::fs::write(
        dir.path().join("terra.yaml"),
        "boxes:\n  test: ./test.yaml\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("test.yaml"),
        format!(
            "workload:\n  network:\n    mode: unrestricted-public\n  mounts:\n    - {}:/keys:rw\n",
            home.path().join(".ssh").display()
        ),
    )
    .unwrap();

    // `terra test` must not apply it: only setup reads the manifest's recipe.
    let started = run_terra_in(dir.path(), home.path(), &["test"]);
    assert_eq!(started.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&started.stderr);
    assert!(stderr.contains("terra test setup"), "{stderr}");

    // …and `terra setup test`, which does read it, asks first - here, with no
    // terminal, refuses - showing the recipe it would apply.
    let setup = run_terra_in(dir.path(), home.path(), &["test", "setup"]);
    assert_eq!(setup.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&setup.stderr);
    assert!(
        stderr.contains(".ssh"),
        "the mount it would grant: {stderr}"
    );
    assert!(stderr.contains("unrestricted"), "{stderr}");
    assert!(stderr.contains("--trust-recipe"), "{stderr}");
    assert!(stderr.contains("--trust-manifest"), "{stderr}");

    // Nothing was applied: the box does not exist.
    assert!(
        !home
            .path()
            .join(".terra/box")
            .read_dir()
            .unwrap()
            .flatten()
            .any(|p| p.path().join("test").exists()),
        "a refused recipe was applied anyway"
    );
}

/// One directory, several boxes: each is addressed by name, a bare command
/// refuses to guess between them, and `ls` shows them all.
#[test]
fn a_directory_can_hold_several_named_boxes() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("dev.yaml"), "hw:\n  cpus: 1\n").unwrap();
    std::fs::write(dir.path().join("ci.yaml"), "hw:\n  cpus: 2\n").unwrap();

    for r in ["dev", "ci"] {
        let out = setup_trusted_fixture(dir.path(), home.path(), r);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // A bare command cannot mean both.
    let ambiguous = run_terra_in(dir.path(), home.path(), &["stop"]);
    assert_eq!(ambiguous.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&ambiguous.stderr);
    assert!(stderr.contains("several boxes"), "{stderr}");
    assert!(stderr.contains("ci") && stderr.contains("dev"), "{stderr}");

    // A named one addresses exactly that box.
    let stop = run_terra_in(dir.path(), home.path(), &["ci", "stop"]);
    assert!(stop.status.success());
    assert!(String::from_utf8_lossy(&stop.stderr).contains("already stopped"));

    // A bare `ls` lists them rather than refusing, and names them by name:
    // the directory is the one thing they have in common.
    let listed = run_terra_in(dir.path(), home.path(), &["ls"]);
    let stdout = String::from_utf8_lossy(&listed.stdout);
    assert!(stdout.contains("dev") && stdout.contains("ci"), "{stdout}");

    // `--all` spans directories, so there each line carries its own.
    let everywhere = run_terra_in(dir.path(), home.path(), &["ls", "--all"]);
    let stdout = String::from_utf8_lossy(&everywhere.stdout);
    assert!(
        stdout.contains("(dev)") && stdout.contains("(ci)"),
        "{stdout}"
    );
    // `ls` takes no box names - it lists; the per-box question is `show`'s.
    assert_eq!(
        run_terra_in(dir.path(), home.path(), &["ls", "--all", "dev"])
            .status
            .code(),
        Some(2)
    );

    // Purging one box keeps the project's label for the sibling still there.
    let purged = run_terra_in(dir.path(), home.path(), &["ci", "rm", "--purge"]);
    assert!(
        purged.status.success(),
        "{}",
        String::from_utf8_lossy(&purged.stderr)
    );
    let everywhere = run_terra_in(dir.path(), home.path(), &["ls", "--all"]);
    let stdout = String::from_utf8_lossy(&everywhere.stdout);
    assert!(
        stdout.contains("(dev)") && !stdout.contains("(ci)"),
        "{stdout}"
    );
}

/// `prune` is for the moment a project directory was deleted, often with a
/// shell still inside it, so neither it, nor the `ls --all` that previews it,
/// nor an absolute `--project` may need a working directory.
#[cfg(unix)]
#[test]
fn prune_runs_from_a_deleted_working_directory() {
    let home = tempfile::tempdir().unwrap();
    let parent = tempfile::tempdir().unwrap();
    let project = parent.path().join("project");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("dev.yaml"), "hw:\n  cpus: 1\n").unwrap();
    let setup = setup_trusted_fixture(&project, home.path(), "dev");
    assert!(
        setup.status.success(),
        "{}",
        String::from_utf8_lossy(&setup.stderr)
    );

    let pruned = Command::new("sh")
        .args([
            "-c",
            r#"cd "$1" && rm -rf "$1" && "$2" ls --all && exec "$2" --project "$1" prune --yes"#,
            "sh",
        ])
        .arg(&project)
        .arg(env!("CARGO_BIN_EXE_terra"))
        .env("HOME", home.path())
        .output()
        .unwrap();
    let pruned_stderr = String::from_utf8_lossy(&pruned.stderr);
    assert!(pruned.status.success(), "{pruned_stderr}");
    assert!(
        pruned_stderr.contains("unmounted drive's mount point counts as gone"),
        "--yes still warns before removing: {pruned_stderr}"
    );
    let listed = run_terra_in(parent.path(), home.path(), &["ls", "--all", "--quiet"]);
    assert!(
        listed.status.success(),
        "{}",
        String::from_utf8_lossy(&listed.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&listed.stdout), "");
}

/// Setup fills in the manifest's vars and pins the mount host they choose.
/// The diff detects variable changes even when the recipe file stays the same.
#[test]
fn a_diff_detects_manifest_vars_that_changed_since_setup() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| run_terra_in(dir.path(), home.path(), args);
    let recipe = "vars: {cpus: 1, src: ./a}\nhw: {cpus: '${{ cpus }}'}\n\
                  workload: {run: 'true', mounts: ['${{ src }}:/src:ro']}\n";
    std::fs::write(dir.path().join("box.yaml"), recipe).unwrap();
    for directory in ["a", "b"] {
        std::fs::create_dir(dir.path().join(directory)).unwrap();
    }
    let manifest = |cpus: u8| {
        format!("boxes:\n  dev: {{recipe: ./box.yaml, vars: {{cpus: {cpus}, src: ./b}}}}\n")
    };
    std::fs::write(dir.path().join("terra.yaml"), manifest(2)).unwrap();
    let made = setup_manifest_fixture(dir.path(), home.path(), "dev");
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );
    let box_dir = find_only_box(home.path());
    let applied = std::fs::read_to_string(box_dir.join("recipe.yaml")).unwrap();
    assert!(applied.contains("cpus: 2"), "{applied}");
    assert!(applied.contains("./b:/src:ro"), "{applied}");
    let pinned = std::fs::read_to_string(box_dir.join("pinned-paths.yaml")).unwrap();
    let chosen = std::fs::canonicalize(dir.path().join("b")).unwrap();
    assert!(pinned.contains(&*chosen.to_string_lossy()), "{pinned}");
    assert!(
        !applied.contains("vars") && !applied.contains("${{"),
        "{applied}"
    );

    let updated_manifest = manifest(3);
    std::fs::write(dir.path().join("terra.yaml"), &updated_manifest).unwrap();
    let shown = run(&["dev", "show", "--diff"]);
    assert!(shown.status.success(), "{shown:?}");
    let stdout = String::from_utf8_lossy(&shown.stdout);
    assert!(stdout.contains("hw.cpus: 2 -> 3"), "{stdout}");
    assert!(stdout.contains("terra dev reconfigure"), "{stdout}");
    let recipe_hash = sha256(recipe);
    let manifest_hash = sha256(&updated_manifest);
    let recipe_pin = format!("--trust-recipe={recipe_hash}");
    let manifest_pin = format!("--trust-manifest={manifest_hash}");
    assert!(stdout.contains(&recipe_pin), "{stdout}");
    assert!(stdout.contains(&manifest_pin), "{stdout}");

    let shown = run(&["dev", "show", "--diff", "--json"]);
    assert!(shown.status.success(), "{shown:?}");
    let json: serde_json::Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(json["recipe_hash"], recipe_hash);
    assert_eq!(json["manifest_hash"], manifest_hash);
    assert!(json.get("review_hash").is_none(), "{json}");

    let refusal = run(&["dev", "reconfigure", &recipe_pin]);
    assert_eq!(refusal.status.code(), Some(1), "{refusal:?}");
    let error = String::from_utf8_lossy(&refusal.stderr);
    assert!(error.contains("cpus: 3"), "{error}");
    assert!(error.contains("--trust-manifest"), "{error}");
    assert_eq!(
        std::fs::read_to_string(box_dir.join("recipe.yaml")).unwrap(),
        applied
    );
    let applied = run(&["dev", "reconfigure", &recipe_pin, &manifest_pin]);
    assert!(applied.status.success(), "{applied:?}");
    let shown = run(&["dev", "show", "--json"]);
    assert!(shown.status.success(), "{shown:?}");
    let json: serde_json::Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(json["recipe"]["hw"]["cpus"], 3);

    let updated_manifest = format!("{updated_manifest}  sibling: ./unrelated.yaml\n");
    std::fs::write(dir.path().join("terra.yaml"), &updated_manifest).unwrap();
    assert_trust_mismatch(
        &run(&["dev", "reconfigure", &recipe_pin, &manifest_pin]),
        "--trust-manifest",
        &sha256(&updated_manifest),
    );

    std::fs::remove_file(dir.path().join("box.yaml")).unwrap();
    let missing = run(&["dev", "show", "--diff"]);
    assert_eq!(missing.status.code(), Some(1), "{missing:?}");
    assert!(String::from_utf8_lossy(&missing.stderr).contains("recipe not found"));
}

/// `terra.yaml` maps the project's box names to recipes. A guest that can write
/// it (it lives in the tree boxes share) can repoint a name or change its vars,
/// and applying either is gated at `terra setup` - see
/// `a_recipe_a_sibling_box_could_have_written_is_not_applied_silently`.
#[test]
fn the_manifest_names_the_projects_boxes() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("dev-recipe.yaml"), "hw:\n  cpus: 3\n").unwrap();
    std::fs::write(dir.path().join("ci-recipe.yaml"), "hw:\n  cpus: 2\n").unwrap();
    std::fs::write(
        dir.path().join("terra.yaml"),
        "boxes:\n  dev: ./dev-recipe.yaml\n  ci: ./ci-recipe.yaml\n",
    )
    .unwrap();

    // With several declared and none set up, the bare form names them rather
    // than guessing - without reading any of them.
    let bare = run_terra_in(dir.path(), home.path(), &[]);
    assert_eq!(bare.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&bare.stderr);
    assert!(stderr.contains("name one: ci, dev"), "{stderr}");

    // A manifest name resolves through its reference and names the box.
    let made = setup_manifest_fixture(dir.path(), home.path(), "dev");
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );
    let state = find_only_box(home.path());
    assert_eq!(state.file_name().unwrap(), "dev");
    let applied = std::fs::read_to_string(state.join("recipe.yaml")).unwrap();
    assert!(applied.contains("cpus: 3"), "{applied}");

    // A bare word in neither the manifest nor on disk: the manifest is where a
    // new box is declared, and the error gives the entry to add.
    let missing = run_terra_in(dir.path(), home.path(), &["nope", "setup"]);
    assert_eq!(missing.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(stderr.contains("no recipe for box 'nope'"), "{stderr}");
    assert!(stderr.contains("nope: ./nope.yaml"), "{stderr}");

    // A manifest entry pointing nowhere blames the manifest, not the argument.
    std::fs::write(
        dir.path().join("terra.yaml"),
        "boxes:\n  dev: ./gone.yaml\n",
    )
    .unwrap();
    let dangling = run_terra_in(dir.path(), home.path(), &["dev", "setup"]);
    assert_eq!(dangling.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&dangling.stderr);
    assert!(stderr.contains("terra.yaml"), "{stderr}");
}

/// `terra ls --all` answers "what boxes are on this machine, and which are up" -
/// which only has an answer at all because every box's state is in one
/// directory. The project directories are named by a hash, so the listing reads
/// the `path` file each records rather than the names on disk.
#[test]
fn ls_all_lists_boxes_by_the_directory_they_belong_to() {
    let home = tempfile::tempdir().unwrap();
    let one = tempfile::tempdir().unwrap();
    let two = tempfile::tempdir().unwrap();
    let one_dir = project_path(one.path());
    let two_dir = project_path(two.path());

    // On stderr: the listing is what a caller redirects, and this is a hint
    // about there being none rather than a line of it.
    let empty = run_terra_in(one.path(), home.path(), &["ls", "--all"]);
    assert!(
        String::from_utf8_lossy(&empty.stderr).contains("no boxes on this machine"),
        "{}",
        String::from_utf8_lossy(&empty.stderr)
    );
    assert!(empty.stdout.is_empty(), "the listing itself is empty");

    // An explicit recipe, so each box is actually built: a bare `terra setup`
    // in an empty directory scaffolds a starter and stops, leaving nothing to
    // call "stopped".
    for d in [one.path(), two.path()] {
        std::fs::write(d.join("b.yaml"), "hw:\n  cpus: 1\n").unwrap();
        let out = setup_trusted_fixture(d, home.path(), "b");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let out = run_terra_in(one.path(), home.path(), &["ls", "--all"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    for dir in [&one_dir, &two_dir] {
        assert!(
            stdout.contains(&format!("{} (b)", dir.display())),
            "{stdout}"
        );
    }
    // Set up but never booted: setup's VM has exited, so there is a
    // filesystem and nothing holding the lock.
    assert_eq!(stdout.matches("stopped").count(), 2, "{stdout}");

    // A box outlives the directory it was made for, and says so rather than
    // being quietly dropped from the listing - it still owns a filesystem.
    let gone = two_dir.clone();
    two.close().unwrap();
    let out = run_terra_in(one.path(), home.path(), &["ps", "--all"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&format!("gone         {} (b)", gone.display())),
        "{stdout}"
    );

    // `rm --purge` on the last box of a directory clears its project entry
    // too: nothing left for `ls` to list forever.
    let removed = run_terra_in(one.path(), home.path(), &["rm", "--purge"]);
    assert!(removed.status.success());
    let out = run_terra_in(one.path(), home.path(), &["ls", "--all"]);
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains(&one_dir.display().to_string()),
        "rm --purge left the project listed"
    );
}

/// `terra exec` talks to the live agent, so a box that is not up has nothing to
/// run the command on - and it must say so rather than dialling a socket that
/// is not there. (What exec does on a *running* box is the boot suite's job.)
#[test]
fn exec_on_a_box_that_is_not_running_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("dev.yaml"), "hw:\n  cpus: 1\n").unwrap();
    assert!(
        setup_trusted_fixture(dir.path(), home.path(), "dev")
            .status
            .success()
    );

    let out = run_terra_in(dir.path(), home.path(), &["dev", "exec", "--", "id", "-u"]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("is not running"), "{stderr}");

    // …and `--root` reaches the same check rather than a different path.
    let rooted = run_terra_in(
        dir.path(),
        home.path(),
        &["dev", "exec", "--root", "--", "id", "-u"],
    );
    assert_eq!(rooted.status.code(), Some(1));

    // A command is required: with nothing after `--` there is nothing to run.
    assert_eq!(
        run_terra_in(dir.path(), home.path(), &["dev", "exec"])
            .status
            .code(),
        Some(2),
        "clap should refuse an exec with no command"
    );
}

/// A mistake in the *command line* exits 2, as every clap usage error does -
/// never 1, which is what a box that ran and failed exits with. Both halves
/// used to disagree: clap's own refusals exited 2 while the two `Cli::validate`
/// raises came back as ordinary errors and exited 1, so a script could not tell
/// "you typed this wrong" from "the workload failed".
///
/// Pinned here rather than in `cli::tests`, because the exit code is the part
/// no unit test sees: `validate` hands back a `Result` either way, and what
/// turned it into a status was the call site.
#[test]
fn a_command_line_terra_refuses_exits_as_a_usage_error() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    for args in [
        // The boot flags shape a boot, and a verb is not one.
        &["dev", "-d", "stop"][..],
        &["dev", "--foreground", "logs"][..],
        &["--root", "exec", "--", "ls"][..],
        // `ls` asks about the directory, so it takes no box before it.
        &["dev", "ls"][..],
        // …and clap's own, which this must not have drifted away from.
        &["--no-such-flag"][..],
        &["ls", "--all", "dev"][..],
    ] {
        let out = run_terra_in(dir.path(), home.path(), args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
    }

    // The refusals still say what to do instead - an exit code is not an
    // explanation.
    let flagged = run_terra_in(dir.path(), home.path(), &["dev", "-d", "stop"]);
    let stderr = String::from_utf8_lossy(&flagged.stderr);
    assert!(stderr.contains("boot flags"), "{stderr}");
    assert!(
        stderr.contains("drop `stop` to start the box"),
        "the way to do it: {stderr}"
    );

    let boxed = run_terra_in(dir.path(), home.path(), &["dev", "ls"]);
    let stderr = String::from_utf8_lossy(&boxed.stderr);
    assert!(stderr.contains("terra ls"), "{stderr}");
}

/// A bare start with no terminal and neither `-d` nor `--foreground` is
/// refused, naming both - it used to silently run the VM in this process,
/// which turned any redirected script into a hung foreground VM. Refused
/// before a VM exists, so no KVM is needed to test it.
#[test]
fn a_bare_start_without_a_terminal_names_both_ways_to_run() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("dev.yaml"), "hw:\n  cpus: 1\n").unwrap();
    assert!(
        setup_trusted_fixture(dir.path(), home.path(), "dev")
            .status
            .success()
    );

    let out = run_terra_in(dir.path(), home.path(), &["dev"]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("-d"), "{stderr}");
    assert!(stderr.contains("--foreground"), "{stderr}");
}

/// A box that was never set up is "no box" to every verb that acts on an
/// existing one - not "nothing is running" or "no log", which answer a question
/// about a box that does not exist and send the user off to boot it.
///
/// `rm` reaches the same answer by its own route: it takes the box as an
/// address whether or not a recipe was ever applied (a setup that died mid-way
/// leaves state and no recipe), so what it refuses on is having nothing on disk
/// at all. It used to be the one verb that answered a name nobody has with
/// success.
#[test]
fn every_verb_that_needs_a_box_says_when_there_is_none() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    for args in [
        &["typo", "exec", "--", "ls"][..],
        &["typo", "put", "a.txt", "/a"][..],
        &["typo", "get", "/a", "a.txt"][..],
        &["typo", "stop"][..],
        &["typo", "logs"][..],
        &["typo", "rm"][..],
    ] {
        let out = run_terra_in(dir.path(), home.path(), args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("no box 'typo'"), "{args:?}: {stderr}");
        assert!(!stderr.contains("not running"), "{args:?}: {stderr}");
        assert!(!stderr.contains("no log"), "{args:?}: {stderr}");
    }
}

/// Every message about a box names it - the name somebody gave it *and* the
/// directory it belongs to. One directory can hold several boxes, so "nothing is
/// running in /home/me/project" answered about none of them in particular.
#[test]
fn a_message_about_a_box_names_the_box() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("dev.yaml"), "hw:\n  cpus: 1\n").unwrap();
    assert!(
        setup_trusted_fixture(dir.path(), home.path(), "dev")
            .status
            .success()
    );
    let named = format!("dev ({})", project_path(dir.path()).display());
    let stopped = run_terra_in(dir.path(), home.path(), &["dev", "stop"]);
    let stderr = String::from_utf8_lossy(&stopped.stderr);
    assert!(stderr.contains(&named), "{stderr}");
    let exec = run_terra_in(dir.path(), home.path(), &["dev", "exec", "--", "ls"]);
    let stderr = String::from_utf8_lossy(&exec.stderr);
    assert!(stderr.contains(&named), "{stderr}");
}

/// `dev` is not even set up, so any later check would name the box instead.
#[test]
fn exec_refuses_a_bad_env_entry_before_looking_for_the_box() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    for (entry, reason) in [
        ("TERRA_TEST_UNSET", "is not set on the host"),
        ("=x", "empty variable name"),
    ] {
        let args = ["dev", "exec", "--env", entry, "--", "true"];
        let refused = run_terra_in(dir.path(), home.path(), &args);
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(stderr.contains(reason), "{entry}: {stderr}");
    }
}

/// A bare `terra` with nothing set up never sets one up, terminal or not: only
/// `terra <box> setup` creates or applies a box, so it says what to run instead.
#[test]
fn the_bare_form_without_a_recipe_says_how_to_set_one_up() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let out = run_terra_in(dir.path(), home.path(), &[]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("no box"), "{stderr}");
    assert!(stderr.contains("terra dev setup"), "{stderr}");
}

/// Box names and terra's own words share one namespace, because using a box is
/// `terra <box>` - so terra's words are reserved.
#[test]
fn a_terra_word_cannot_name_a_box() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    // The bare `terra logs` is the log viewer, as it always was.
    let shadowed = run_terra_in(dir.path(), home.path(), &["logs"]);
    assert!(!shadowed.status.success());
    let stderr = String::from_utf8_lossy(&shadowed.stderr);
    assert!(stderr.contains("no box"), "{stderr}");

    // …and the names people actually give sandboxes still work.
    std::fs::write(dir.path().join("dev.yaml"), "hw:\n  cpus: 1\n").unwrap();
    let ok = setup_trusted_fixture(dir.path(), home.path(), "dev");
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert_eq!(find_only_box(home.path()).file_name().unwrap(), "dev");
}

/// One line per box - its state and its name; the recipe's details are `show`'s
/// job. `running` needs a VM, so the boot suite covers it; the other two states
/// and the empty directory are pinned here.
#[test]
fn ls_reports_a_state_line_per_box() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let dir_path = project_path(dir.path());

    // No boxes and nothing declared: says so, and is not an error. On stderr,
    // because the listing is what a caller redirects and this is a hint about
    // there being none rather than a line of it.
    let empty = run_terra_in(dir.path(), home.path(), &["ls"]);
    assert!(empty.status.success());
    let stderr = String::from_utf8_lossy(&empty.stderr);
    assert!(stderr.contains("no boxes in"), "{stderr}");
    assert!(stderr.contains(&dir_path.display().to_string()), "{stderr}");
    assert!(empty.stdout.is_empty(), "the listing itself is empty");

    // Declared in the manifest but never set up: listed, as not created -
    // `terra <box> setup` builds it from that recipe, so it is a box worth reporting.
    // No `files:` line: there are no files to point at yet.
    std::fs::write(dir.path().join("terra.yaml"), "boxes:\n  b: ./b.yaml\n").unwrap();
    std::fs::write(dir.path().join("b.yaml"), "hw:\n  cpus: 1\n").unwrap();
    let declared = run_terra_in(dir.path(), home.path(), &["ls"]);
    let stdout = String::from_utf8_lossy(&declared.stdout);
    assert!(stdout.contains("not_created"), "{stdout}");
    assert!(stdout.contains('b'), "{stdout}");
    assert!(!stdout.contains("files:"), "{stdout}");

    // Set up: created, not running.
    let setup = setup_manifest_fixture(dir.path(), home.path(), "b");
    assert!(
        setup.status.success(),
        "{}",
        String::from_utf8_lossy(&setup.stderr)
    );
    let created = run_terra_in(dir.path(), home.path(), &["ls"]);
    let stdout = String::from_utf8_lossy(&created.stdout);
    assert!(stdout.contains("stopped"), "{stdout}");
    assert!(!stdout.contains("not_created"), "{stdout}");
    // A box on disk says where its files are - the state dir's name is a hash,
    // so nothing else can.
    assert!(
        stdout.contains(&format!("files: {}", find_only_box(home.path()).display())),
        "{stdout}"
    );

    // `--tsv` is the format scripts (the boot suite's runner included)
    // may rely on: one tab-separated line per box - state, name, directory,
    // files - and nothing else. The human listing above stays free to change.
    let tsv = run_terra_in(dir.path(), home.path(), &["ls", "--tsv"]);
    assert!(tsv.status.success());
    let stdout = String::from_utf8_lossy(&tsv.stdout);
    assert_eq!(
        stdout.trim_end(),
        format!(
            "stopped\tb\t{}\t{}",
            dir_path.display(),
            find_only_box(home.path()).display()
        ),
        "{stdout}"
    );

    // An empty directory is empty output, not prose a script would trip over.
    let none = tempfile::tempdir().unwrap();
    let empty = run_terra_in(none.path(), home.path(), &["ls", "--tsv"]);
    assert!(empty.status.success());
    assert!(empty.stdout.is_empty(), "{:?}", empty.stdout);
}

#[test]
fn ls_state_filters_apply_to_every_format() {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let removed_project = tempfile::tempdir().unwrap();
    let project_dir_label = project_path(project.path());
    let removed_path = project_path(removed_project.path());

    for dir in [project.path(), removed_project.path()] {
        std::fs::write(dir.join("b.yaml"), "hw:\n  cpus: 1\n").unwrap();
    }
    std::fs::write(project.path().join("c.yaml"), "hw:\n  cpus: 1\n").unwrap();
    std::fs::write(
        project.path().join("terra.yaml"),
        "boxes:\n  b: ./b.yaml\n  c: ./c.yaml\n",
    )
    .unwrap();
    for setup in [
        setup_manifest_fixture(project.path(), home.path(), "b"),
        setup_trusted_fixture(removed_project.path(), home.path(), "b"),
    ] {
        assert!(
            setup.status.success(),
            "{}",
            String::from_utf8_lossy(&setup.stderr)
        );
    }
    removed_project.close().unwrap();

    // Repeated values and comma-separated values form the same union.
    let human = run_terra_in(
        project.path(),
        home.path(),
        &["ls", "--state", "stopped", "--state", "not_created"],
    );
    assert!(human.status.success());
    let stdout = String::from_utf8_lossy(&human.stdout);
    let rows: Vec<(&str, &str)> = stdout
        .lines()
        .filter(|line| !line.starts_with("  files:"))
        .map(|line| {
            let mut fields = line.split_whitespace();
            (fields.next().unwrap(), fields.next().unwrap())
        })
        .collect();
    assert_eq!(rows, [("stopped", "b"), ("not_created", "c")]);

    let json = run_terra_in(
        project.path(),
        home.path(),
        &["ls", "--state", "stopped,not_created", "--json"],
    );
    assert!(json.status.success());
    let entries: Vec<serde_json::Value> = serde_json::from_slice(&json.stdout).unwrap();
    let states: Vec<(&str, &str)> = entries
        .iter()
        .map(|entry| {
            (
                entry["name"].as_str().unwrap(),
                entry["state"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(states, [("b", "stopped"), ("c", "not_created")]);

    let tsv = run_terra_in(
        project.path(),
        home.path(),
        &[
            "ls",
            "--state",
            "stopped",
            "--state",
            "not_created",
            "--tsv",
        ],
    );
    assert!(tsv.status.success());
    let stdout = String::from_utf8_lossy(&tsv.stdout);
    let rows: Vec<Vec<&str>> = stdout
        .lines()
        .map(|line| line.split('\t').take(2).collect())
        .collect();
    assert_eq!(rows, [["stopped", "b"], ["not_created", "c"]]);

    // `--all` keeps same-named boxes from different projects as separate lines.
    let quiet = run_terra_in(
        project.path(),
        home.path(),
        &["ls", "--all", "--state", "stopped,gone", "--quiet"],
    );
    assert!(quiet.status.success());
    assert_eq!(String::from_utf8_lossy(&quiet.stdout), "b\nb\n");

    // The origin directory is gone, but its box remains available to --all.
    let all = run_terra_in(
        project.path(),
        home.path(),
        &["ls", "--all", "--state", "gone"],
    );
    let stdout = String::from_utf8_lossy(&all.stdout);
    assert!(
        stdout.contains(&format!("{} (b)", removed_path.display())),
        "{stdout}"
    );
    assert!(
        !stdout.contains(&format!("{} (b)", project_dir_label.display())),
        "{stdout}"
    );
}

#[test]
fn ls_state_filters_succeed_with_no_matches() {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join("terra.yaml"),
        "boxes:\n  dev: ./dev.yaml\n",
    )
    .unwrap();

    let no_match = run_terra_in(project.path(), home.path(), &["ls", "--state", "running"]);
    assert!(no_match.status.success());
    assert_eq!(no_match.stdout, [] as [u8; 0]);
    assert!(
        String::from_utf8_lossy(&no_match.stderr).contains("no boxes match the requested states")
    );
    let empty_json = run_terra_in(
        project.path(),
        home.path(),
        &["ls", "--state", "setting_up", "--json"],
    );
    assert!(empty_json.status.success());
    assert_eq!(
        serde_json::from_slice::<Vec<serde_json::Value>>(&empty_json.stdout)
            .unwrap()
            .len(),
        0
    );
    for format in ["--tsv", "--quiet"] {
        let empty = run_terra_in(
            project.path(),
            home.path(),
            &["ls", "--state", "setting_up", format],
        );
        assert!(empty.status.success(), "{format}");
        assert!(empty.stdout.is_empty(), "{format}: {:?}", empty.stdout);
    }
}

/// A box is self-contained: without its recipe file it is set up again from the saved recipe.
#[test]
fn a_box_whose_recipe_file_is_gone_is_set_up_from_the_saved_one() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let source = dir.path().join("ci.yaml");
    let recipe = "vars: {cpus: 1}\nhw: {cpus: '${{ cpus }}'}\n";
    std::fs::write(&source, recipe).unwrap();
    let run = |args: &[&str]| run_terra_in(dir.path(), home.path(), args);
    let recipe_pin = format!("--trust-recipe={}", sha256(recipe));
    let first = complete_setup_fixture(dir.path(), home.path(), &["ci", "setup", &recipe_pin]);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );

    let saved = std::fs::read(find_only_box(home.path()).join("recipe.yaml")).unwrap();
    assert_ne!(saved, recipe.as_bytes());
    let saved_hash = sha256(&saved);
    let saved_pin = format!("--trust-recipe={saved_hash}");
    std::fs::remove_file(&source).unwrap();
    assert_trust_mismatch(
        &run(&["ci", "setup", "--dry-run", &recipe_pin]),
        "--trust-recipe",
        &saved_hash,
    );
    let by_name = complete_setup_fixture(dir.path(), home.path(), &["ci", "setup", &saved_pin]);
    let stderr = String::from_utf8_lossy(&by_name.stderr);
    assert!(by_name.status.success(), "{stderr}");
    assert!(
        stderr.contains("saved recipe") && stderr.contains("ci.yaml"),
        "{stderr}"
    );

    std::fs::write(
        dir.path().join("terra.yaml"),
        "boxes:\n  unrelated: ./other.yaml\n",
    )
    .unwrap();
    let preview = run(&["ci", "setup", "--dry-run", &saved_pin]);
    assert!(preview.status.success(), "{preview:?}");
    let review = String::from_utf8_lossy(&preview.stderr);
    assert!(review.contains(&saved_pin), "{review}");
    assert!(!review.contains("--trust-manifest"), "{review}");
    for args in [
        &["ci", "setup", "--dry-run", &saved_pin, "--trust-manifest"][..],
        &["ci", "reconfigure", &saved_pin, "--trust-manifest"],
    ] {
        let out = run(args);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains("--trust-manifest"), "{error}");
        assert!(error.contains("terra.yaml"), "{error}");
    }
}

#[test]
fn a_malformed_pin_cannot_inject_lines_into_the_error() {
    for flag in ["--trust-recipe", "--trust-manifest"] {
        let pin = format!("{flag}=bad\nforged");
        let output = run_terra_command(&["dev", "setup", &pin]);
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(r"bad\nforged"), "{error}");
        assert!(!error.contains("\nforged"), "{error}");
    }
}

fn review_note<'a>(shown: &'a serde_json::Value, at: &str) -> &'a str {
    shown["notes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|note| note["at"] == at)
        .and_then(|note| note["text"].as_str())
        .unwrap_or_else(|| panic!("missing note for {at} in {shown}"))
}

#[test]
fn show_prints_inline_env_but_never_env_file_values() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("box.yaml"),
        "env: {FOO: visible}\nenv_file: ./secrets.env\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("secrets.env"), "FOO=sk-secret\n").unwrap();
    setup_trusted_fixture(dir.path(), home.path(), "box");
    let show = |args: &[&str]| {
        let out = run_terra_in(dir.path(), home.path(), args);
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8(out.stdout).unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(!stdout.contains("sk-secret") && !stderr.contains("sk-secret"));
        assert!(stderr.contains("inline env: values"), "{stderr}");
        stdout
    };

    let yaml = show(&["box", "show"]);
    assert!(yaml.contains("FOO: visible"), "{yaml}");
    assert!(yaml.contains("Overrides matching env:"), "{yaml}");
    assert!(yaml.contains("Check for secrets before sharing"), "{yaml}");

    let json = show(&["box", "show", "--json"]);
    let shown: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(shown["recipe"]["env"]["FOO"], "visible");
    assert!(review_note(&shown, "env").contains("Check for secrets before sharing"));
}

fn sha256(contents: impl AsRef<[u8]>) -> String {
    let mut hash = String::new();
    for byte in Sha256::digest(contents) {
        write!(hash, "{byte:02x}").unwrap();
    }
    hash
}

fn assert_trust_mismatch(out: &Output, flag: &str, current_hash: &str) {
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains(flag), "{error}");
    assert!(error.contains("does not match"), "{error}");
    assert!(!error.contains(current_hash), "{error}");
    assert!(!error.contains("reviewing"), "{error}");
}

#[test]
fn unattended_dry_run_reviews_a_recipe_without_applying_it() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let file = dir.path().join("dev.yaml");
    let run = |args: &[&str]| run_terra_in(dir.path(), home.path(), args);
    let recipe = "# original comment\r\nenv: {TOKEN: first-secret}\r\n";
    std::fs::write(&file, recipe).unwrap();
    let hash = sha256(recipe);
    let pin = format!("--trust-recipe={hash}");

    let preview = run(&["dev", "setup", "--dry-run"]);
    assert!(preview.status.success(), "{preview:?}");
    assert!(preview.stdout.is_empty(), "{preview:?}");
    let review = String::from_utf8_lossy(&preview.stderr);
    assert!(review.contains("setup would build dev"), "{review}");
    assert!(review.contains("No changes were made."), "{review}");
    assert!(review.contains(&pin), "{review}");
    assert!(!review.contains("--trust-manifest"), "{review}");
    assert!(
        review.contains("TOKEN:") && review.contains("(redacted)"),
        "{review}"
    );
    assert!(!review.contains("first-secret"), "{review}");
    assert!(!home.path().join(".terra").exists());

    let refusal = run(&["dev", "setup"]);
    assert_eq!(refusal.status.code(), Some(1), "{refusal:?}");
    let error = String::from_utf8_lossy(&refusal.stderr);
    assert!(error.contains("needs approval to build dev"), "{error}");
    assert!(
        error.contains("TOKEN:") && error.contains("(redacted)"),
        "{error}"
    );
    assert!(!error.contains("first-secret"), "{error}");
    assert!(error.contains("--trust-recipe"), "{error}");
    assert!(!error.contains("--trust-manifest"), "{error}");

    let accepted = run(&["dev", "setup", "--dry-run", &pin]);
    assert!(accepted.status.success(), "{accepted:?}");
    assert!(String::from_utf8_lossy(&accepted.stderr).contains(&pin));
    let surplus = run(&["dev", "setup", "--dry-run", &pin, "--trust-manifest"]);
    assert_eq!(surplus.status.code(), Some(1), "{surplus:?}");
    let error = String::from_utf8_lossy(&surplus.stderr);
    assert!(error.contains("--trust-manifest"), "{error}");
    assert!(!home.path().join(".terra").exists());
    for edited in [
        "env: {TOKEN: first-secret}\n",
        "env: {TOKEN: second-secret}\n",
    ] {
        std::fs::write(&file, edited).unwrap();
        let current_hash = sha256(edited);
        for args in [
            &["dev", "setup", &pin][..],
            &["dev", "setup", "--dry-run", &pin],
        ] {
            let stale = run(args);
            assert_trust_mismatch(&stale, "--trust-recipe", &current_hash);
            let error = String::from_utf8_lossy(&stale.stderr);
            assert!(!error.contains("TOKEN:"), "{error}");
            assert!(!error.contains("-secret"), "{error}");
        }
    }
    assert!(!home.path().join(".terra").exists());
}

/// The manifest entry picks the recipe and fills its vars, so trusting the recipe file alone
/// still leaves the whole effective recipe to review.
#[test]
fn trusting_the_recipe_file_alone_does_not_approve_its_manifest_entry() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| run_terra_in(dir.path(), home.path(), args);
    let recipe = "vars: {overridden: default-secret}\n\
                  hw: {cpus: 7}\n\
                  env: {TOKEN: '${{ overridden }}', INLINE: inline-secret}\n";
    let manifest = concat!(
        "boxes:\n",
        "  dev: {recipe: ./source.yaml, vars: {overridden: override-secret}}\n",
        "  sibling: ./unrelated.yaml\n",
    );
    std::fs::write(dir.path().join("source.yaml"), recipe).unwrap();
    std::fs::write(dir.path().join("terra.yaml"), manifest).unwrap();
    let recipe_pin = format!("--trust-recipe={}", sha256(recipe));
    let manifest_pin = format!("--trust-manifest={}", sha256(manifest));

    for verb in ["setup", "reconfigure"] {
        let out = run(&["dev", verb, "--trust-manifest"]);
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains("--trust-recipe"), "{error}");
    }

    let preview = run(&["dev", "setup", "--dry-run"]);
    assert!(preview.status.success(), "{preview:?}");
    let review = String::from_utf8_lossy(&preview.stderr);
    assert!(review.contains(&recipe_pin), "{review}");
    assert!(review.contains(&manifest_pin), "{review}");
    assert!(
        review.contains("TOKEN:") && review.contains("INLINE:"),
        "{review}"
    );
    assert!(review.contains("cpus: 7"), "{review}");
    assert!(!review.contains("-secret"), "{review}");

    let untrusted = run(&["dev", "setup"]);
    assert_eq!(untrusted.status.code(), Some(1), "{untrusted:?}");
    let error = String::from_utf8_lossy(&untrusted.stderr);
    assert!(
        error.contains("--trust-recipe") && error.contains("--trust-manifest"),
        "{error}"
    );
    assert!(
        error.contains("TOKEN:") && error.contains("INLINE:"),
        "{error}"
    );
    assert!(
        error.contains("cpus: 7") && error.contains("(redacted)"),
        "{error}"
    );
    assert!(!error.contains("-secret"), "{error}");

    for flag in ["--trust-recipe", &recipe_pin] {
        let partial = run(&["dev", "setup", flag]);
        assert_eq!(partial.status.code(), Some(1), "{partial:?}");
        let error = String::from_utf8_lossy(&partial.stderr);
        assert!(error.contains("--trust-manifest"), "{error}");
        assert!(
            error.contains("cpus: 7") && error.contains("(redacted)"),
            "{error}"
        );
        assert!(!error.contains("-secret"), "{error}");
    }
    assert!(!home.path().join(".terra").exists());

    let both = run(&["dev", "setup", "--dry-run", &recipe_pin, &manifest_pin]);
    assert!(both.status.success(), "{both:?}");
    let review = String::from_utf8_lossy(&both.stderr);
    assert!(review.contains(&recipe_pin), "{review}");
    assert!(review.contains(&manifest_pin), "{review}");
    assert!(!home.path().join(".terra").exists());

    let args = ["dev", "setup", &recipe_pin, &manifest_pin];
    let applied = complete_setup_fixture(dir.path(), home.path(), &args);
    assert!(
        !String::from_utf8_lossy(&applied.stderr).contains("reviewing"),
        "{applied:?}"
    );
    let saved = std::fs::read_to_string(find_only_box(home.path()).join("recipe.yaml")).unwrap();
    assert!(saved.contains("override-secret"), "{saved}");
}

#[test]
fn a_dry_run_validates_the_env_file_without_hashing_its_contents() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let recipe = "env_file: ./secrets.env\n";
    let env = dir.path().join("secrets.env");
    let run = |args: &[&str]| run_terra_in(dir.path(), home.path(), args);
    std::fs::write(dir.path().join("dev.yaml"), recipe).unwrap();
    let pin = format!("--trust-recipe={}", sha256(recipe));
    for contents in ["TOKEN=first-secret\n", "TOKEN=second-secret\n"] {
        std::fs::write(&env, contents).unwrap();
        let preview = run(&["dev", "setup", "--dry-run", &pin]);
        assert!(preview.status.success(), "{preview:?}");
        let review = String::from_utf8_lossy(&preview.stderr);
        assert!(review.contains(&pin), "{review}");
        assert!(!review.contains("-secret"), "{review}");
    }

    std::fs::write(&env, "malformed-secret\n").unwrap();
    let preview = run(&["dev", "setup", "--dry-run"]);
    assert_eq!(preview.status.code(), Some(1), "{preview:?}");
    let error = String::from_utf8_lossy(&preview.stderr);
    assert!(error.contains("invalid env file line 1"), "{error}");
    assert!(!error.contains("malformed-secret"), "{error}");
    assert!(!error.contains("--trust-recipe="), "{error}");
    assert!(!home.path().join(".terra").exists());
}

#[test]
fn show_and_setup_review_the_guest_paths_the_box_uses() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let file = dir.path().join("dev.yaml");
    let recipe = "setup: {mounts: ['./src:/tmp/../opt:ro'], workdir: /tmp/../opt}\n\
                  workload: {mounts: ['./src:/work/../etc:ro'], workdir: /home/terri/../../etc}\n\
                  volumes: [{name: data, guest: /tmp/../data, size_mib: 8}]\n";
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(&file, recipe).unwrap();
    let preview = run_terra_in(dir.path(), home.path(), &["dev", "setup", "--dry-run"]);
    assert!(preview.status.success(), "{preview:?}");
    let review = String::from_utf8_lossy(&preview.stderr);
    assert!(review.contains("./src:/opt:ro"), "{review}");
    assert!(review.contains("./src:/etc:ro"), "{review}");

    setup_trusted_fixture(dir.path(), home.path(), "dev");
    let shown = run_terra_in(dir.path(), home.path(), &["dev", "show", "--json"]);
    assert!(shown.status.success(), "{shown:?}");
    let json: serde_json::Value = serde_json::from_slice(&shown.stdout).unwrap();
    let review = &json["recipe"];
    assert_eq!(review["setup"]["mounts"][0], "./src:/opt:ro");
    assert_eq!(review["setup"]["workdir"], "/opt");
    assert_eq!(review["workload"]["mounts"][0], "./src:/etc:ro");
    assert_eq!(review["workload"]["workdir"], "/etc");
    assert_eq!(review["volumes"][0]["guest"], "/data");
}

#[test]
fn show_prints_the_effective_recipe_without_hashes() {
    let dir = tempfile::Builder::new()
        .prefix("terra project ")
        .tempdir()
        .unwrap();
    let home = tempfile::tempdir().unwrap();
    let recipe = "hw: {cpus: 3}\nworkload: {sudo: [' apk ']}\n";
    std::fs::write(dir.path().join("dev.yaml"), recipe).unwrap();
    setup_trusted_fixture(dir.path(), home.path(), "dev");
    let yaml = run_terra_in(dir.path(), home.path(), &["dev", "show"]);
    assert!(yaml.status.success(), "{yaml:?}");
    let yaml = String::from_utf8_lossy(&yaml.stdout);
    assert!(yaml.contains("cpus: 3"), "{yaml}");
    assert!(!yaml.contains("hash"), "{yaml}");
    assert!(!yaml.contains("--trust-recipe"), "{yaml}");
    let json = run_terra_in(dir.path(), home.path(), &["dev", "show", "--json"]);
    assert!(json.status.success(), "{json:?}");
    let json: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    for field in ["review_hash", "recipe_hash", "manifest_hash"] {
        assert!(json.get(field).is_none(), "{json}");
    }
    assert_eq!(json["recipe"]["hw"]["cpus"], 3);
    assert_eq!(json["recipe"]["workload"]["sudo"][0], "apk");
    assert!(review_note(&json, "setup.network.mode").contains("allowlist"));
}

#[test]
fn show_without_a_box_suggests_setup() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("dev.yaml"), "hw: {cpus: 2}\n").unwrap();
    for args in [
        &["show"][..],
        &["show", "--diff"],
        &["dev", "show", "--json"],
    ] {
        let out = run_terra_in(dir.path(), home.path(), args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains("`terra dev setup"), "{args:?}: {error}");
    }
    assert!(!home.path().join(".terra").exists());
}

#[test]
fn show_keeps_the_saved_recipe_as_the_project_recipe_changes() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let source = dir.path().join("dev.yaml");
    std::fs::write(&source, "hw:\n  cpus: 3\n").unwrap();
    setup_trusted_fixture(dir.path(), home.path(), "dev");
    let show = |args: &[&str]| {
        let out = run_terra_in(dir.path(), home.path(), args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        assert!(out.stderr.is_empty(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let saved = show(&["dev", "show"]);
    assert!(saved.contains("cpus: 3"), "{saved}");
    let json = show(&["dev", "show", "--json"]);
    for recipe in [Some("hw:\n  cpus: 4\n"), Some("hw: ["), None] {
        match recipe {
            Some(recipe) => std::fs::write(&source, recipe).unwrap(),
            None => std::fs::remove_file(&source).unwrap(),
        }
        assert_eq!(show(&["show"]), saved);
        assert_eq!(show(&["dev", "show", "--json"]), json);
    }
}

#[test]
fn a_diff_previews_the_same_changes_and_hash_that_reconfigure_applies() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| run_terra_in(dir.path(), home.path(), args);
    let source = dir.path().join("dev.yaml");
    std::fs::write(&source, "hw: {cpus: 1}\n").unwrap();
    setup_trusted_fixture(dir.path(), home.path(), "dev");
    let show = |flags: &[&str]| {
        let out = run(&[&["dev", "show", "--json"][..], flags].concat());
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    let original = show(&[]);
    let formatted = "# only formatting\nhw: {cpus: 1, mem_mib: 1024}\n";
    std::fs::write(&source, formatted).unwrap();
    let unchanged = show(&["--diff"]);
    assert_eq!(unchanged["action"], "none");
    assert_eq!(unchanged["changes"], serde_json::json!([]));
    assert_eq!(unchanged["recipe_hash"], sha256(formatted));

    let recipe = "hw: {cpus: 3}\n";
    std::fs::write(&source, recipe).unwrap();
    let diff = show(&["--diff"]);
    assert_eq!(diff["action"], "reconfigure");
    let hash = sha256(recipe);
    assert_eq!(diff["recipe_hash"], hash);
    assert!(diff.get("manifest_hash").is_none(), "{diff}");
    assert!(diff.get("review_hash").is_none(), "{diff}");
    assert_eq!(
        diff["changes"],
        serde_json::json!([
            {"field": "hw.cpus", "before": 1, "after": 3}
        ])
    );
    let text = run(&["dev", "show", "--diff"]);
    assert!(text.status.success(), "{text:?}");
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.contains("hw.cpus: 1 -> 3"), "{text}");
    assert!(text.contains("terra dev reconfigure"), "{text}");
    let pin = format!("--trust-recipe={hash}");
    assert!(text.contains(&pin), "{text}");
    assert!(!text.contains("--trust-manifest"), "{text}");
    assert!(!text.contains("mem_mib"), "{text}");
    assert_eq!(show(&[]), original);
    let applied = run(&["dev", "reconfigure", &pin]);
    assert!(applied.status.success(), "{applied:?}");
    let updated = show(&[]);
    assert_eq!(updated["recipe"]["hw"]["cpus"], 3);
    assert_eq!(show(&["--diff"])["action"], "none");
    std::fs::write(&source, "hw: [").unwrap();
    assert_eq!(run(&["dev", "show", "--diff"]).status.code(), Some(1));
}

#[test]
fn a_diff_that_needs_setup_hides_env_values_and_states_the_cost() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| run_terra_in(dir.path(), home.path(), args);
    let source = dir.path().join("dev.yaml");
    let recipe = "env: {TOKEN: old-secret}\n\
                  volumes: [{name: cache, guest: /cache, size_mib: 8, lifetime: setup}]\n";
    std::fs::write(&source, recipe).unwrap();
    setup_trusted_fixture(dir.path(), home.path(), "dev");
    std::fs::write(&source, recipe.replace("old-secret", "new-secret")).unwrap();
    for args in [&["show", "--diff"][..], &["show", "--diff", "--json"]] {
        let out = run(args);
        assert!(out.status.success(), "{out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(
            text.contains("env.TOKEN") && text.contains("(redacted)"),
            "{text}"
        );
        assert!(!text.contains("-secret"), "{text}");
        assert!(
            text.contains("replaces the root filesystem and empties `lifetime: setup` volumes"),
            "{text}"
        );
        if args.contains(&"--json") {
            let diff: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(diff["action"], "setup");
        }
    }
}

/// A manifest declaring one box supplies its name to `show` before and after setup.
#[test]
fn a_single_declared_box_is_what_the_directory_means() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("dev-recipe.yaml"), "hw:\n  cpus: 7\n").unwrap();
    std::fs::write(
        dir.path().join("terra.yaml"),
        "boxes:\n  dev: ./dev-recipe.yaml\n",
    )
    .unwrap();

    for args in [
        &["show"][..],
        &["dev", "show", "--json"],
        &["show", "--diff"],
        &["dev", "show", "--diff", "--json"],
    ] {
        let missing = run_terra_in(dir.path(), home.path(), args);
        assert_eq!(missing.status.code(), Some(1), "{missing:?}");
        assert!(missing.stdout.is_empty(), "{missing:?}");
        let error = String::from_utf8_lossy(&missing.stderr);
        assert!(error.contains("no applied recipe"), "{error}");
        assert!(error.contains("terra dev setup --dry-run"), "{error}");
    }
    assert!(!home.path().join(".terra").exists());
    for flag in ["--applied", "--proposed"] {
        let removed = run_terra_in(dir.path(), home.path(), &["dev", "show", flag]);
        assert_eq!(removed.status.code(), Some(2), "{removed:?}");
    }
    setup_manifest_fixture(dir.path(), home.path(), "dev");
    let out = run_terra_in(dir.path(), home.path(), &["show"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("cpus: 7"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// A box only ever has the name somebody gave it, so a directory with no boxes
/// has nothing to address: every box command says that, rather than answering
/// about a box terra made up a name for. (It used to invent `default`, which
/// made `stop` report on a box that had never existed.)
#[test]
fn a_directory_with_no_boxes_addresses_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    for args in [&["rm"][..], &["stop"], &["logs"], &["exec", "--", "true"]] {
        let out = run_terra_in(dir.path(), home.path(), args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("no box"), "{args:?}: {stderr}");
        assert!(stderr.contains("terra dev setup"), "{args:?}: {stderr}");
    }
}

/// A box that exists but is not up is already in the state a stop asks for, so
/// stopping it succeeds - as `docker stop` does - and a stop-then-rebuild
/// script needs no `|| true`. A box that does not exist at all is still an
/// error (see `every_verb_that_needs_a_box_says_when_there_is_none`).
#[test]
fn stop_of_a_stopped_box_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("b.yaml"), "hw:\n  cpus: 1\n").unwrap();
    setup_trusted_fixture(dir.path(), home.path(), "b");
    let out = run_terra_in(dir.path(), home.path(), &["stop"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("already stopped"));
}

#[test]
fn logs_without_a_log_errors() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("b.yaml"), "hw:\n  cpus: 1\n").unwrap();
    setup_trusted_fixture(dir.path(), home.path(), "b");
    // Setup's VM may already have logged; this pins the box that has no log.
    let _ = std::fs::remove_file(find_only_box(home.path()).join("runtime-logs/terra.log"));
    let out = run_terra_in(dir.path(), home.path(), &["logs"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("no log"));
}

/// What `terra rm` is idempotent about, and what it is not.
///
/// A plain `rm` keeps the recipe, so the box is still addressable and running
/// it again is a no-op that succeeds. A `--purge` leaves nothing at all, and a
/// name with nothing behind it is indistinguishable from a typo - so the second
/// one is an error. `terra rm dve` reporting success used to make a mistyped
/// cleanup step pass while the box it meant stayed exactly where it was.
#[test]
fn rm_is_repeatable_while_the_box_is_addressable_and_an_error_once_it_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("b.yaml"), "hw:\n  cpus: 1\n").unwrap();
    setup_trusted_fixture(dir.path(), home.path(), "b");

    // The recipe is kept, so the box is still there to remove again.
    for _ in 0..2 {
        let out = run_terra_in(dir.path(), home.path(), &["rm"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    assert!(
        run_terra_in(dir.path(), home.path(), &["b", "rm", "--purge"])
            .status
            .success()
    );
    // Nothing left to address: the same call again is the typo case.
    let again = run_terra_in(dir.path(), home.path(), &["b", "rm", "--purge"]);
    assert_eq!(again.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&again.stderr);
    assert!(stderr.contains("no box 'b'"), "{stderr}");

    let typo = run_terra_in(dir.path(), home.path(), &["dve", "rm", "--purge"]);
    assert_eq!(typo.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&typo.stderr).contains("no box 'dve'"),
        "{}",
        String::from_utf8_lossy(&typo.stderr)
    );
}

#[test]
fn a_box_without_any_recipe_is_told_which_file_to_create() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let out = run_terra_in(dir.path(), home.path(), &["nope", "setup"]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("no recipe for box 'nope'"), "{stderr}");
    assert!(stderr.contains("needs nope.yaml"), "{stderr}");
}

#[test]
fn invalid_yaml_reports_parse_error_and_exits_one() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("bad.yaml"), "hw: [not, a, mapping]").unwrap();
    let out = run_terra_in(dir.path(), home.path(), &["bad", "setup"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("failed to parse YAML"));
}

/// The Quickstart's copy-paste recipe passes the CLI's setup preflight.
#[test]
fn the_readme_quickstart_recipe_passes_preflight() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let readme = include_str!("../../../README.md").replace("\r\n", "\n");
    let (_, quickstart) = readme.split_once("\n## Quickstart\n").unwrap();
    let quickstart = quickstart.split("\n## ").next().unwrap();
    let (_, yaml) = quickstart.split_once("```yaml\n").unwrap();
    let (recipe, _) = yaml.split_once("\n```").unwrap();
    std::fs::create_dir(dir.path().join("app")).unwrap();
    std::fs::write(dir.path().join("dev.yaml"), recipe).unwrap();
    let out = run_terra_in(dir.path(), home.path(), &["dev", "setup", "--dry-run"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("setup would build"), "{stderr}");
}

/// Without a readable recipe, Terra cannot tell which volumes are safe to prune.
#[test]
fn an_invalid_recipe_leaves_volume_usage_unknown_and_blocks_pruning() {
    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("dev.yaml"), "{}").unwrap();
    setup_trusted_fixture(project.path(), home.path(), "dev");
    let box_dir = find_only_box(home.path());
    std::fs::write(box_dir.join("recipe.yaml"), "volumes: [").unwrap();
    let volume = box_dir.join("vol-data.img");
    std::fs::write(&volume, b"data").unwrap();

    let run = |args: &[&str]| run_terra_in(project.path(), home.path(), args);
    let shown = run(&["dev", "storage", "show"]);
    assert!(shown.status.success(), "{shown:?}");
    let text = String::from_utf8_lossy(&shown.stdout);
    assert!(text.contains("usage unknown"), "{text}");
    assert!(!text.contains("storage prune"), "{text}");
    let json = run(&["dev", "storage", "show", "--json"]);
    let storage: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(storage["images"][0]["is_unused"], false);
    assert_eq!(storage["images"][1]["is_unused"], serde_json::Value::Null);
    let refused = run(&["dev", "storage", "prune"]);
    assert!(!refused.status.success(), "{refused:?}");
    assert_eq!(std::fs::read(volume).unwrap(), b"data");
}

#[test]
fn storage_import_pins_the_embedded_recipe_without_hashing_images() {
    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| run_terra_in(project.path(), home.path(), args);
    std::fs::write(project.path().join("dev.yaml"), "{}").unwrap();
    setup_trusted_fixture(project.path(), home.path(), "dev");
    let source = find_only_box(home.path());
    let recipe = "# exported bytes\r\nenv: {TOKEN: carried-secret}\r\n";
    std::fs::write(source.join("recipe.yaml"), recipe).unwrap();
    std::fs::write(
        project.path().join("terra.yaml"),
        "boxes:\n  restored: ./unused.yaml\n",
    )
    .unwrap();
    let artifact = "storage.terra";
    let recipe_hash = sha256(recipe);
    let pin = format!("--trust-recipe={recipe_hash}");
    for image in [b"first root".as_slice(), b"replacement root".as_slice()] {
        std::fs::write(source.join("rootfs.img"), image).unwrap();
        let exported = run(&["dev", "storage", "export", artifact]);
        assert!(exported.status.success(), "{exported:?}");
        let import = |flag: &str| run(&["restored", "storage", "import", artifact, flag]);
        let refused = run(&["restored", "storage", "import", artifact]);
        assert_eq!(refused.status.code(), Some(1), "{refused:?}");
        let error = String::from_utf8_lossy(&refused.stderr);
        assert!(error.contains("--trust-recipe"), "{error}");
        assert!(
            error.contains("TOKEN:") && error.contains("(redacted)"),
            "{error}"
        );
        assert!(!error.contains("--trust-manifest"), "{error}");
        assert!(!error.contains("carried-secret"), "{error}");

        let archive = std::fs::read(project.path().join(artifact)).unwrap();
        let wrong_pin = format!("--trust-recipe={}", sha256(archive));
        assert_trust_mismatch(&import(&wrong_pin), "--trust-recipe", &recipe_hash);
        let extra_flag = run(&[
            "restored",
            "storage",
            "import",
            artifact,
            &pin,
            "--trust-manifest",
        ]);
        assert_eq!(extra_flag.status.code(), Some(2), "{extra_flag:?}");
        let imported = import(&pin);
        assert!(imported.status.success(), "{imported:?}");
        let restored = find_boxes(home.path())
            .into_iter()
            .find(|path| path.file_name().unwrap() == "restored")
            .unwrap();
        assert_eq!(std::fs::read(restored.join("rootfs.img")).unwrap(), image);
    }
}

/// The saved recipe keeps setup mount declarations and notes where the workload symlink leads.
#[cfg(unix)]
#[test]
fn show_keeps_setup_mount_declarations_when_their_sources_change() {
    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    for directory in ["source", "replacement", "workload-target"] {
        std::fs::create_dir_all(project.path().join(directory)).unwrap();
    }
    std::os::unix::fs::symlink("workload-target", project.path().join("workload")).unwrap();
    std::fs::write(
        project.path().join("dev.yaml"),
        "setup: {mounts: [./source:/setup:rw]}\n\
         workload: {mounts: [./workload:/work:rw]}\n",
    )
    .unwrap();
    setup_trusted_fixture(project.path(), home.path(), "dev");
    let workload_target = project_path(project.path()).join("workload-target");
    let detour = format!(
        "resolves to {} through a symlink",
        workload_target.display()
    );
    let show = || {
        let output = run_terra_in(project.path(), home.path(), &["dev", "show", "--json"]);
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        let shown: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(shown["recipe"]["setup"]["mounts"][0], "./source:/setup:rw");
        assert_eq!(
            shown["recipe"]["workload"]["mounts"][0],
            "./workload:/work:rw"
        );
        assert_eq!(review_note(&shown, "workload.mounts[0]"), detour);
    };
    show();

    let source = project.path().join("source");
    std::fs::remove_dir(&source).unwrap();
    show();
    std::fs::write(&source, b"file").unwrap();
    show();
    std::fs::remove_file(&source).unwrap();
    std::fs::create_dir(home.path().join(".ssh")).unwrap();
    for target in [
        project.path().join("replacement"),
        home.path().join(".terra"),
        home.path().join(".ssh"),
    ] {
        std::os::unix::fs::symlink(target, &source).unwrap();
        show();
        std::fs::remove_file(&source).unwrap();
    }
}

/// A pending mount declaration can be reviewed while its source is missing.
#[cfg(unix)]
#[test]
fn a_diff_keeps_proposed_mount_declarations_when_a_source_is_missing() {
    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let source = project.path().join("dev.yaml");
    std::fs::create_dir(project.path().join("actual")).unwrap();
    std::os::unix::fs::symlink("actual", project.path().join("source")).unwrap();
    std::fs::write(&source, "{}").unwrap();
    setup_trusted_fixture(project.path(), home.path(), "dev");
    for (first_phase, second_phase) in [
        ("setup", "setup"),
        ("workload", "workload"),
        ("setup", "workload"),
    ] {
        let first = "    - ./source:/first:rw\n";
        let second = "    - ./missing:/second:rw\n";
        let recipe = if first_phase == second_phase {
            format!("{first_phase}:\n  mounts:\n{first}{second}")
        } else {
            format!("{first_phase}:\n  mounts:\n{first}{second_phase}:\n  mounts:\n{second}")
        };
        std::fs::write(&source, recipe).unwrap();
        let output = run_terra_in(
            project.path(),
            home.path(),
            &["dev", "show", "--diff", "--json"],
        );
        assert!(output.status.success(), "{output:?}");
        let shown: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let missing_index = usize::from(first_phase == second_phase);
        assert_eq!(
            shown["changes"],
            serde_json::json!([
                {"field": format!("{first_phase}.mounts[0]"), "before": null, "after": "./source:/first:rw"},
                {"field": format!("{second_phase}.mounts[{missing_index}]"), "before": null, "after": "./missing:/second:rw"}
            ])
        );
    }
}

#[test]
fn setup_refuses_a_file_mount_before_replacing_the_baked_root() {
    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let recipe = project.path().join("dev.yaml");
    std::fs::write(&recipe, "workload: {network: {enabled: false}}\n").unwrap();
    setup_trusted_fixture(project.path(), home.path(), "dev");
    let root = find_only_box(home.path()).join("rootfs.img");
    std::fs::write(&root, b"BAKED_ROOT").unwrap();
    for phase in ["setup", "workload"] {
        std::fs::write(
            &recipe,
            format!("{phase}: {{mounts: [./dev.yaml:/work:rw]}}\n"),
        )
        .unwrap();
        for flag in ["--dry-run", "--trust-recipe"] {
            let out = run_terra_in(project.path(), home.path(), &["dev", "setup", flag]);
            let error = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(1), "{error}");
            assert!(error.contains("must be a directory"), "{error}");
            assert!(error.contains("dev.yaml"), "{error}");
            assert_eq!(std::fs::read(&root).unwrap(), b"BAKED_ROOT");
        }
    }
}

#[test]
fn missing_mount_host_path_exits_one() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let recipe = dir.path().join("recipe.yaml");
    for phase in ["setup", "workload"] {
        std::fs::write(
            &recipe,
            format!("{phase}:\n  mounts:\n    - ./nonexistent-e2e-path:/work:rw\n"),
        )
        .unwrap();
        let out = run_terra_in(dir.path(), home.path(), &["recipe", "setup"]);
        assert_eq!(out.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("resolving mount host path"), "{stderr}");
        assert!(stderr.contains("nonexistent-e2e-path"), "{stderr}");
    }
}
