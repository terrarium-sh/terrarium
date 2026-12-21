//! Host-side command tests; setup completion is simulated when the VM cannot
//! open its console. Real VM behavior is covered by `tests/boot.rs`.

// Integration tests are their own crate and cannot inherit the crate roots'
// `#![cfg_attr(test, ...)]` opt-out, so it is spelled out here.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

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
    setup_without_vm(dir, home, &[box_selector, "setup", "--trust-recipe"])
}

/// Simulate setup completion after a pre-console VM failure, preserving host
/// preparation for subsequent assertions. Boot tests cover real setup failures.
fn setup_without_vm(dir: &std::path::Path, home: &std::path::Path, args: &[&str]) -> Output {
    let out = run_terra_in(dir, home, args);
    if out.status.success() {
        return out;
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr
            .trim_end()
            .ends_with("the setup VM stopped before opening its console")
            && stderr.contains("no guest diagnostics were received"),
        "setup failed other than by its VM not launching: {stderr}"
    );
    // Only the box this setup prepared lacks the stamp for its applied recipe that its VM writes on success;
    // writing it lets later steps meet a set-up box.
    let unfinished: Vec<_> = find_boxes(home)
        .into_iter()
        .filter(|state| {
            let Ok(recipe) = std::fs::read_to_string(state.join("recipe.yaml")) else {
                return false;
            };
            state.join("rootfs.img").exists()
                && std::fs::read(state.join("setup-finished")).ok()
                    != Some(terra::digest_setup_boot_inputs(&recipe))
        })
        .collect();
    assert_eq!(
        unfinished.len(),
        1,
        "expected one box whose setup VM did not run: {unfinished:?}\n{stderr}"
    );
    let recipe = std::fs::read_to_string(unfinished[0].join("recipe.yaml")).unwrap();
    std::fs::write(
        unfinished[0].join("setup-finished"),
        terra::digest_setup_boot_inputs(&recipe),
    )
    .unwrap();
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
        "setup", "exec", "put", "get", "stop", "rm", "show", "ls", "logs",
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

#[test]
fn setup_by_path_warns_about_broken_entries_without_requiring_them() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("terra.yaml"), "boxes: [not, a, map\n").unwrap();
    std::fs::write(dir.path().join("dev.yaml"), "hw:\n  cpus: 1\n").unwrap();
    let output = run_terra_in(
        dir.path(),
        home.path(),
        &["./dev.yaml", "setup", "--dry-run", "--trust-recipe"],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("fix terra.yaml so `terra setup` can use its entries"),
        "{stderr}"
    );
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
            &[
                "./b.yaml",
                "setup",
                flag,
                "--project",
                missing.to_str().unwrap(),
            ],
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
    let first = setup_trusted_fixture(dir.path(), home.path(), "./b.yaml");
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
    let second = setup_without_vm(dir.path(), home.path(), &["b", "setup"]);
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(std::fs::read_to_string(&recipe).unwrap(), marker);
}

/// `terra start` boots the recipe the box was set up from; only `terra setup`
/// reads a source at all. So editing a recipe file changes nothing until a setup
/// names it again - at which point it rebuilds the box for it, and says so.
#[test]
fn setup_adopts_recipe_edits_and_start_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let other = dir.path().join("other.yaml");
    std::fs::write(&other, "hw:\n  cpus: 3\n").unwrap();

    let made = setup_trusted_fixture(dir.path(), home.path(), "./other.yaml");
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );
    // The box is named after the file's stem.
    let state = find_only_box(home.path());
    assert_eq!(state.file_name().unwrap(), "other");

    // The source changes; the applied copy does not, and `show` (which answers
    // for `start`) still sees the old value.
    std::fs::write(&other, "hw:\n  cpus: 5\n").unwrap();
    let shown = run_terra_in(dir.path(), home.path(), &["other", "show"]);
    assert!(shown.status.success(), "{shown:?}");
    assert!(
        String::from_utf8_lossy(&shown.stdout).contains("cpus: 3"),
        "start/show should answer from the applied copy"
    );

    // `setup` is the adopt step, and says so.
    let adopted = setup_trusted_fixture(dir.path(), home.path(), "./other.yaml");
    assert!(adopted.status.success());
    assert!(String::from_utf8_lossy(&adopted.stderr).contains("from scratch: the recipe changed"));
    let recipe = std::fs::read_to_string(state.join("recipe.yaml")).unwrap();
    assert!(recipe.contains("cpus: 5"));

    let again = setup_without_vm(dir.path(), home.path(), &["./other.yaml", "setup"]);
    assert!(again.status.success());
    assert!(!String::from_utf8_lossy(&again.stderr).contains("rebuilding"));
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

    let out = setup_trusted_fixture(dir.path(), home.path(), "./sandbox.yaml");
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
    let refused = run_terra_in(dir.path(), home.path(), &["./sandbox.yaml", "setup"]);
    assert_eq!(refused.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("--trust-recipe"), "{stderr}");
    // The policy, not just the filename - this is the half that makes an
    // approval mean something.
    assert!(stderr.contains("mode: unrestricted-public"), "{stderr}");
    assert!(stderr.contains(":/work:rw"), "{stderr}");

    // `--rebuild` decides the clean slate and says nothing about trust: it must
    // NOT be a way past this. `--trust-recipe` alone decides whether to ask.
    let forced = run_terra_in(
        dir.path(),
        home.path(),
        &["./sandbox.yaml", "setup", "--rebuild"],
    );
    assert_eq!(
        forced.status.code(),
        Some(1),
        "--rebuild must not double as --trust-recipe"
    );

    // …and --trust-recipe applies it, out loud, without asking.
    let trusted = setup_without_vm(
        dir.path(),
        home.path(),
        &["./sandbox.yaml", "setup", "--trust-recipe"],
    );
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
    let dev = setup_trusted_fixture(dir.path(), home.path(), "./dev.yaml");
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

    for r in ["./dev.yaml", "./ci.yaml"] {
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
    let setup = setup_trusted_fixture(&project, home.path(), "./dev.yaml");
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

/// A boot runs the applied recipe, never the file the manifest names; when that
/// file changed since setup, the boot says so instead of silently ignoring it.
/// The boot runs `true`, so it ends whether or not a VM can launch here.
#[test]
fn a_start_notes_a_manifest_recipe_that_changed_since_setup() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("dev.yaml"),
        "hw: {cpus: 1}\nworkload: {run: 'true'}\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("terra.yaml"), "boxes:\n  dev: ./dev.yaml\n").unwrap();
    let made = setup_trusted_fixture(dir.path(), home.path(), "dev");
    assert!(made.status.success());

    let boot = ["dev", "--foreground"];
    let unchanged = run_terra_in(dir.path(), home.path(), &boot);
    let stderr = String::from_utf8_lossy(&unchanged.stderr);
    assert!(!stderr.contains("a different recipe"), "{stderr}");

    std::fs::write(
        dir.path().join("dev.yaml"),
        "hw: {cpus: 3}\nworkload: {run: 'true'}\n",
    )
    .unwrap();
    let changed = run_terra_in(dir.path(), home.path(), &boot);
    let stderr = String::from_utf8_lossy(&changed.stderr);
    assert!(
        stderr.contains("terra.yaml's dev entry (")
            && stderr.contains("now gives a different recipe"),
        "{stderr}"
    );
    assert!(
        stderr.contains("`terra dev setup` applies the change"),
        "{stderr}"
    );
}

/// Setup applies the recipe with the manifest's vars filled in, as the final
/// recipe with no `vars` left, pins the mount host a var chose, and `show` notes
/// a var changed since then even though the recipe file is the same.
#[test]
fn a_show_notes_manifest_vars_that_changed_since_setup() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("box.yaml"),
        "vars: {cpus: 1, src: ./a}\nhw: {cpus: '${{ cpus }}'}\n\
         workload: {run: 'true', mounts: ['${{ src }}:/src:ro']}\n",
    )
    .unwrap();
    for directory in ["a", "b"] {
        std::fs::create_dir(dir.path().join(directory)).unwrap();
    }
    let manifest = |cpus: u8| {
        format!("boxes:\n  dev: {{recipe: ./box.yaml, vars: {{cpus: {cpus}, src: ./b}}}}\n")
    };
    std::fs::write(dir.path().join("terra.yaml"), manifest(2)).unwrap();
    let made = setup_trusted_fixture(dir.path(), home.path(), "dev");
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

    std::fs::write(dir.path().join("terra.yaml"), manifest(3)).unwrap();
    let shown = run_terra_in(dir.path(), home.path(), &["dev", "show"]);
    assert!(shown.status.success(), "{shown:?}");
    let stdout = String::from_utf8_lossy(&shown.stdout);
    assert!(stdout.contains("cpus: 2"), "the applied values: {stdout}");
    assert!(stdout.contains("# review hash: "), "{stdout}");
    assert!(!stdout.contains("--trust-recipe"), "{stdout}");
    let stderr = String::from_utf8_lossy(&shown.stderr);
    assert!(
        stderr.contains("terra.yaml's dev entry (")
            && stderr.contains("now gives a different recipe"),
        "{stderr}"
    );

    std::fs::remove_file(dir.path().join("box.yaml")).unwrap();
    let missing = run_terra_in(dir.path(), home.path(), &["dev", "show"]);
    assert!(missing.status.success(), "{missing:?}");
    assert_eq!(missing.stdout, shown.stdout);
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
    assert!(stderr.contains("none is set up yet"), "{stderr}");
    assert!(stderr.contains("dev") && stderr.contains("ci"), "{stderr}");

    // A manifest name resolves through its reference and names the box.
    let made = setup_trusted_fixture(dir.path(), home.path(), "dev");
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );
    let state = find_only_box(home.path());
    assert_eq!(state.file_name().unwrap(), "dev");
    let applied = std::fs::read_to_string(state.join("recipe.yaml")).unwrap();
    assert!(applied.contains("cpus: 3"), "{applied}");

    // A project with a manifest names its boxes there: a recipe path is refused.
    let by_path = run_terra_in(dir.path(), home.path(), &["./dev.yaml", "setup"]);
    assert_eq!(by_path.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&by_path.stderr);
    assert!(stderr.contains("boxes (ci, dev)"), "{stderr}");

    // A bare word in neither the manifest nor on disk: the manifest is where a
    // new box is declared, and the error gives the entry to add.
    let missing = run_terra_in(dir.path(), home.path(), &["nope", "setup"]);
    assert_eq!(missing.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(stderr.contains("no box 'nope'"), "{stderr}");
    assert!(stderr.contains("nope: ./nope.yaml"), "{stderr}");

    // A manifest entry pointing nowhere blames the manifest, not the argument.
    std::fs::write(
        dir.path().join("terra.yaml"),
        "boxes:\n  dev: ./gone.yaml\n",
    )
    .unwrap();
    let dangling = run_terra_in(dir.path(), home.path(), &["dev", "setup", "--rebuild"]);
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
        let out = setup_trusted_fixture(d, home.path(), "./b.yaml");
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
        setup_trusted_fixture(dir.path(), home.path(), "./dev.yaml")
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
        stderr.contains("terra dev -d"),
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
        setup_trusted_fixture(dir.path(), home.path(), "./dev.yaml")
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
        setup_trusted_fixture(dir.path(), home.path(), "./dev.yaml")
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
    assert!(stderr.contains("<box> setup"), "{stderr}");
}

/// Box names and terra's own words share one namespace, because using a box is
/// `terra <box>` - so terra's words are reserved. A recipe whose stem is one
/// is refused before anything is built, instead of making a box the bare form
/// could never address.
#[test]
fn a_terra_word_cannot_name_a_box() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("logs.yaml"), "hw:\n  cpus: 1\n").unwrap();

    let refused = run_terra_in(dir.path(), home.path(), &["./logs.yaml", "setup"]);
    assert_eq!(refused.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("cannot name a box"), "{stderr}");

    // The bare `terra logs` is the log viewer, as it always was.
    let shadowed = run_terra_in(dir.path(), home.path(), &["logs"]);
    assert!(!shadowed.status.success());
    let stderr = String::from_utf8_lossy(&shadowed.stderr);
    assert!(stderr.contains("no box"), "{stderr}");

    // …and the names people actually give sandboxes still work.
    std::fs::write(dir.path().join("dev.yaml"), "hw:\n  cpus: 1\n").unwrap();
    let ok = setup_trusted_fixture(dir.path(), home.path(), "./dev.yaml");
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
    let setup = setup_trusted_fixture(dir.path(), home.path(), "b");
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
    for (dir, name) in [(project.path(), "b"), (removed_project.path(), "./b.yaml")] {
        let setup = setup_trusted_fixture(dir, home.path(), name);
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

/// A recipe *path* names a file to apply, so a missing file is an error - not a
/// silent re-check of whatever recipe happens to be applied under the same stem.
/// A bare *name* still answers from the box's own applied recipe: the box is
/// self-contained, and the name stopped resolving to anything else.
#[test]
fn a_missing_recipe_path_is_an_error_even_when_the_box_exists() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let recipe = dir.path().join("ci.yaml");
    std::fs::write(&recipe, "hw:\n  cpus: 1\n").unwrap();
    let first = setup_trusted_fixture(dir.path(), home.path(), "./ci.yaml");
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );

    std::fs::remove_file(&recipe).unwrap();
    let gone = run_terra_in(dir.path(), home.path(), &["./ci.yaml", "setup"]);
    assert_eq!(gone.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&gone.stderr);
    assert!(stderr.contains("not found"), "{stderr}");

    let by_name = setup_without_vm(dir.path(), home.path(), &["ci", "setup"]);
    assert!(
        by_name.status.success(),
        "{}",
        String::from_utf8_lossy(&by_name.stderr)
    );
}

#[test]
fn a_malformed_pin_cannot_inject_lines_into_the_error() {
    let output = run_terra_command(&["dev", "setup", "--trust-recipe=bad\nforged"]);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains(r"bad\nforged"), "{error}");
    assert!(!error.contains("\nforged"), "{error}");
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
    let show = |args: &[&str]| {
        let out = run_terra_in(dir.path(), home.path(), args);
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8(out.stdout).unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(!stdout.contains("sk-secret") && !stderr.contains("sk-secret"));
        assert!(stderr.contains("inline env: values"), "{stderr}");
        stdout
    };

    let yaml = show(&["./box.yaml", "show"]);
    assert!(yaml.contains("FOO: visible"), "{yaml}");
    assert!(yaml.contains("Overrides matching env:"), "{yaml}");
    assert!(yaml.contains("Check for secrets before sharing"), "{yaml}");

    let json = show(&["./box.yaml", "show", "--json"]);
    let shown: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(shown["recipe"]["env"]["FOO"], "visible");
    assert!(review_note(&shown, "env").contains("Check for secrets before sharing"));
}

#[test]
fn unattended_refusals_hide_inline_env_values_but_hash_them() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let file = dir.path().join("dev.yaml");
    let run = |args: &[&str]| run_terra_in(dir.path(), home.path(), args);
    std::fs::write(&file, "env: {TOKEN: first-secret}\n").unwrap();
    let shown = run(&["./dev.yaml", "show", "--json"]);
    assert!(shown.status.success(), "{shown:?}");
    let json: serde_json::Value = serde_json::from_slice(&shown.stdout).unwrap();
    let hash = json["review_hash"].as_str().unwrap();
    let pin = format!("--trust-recipe={hash}");
    let refusal = run(&["./dev.yaml", "setup", "--dry-run"]);
    assert!(!refusal.status.success());
    let error = String::from_utf8_lossy(&refusal.stderr);
    assert!(error.contains("needs approval to create dev"), "{error}");
    assert!(error.contains("TOKEN:") && error.contains(&pin), "{error}");
    assert!(!error.contains("first-secret"), "{error}");

    let accepted = run(&["./dev.yaml", "setup", "--dry-run", &pin]);
    assert!(accepted.status.success(), "{accepted:?}");
    assert!(String::from_utf8_lossy(&accepted.stderr).contains(hash));
    std::fs::write(&file, "env: {TOKEN: second-secret}\n").unwrap();
    let stale = run(&["./dev.yaml", "setup", &pin]);
    assert!(!stale.status.success());
    let error = String::from_utf8_lossy(&stale.stderr);
    assert!(error.contains("another review"), "{error}");
    assert!(!error.contains("second-secret"), "{error}");
}

#[test]
fn show_warns_when_setup_would_refuse_a_writable_env_file() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(".env"), "A=1\n").unwrap();
    std::fs::write(
        dir.path().join("dev.yaml"),
        "env_file: .env\nsetup: {mounts: ['.:/work:rw']}\n",
    )
    .unwrap();
    let out = run_terra_in(dir.path(), home.path(), &["./dev.yaml", "show"]);
    assert!(out.status.success(), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("inside the writable mount"), "{stderr}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("env_file: .env"), "{stdout}");
    assert!(!stdout.contains("--trust-recipe"), "{stdout}");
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
    let shown = run_terra_in(dir.path(), home.path(), &["./dev.yaml", "show", "--json"]);
    assert!(shown.status.success(), "{shown:?}");
    let json: serde_json::Value = serde_json::from_slice(&shown.stdout).unwrap();
    let review = &json["recipe"];
    assert_eq!(review["setup"]["mounts"][0], "./src:/opt:ro");
    assert_eq!(review["setup"]["workdir"], "/opt");
    assert_eq!(review["workload"]["mounts"][0], "./src:/etc:ro");
    assert_eq!(review["workload"]["workdir"], "/etc");
    assert_eq!(review["volumes"][0]["guest"], "/data");

    std::fs::write(&file, yaml_serde::to_string(review).unwrap()).unwrap();
    let flag = format!("--trust-recipe={}", json["review_hash"].as_str().unwrap());
    let accepted = run_terra_in(
        dir.path(),
        home.path(),
        &["./dev.yaml", "setup", "--dry-run", &flag],
    );
    assert!(accepted.status.success(), "{accepted:?}");
}

/// `show` prints the hash setup computes, alike in YAML and JSON, so a recipe
/// can be pinned from it: `setup --dry-run --trust-recipe=HASH` passes on the
/// box it was printed for.
#[test]
fn show_prints_the_review_hash_setup_asserts() {
    let dir = tempfile::Builder::new()
        .prefix("terra project ")
        .tempdir()
        .unwrap();
    let home = tempfile::tempdir().unwrap();
    let file = dir.path().join("dev.yaml");
    let recipe = "hw: {cpus: 3}\nworkload: {sudo: [' apk ']}\n";
    std::fs::write(&file, recipe).unwrap();
    setup_trusted_fixture(dir.path(), home.path(), "./dev.yaml");
    let yaml = run_terra_in(dir.path(), home.path(), &["dev", "show"]);
    assert!(yaml.status.success(), "{yaml:?}");
    let yaml = String::from_utf8_lossy(&yaml.stdout);
    let (_, hash) = yaml
        .trim_end()
        .rsplit_once("# terra dev setup --trust-recipe=")
        .unwrap_or_else(|| panic!("no hash in: {yaml}"));
    let json = run_terra_in(dir.path(), home.path(), &["dev", "show", "--json"]);
    assert!(json.status.success(), "{json:?}");
    let json: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(json["review_hash"], hash);
    assert_eq!(json["recipe"]["hw"]["cpus"], 3);
    assert_eq!(json["recipe"]["workload"]["sudo"][0], "apk");
    assert!(review_note(&json, "setup.network.mode").contains("allowlist"));
    let project = dir.path().to_string_lossy();
    let elsewhere = run_terra_in(
        home.path(),
        home.path(),
        &["--project", &project, "dev", "show"],
    );
    assert!(elsewhere.status.success(), "{elsewhere:?}");
    let elsewhere = String::from_utf8_lossy(&elsewhere.stdout);
    assert!(
        elsewhere.contains(&format!(
            "# terra --project '{project}' dev setup --trust-recipe={hash}"
        )),
        "{elsewhere}"
    );

    std::fs::write(&file, recipe.replace(" apk ", "apk")).unwrap();
    let flag = format!("--trust-recipe={hash}");
    let accepted = run_terra_in(
        dir.path(),
        home.path(),
        &["./dev.yaml", "setup", "--dry-run", &flag],
    );
    assert!(accepted.status.success(), "{accepted:?}");
    assert!(
        String::from_utf8_lossy(&accepted.stderr).contains(hash),
        "{accepted:?}"
    );
}

#[test]
fn show_with_another_project_names_the_recipe_by_absolute_path() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let project = dir.path().join("box project");
    let source = dir.path().join("recipe files");
    std::fs::create_dir(&project).unwrap();
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("dev.yaml"), "{}").unwrap();
    let shown = run_terra_in(
        &source,
        home.path(),
        &["--project", project.to_str().unwrap(), "./dev.yaml", "show"],
    );
    assert!(shown.status.success(), "{shown:?}");
    let stdout = String::from_utf8_lossy(&shown.stdout);
    let file = project_path(&source).join("dev.yaml");
    assert!(
        stdout.contains(&format!("'{}' setup --trust-recipe=", file.display())),
        "{stdout}"
    );

    #[cfg(unix)]
    {
        let hint = stdout
            .lines()
            .find_map(|line| line.strip_prefix("# terra "))
            .unwrap_or_else(|| panic!("no setup hint in: {stdout}"));
        let accepted = Command::new("/bin/sh")
            .current_dir(home.path())
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .args([
                "-c",
                &format!("\"$1\" {hint} --dry-run"),
                "sh",
                env!("CARGO_BIN_EXE_terra"),
            ])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&accepted.stderr);
        assert!(accepted.status.success(), "{stderr}");
        assert!(
            stderr.contains(&format!(
                "--dry-run: setup would create dev ({})",
                project.display()
            )),
            "{stderr}"
        );
    }
}

/// `show` answers for a boot, and a boot reads the *applied* recipe - so once a
/// box exists, an edit to the file it was set up from is not what `show` prints.
/// It used to re-resolve the name and print the edited source: a report of a
/// boot that was not going to happen.
///
/// A path is the exception, and the way a recipe is read before there is a box.
#[test]
fn show_answers_from_the_applied_recipe_not_the_source_it_came_from() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let shared = home.path().join(".terra");
    std::fs::create_dir_all(&shared).unwrap();
    let source = shared.join("dev.yaml");
    std::fs::write(&source, "hw:\n  cpus: 3\n").unwrap();

    let made = setup_trusted_fixture(dir.path(), home.path(), "~/.terra/dev.yaml");
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );
    std::fs::write(&source, "hw:\n  cpus: 4\n").unwrap();

    // By name, and with no name at all - the directory's only box.
    for args in [&["dev", "show"][..], &["show"]] {
        let out = run_terra_in(dir.path(), home.path(), args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("cpus: 3"), "{args:?}: {stdout}");
    }

    // The file itself is still readable as a file.
    let by_path = run_terra_in(dir.path(), home.path(), &["~/.terra/dev.yaml", "show"]);
    assert!(by_path.status.success(), "{by_path:?}");
    assert!(
        String::from_utf8_lossy(&by_path.stdout).contains("cpus: 4"),
        "{}",
        String::from_utf8_lossy(&by_path.stdout)
    );
}

/// A directory whose `terra.yaml` declares exactly one box has one box to
/// address, set up or not - `terra show` with no argument reaches it rather
/// than reporting that no BOX was given.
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
        assert!(stderr.contains("<box> setup"), "{args:?}: {stderr}");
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
    setup_trusted_fixture(dir.path(), home.path(), "./b.yaml");
    let out = run_terra_in(dir.path(), home.path(), &["stop"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("already stopped"));
}

#[test]
fn logs_without_a_log_errors() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("b.yaml"), "hw:\n  cpus: 1\n").unwrap();
    setup_trusted_fixture(dir.path(), home.path(), "./b.yaml");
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
    setup_trusted_fixture(dir.path(), home.path(), "./b.yaml");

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
fn missing_recipe_reports_the_path_and_exits_one() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let out = run_terra_in(
        dir.path(),
        home.path(),
        &["./definitely-not-a-recipe-e2e.yaml", "setup"],
    );
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("recipe not found"), "{stderr}");
    assert!(stderr.contains("definitely-not-a-recipe-e2e"), "{stderr}");
}

#[test]
fn invalid_yaml_reports_parse_error_and_exits_one() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let recipe = dir.path().join("bad.yaml");
    std::fs::write(&recipe, "hw: [not, a, mapping]").unwrap();
    let out = run_terra_in(
        dir.path(),
        home.path(),
        &[recipe.to_str().unwrap(), "setup"],
    );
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
    std::fs::write(dir.path().join("dev.yaml"), recipe).unwrap();
    let out = run_terra_in(
        dir.path(),
        home.path(),
        &["./dev.yaml", "setup", "--dry-run", "--trust-recipe"],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("and run setup"), "{stderr}");
}

/// Old stored spellings remain inspectable, and errors direct migration to the
/// rewritten source file rather than retrying the unreadable applied recipe.
#[test]
fn old_applied_recipes_report_needs_setup_and_name_the_migration_path() {
    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join("dev.yaml"),
        "workload: {network: {enabled: false}}\n",
    )
    .unwrap();
    setup_trusted_fixture(project.path(), home.path(), "./dev.yaml");
    let box_dir = find_only_box(home.path());
    let old_recipe =
        "mounts: []\nhooks: {on_create: [echo old]}\nworkload: {mounts: [{host: ., guest: /w}]}\n";
    std::fs::write(box_dir.join("recipe.yaml"), old_recipe).unwrap();
    std::fs::write(box_dir.join("rootfs.img"), b"LEGACY_ROOT").unwrap();
    let volume = box_dir.join("vol-data.img");
    std::fs::write(&volume, b"PRESERVE_VOLUME").unwrap();

    for args in [vec!["ls"], vec!["dev", "storage", "show"]] {
        let output = run_terra_in(project.path(), home.path(), &args);
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("needs_setup"), "{text}");
        if args.contains(&"storage") {
            assert!(text.contains("usage unknown"), "{text}");
            assert!(!text.contains("storage prune"), "{text}");
        }
    }
    let output = run_terra_in(
        project.path(),
        home.path(),
        &["dev", "storage", "show", "--json"],
    );
    assert!(output.status.success(), "{output:?}");
    let storage: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(storage["state"], "needs_setup");
    assert_eq!(storage["images"][0]["is_unused"], false);
    assert_eq!(storage["images"][1]["is_unused"], serde_json::Value::Null);
    for args in [
        vec!["dev", "setup", "--dry-run"],
        vec!["dev", "show"],
        vec!["dev", "storage", "prune"],
        vec!["dev", "storage", "export", "export.terra"],
    ] {
        let output = run_terra_in(project.path(), home.path(), &args);
        assert!(!output.status.success(), "{args:?}: {output:?}");
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("`terra <recipe-path> setup`"), "{error}");
        assert!(error.contains("unknown field"), "{error}");
    }
    let manifest = project.path().join("terra.yaml");
    std::fs::write(&manifest, "boxes: {other: ./dev.yaml}\n").unwrap();
    let output = run_terra_in(project.path(), home.path(), &["dev", "show"]);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{error}");
    assert!(
        error.contains("add `dev: <recipe-path>` to terra.yaml's boxes and run `terra dev setup`"),
        "a path is refused beside a manifest, so the hint names the entry: {error}"
    );
    std::fs::remove_file(manifest).unwrap();
    assert_eq!(std::fs::read(&volume).unwrap(), b"PRESERVE_VOLUME");
    assert_eq!(
        std::fs::read(box_dir.join("rootfs.img")).unwrap(),
        b"LEGACY_ROOT"
    );
    assert!(!project.path().join("export.terra").exists());
    let refused = run_terra_in(
        project.path(),
        home.path(),
        &["./dev.yaml", "setup", "--dry-run"],
    );
    assert!(!refused.status.success());
    let error = String::from_utf8_lossy(&refused.stderr);
    assert!(error.contains("--trust-recipe"), "{error}");
    assert_eq!(
        std::fs::read_to_string(box_dir.join("recipe.yaml")).unwrap(),
        old_recipe
    );
    setup_without_vm(
        project.path(),
        home.path(),
        &["./dev.yaml", "setup", "--trust-recipe"],
    );
    let output = run_terra_in(project.path(), home.path(), &["ls"]);
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("stopped"));
    assert_eq!(std::fs::read(volume).unwrap(), b"PRESERVE_VOLUME");
}

/// Reviews keep the mount declarations and note where the workload symlink leads.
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
    setup_trusted_fixture(project.path(), home.path(), "./dev.yaml");
    let workload_target = project_path(project.path()).join("workload-target");
    let detour = format!(
        "resolves to {} through a symlink",
        workload_target.display()
    );
    let show = || {
        for name in ["dev", "./dev.yaml"] {
            let output = run_terra_in(project.path(), home.path(), &[name, "show", "--json"]);
            assert!(output.status.success(), "{output:?}");
            assert!(output.stderr.is_empty(), "{output:?}");
            let shown: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(shown["recipe"]["setup"]["mounts"][0], "./source:/setup:rw");
            assert_eq!(
                shown["recipe"]["workload"]["mounts"][0],
                "./workload:/work:rw"
            );
            assert_eq!(review_note(&shown, "workload.mounts.0"), detour);
        }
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

/// A missing workload source reports a setup refusal while the recipe remains readable.
#[cfg(unix)]
#[test]
fn show_keeps_mount_declarations_when_a_source_is_missing() {
    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(project.path().join("actual")).unwrap();
    std::os::unix::fs::symlink("actual", project.path().join("source")).unwrap();
    for (first_phase, second_phase, warns) in [
        ("setup", "setup", false),
        ("workload", "workload", true),
        ("setup", "workload", true),
    ] {
        let first = "    - ./source:/first:rw\n";
        let second = "    - ./missing:/second:rw\n";
        let recipe = if first_phase == second_phase {
            format!("{first_phase}:\n  mounts:\n{first}{second}")
        } else {
            format!("{first_phase}:\n  mounts:\n{first}{second_phase}:\n  mounts:\n{second}")
        };
        std::fs::write(project.path().join("dev.yaml"), recipe).unwrap();
        let output = run_terra_in(
            project.path(),
            home.path(),
            &["./dev.yaml", "show", "--json"],
        );
        assert!(output.status.success(), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        if warns {
            assert!(
                stderr.contains("`terra setup` would refuse this recipe"),
                "{stderr}"
            );
            assert!(
                stderr.contains("resolving mount host path") && stderr.contains("missing"),
                "{stderr}"
            );
        } else {
            assert!(stderr.is_empty(), "{stderr}");
        }
        let shown: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            shown["recipe"][first_phase]["mounts"][0],
            "./source:/first:rw"
        );
        let missing_index = usize::from(first_phase == second_phase);
        assert_eq!(
            shown["recipe"][second_phase]["mounts"][missing_index],
            "./missing:/second:rw"
        );
    }
}

#[test]
fn setup_refuses_a_file_mount_before_replacing_the_baked_root() {
    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let recipe = project.path().join("dev.yaml");
    std::fs::write(&recipe, "workload: {network: {enabled: false}}\n").unwrap();
    setup_trusted_fixture(project.path(), home.path(), "./dev.yaml");
    let root = find_only_box(home.path()).join("rootfs.img");
    std::fs::write(&root, b"BAKED_ROOT").unwrap();
    for phase in ["setup", "workload"] {
        std::fs::write(
            &recipe,
            format!("{phase}: {{mounts: [./dev.yaml:/work:rw]}}\n"),
        )
        .unwrap();
        for flag in ["--dry-run", "--trust-recipe"] {
            let out = run_terra_in(project.path(), home.path(), &["./dev.yaml", "setup", flag]);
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
        let out = run_terra_in(
            dir.path(),
            home.path(),
            &[recipe.to_str().unwrap(), "setup"],
        );
        assert_eq!(out.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("resolving mount host path"), "{stderr}");
        assert!(stderr.contains("nonexistent-e2e-path"), "{stderr}");
    }
}
