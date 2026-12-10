use super::*;

/// The two directories a load spends: the shell's, which finds the recipe
/// file, and the box's, which its mounts are relative to.
fn load_from(arg: &str, cwd: &Path, project_dir: &Path) -> Result<Recipe> {
    let recipe = crate::recipe::resolve::read_recipe(arg, &vars::Vars::new(), cwd)?
        .ok_or_else(|| crate::recipe::resolve::build_missing_recipe_error(arg, arg, cwd))
        .context("resolving the recipe")?;
    parse_recipe(&recipe.text, project_dir, &recipe.from)
}

fn load(arg: &str, cwd: &Path) -> Result<Recipe> {
    load_from(arg, cwd, cwd)
}

fn read_fully(text: &str, project_dir: &Path, source: &Path) -> Result<Recipe> {
    let project_dir = std::fs::canonicalize(project_dir)?;
    let mut recipe = parse_recipe(text, &project_dir, source)?;
    merge_env_file(&mut recipe)?;
    Ok(recipe)
}

/// A relative `host:` belongs to the box, so it resolves against the
/// directory the box is of - not the one the shell happens to be in, which
/// would give `terra --project` a different filesystem per caller.
#[test]
fn a_relative_mount_resolves_against_the_project_directory() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    let elsewhere = dir.path().join("elsewhere");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::create_dir_all(elsewhere.join("src")).unwrap();
    std::fs::write(
        elsewhere.join("recipe.yaml"),
        "workload:\n  mounts:\n    - src:/work:rw\n",
    )
    .unwrap();

    // The recipe path is the shell's to resolve; the mount inside it is the
    // box's: standing in `elsewhere`, `./recipe.yaml` is found there - and its
    // `src` is still the *project's*.
    let recipe = load_from("./recipe.yaml", &elsewhere, &project).unwrap();
    assert_eq!(recipe.workload.mounts[0].host, project.join("src"));
}

/// Reading a recipe must not depend on its shares being there: a guest with
/// a writable share can delete a directory a *sibling* mount names, and the
/// applied recipe is what the adoption gate reads to decide whether a guest
/// could have authored the next one. Existence is a boot's question.
#[test]
fn parsing_a_recipe_does_not_touch_the_host_paths_it_names() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path();
    let yaml = "workload:\n  mounts:\n    - ./gone:/work:rw\n";

    let mut recipe = parse_recipe(yaml, project, Path::new("r.yaml")).unwrap();
    assert_eq!(
        recipe.workload.mounts[0].host,
        project.join("gone"),
        "a relative host is still made absolute against the project"
    );

    let bx = crate::state::BoxRef::from_state_dir(project.join("box-state"), project);
    let err = crate::policy::mount::resolve_workload_mounts(&mut recipe, &bx)
        .unwrap_err()
        .to_string();
    assert!(err.contains("resolving mount host path"), "{err}");

    std::fs::create_dir(project.join("gone")).unwrap();
    crate::policy::mount::resolve_workload_mounts(&mut recipe, &bx).unwrap();
    assert_eq!(
        recipe.workload.mounts[0].host,
        std::fs::canonicalize(project.join("gone")).unwrap()
    );
}

#[test]
fn duplicate_unrelated_yaml_keys_do_not_hide_writable_shares() {
    let dir = tempfile::tempdir().unwrap();
    let shares = list_declared_writable_shares(
        "env: {A: one, A: two}\nworkload:\n  mounts:\n    - .:/work:rw\n",
        dir.path(),
    )
    .unwrap();
    assert_eq!(shares, vec![dir.path().to_path_buf()]);
}

/// A host the recipe reads as a path is a share to the gate too, whatever YAML
/// would call it untyped: an unquoted `~` is the home directory, not a null to
/// skip, and a directory may be named like a number or a boolean.
#[test]
fn a_host_yaml_would_not_call_text_is_still_a_writable_share() {
    let dir = tempfile::tempdir().unwrap();
    let recipe = "workload:\n  mounts:\n    - ~:/home:rw\n    \
                  - 2024:/year:rw\n    - true:/flag:rw\n";
    let hosts: Vec<PathBuf> = read_recipe_yaml::<Recipe>(recipe)
        .unwrap()
        .workload
        .mounts
        .into_iter()
        .map(|mount| mount.host)
        .collect();
    assert_eq!(hosts, ["~", "2024", "true"].map(PathBuf::from));
    let mounted: Vec<PathBuf> = hosts
        .iter()
        .map(|host| resolve_recipe_path(host, dir.path()).unwrap())
        .collect();
    assert_eq!(
        list_declared_writable_shares(recipe, dir.path()).unwrap(),
        mounted
    );
}

/// Either phase can author a recipe through a writable share.
#[test]
fn the_authorship_gate_reads_writable_shares_from_both_phases() {
    let dir = tempfile::tempdir().unwrap();
    let shares = list_declared_writable_shares(
        "setup:\n  mounts:\n    - ./setup:/setup:rw\n    - ./input:/input:ro\n\
         workload:\n  mounts:\n    - ./ro:/ro:ro\n    - ./rw:/rw:rw\n",
        dir.path(),
    )
    .unwrap();
    assert_eq!(
        shares,
        vec![dir.path().join("setup"), dir.path().join("rw")]
    );
}

#[test]
fn relative_mount_resolved_against_cwd() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    std::fs::create_dir(cwd.join("src")).unwrap();

    let yaml = "hw:\n  cpus: 1\n  mem_mib: 512\nworkload:\n  mounts:\n    - src:/work:rw\n  on_start:\n    - echo hi\n  network:\n    mode: allowlist\n    allow:\n      - example.com:443\n";
    std::fs::write(cwd.join("recipe.yaml"), yaml).unwrap();
    let recipe = load("./recipe.yaml", &cwd).unwrap();
    assert_eq!(recipe.workload.mounts[0].host, cwd.join("src"));
    assert_eq!(recipe.hw.cpus, 1);
    assert_eq!(recipe.hw.mem_mib, 512);
    assert_eq!(recipe.hw.rootfs_mib, 512); // untouched fields still get their default
    assert_eq!(recipe.workload.network.mode, NetworkMode::Allowlist);
    assert_eq!(
        recipe.workload.network.allow,
        vec!["example.com:443".to_string()]
    );
    assert_eq!(recipe.setup.network.allow, Vec::<String>::new());
    assert_eq!(recipe.workload.on_start, vec!["echo hi"]);
}

/// A recipe's daemons are shell lines, taken as written.
#[test]
fn daemons_parse_and_default_empty() {
    let recipe: Recipe = yaml_serde::from_str("workload: {daemons: [ascend]}\n").unwrap();
    assert_eq!(recipe.workload.daemons, vec!["ascend"]);
    let none: Recipe = yaml_serde::from_str("{}").unwrap();
    assert_eq!(none.workload.daemons, Vec::<String>::new());
}

/// The recipe's own spellings, refused variants included.
#[test]
fn network_mode_parses_from_yaml_scalar() {
    assert_eq!(
        yaml_serde::from_str::<NetworkMode>("allowlist").unwrap(),
        NetworkMode::Allowlist
    );
    assert_eq!(
        yaml_serde::from_str::<NetworkMode>("unrestricted-public").unwrap(),
        NetworkMode::UnrestrictedPublic
    );
    // The short spelling is refused with an error naming the replacement,
    // not aliased.
    let err = yaml_serde::from_str::<NetworkMode>("unrestricted")
        .unwrap_err()
        .to_string();
    assert!(err.contains("unrestricted-public"), "{err}");
    // What terra writes back keeps that spelling.
    assert_eq!(
        yaml_serde::to_string(&NetworkMode::UnrestrictedPublic)
            .unwrap()
            .trim(),
        "unrestricted-public"
    );
    assert!(yaml_serde::from_str::<NetworkMode>("isolated").is_err());
}

#[test]
fn local_only_networking_is_explicit_and_refuses_host_grants() {
    let try_parse = |yaml: &str| parse_recipe(yaml, Path::new("/proj"), Path::new("/proj/r.yaml"));
    assert!(Network::default().enabled);
    let defaults = try_parse("{setup: {network: {}}, workload: {network: {}}}").unwrap();
    assert!(defaults.setup.network.enabled && defaults.workload.network.enabled);
    let local = try_parse("workload: {network: {enabled: false}}").unwrap();
    assert!(!local.workload.network.enabled);
    assert!(local.setup.network.enabled, "the phases are independent");
    assert_eq!(
        crate::policy::network::describe(&local.workload.network),
        "local-only (guest networking; no host network broker)"
    );
    for phase in ["setup", "workload"] {
        for grant in [
            "mode: unrestricted-public",
            "allow: [example.com]",
            "hosts: [{name: local.test, addr: 127.0.0.1}]",
            "ports: [\"8080\"]",
        ] {
            let recipe = format!("{phase}:\n  network:\n    enabled: false\n    {grant}\n");
            let error = try_parse(&recipe).unwrap_err();
            let wanted = format!("{phase}.network.enabled: false");
            assert!(error.to_string().contains(&wanted), "{error:#}");
        }
    }
}

/// Each phase keeps its own rules, ports included; the old top-level
/// `network:` section is an unknown field, not an alias.
#[test]
fn network_belongs_to_a_phase() {
    let try_parse = |yaml: &str| parse_recipe(yaml, Path::new("/proj"), Path::new("/proj/r.yaml"));
    let error = format!(
        "{:#}",
        try_parse("network: {enabled: false}\n").unwrap_err()
    );
    assert!(
        error.contains("unknown field") && error.contains("network"),
        "{error}"
    );

    let recipe = try_parse(
        "setup: {network: {allow: ['dl.test:443'], ports: ['9000:80']}}\n\
         workload: {network: {mode: unrestricted-public, ports: ['8080:80']}}\n",
    )
    .unwrap();
    assert_eq!(recipe.setup.network.allow, vec!["dl.test:443".to_string()]);
    assert_eq!(recipe.setup.network.mode, NetworkMode::Allowlist);
    assert_eq!(recipe.setup.network.ports, vec!["9000:80".to_string()]);
    assert_eq!(recipe.workload.network.allow, Vec::<String>::new());
    assert_eq!(
        recipe.workload.network.mode,
        NetworkMode::UnrestrictedPublic
    );
    assert_eq!(recipe.workload.network.ports, vec!["8080:80".to_string()]);
}

#[test]
fn env_map_parses() {
    let recipe: Recipe = yaml_serde::from_str("env:\n  MODEL: gpt-4o\n  DEBUG: \"1\"\n").unwrap();
    assert_eq!(recipe.env.get("MODEL").map(String::as_str), Some("gpt-4o"));
    assert_eq!(recipe.env.get("DEBUG").map(String::as_str), Some("1"));
    let none: Recipe = yaml_serde::from_str("hw:\n  cpus: 1\n  mem_mib: 64\n").unwrap();
    assert!(none.env.is_empty());
}

/// `env_file:` merges over `env:` - the file wins - and a relative path
/// is the box project's, like every other path in a recipe.
#[test]
fn env_file_merges_over_env() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("secrets.env"),
        "# comment\n\nA=from-file\nB=only-file\n",
    )
    .unwrap();
    let recipe = read_fully(
        "env:\n  A: from-recipe\n  C: only-recipe\nenv_file: secrets.env\n",
        dir.path(),
        Path::new("r.yaml"),
    )
    .unwrap();
    assert_eq!(recipe.env["A"], "from-file"); // the file wins
    assert_eq!(recipe.env["B"], "only-file"); // only in the file
    assert_eq!(recipe.env["C"], "only-recipe"); // only in the recipe
}

#[test]
fn a_bad_env_file_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("bad.env"), "NO_EQUALS\n").unwrap();
    let err = read_fully("env_file: bad.env\n", dir.path(), Path::new("r.yaml"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("KEY=VAL"), "{err}");

    let err = read_fully("env_file: missing.env\n", dir.path(), Path::new("r.yaml"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("opening env file"), "{err}");

    // A space around the `=` is refused rather than trimmed off the name
    // alone: `A = 1` used to export `A` with a value of " 1", which nothing
    // comparing that string in the guest can match and no message explains.
    std::fs::write(dir.path().join("spaced.env"), "A = 1\n").unwrap();
    let err = read_fully("env_file: spaced.env\n", dir.path(), Path::new("r.yaml"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("environment variable"), "{err}");
    assert!(err.contains("KEY=VAL"), "the spelling that works: {err}");
}

#[test]
fn an_env_file_past_the_size_limit_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("large.env"),
        vec![b'x'; usize::try_from(MAX_ENV_FILE_BYTES + 1).unwrap()],
    )
    .unwrap();

    let err = read_fully("env_file: large.env\n", dir.path(), Path::new("r.yaml"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("env file"), "{err}");
    assert!(err.contains("limit"), "{err}");
}

/// An `env_file:` that is not there must not stop the recipe *parsing*: a
/// guest with a writable share can delete the dotenv a box's applied recipe
/// names, and the authorship gate re-parses every sibling's applied recipe to find the
/// shares one of them could have written a new recipe through. A parse that
/// failed here took those shares out of the question, and the applied recipe went
/// through unwarned. Reading the file is a later step for exactly this.
#[test]
fn a_deleted_env_file_does_not_stop_the_recipe_parsing() {
    let dir = tempfile::tempdir().unwrap();
    let recipe = "workload:\n  mounts:\n    - .:/work:rw\nenv_file: ./gone.env\n";

    let mut recipe = parse_recipe(recipe, dir.path(), Path::new("r.yaml"))
        .expect("a missing env_file is not a parse failure");
    assert_eq!(
        recipe.workload.mounts[0].host,
        dir.path(),
        "the shares are still there"
    );
    assert_eq!(
        recipe.env_file.as_deref(),
        Some(dir.path().join("gone.env").as_path()),
        "the path is settled at parse time; only the read is deferred"
    );

    // …and the read itself still fails, for whoever actually wanted it.
    let err = merge_env_file(&mut recipe).unwrap_err().to_string();
    assert!(err.contains("opening env file"), "{err}");
}

/// `export KEY=val` is how every dotenv written to be `source`d spells a
/// line, and it parses here as a *name with a space in it*: PID 1 exports
/// that, and nothing in the guest can read `KEY`. It has to fail the
/// recipe, since the alternative is a variable that silently never
/// arrives, and it is refused rather than stripped, because a name nobody
/// typed is not terra's to invent.
#[test]
fn a_shell_export_prefix_in_an_env_file_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("shell.env"), "export API_KEY=sk-1\n").unwrap();
    let err = read_fully("env_file: shell.env\n", dir.path(), Path::new("r.yaml"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("export"), "the fix is named: {err}");
    assert!(err.contains("KEY=VAL"), "{err}");

    // The plain spelling of that same line is what works - and the value is
    // taken literally, quotes and all, which is why they are not written.
    std::fs::write(dir.path().join("plain.env"), "API_KEY=sk-1\nQ=\"quoted\"\n").unwrap();
    let recipe = read_fully("env_file: plain.env\n", dir.path(), Path::new("r.yaml")).unwrap();
    assert_eq!(recipe.env["API_KEY"], "sk-1");
    assert_eq!(recipe.env["Q"], "\"quoted\"");
}

/// `~alice` is the *shell's* expansion, and terra never sees it expanded
/// when it is quoted or comes out of a recipe. Left alone it silently
/// became a relative path - `<project>/~alice/data` - and surfaced a step
/// later as a mount host that does not exist, which names neither the
/// mistake nor the fix. Refused in the one function every recipe path goes
/// through, so mounts, `env_file:` and recipe references all say it.
#[test]
fn another_users_home_is_refused_not_silently_made_relative() {
    let err = expand_tilde(Path::new("~alice/data"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("absolute path"), "the fix is named: {err}");

    // The current user's `~` still expands, and nothing else changes: a
    // `~` anywhere but the first component is an ordinary name.
    assert_eq!(
        expand_tilde(Path::new("~/x")).unwrap(),
        std::env::home_dir().unwrap().join("x")
    );
    assert_eq!(
        expand_tilde(Path::new("src/x")).unwrap(),
        PathBuf::from("src/x")
    );
    assert_eq!(
        expand_tilde(Path::new("src/~odd")).unwrap(),
        PathBuf::from("src/~odd")
    );

    // …and it reaches the recipe, which is where anyone would meet it.
    let err = parse_recipe(
        "workload:\n  mounts:\n    - \"~alice/data:/work:rw\"\n",
        Path::new("/proj"),
        Path::new("r.yaml"),
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("absolute path"), "{err}");
}

/// A name the guest cannot export must fail the recipe: `setenv` in PID 1
/// panics on it, which is a reboot loop rather than a message.
#[test]
fn env_the_guest_cannot_export_is_refused() {
    for yaml in [
        "env:\n  \"\": oops\n",
        "env:\n  \"FOO=BAR\": x\n",
        "env:\n  FOO: \"a\\0b\"\n",
        "env:\n  \"FO\\0O\": x\n",
        // Whitespace: an exported name nothing in the guest can read.
        "env:\n  \"export FOO\": x\n",
        "env:\n  \"FOO BAR\": x\n",
        "env:\n  \"FOO\\tBAR\": x\n",
    ] {
        let err = parse_recipe(yaml, Path::new("/proj"), Path::new("r.yaml"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("environment variable"),
            "{yaml:?} should be refused: {err}"
        );
    }
    // A value may contain `=`; only names are restricted.
    let ok = parse_recipe(
        "env:\n  API_KEY: sk-with=equals\n",
        Path::new("/proj"),
        Path::new("r.yaml"),
    )
    .unwrap();
    assert_eq!(ok.env["API_KEY"], "sk-with=equals");
}

/// A manifest entry names its recipe by path: a bare word
/// would read as a box name, one argument meaning two things. Refused with
/// the spelling that works - and only a manifest that is not there at all
/// reads as "none", so an unreadable one cannot silently change what a
/// bare name means.
#[test]
fn a_manifest_reference_must_be_a_recipe_path() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(MANIFEST_FILE), "boxes:\n  dev: example\n").unwrap();
    let err = load_manifest(dir.path()).unwrap_err().to_string();
    assert!(err.contains("not a recipe path"), "{err}");
    assert!(
        err.contains("./example.yaml"),
        "the fix is spelled out: {err}"
    );

    std::fs::write(
        dir.path().join(MANIFEST_FILE),
        "boxes:\n  dev: {recipe: example, vars: {a: 1}}\n",
    )
    .unwrap();
    let err = load_manifest(dir.path()).unwrap_err().to_string();
    assert!(err.contains("not a recipe path"), "{err}");

    std::fs::write(
        dir.path().join(MANIFEST_FILE),
        "boxes:\n  dev: {recipe: ./dev.yaml, var: {a: 1}}\n",
    )
    .unwrap();
    let err = format!("{:#}", load_manifest(dir.path()).unwrap_err());
    assert!(err.contains("box 'dev'"), "{err}");
    assert!(err.contains("unknown field `var`"), "{err}");

    std::fs::write(
        dir.path().join(MANIFEST_FILE),
        "boxes:\n  dev: ./dev.yaml\n  ci: {recipe: ./dev.yaml, vars: {a: 1}}\n",
    )
    .unwrap();
    assert!(load_manifest(dir.path()).unwrap().is_some());

    assert!(
        load_manifest(&dir.path().join("not-there"))
            .unwrap()
            .is_none(),
        "a missing manifest is no manifest"
    );
    assert!(
        load_manifest(&dir.path().join(MANIFEST_FILE))
            .unwrap()
            .is_none(),
        "a project path that is a file has no manifest"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.path().join(MANIFEST_FILE);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_to_string(&path).is_err() {
            // Skipped as root, which reads through 0o000.
            let err = format!("{:#}", load_manifest(dir.path()).unwrap_err());
            assert!(err.contains("reading"), "{err}");
        }
    }
}

/// Container-level `#[serde(default)]` must not leak into structs without it.
#[test]
fn unknown_keys_and_missing_required_fields_are_refused() {
    assert!(read_recipe_yaml::<Recipe>("hw:\n  cpus: 1\n  nope: 2\n").is_err());
    assert!(read_recipe_yaml::<Recipe>("nope: 1\n").is_err());
    assert!(read_recipe_yaml::<Mount>("./src\n").is_err());
    assert!(read_recipe_yaml::<StaticDnsRecord>("name: db\n").is_err());
}

/// The phase redesign is breaking: none of the removed spellings parses, so an
/// old recipe fails setup instead of silently losing its mounts or hooks.
#[test]
fn removed_recipe_fields_are_refused() {
    let try_parse = |yaml: &str| parse_recipe(yaml, Path::new("/proj"), Path::new("/proj/r.yaml"));
    for (yaml, field) in [
        ("mounts: [.:/work:rw]\n", "mounts"),
        ("hooks: {on_create: [echo setup]}\n", "hooks"),
        ("daemons: [echo ready]\n", "daemons"),
        ("sudo: [apk]\n", "sudo"),
        ("workload: {on_create: [echo setup]}\n", "on_create"),
    ] {
        let error = format!("{:#}", try_parse(yaml).unwrap_err());
        assert!(
            error.contains(&format!("unknown field `{field}`")),
            "{yaml}: {error}"
        );
    }
}

/// The new sections parse with the documented defaults and keep their scope.
#[test]
fn setup_and_workload_parse_with_their_own_fields() {
    let recipe = try_parse_recipe(
        "setup:
  run: [apk add git]
  workdir: /setup
  mounts: [./setup:/setup:rw]
workload:
  run: make
  workdir: /work
  mounts: [.:/work:rw]
  on_start: [echo start]
  pre_stop: [echo stop]
  daemons: [watch]
  sudo: [apk]
",
    )
    .unwrap();
    assert_eq!(recipe.setup.run, ["apk add git"]);
    assert_eq!(recipe.setup.workdir.as_deref(), Some(Path::new("/setup")));
    assert_eq!(recipe.setup.mounts[0].guest, Path::new("/setup"));
    assert_eq!(recipe.workload.run.as_deref(), Some("make"));
    assert_eq!(recipe.workload.workdir.as_deref(), Some(Path::new("/work")));
    assert_eq!(recipe.workload.mounts[0].guest, Path::new("/work"));
    assert_eq!(recipe.workload.on_start, ["echo start"]);
    assert_eq!(recipe.workload.pre_stop, ["echo stop"]);
    assert_eq!(recipe.workload.daemons, ["watch"]);
    assert_eq!(recipe.workload.sudo, ["apk"]);

    let empty = try_parse_recipe("{}").unwrap();
    assert_eq!(empty.setup.run, [] as [String; 0]);
    assert_eq!(empty.setup.workdir, None);
    assert_eq!(empty.setup.mounts, [] as [Mount; 0]);
    assert_eq!(empty.workload.mounts, [] as [Mount; 0]);
    assert_eq!(empty.workload.on_start, [] as [String; 0]);
    assert_eq!(empty.workload.pre_stop, [] as [String; 0]);
    assert_eq!(empty.workload.daemons, [] as [String; 0]);
    assert_eq!(empty.workload.sudo, [] as [String; 0]);
}

#[test]
fn both_phases_require_a_mount_mode_and_read_it() {
    assert!(try_parse_recipe("setup: {mounts: [./setup:/setup]}").is_err());
    assert!(try_parse_recipe("workload: {mounts: [./work:/work]}").is_err());
    for (access, mode) in [(":rw", MountMode::ReadWrite), (":ro", MountMode::ReadOnly)] {
        let recipe = try_parse_recipe(&format!(
            "setup: {{mounts: [./setup:/setup{access}]}}\n\
             workload: {{mounts: [./work:/work{access}]}}"
        ))
        .unwrap();
        assert_eq!(recipe.setup.mounts[0].mode, mode);
        assert_eq!(recipe.workload.mounts[0].mode, mode);
    }
}

#[test]
fn validate_volume_names() {
    let try_parse = |yaml: &str| parse_recipe(yaml, Path::new("/proj"), Path::new("/proj/r.yaml"));
    assert!(try_parse("volumes:\n  - {name: data, guest: /data, size_mib: 64}\n").is_ok());
    // The name is required - it keys the image file.
    assert!(try_parse("volumes:\n  - {guest: /data, size_mib: 64}\n").is_err());
    // Duplicates would mount one image read-write twice.
    assert!(
        try_parse(
            "volumes:\n  - {name: d, guest: /a, size_mib: 64}\n  - {name: d, guest: /b, size_mib: 64}\n"
        )
        .is_err()
    );
    // The name becomes a filename - no separators or traversal.
    assert!(try_parse("volumes:\n  - {name: ../x, guest: /a, size_mib: 64}\n").is_err());
    assert!(try_parse(
        "volumes:\n  - {name: data, guest: /a, size_mib: 64}\n  - {name: DATA, guest: /b, size_mib: 64}\n"
    )
    .is_err());
    let long_name = "x".repeat(248);
    assert!(
        try_parse(&format!(
            "volumes:\n  - {{name: {long_name}, guest: /a, size_mib: 64}}\n"
        ))
        .is_err()
    );

    // Past the last device letter it used to panic rather than error.
    let many = |n: usize| {
        use std::fmt::Write as _;
        let mut y = String::from("volumes:\n");
        for i in 0..n {
            let _ = writeln!(y, "  - {{name: v{i}, guest: /v{i}, size_mib: 1}}");
        }
        try_parse(&y)
    };
    let limit = crate::vm::MAX_GUEST_STORAGE_DEVICES;
    assert!(many(limit).is_ok());
    let err = many(limit + 1).unwrap_err().to_string();
    assert!(err.contains("at most"), "{err}");
}

/// doas fails closed on a parse error: a smuggled entry revokes every
/// grant rather than widening any.
#[test]
fn sudo_entries_are_normalized_to_bare_commands() {
    let try_parse = |yaml: &str| parse_recipe(yaml, Path::new("/proj"), Path::new("/proj/r.yaml"));
    assert_eq!(
        try_parse("workload: {sudo: [apk]}\n")
            .unwrap()
            .workload
            .sudo,
        vec!["apk"]
    );

    // Trimmed so whitespace cannot ride into the rule - `"\napk"` is one
    // token, which passed the old check.
    for yaml in [
        "workload: {sudo: [\"  apk  \"]}\n",
        "workload: {sudo: [\"\\napk\"]}\n",
    ] {
        assert_eq!(
            try_parse(yaml).unwrap().workload.sudo,
            vec!["apk"],
            "{yaml:?}"
        );
    }

    for bad in [
        "workload: {sudo: [\"apk add git\"]}\n", // arguments never match
        "workload: {sudo: [\"   \"]}\n",         // empty once trimmed
        "workload: {sudo: [\"a\\u0007pk\"]}\n",  // an interior control byte
        "workload: {sudo: [\"apk\\ndoas\"]}\n",  // two rules smuggled into one entry
    ] {
        let err = try_parse(bad).unwrap_err().to_string();
        assert!(
            err.contains("bare command") || err.contains("not empty strings"),
            "{bad:?} should be refused by the guard, not by chance: {err}"
        );
    }
}

/// A `network:` section the gateway cannot be built from must fail the
/// recipe too: the gateway is started in the background VM process, so a
/// rule refused there is refused *after* `terra setup` applied the recipe
/// and listed that very rule on the page the approving `y` was given to.
#[test]
fn a_network_section_the_gateway_is_refused_by_fails_the_recipe() {
    let try_parse = |yaml: &str| parse_recipe(yaml, Path::new("/proj"), Path::new("/proj/r.yaml"));
    for phase in ["setup", "workload"] {
        for (network, wanted) in [
            ("allow: [\"10.0.0.0/33\"]", "prefix length"),
            ("allow: [\"*.*.example.com\"]", "only wildcard"),
            ("allow: [\"1.1.1.1:0\"]", "not a port"),
            (
                "hosts: [{name: db.local, addr: nope}]",
                "neither an IP address",
            ),
            (
                "hosts: [{name: a.test, addr: 10.0.0.5}, {name: A.TEST, addr: 10.0.0.6}]",
                "duplicate",
            ),
            (
                "mode: unrestricted-public, allow: [\"nas.local:445\"]",
                "opens nothing",
            ),
            ("ports: [\"8080:0\"]", "guest port must be 1-65535"),
            ("ports: [\"8080/sctp\"]", "use HOST[:GUEST][/tcp|/udp]"),
        ] {
            let yaml = format!("{phase}: {{network: {{{network}}}}}\n");
            let err = format!("{:#}", try_parse(&yaml).unwrap_err());
            assert!(err.contains(wanted), "{yaml:?}: {err}");
            assert!(err.contains(&format!("invalid {phase}.network")), "{err}");
        }
        // A section that builds still parses.
        let yaml = format!(
            "{phase}: {{network: {{allow: [\"api.test:443\", \"HOST_LOOPBACK:5432\"], \
             hosts: [{{name: db.local, addr: HOST_LOOPBACK}}]}}}}\n"
        );
        assert!(try_parse(&yaml).is_ok());
    }
}

/// Hardware a hypervisor cannot build must fail the recipe, not the boot: a
/// detached VM's only report is a replayed log, and a guest starved of
/// memory dies part-way through its kernel, which reads as a hang.
#[test]
fn hardware_a_vm_cannot_be_built_from_is_refused() {
    let try_parse = |yaml: &str| parse_recipe(yaml, Path::new("/proj"), Path::new("/proj/r.yaml"));
    let err = try_parse("hw:\n  cpus: 0\n").unwrap_err().to_string();
    assert!(err.contains("hw.cpus"), "{err}");

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        let limit = terra_runtime::machine::MAX_VCPUS;
        assert!(try_parse(&format!("hw:\n  cpus: {limit}\n")).is_ok());
        let err = try_parse(&format!("hw:\n  cpus: {}\n", limit + 1))
            .unwrap_err()
            .to_string();
        assert!(err.contains(&format!("at most {limit} vCPUs")), "{err}");
    }

    let err = try_parse("hw:\n  mem_mib: 16\n").unwrap_err().to_string();
    assert!(err.contains("hw.mem_mib"), "{err}");
    assert!(err.contains("128"), "the floor is named: {err}");

    // The floor itself boots, and so do the defaults.
    assert!(try_parse("hw:\n  cpus: 1\n  mem_mib: 128\n").is_ok());
    assert!(try_parse("{}").is_ok());
}

/// Two entries on one guest path are mounted in recipe order, so the later
/// silently wins and the earlier is a line that does nothing - including
/// across the kinds, where a volume lands on top of a share.
#[test]
fn one_guest_path_carries_one_thing() {
    let try_parse = |yaml: &str| parse_recipe(yaml, Path::new("/proj"), Path::new("/proj/r.yaml"));
    for clash in [
        "workload:\n  mounts:\n    - ./a:/work:rw\n    - ./b:/work:rw\n",
        "setup:\n  mounts:\n    - ./a:/setup:rw\n    - ./b:/setup:rw\n",
        "volumes:\n  - {name: a, guest: /data, size_mib: 8}\n  - {name: b, guest: /data, size_mib: 8}\n",
        "workload:\n  mounts:\n    - ./a:/data:rw\nvolumes:\n  - {name: v, guest: /data, size_mib: 8}\n",
        "setup:\n  mounts:\n    - ./a:/data:rw\nvolumes:\n  - {name: v, guest: /data, size_mib: 8}\n",
        // A trailing slash is the same path, and used to slip past.
        "workload:\n  mounts:\n    - ./a:/work:rw\n    - ./b:/work/:rw\n",
    ] {
        let err = try_parse(clash).unwrap_err().to_string();
        assert!(err.contains("overlap"), "{clash}: {err}");
    }

    // Setup and workload shares never attach together, so one guest path may
    // be used by both phases.
    assert!(
        try_parse(
            "setup:\n  mounts:\n    - ./a:/same:rw\nworkload:\n  mounts:\n    - ./b:/same:rw\n"
        )
        .is_ok()
    );
}

/// Mount nesting is refused in either order within a phase, across shares and
/// volumes; component prefixes and different phases remain independent.
#[test]
fn guest_mount_paths_do_not_overlap_within_a_phase() {
    let try_parse = |yaml: &str| parse_recipe(yaml, Path::new("/proj"), Path::new("/proj/r.yaml"));
    for (first, second) in [("/work", "/work/cache"), ("/work/cache", "/work")] {
        for phase in ["setup", "workload"] {
            for recipe in [
                format!("{phase}: {{mounts: [./a:{first}:rw, ./b:{second}:rw]}}"),
                format!(
                    "{phase}: {{mounts: [./a:{first}:rw]}}\nvolumes: [{{name: cache, guest: {second}, size_mib: 8}}]"
                ),
            ] {
                let error = try_parse(&recipe).unwrap_err().to_string();
                assert!(error.contains(&format!("overlap in {phase}")), "{error}");
                assert!(error.contains("mount at separate paths"), "{error}");
            }
        }
        let recipe = format!(
            "volumes: [{{name: a, guest: {first}, size_mib: 8}}, {{name: b, guest: {second}, size_mib: 8}}]"
        );
        assert!(
            try_parse(&recipe)
                .unwrap_err()
                .to_string()
                .contains("overlap")
        );
    }
    for recipe in [
        "workload: {mounts: [./a:/work:rw, ./b:/worker:rw]}\nvolumes: [{name: cache, guest: /cache, size_mib: 8}]",
        "setup: {mounts: [./a:/work:rw]}\nworkload: {mounts: [./b:/work/cache:rw]}",
    ] {
        try_parse(recipe).unwrap();
    }
}

#[test]
fn relative_guest_mount_path_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::write(
        cwd.join("recipe.yaml"),
        "workload:\n  mounts:\n    - .:work:rw\n",
    )
    .unwrap();
    let err = format!("{:#}", load("./recipe.yaml", cwd).unwrap_err());
    assert!(err.contains("with an absolute GUEST"), "{err}");
}

/// A mount is one `HOST:GUEST:ro|rw` string; an object, a missing side, a
/// missing mode or an unknown mode is refused instead of reading as a share.
#[test]
fn malformed_mount_entries_are_refused() {
    for entry in [
        "./src",
        ":/x",
        ":/work:rw",
        "./src::rw",
        "./src:",
        "./src:work",
        "./src:/work",
        "./src:/work:idmap",
        "{host: ., guest: /work}",
    ] {
        let yaml = format!("workload: {{mounts: [\"{entry}\"]}}");
        let error = format!("{:#}", try_parse_recipe(&yaml).unwrap_err());
        assert!(
            error.contains("is not HOST:GUEST:ro or HOST:GUEST:rw"),
            "{entry}: {error}"
        );
    }
    let error = format!(
        "{:#}",
        try_parse_recipe("workload: {mounts: [{host: ., guest: /work}]}").unwrap_err()
    );
    assert!(error.contains("mounts"), "{error}");
}

#[test]
fn missing_recipe_names_the_path() {
    let err = load("no-such-profile-xyz", Path::new("/proj"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("resolving the recipe"), "{err}");
}

#[test]
fn recipes_and_manifests_have_a_bounded_read() {
    let dir = tempfile::tempdir().unwrap();
    let oversized = dir.path().join("large.yaml");
    std::fs::File::create(&oversized)
        .unwrap()
        .set_len(MAX_RECIPE_BYTES + 1)
        .unwrap();
    let recipe = format!("{:#}", load_path(&oversized, dir.path()).unwrap_err());
    assert!(recipe.contains("larger than"), "{recipe}");
    std::fs::rename(&oversized, dir.path().join(MANIFEST_FILE)).unwrap();
    let manifest = format!("{:#}", load_manifest(dir.path()).unwrap_err());
    assert!(manifest.contains("larger than"), "{manifest}");
}

/// Every recipe shell line becomes a process argument, which cannot carry a
/// NUL: setup refuses one and names where it is, rather than the boot failing
/// to start the line.
#[test]
fn a_shell_line_with_a_nul_is_refused() {
    let cwd = std::env::temp_dir();
    for (recipe, field) in [
        ("setup: {run: [\"a\\0b\"]}\n", "setup.run[0]"),
        (
            "workload:\n  on_start: [ok, \"a\\0b\"]\n",
            "workload.on_start[1]",
        ),
        (
            "workload:\n  pre_stop: [\"a\\0b\"]\n",
            "workload.pre_stop[0]",
        ),
        ("workload: {daemons: [\"a\\0b\"]}\n", "workload.daemons[0]"),
        ("workload:\n  run: \"a\\0b\"\n", "workload.run"),
    ] {
        let err = format!(
            "{:#}",
            parse_recipe(recipe, &cwd, Path::new("t.yaml")).unwrap_err()
        );
        assert!(
            err.contains(&format!("{field} cannot contain a NUL")),
            "{err}"
        );
    }
    let multi_line = "workload:\n  run: |\n    set -e\n    echo ok\n";
    parse_recipe(multi_line, &cwd, Path::new("t.yaml")).expect("a multi-line run is a script");
}

/// A guest path: a relative one has no host cwd to mean and would silently
/// land wherever the workload happened to start.
#[test]
fn a_relative_workdir_is_refused() {
    let cwd = std::env::temp_dir();
    let err = parse_recipe("workload:\n  workdir: work\n", &cwd, Path::new("t.yaml")).unwrap_err();
    let err = format!("{err:#}");
    assert!(err.contains("workload.workdir"), "{err}");
    assert!(err.contains("guest path must be absolute"), "{err}");

    let ok = parse_recipe("workload:\n  workdir: /work\n", &cwd, Path::new("t.yaml")).unwrap();
    assert_eq!(ok.workload.workdir.unwrap(), Path::new("/work"));

    let err = parse_recipe("setup:\n  workdir: work\n", &cwd, Path::new("t.yaml")).unwrap_err();
    let err = format!("{err:#}");
    assert!(err.contains("setup.workdir"), "{err}");
    assert!(err.contains("guest path must be absolute"), "{err}");
    let ok = parse_recipe("setup:\n  workdir: /setup\n", &cwd, Path::new("t.yaml")).unwrap();
    assert_eq!(ok.setup.workdir.unwrap(), Path::new("/setup"));
}

#[test]
fn invalid_workdirs_report_the_field_and_cause() {
    for phase in ["setup", "workload"] {
        for (path, cause) in [
            (r"/work\0data", "cannot contain a NUL"),
            (r"/work\\data", "contains a backslash"),
        ] {
            let yaml = format!("{phase}: {{workdir: \"{path}\"}}");
            let error = format!("{:#}", try_parse_recipe(&yaml).unwrap_err());
            assert!(error.contains(&format!("{phase}.workdir")), "{error}");
            assert!(error.contains(cause), "{error}");
            assert!(!error.contains("must be absolute"), "{error}");
        }
    }
}

#[test]
fn guest_paths_use_posix_separators_on_every_host() {
    assert_eq!(
        normalize_guest_path(Path::new("/work/../data")).unwrap(),
        Path::new("/data")
    );
    assert_eq!(
        normalize_guest_path(Path::new("/C:/data")).unwrap(),
        Path::new("/C:/data")
    );
    assert!(normalize_guest_path(Path::new(r"\work")).is_err());
    assert!(normalize_guest_path(Path::new("/work\\data")).is_err());
}

#[test]
fn guest_paths_with_a_nul_are_refused_before_normalization() {
    for path in [r"/work\0data", r"/work\0data/../safe"] {
        for yaml in [
            format!("setup: {{workdir: \"{path}\"}}"),
            format!("workload: {{workdir: \"{path}\"}}"),
            format!("setup: {{mounts: [\".:{path}:rw\"]}}"),
            format!("workload: {{mounts: [\".:{path}:rw\"]}}"),
            format!("volumes: [{{name: data, guest: \"{path}\", size_mib: 8}}]"),
        ] {
            let error = format!("{:#}", try_parse_recipe(&yaml).unwrap_err());
            assert!(error.contains("cannot contain a NUL"), "{yaml}: {error}");
            assert!(error.contains("guest path"), "{yaml}: {error}");
            assert!(!error.contains('\0'), "{yaml}: {error}");
        }
    }
}

#[test]
fn component_memory_defaults_overrides_and_validation() {
    let try_parse = |yaml: &str| parse_recipe(yaml, Path::new("/proj"), Path::new("/proj/r.yaml"));
    let defaults = try_parse("{}").unwrap();
    assert_eq!(defaults.components.memory_mib, 16);
    let custom = try_parse("components: {memory_mib: 32}").unwrap();
    assert_eq!(
        custom.components.memory_limits().unwrap().component_bytes(),
        32 << 20
    );
    let encoded = yaml_serde::to_string(&custom).unwrap();
    assert_eq!(try_parse(&encoded).unwrap(), custom);
    for yaml in [
        "components: {memory_mib: 0}",
        "components: {memory_mib: 15}",
        "components: {total_memory_mib: 0}",
        "components: {memory_mib: 16, total_memory_mib: 16}",
        "components: {memory_mib: -1}",
        "components: {memory_mib: 4294967296}",
        "components: {unknown: 1}",
        "components: {network: {memory_mib: 32}}",
    ] {
        assert!(try_parse(yaml).is_err(), "{yaml}");
    }
}

#[cfg(unix)]
#[test]
#[allow(unsafe_code)]
fn recipe_reads_reject_fifos_and_device_symlinks() {
    use std::os::unix::ffi::OsStrExt as _;

    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join(MANIFEST_FILE);
    let fifo_c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: `fifo_c` stays alive for the call and the tempdir owns the path.
    assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
    assert!(read_recipe_text(&fifo).is_err());
    let device = dir.path().join("device.yaml");
    std::os::unix::fs::symlink("/dev/zero", &device).unwrap();
    assert!(read_recipe_text(&device).is_err());
}

#[test]
fn manifest_reference_errors_escape_terminal_controls() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(MANIFEST_FILE),
        "boxes:\n  dev: \"bad\\e\\a\"\n",
    )
    .unwrap();
    let error = load_manifest(dir.path()).unwrap_err().to_string();
    assert!(!error.contains(['\x1b', '\x07']), "{error:?}");
    assert!(error.contains("not a recipe path"), "{error}");
}

#[test]
fn yaml_errors_escape_terminal_controls() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "\"\\e]52;c;payload\\a\": true\n";
    std::fs::write(dir.path().join(MANIFEST_FILE), yaml).unwrap();
    for error in [
        parse_recipe(yaml, dir.path(), Path::new("r.yaml")).unwrap_err(),
        load_manifest(dir.path()).unwrap_err(),
    ] {
        let message = format!("{error:#}");
        assert!(!message.contains('\x1b'), "{message:?}");
        assert!(!message.contains('\x07'), "{message:?}");
    }
}

#[test]
fn validation_errors_escape_terminal_controls() {
    let dir = tempfile::tempdir().unwrap();
    for yaml in [
        "workload:\n  workdir: \"bad\\e\\a\"\n",
        "setup:\n  workdir: \"bad\\e\\a\"\n",
        "workload: {sudo: [\"apk\\e\\a add\"]}\n",
        "workload: {mounts: [\".:bad\\e\\a:rw\"]}\n",
        "workload: {mounts: [\".:/work\\e\\a:rw\"]}\nvolumes: [{name: data, guest: \"/work\\e\\a\", size_mib: 1}]\n",
    ] {
        let error = format!(
            "{:#}",
            parse_recipe(yaml, dir.path(), Path::new("r.yaml")).unwrap_err()
        );
        assert!(!error.contains(['\x1b', '\x07']), "{error:?}");
    }
}

/// Aliases count toward the recipe size limit as they expand, in every read:
/// a guest-written recipe or `terra.yaml` repeating a large anchor would
/// otherwise make the host allocate a copy per alias.
#[test]
fn an_alias_expansion_past_the_recipe_limit_is_refused() {
    let anchor = "x".repeat(1 << 20);
    let aliases = ["*big"; 9].join(", ");
    let recipe = format!("env: {{A: &big {anchor}}}\nworkload: {{on_start: [{aliases}]}}\n");
    let manifest = format!("boxes: {{}}\nunread: [&big {anchor}, {aliases}]\n");
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(MANIFEST_FILE), manifest).unwrap();
    for error in [
        format!("{:#}", try_parse_recipe(&recipe).unwrap_err()),
        format!(
            "{:#}",
            list_declared_writable_shares(&recipe, dir.path()).unwrap_err()
        ),
        format!("{:#}", load_manifest(dir.path()).unwrap_err()),
    ] {
        assert!(error.contains("aliases expand it past"), "{error}");
    }
    let small = "env: {A: &a x, B: *a}\n";
    assert_eq!(try_parse_recipe(small).unwrap().env["B"], "x");
}

#[test]
fn invalid_env_lines_do_not_disclose_contents() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("secret"), "# comment\nsecret-token\x1b\n").unwrap();
    let error = read_fully("env_file: secret", dir.path(), Path::new("r.yaml"))
        .unwrap_err()
        .to_string();
    assert!(error.contains("line 2"), "{error}");
    assert!(!error.contains("secret-token"));
    assert!(!error.contains('\x1b'));
}

#[test]
fn volume_names_reject_windows_filename_metacharacters() {
    for character in [':', '*', '?', '"', '<', '>', '|', '\0'] {
        let name = format!("data{character}stream");
        let mut recipe = Recipe::default();
        recipe.volumes.push(Volume {
            name,
            guest: Some(PathBuf::from("/data")),
            rootfs_overlay: false,
            size_mib: 64,
            lifetime: VolumeLifetime::Box,
        });
        assert!(validate(&recipe).is_err());
    }
}

/// Unicode normalization and case aliases must never attach one ext4 image twice.
#[test]
fn volume_names_reject_unicode_and_ascii_case_aliases_on_every_platform() {
    for (first, second) in [
        ("café", "cafe\u{301}"),
        ("ß", "ss"),
        ("ſ", "S"),
        ("data", "DATA"),
    ] {
        let mut recipe = Recipe::default();
        for (name, guest) in [(first, "/a"), (second, "/b")] {
            recipe.volumes.push(Volume {
                name: name.into(),
                guest: Some(guest.into()),
                rootfs_overlay: false,
                size_mib: 64,
                lifetime: VolumeLifetime::Box,
            });
        }
        assert!(validate(&recipe).is_err(), "{first}, {second}");
    }
    for name in [
        "café",
        "cafe\u{301}",
        "ß",
        "ſ",
        "CON",
        "data.",
        "data space",
    ] {
        let mut recipe = Recipe::default();
        recipe.volumes.push(Volume {
            name: name.into(),
            guest: Some("/data".into()),
            rootfs_overlay: false,
            size_mib: 64,
            lifetime: VolumeLifetime::Box,
        });
        assert!(validate(&recipe).is_err(), "{name}");
    }
}

#[test]
fn a_writable_root_and_box_lifetime_are_the_defaults_and_both_round_trip() {
    let recipe: Recipe =
        yaml_serde::from_str("volumes: [{name: v, guest: /v, size_mib: 8}]").unwrap();
    assert!(!recipe.hw.rootfs_readonly);
    assert_eq!(recipe.volumes[0].lifetime, VolumeLifetime::Box);

    let recipe: Recipe = yaml_serde::from_str(
        "hw: {rootfs_readonly: true}\nvolumes: [{name: v, guest: /v, size_mib: 8, lifetime: boot}]",
    )
    .unwrap();
    assert!(recipe.hw.rootfs_readonly);
    assert_eq!(recipe.volumes[0].lifetime, VolumeLifetime::Boot);
    let again: Recipe = yaml_serde::from_str(&yaml_serde::to_string(&recipe).unwrap()).unwrap();
    assert_eq!(again, recipe);
}

#[test]
fn volume_lifetimes_reject_unknown_values() {
    for recipe in [
        "hw: {rootfs_readonly: boot}",
        "volumes: [{name: v, guest: /v, size_mib: 8, lifetime: forever}]",
        "volumes: [{name: v, guest: /v, size_mib: 8, lifetime: true}]",
    ] {
        assert!(yaml_serde::from_str::<Recipe>(recipe).is_err(), "{recipe}");
    }
}

fn try_parse_recipe(yaml: &str) -> Result<Recipe> {
    parse_recipe(yaml, Path::new("/proj"), Path::new("/proj/r.yaml"))
}

const OVERLAY_HW: &str = "hw: {rootfs_readonly: true}\n";

/// `terra show` and the guest README print an overlay volume as
/// `rootfs_overlay: true` with no `guest`, and an ordinary volume as before.
#[test]
fn a_volume_round_trips_with_only_the_target_it_sets() {
    let recipe = try_parse_recipe(&format!(
        "{OVERLAY_HW}volumes:\n  - {{name: a, guest: /x/../a, size_mib: 8}}\n  - {{name: b, rootfs_overlay: true, size_mib: 8, lifetime: boot}}"
    ))
    .unwrap();
    assert_eq!(recipe.volumes[0].guest, Some("/a".into()));
    let yaml = yaml_serde::to_string(&recipe.volumes).unwrap();
    assert_eq!(yaml.matches("rootfs_overlay").count(), 1, "{yaml}");
    assert_eq!(yaml.matches("guest:").count(), 1, "{yaml}");
    let again: Vec<Volume> = yaml_serde::from_str(&yaml).unwrap();
    assert_eq!(again, recipe.volumes);
}

#[test]
fn a_volume_target_mistake_is_refused_with_the_fix() {
    let overlay = |name: &str, lifetime: &str| {
        format!("{{name: {name}, rootfs_overlay: true, size_mib: 8{lifetime}}}")
    };
    let boot = ", lifetime: boot";
    for (recipe, expected) in [
        (
            format!(
                "{OVERLAY_HW}volumes: [{{name: v, guest: /v, rootfs_overlay: true, size_mib: 8}}]"
            ),
            "sets both guest and rootfs_overlay",
        ),
        (
            format!("{OVERLAY_HW}volumes: [{{name: v, size_mib: 8}}]"),
            "set guest: /path, or rootfs_overlay: true",
        ),
        (
            format!("volumes: [{}]", overlay("o", boot)),
            "set hw.rootfs_readonly: true",
        ),
        (
            format!("{OVERLAY_HW}volumes: [{}]", overlay("o", "")),
            "set lifetime: boot",
        ),
        (
            format!("{OVERLAY_HW}volumes: [{}]", overlay("o", ", lifetime: box")),
            "set lifetime: boot",
        ),
        (
            format!(
                "{OVERLAY_HW}volumes: [{}, {}]",
                overlay("o", boot),
                overlay("p", boot)
            ),
            "second rootfs_overlay",
        ),
    ] {
        let error = try_parse_recipe(&recipe).unwrap_err().to_string();
        assert!(error.contains(expected), "{recipe}: {error}");
    }
}

/// A filesystem at `/` would hide the root, however the path is spelled.
#[test]
fn guest_root_is_refused_for_a_mount_and_a_volume() {
    for recipe in [
        "workload: {mounts: [.:/x/..:rw]}",
        "setup: {mounts: [.:/x/..:rw]}",
        "volumes: [{name: v, guest: /., size_mib: 8}]",
    ] {
        let error = try_parse_recipe(recipe).unwrap_err().to_string();
        assert!(error.contains("guest path '/' on "), "{recipe}: {error}");
    }
}

/// A box's vars in terra.yaml are YAML values with YAML's types: a number fills
/// a number field, quoted text keeps its spelling, unquoted `True` and `0x1F`
/// arrive as `true` and `31`, and an unquoted decimal is refused with its var
/// named. A tag on an entry is ignored as typed parsing ignores it, an empty
/// `vars:` sets none, a box or var name may look like a number, and each mistake in
/// the manifest's shape, a box named twice in any spelling included, is named.
#[test]
fn a_manifests_vars_are_typed_yaml_values() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("box.yaml"),
        "vars: {cpus: 1, python: x, flags: [], 7: seven}\nhw: {cpus: '${{ cpus }}'}\n\
         env: {PY: '${{ python }}', N: '${{ 7 }}'}\nworkload: {on_start: ['${{ ...flags }}']}\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join(MANIFEST_FILE),
        "boxes:\n  dev: !pinned ./box.yaml\n  bare: {recipe: ./box.yaml, vars: }\n  \
         ci:\n    recipe: ./box.yaml\n    vars:\n      cpus: 2\n      python: '3.10'\n      \
         flags: [True, 0x1F, 'True']\n      7: eight\n  \
         decimal: {recipe: ./box.yaml, vars: {python: 3.10}}\n  2024: ./box.yaml\n",
    )
    .unwrap();
    let manifest = load_manifest(dir.path()).unwrap().unwrap();
    assert_eq!(manifest.boxes["dev"].recipe_path, "./box.yaml");
    assert_eq!(manifest.boxes["2024"].recipe_path, "./box.yaml");
    assert!(manifest.boxes["bare"].vars.is_empty());
    let read_box_recipe = |name: &str| -> Result<Recipe> {
        let entry = &manifest.boxes[name];
        let vars = &entry.vars;
        let recipe = crate::recipe::resolve::read_recipe(&entry.recipe_path, vars, dir.path())?;
        let recipe = recipe.unwrap();
        parse_recipe(&recipe.text, dir.path(), &recipe.from)
    };
    let recipe = read_box_recipe("ci").unwrap();
    assert_eq!(recipe.hw.cpus, 2);
    assert_eq!(recipe.env["PY"], "3.10");
    assert_eq!(recipe.env["N"], "eight");
    assert_eq!(recipe.workload.on_start, ["true", "31", "True"]);
    let error = format!("{:#}", read_box_recipe("decimal").unwrap_err());
    assert!(
        error.contains("var 'python': 3.1 is an unquoted decimal"),
        "{error}"
    );

    for (manifest, expected) in [
        ("", "missing field `boxes`"),
        ("boxes: {}\nextra: 1\n", "unknown field `extra`"),
        (
            "boxes: [a]\n",
            "boxes: invalid type: sequence, expected a YAML mapping",
        ),
        ("boxes:\n  dev: {vars: {a: 1}}\n", "missing field `recipe`"),
        (
            "boxes:\n  dev: {recipe: ./box.yaml, vars: [a]}\n",
            "invalid type: sequence, expected a YAML mapping",
        ),
        ("boxes:\n  dev: [./box.yaml]\n", "neither a recipe path"),
        ("boxes:\n  dev: ~\n", "neither a recipe path"),
        ("boxes: {}\nboxes: {}\n", "duplicate field `boxes`"),
        (
            "boxes:\n  dev: {recipe: ./a.yaml, recipe: ./box.yaml}\n",
            "duplicate entry with key \"recipe\"",
        ),
        (
            "boxes:\n  dev: ./box.yaml\n  dev: ./box.yaml\n",
            "duplicate entry with key \"dev\"",
        ),
        ("boxes:\n  dev: !!binary Li9h\n", "not a recipe path"),
        (
            "boxes:\n  dev: {recipe: ./box.yaml, vars: {3.10: x}}\n",
            "a var name is not text; quote it",
        ),
        (
            "boxes:\n  2024: ./a.yaml\n  '2024': ./b.yaml\n",
            "names box '2024' twice, spelled differently",
        ),
        (
            "boxes:\n  [a]: ./box.yaml\n",
            "names a box with a key that is not text",
        ),
        ("boxes: {dev: ./box.yaml\n", "failed to parse"),
    ] {
        std::fs::write(dir.path().join(MANIFEST_FILE), manifest).unwrap();
        let error = format!("{:#}", load_manifest(dir.path()).unwrap_err());
        assert!(error.contains(expected), "{manifest:?}: {error}");
    }
}

/// Box names are case-insensitive: a manifest key normalizes to lowercase, and two
/// keys differing only by case are refused rather than one silently winning.
#[test]
fn manifest_box_names_normalize_to_lowercase() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(MANIFEST_FILE),
        "boxes:\n  Dev: ./dev.yaml\n",
    )
    .unwrap();
    let manifest = load_manifest(dir.path()).unwrap().unwrap();
    assert_eq!(manifest.boxes.keys().collect::<Vec<_>>(), ["dev"]);

    std::fs::write(
        dir.path().join(MANIFEST_FILE),
        "boxes:\n  Dev: ./a.yaml\n  dev: ./b.yaml\n",
    )
    .unwrap();
    let err = load_manifest(dir.path()).unwrap_err().to_string();
    assert!(err.contains("twice, spelled differently"), "{err}");
}

#[test]
fn combined_volumes_and_mounts_fit_the_vmm() {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    assert_eq!(crate::vm::MAX_GUEST_STORAGE_DEVICES, 32);
    let mut recipe = Recipe {
        workload: Workload {
            mounts: (0..crate::vm::MAX_GUEST_STORAGE_DEVICES)
                .map(|index| Mount {
                    host: format!("/host/{index}").into(),
                    guest: format!("/guest/{index}").into(),
                    mode: MountMode::ReadWrite,
                })
                .collect(),
            ..Workload::default()
        },
        ..Recipe::default()
    };
    assert!(validate::validate_storage_devices(&recipe).is_ok());
    let workload_only = recipe.clone();
    recipe.setup.mounts = recipe.workload.mounts.clone();
    assert!(validate::validate_storage_devices(&recipe).is_ok());
    recipe.workload.mounts.clear();
    assert!(validate::validate_storage_devices(&recipe).is_ok());

    for mut over in [workload_only, recipe] {
        over.volumes.push(Volume {
            name: "over".into(),
            guest: Some("/data".into()),
            rootfs_overlay: false,
            size_mib: 1,
            lifetime: VolumeLifetime::Box,
        });
        let err = validate::validate_storage_devices(&over)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("combined volumes and host-directory mounts"),
            "{err}"
        );
        assert!(
            err.contains(&crate::vm::MAX_GUEST_STORAGE_DEVICES.to_string()),
            "{err}"
        );
    }
}

/// A mount crosses to the boot process as JSON and is shown as YAML, so its
/// text gives back the same host, guest and mode, even for a Windows host
/// with a drive colon or a host holding `:` or a line break; and an old
/// object-form mount is refused with the spelling that replaces it.
#[test]
fn a_mount_round_trips_through_its_text() {
    for host in [r"\\?\C:\src", "/a:/b", "C:", "./a\nb: c", "~"] {
        for mode in [MountMode::ReadWrite, MountMode::ReadOnly] {
            let mount = Mount {
                host: host.into(),
                guest: "/work".into(),
                mode,
            };
            let json = serde_json::to_string(&mount).unwrap();
            assert_eq!(
                serde_json::from_str::<Mount>(&json).unwrap(),
                mount,
                "{json}"
            );
            let yaml = yaml_serde::to_string(&mount).unwrap();
            assert_eq!(
                yaml_serde::from_str::<Mount>(&yaml).unwrap(),
                mount,
                "{yaml}"
            );
        }
    }
    let error = yaml_serde::from_str::<Mount>("{host: ./src, guest: /work}")
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("expected a mount written HOST:GUEST:ro or HOST:GUEST:rw"),
        "{error}"
    );
}
