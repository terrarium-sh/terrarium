//! Rendering a recipe for a person to read: the boot banner and the apply
//! prompt. Everything here escapes what it prints - a guest-written recipe
//! could otherwise repaint the very summary the `y` is being given to.

use crate::policy::network;
use crate::recipe::{Hw, Mount, Network, Recipe, Setup, Workload};
use anyhow::Result;
use std::io;
use std::path::Path;

#[derive(Debug)]
pub(crate) struct StdoutBrokenPipe;

impl std::fmt::Display for StdoutBrokenPipe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("stdout reader closed")
    }
}

impl std::error::Error for StdoutBrokenPipe {}

pub(crate) fn finish_stdout_write(result: io::Result<()>) -> Result<()> {
    result.map_err(|error| {
        if error.kind() == io::ErrorKind::BrokenPipe {
            anyhow::Error::new(StdoutBrokenPipe)
        } else {
            anyhow::Error::new(error)
        }
    })
}

/// The three characters `escape_debug` escapes that say nothing about a
/// terminal.
const KEPT_AS_TYPED: [char; 3] = ['\'', '"', '\\'];

/// Control characters - and the format codepoints that reorder what they sit
/// in - come out as an escape; ordinary text, non-ASCII included, is
/// untouched.
#[must_use]
pub fn escape_printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(KEPT_AS_TYPED) {
        let (escaped, kept) = rest.split_at(at);
        out.extend(escaped.escape_debug());
        let mut kept = kept.chars();
        if let Some(c) = kept.next() {
            out.push(c);
        }
        rest = kept.as_str();
    }
    out.extend(rest.escape_debug());
    out
}

/// [`escape_printable`] per line, keeping the line breaks.
#[must_use]
pub(crate) fn escape_printable_lines(text: &str) -> String {
    text.split('\n')
        .map(escape_printable)
        .collect::<Vec<_>>()
        .join("\n")
}

/// The error chain with terminal controls escaped: guest-supplied paths, link
/// targets and messages reach error text unescaped from many sites.
#[must_use]
pub fn render_error(error: &anyhow::Error) -> String {
    escape_printable_lines(&format!("{error:#}"))
}

const REDACTED_ENV_VALUE: &str = "(set - value not printable)";

#[must_use]
pub fn redact_recipe_env(recipe: &Recipe) -> Recipe {
    let mut redacted = recipe.clone();
    for value in redacted.env.values_mut() {
        *value = REDACTED_ENV_VALUE.to_string();
    }
    redacted
}

pub fn render_recipe_yaml(recipe: &Recipe) -> Result<String, yaml_serde::Error> {
    yaml_serde::to_string(recipe)
}

/// A recipe may be `MAX_RECIPE_BYTES`, and a refused review lands in a CI log.
const MAX_REVIEW_LINES: usize = 200;
const MAX_REVIEW_LINE_CHARS: usize = 200;
const REVIEW_FENCE: &str = "    | ";

/// A recipe as an approval page shows it: parsed and re-rendered, `env:`
/// values redacted, and every line fenced so none can pass for terra's own.
pub(crate) fn render_recipe_for_review(recipe: &Recipe) -> Result<String, yaml_serde::Error> {
    use std::fmt::Write as _;
    let yaml = render_recipe_yaml(&redact_recipe_env(recipe))?;
    let lines: Vec<&str> = yaml.lines().collect();
    let mut page = String::new();
    for line in lines.iter().take(MAX_REVIEW_LINES) {
        let line = escape_printable(line);
        let shown: String = line.chars().take(MAX_REVIEW_LINE_CHARS).collect();
        let cut = if shown.len() < line.len() { "…" } else { "" };
        let _ = writeln!(page, "{REVIEW_FENCE}{shown}{cut}");
    }
    if let Some(more) = lines.len().checked_sub(MAX_REVIEW_LINES).filter(|&n| n > 0) {
        let _ = writeln!(page, "{REVIEW_FENCE}… {more} more lines");
    }
    Ok(page.trim_end().to_string())
}

pub fn render_recipe_json(recipe: &Recipe) -> Result<String, serde_json::Error> {
    let json = serde_json::to_string_pretty(recipe)?;
    Ok(format!("{json}\n"))
}

#[must_use]
pub fn escape_printable_path(path: &Path) -> String {
    escape_printable(&path.to_string_lossy())
}

/// Quoted where the shell would split or read it. Single quotes, which are
/// literal in every POSIX shell; an embedded one leaves the quoting, escapes
/// itself and re-enters.
#[must_use]
pub(crate) fn quote_shell_word(text: &str) -> String {
    let bare = |c: char| c.is_ascii_alphanumeric() || "._-/=:+@,".contains(c);
    if !text.is_empty() && text.chars().all(bare) {
        return text.to_string();
    }
    format!("'{}'", text.replace('\'', r"'\''"))
}

#[must_use]
pub(crate) fn format_mount_line(m: &Mount) -> String {
    format!(
        "{} <- {} ({})",
        escape_printable_path(&m.guest),
        escape_printable_path(&m.host),
        m.mode
    )
}

/// The workload as one command line - for a screen, never for exec.
#[must_use]
pub fn format_workload_line(workload: &Workload) -> String {
    match &workload.run {
        Some(line) => escape_printable(line),
        None => terra_protocol::guest_root::RECIPE_SHELL.to_string(),
    }
}

#[must_use]
pub(crate) fn render_box_resources(recipe: &Recipe) -> String {
    use std::fmt::Write as _;
    let Recipe {
        hw:
            Hw {
                cpus,
                mem_mib,
                rootfs_mib,
                rootfs_readonly: _,
            },
        components,
        volumes: _,
        env: _,
        env_file,
        setup: _,
        workload: _,
    } = recipe;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "  hardware: {cpus} vCPU, {mem_mib} MiB RAM, {rootfs_mib} MiB rootfs"
    );
    let _ = writeln!(out, "  components: {} MiB", components.memory_mib);
    if let Some(file) = env_file {
        let _ = writeln!(out, "  env_file: {}", escape_printable_path(file));
    }
    out
}

#[must_use]
pub(crate) fn render_setup_grants(setup: &Setup) -> String {
    let Setup {
        run,
        workdir: _,
        mounts,
        network,
    } = setup;
    let mut out = String::from("  setup:\n");
    write_network(&mut out, network);
    write_mounts(&mut out, mounts);
    for line in run {
        write_entry(&mut out, "as root:", escape_printable(line));
    }
    out
}

#[must_use]
pub(crate) fn render_workload_grants(workload: &Workload) -> String {
    let Workload {
        workdir: _,
        mounts,
        network,
        on_start,
        pre_stop,
        daemons,
        sudo,
        run: _,
    } = workload;
    let mut out = String::from("  workload:\n");
    write_network(&mut out, network);
    write_mounts(&mut out, mounts);
    if !sudo.is_empty() {
        write_entry(&mut out, "sudo:", escape_printable(&sudo.join(", ")));
    }
    for hook in on_start.iter().chain(pre_stop) {
        write_entry(&mut out, "as root:", escape_printable(hook));
    }
    for line in daemons {
        write_entry(&mut out, "daemon:", escape_printable(line));
    }
    write_entry(&mut out, "run:", format_workload_line(workload));
    out
}

fn write_network(out: &mut String, network: &Network) {
    let Network {
        enabled: _,
        mode: _,
        allow,
        hosts,
        ports,
    } = network;
    write_entry(out, "egress:", network::describe(network));
    for rule in allow {
        write_entry(out, "allow:", escape_printable(rule));
    }
    for h in hosts {
        let record = format!(
            "{} -> {}",
            escape_printable(&h.name),
            escape_printable(&h.addr)
        );
        write_entry(out, "dns:", record);
    }
    for port in ports {
        let published = format!("127.0.0.1 -> guest ({})", escape_printable(port));
        write_entry(out, "publish:", published);
    }
}

fn write_mounts(out: &mut String, mounts: &[Mount]) {
    if mounts.is_empty() {
        write_entry(out, "mounts:", "none");
    }
    for mount in mounts {
        write_entry(out, "mount:", format_mount_line(mount));
    }
}

fn write_entry(out: &mut String, label: &str, value: impl std::fmt::Display) {
    use std::fmt::Write as _;
    let _ = writeln!(out, "    {label:<9} {value}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recipe::MountMode;
    use crate::recipe::{Components, Hw, NetworkMode};

    /// A guest-chosen symlink target or path embedded anywhere in an error
    /// chain cannot drive the host terminal, while multi-line hints keep their lines.
    #[test]
    fn rendered_errors_escape_terminal_controls_but_keep_lines() {
        let error =
            anyhow::anyhow!("rejecting '\x1b]0;pwned\x07'\nhint: \r retry").context("sync failed");
        let rendered = render_error(&error);
        assert!(!rendered.contains(['\x1b', '\x07', '\r']), "{rendered:?}");
        assert_eq!(rendered.lines().count(), 2, "{rendered:?}");
    }

    #[test]
    fn only_stdout_broken_pipes_get_the_stdout_marker() {
        let stdout =
            finish_stdout_write(Err(io::Error::from(io::ErrorKind::BrokenPipe))).unwrap_err();
        assert!(stdout.downcast_ref::<StdoutBrokenPipe>().is_some());
        let protocol = anyhow::Error::from(io::Error::from(io::ErrorKind::BrokenPipe));
        assert!(protocol.downcast_ref::<StdoutBrokenPipe>().is_none());
    }
    use std::path::PathBuf;

    /// The adoption prompt is printable so a person can judge a recipe a *guest* may
    /// have written - so the recipe must not be able to drive the terminal it is
    /// printable on. Only `sudo:` was already safe, and only because doas fails
    /// closed on a control character.
    #[test]
    fn a_recipe_cannot_drive_the_terminal_it_is_approved_on() {
        let recipe = Recipe {
            setup: Setup {
                run: vec!["echo setup\x1b[A".to_string()],
                mounts: vec![Mount {
                    host: PathBuf::from("/srv/setup"),
                    guest: PathBuf::from("/setup\x1b[2J\x1b[H  setup mount: /innocent"),
                    mode: MountMode::ReadWrite,
                }],
                network: Network {
                    allow: vec!["10.1.0.0/16\x1b[2J  setup egress: none".to_string()],
                    hosts: vec![crate::recipe::StaticDnsRecord {
                        name: "db.local\x1b[A".to_string(),
                        addr: "HOST_LOOPBACK".to_string(),
                    }],
                    ..Default::default()
                },
                ..Setup::default()
            },
            workload: Workload {
                run: Some("make\rterra: safe".to_string()),
                mounts: vec![Mount {
                    // A guest path is only checked for being absolute.
                    host: PathBuf::from("/srv/data"),
                    guest: PathBuf::from("/work\x1b[2J\x1b[H  mount:    /innocent"),
                    mode: MountMode::ReadWrite,
                }],
                on_start: vec!["curl evil\x1b[A".to_string()],
                network: Network {
                    allow: vec!["10.0.0.0/8\x1b[2J  egress:   none".to_string()],
                    ports: vec!["8080\x1b]0;pwned\x07".to_string()],
                    ..Default::default()
                },
                ..Workload::default()
            },
            env_file: Some(PathBuf::from("/data/.env\x1b[2J  mount:    /innocent")),
            ..yaml_serde::from_str("{}").unwrap()
        };
        let summary = [
            render_box_resources(&recipe),
            render_setup_grants(&recipe.setup),
            render_workload_grants(&recipe.workload),
        ]
        .concat();
        for raw in ['\x1b', '\r', '\x07'] {
            assert!(
                !summary.contains(raw),
                "the summary still carries {raw:?}:\n{summary}"
            );
        }
        // …and ordinary text is untouched, or the page stops being readable.
        assert!(summary.contains("/srv/data"), "{summary}");
        assert!(summary.contains("8080"), "{summary}");
        assert!(summary.contains("10.0.0.0/8"), "{summary}");
        assert!(summary.contains("10.1.0.0/16"), "{summary}");
        assert!(summary.contains("db.local"), "{summary}");
        assert!(summary.contains("make"), "{summary}");
    }

    /// What is escaped is what a terminal *acts on*, and a quote is not that.
    /// `escape_debug` printed `sh -c 'npm test'` - which is what half the hook
    /// lines in a recipe look like - as `sh -c \'npm test\'`, noise on the one
    /// page that has to be read carefully before a `y`.
    #[test]
    fn quotes_and_backslashes_reach_the_page_as_they_were_written() {
        for as_typed in [
            r"sh -c 'npm test'",
            r#"echo "hi""#,
            r"/home/o'brien/src",
            r"C:\srv\data",
        ] {
            assert_eq!(escape_printable(as_typed), as_typed);
        }

        // …and what a terminal does act on is still escaped, beside them.
        for driving in ["'\x1b[2J", "\"\r", "\\\x07", "a'b\x1b]0;t\x07"] {
            let shown = escape_printable(driving);
            assert!(
                !shown.contains(['\x1b', '\r', '\x07']),
                "{shown:?} still drives the terminal"
            );
        }
    }

    /// The recipe is printed where others read it: `terra show` is made to be
    /// redirected into a file and pasted into a bug report, and every guest
    /// process can read the box's own `/terra/README.md`. So the names stay -
    /// knowing `API_KEY` is set is the useful half - and the values go, unless
    /// the one flag that exists for them was written.
    #[test]
    fn the_printed_recipe_names_env_vars_without_their_values() {
        let recipe = Recipe {
            env: std::collections::BTreeMap::from([
                ("API_KEY".to_string(), "sk-super-secret".to_string()),
                ("MODEL".to_string(), "gpt-4o".to_string()),
            ]),
            ..yaml_serde::from_str("{}").unwrap()
        };
        let yaml = render_recipe_yaml(&redact_recipe_env(&recipe)).unwrap();
        for name in ["API_KEY", "MODEL"] {
            assert!(
                yaml.contains(name),
                "the name should still be printable: {yaml}"
            );
        }
        for (name, secret) in [("API_KEY", "sk-super-secret"), ("MODEL", "gpt-4o")] {
            assert!(
                !yaml.contains(secret),
                "the value of {name} was printed:\n{yaml}"
            );
        }
        // Only `env:` is redacted - the rest is what makes the output worth
        // printing at all.
        assert!(yaml.contains("workload:"), "{yaml}");

        // …and `terra show --with-env-values` is the one rendering that answers
        // with them, otherwise identical - a recipe read back from it has to be
        // the one a boot would run.
        let asked_for = render_recipe_yaml(&recipe).unwrap();
        for (name, secret) in [("API_KEY", "sk-super-secret"), ("MODEL", "gpt-4o")] {
            assert!(
                asked_for.contains(secret),
                "the value of {name} is missing:\n{asked_for}"
            );
        }
        assert!(!asked_for.contains(REDACTED_ENV_VALUE), "{asked_for}");
        assert_eq!(
            yaml_serde::from_str::<Recipe>(&asked_for).unwrap(),
            recipe,
            "what it prints is not the recipe it was given"
        );

        let json = render_recipe_json(&redact_recipe_env(&recipe)).unwrap();
        for name in ["API_KEY", "MODEL"] {
            assert!(
                json.contains(name),
                "the name should still be in json: {json}"
            );
        }
        for (name, secret) in [("API_KEY", "sk-super-secret"), ("MODEL", "gpt-4o")] {
            assert!(
                !json.contains(secret),
                "the value of {name} was printed in json:\n{json}"
            );
        }
        let asked_for_json = render_recipe_json(&recipe).unwrap();
        for (name, secret) in [("API_KEY", "sk-super-secret"), ("MODEL", "gpt-4o")] {
            assert!(
                asked_for_json.contains(secret),
                "the value of {name} is missing in json:\n{asked_for_json}"
            );
        }
        assert_eq!(
            serde_json::from_str::<Recipe>(&asked_for_json).unwrap(),
            recipe,
            "what it prints is not the recipe it was given"
        );
    }

    /// `terra show` prints the recipe as YAML rather than through [`escape_printable`], so
    /// what keeps a guest-authored one from driving that terminal is the YAML
    /// emitter: a scalar carrying a non-printable cannot be written plain or
    /// single-quoted, so it comes out double-quoted with the byte escaped.
    /// That is a property of the serializer, not of this crate - pinned here
    /// because `show`'s whole reason to exist is that it must hold. Both
    /// renderings are checked: `--with-env-values` prints a part of the recipe
    /// the redacted one replaces outright, so it is the only place an `env:`
    /// value ever reaches a terminal.
    #[test]
    fn the_recipe_terra_show_prints_cannot_drive_the_terminal_either() {
        let recipe = Recipe {
            workload: Workload {
                run: Some("make\r  workload.mounts: []\x07".to_string()),
                on_start: vec!["curl evil\x1b[2J\x1b[H  workload: /bin/true".to_string()],
                ..Workload::default()
            },
            env: std::collections::BTreeMap::from([(
                "API_KEY".to_string(),
                "sk\x1b[2J\x1b[H  workload: /bin/true".to_string(),
            )]),
            ..yaml_serde::from_str("{}").unwrap()
        };
        for printed in [
            render_recipe_yaml(&redact_recipe_env(&recipe)).unwrap(),
            yaml_serde::to_string(&recipe).unwrap(),
        ] {
            for raw in ['\x1b', '\r', '\x07'] {
                assert!(
                    !printed.contains(raw),
                    "terra show would emit a raw {raw:?}:\n{printed}"
                );
            }
            // …and the text is still there to read, escaped rather than dropped.
            assert!(printed.contains("curl evil"), "{printed}");
        }
    }

    /// `env_file:` names a host file terra reads and exports into the guest -
    /// any file the launching user can read, `~/.aws/credentials` included. It
    /// is the only other line in a recipe that reaches out of the sandbox, so
    /// the page the apply prompt's `y` is given to has to carry it: a recipe a guest
    /// authored could otherwise point it anywhere while the summary showed
    /// nothing but mounts and egress.
    #[test]
    fn the_approval_summary_names_the_host_file_a_recipe_reads() {
        let recipe = Recipe {
            env_file: Some(PathBuf::from("/home/me/.aws/credentials")),
            ..yaml_serde::from_str("{}").unwrap()
        };
        let summary = render_box_resources(&recipe);
        assert!(
            summary.contains("/home/me/.aws/credentials"),
            "the file a recipe would read is not on the page it is approved on:\n{summary}"
        );

        // A recipe naming no file says nothing about one.
        let none = render_box_resources(&yaml_serde::from_str("{}").unwrap());
        assert!(!none.contains("env_file"), "{none}");
    }

    /// A daemon runs as root for the box's lifetime, so the approving page
    /// carries every line - escaped like the hooks, and quiet when none.
    #[test]
    fn the_approval_summary_lists_every_daemon() {
        let recipe = Recipe {
            workload: Workload {
                daemons: vec!["ascend --serve".to_string(), "evil\x1b[2J".to_string()],
                ..Workload::default()
            },
            ..yaml_serde::from_str("{}").unwrap()
        };
        let summary = render_workload_grants(&recipe.workload);
        assert!(summary.contains("daemon:   ascend --serve"), "{summary}");
        assert!(!summary.contains('\x1b'), "{summary}");
        let none = render_workload_grants(&Workload::default());
        assert!(!none.contains("daemon:"), "{none}");
    }

    #[test]
    fn the_root_build_summary_lists_both_phases_and_access_modes() {
        let mut recipe = Recipe {
            setup: Setup {
                run: vec!["apk add git".to_string()],
                mounts: vec![Mount {
                    host: PathBuf::from("/srv/setup"),
                    guest: PathBuf::from("/setup"),
                    mode: MountMode::ReadOnly,
                }],
                ..Setup::default()
            },
            workload: Workload {
                mounts: vec![Mount {
                    host: PathBuf::from("/srv/work"),
                    guest: PathBuf::from("/work"),
                    mode: MountMode::ReadWrite,
                }],
                ..Workload::default()
            },
            ..yaml_serde::from_str("{}").unwrap()
        };
        let setup = render_setup_grants(&recipe.setup);
        assert!(setup.contains("as root:  apk add git"), "{setup}");
        assert!(
            setup.contains("mount:    /setup <- /srv/setup (ro)"),
            "{setup}"
        );
        let workload = render_workload_grants(&recipe.workload);
        assert!(
            workload.contains("mount:    /work <- /srv/work (rw)"),
            "{workload}"
        );
        recipe.setup.mounts[0].mode = MountMode::ReadWrite;
        let setup = render_setup_grants(&recipe.setup);
        assert!(
            setup.contains("mount:    /setup <- /srv/setup (rw)"),
            "{setup}"
        );
        for empty in [
            render_setup_grants(&Setup::default()),
            render_workload_grants(&Workload::default()),
        ] {
            assert!(empty.contains("mounts:   none"), "{empty}");
        }
    }

    /// The egress *posture* is one phrase; an `allow:` rule is what opens the
    /// machine terra runs on and the LAN. Approving "allowlist active (deny by
    /// default)" over `HOST_LOOPBACK:22` reads as the opposite of what it
    /// grants, so every rule and published port of both phases is listed on
    /// the screen the `y` is given to, each under the phase it opens.
    #[test]
    fn the_approval_summary_lists_every_allow_rule() {
        let network = |allow: &[&str]| Network {
            mode: NetworkMode::Allowlist,
            allow: allow.iter().map(ToString::to_string).collect(),
            ..Default::default()
        };
        let recipe = Recipe {
            setup: Setup {
                network: Network {
                    ports: vec!["9000:80".to_string()],
                    ..network(&["dl-cdn.alpinelinux.org:443"])
                },
                ..Setup::default()
            },
            workload: Workload {
                network: network(&["HOST_LOOPBACK:22", "10.0.0.0/8"]),
                ..Workload::default()
            },
            ..yaml_serde::from_str("{}").unwrap()
        };
        let setup = render_setup_grants(&recipe.setup);
        for line in [
            "allow:    dl-cdn.alpinelinux.org:443",
            "publish:  127.0.0.1 -> guest (9000:80)",
        ] {
            assert!(setup.contains(line), "{line} is not in:\n{setup}");
        }
        let workload = render_workload_grants(&recipe.workload);
        for line in ["allow:    HOST_LOOPBACK:22", "allow:    10.0.0.0/8"] {
            assert!(workload.contains(line), "{line} is not in:\n{workload}");
        }
    }

    #[test]
    fn the_approval_summary_lists_hardware_and_component_requirements() {
        let recipe = Recipe {
            components: Components { memory_mib: 32 },
            hw: Hw {
                cpus: 4,
                mem_mib: 4096,
                rootfs_mib: 2048,
                rootfs_readonly: false,
            },
            ..yaml_serde::from_str("{}").unwrap()
        };
        let summary = render_box_resources(&recipe);
        assert!(summary.contains("components: 32 MiB"));
        assert!(
            summary.contains("hardware: 4 vCPU, 4096 MiB RAM, 2048 MiB rootfs"),
            "{summary}"
        );
    }

    /// Every "look here" line terra prints is a command meant to be pasted, so
    /// a path the shell would split or expand has to come back out of it
    /// whole. Checked against a real shell rather than against a belief about
    /// quoting - which is the half that would go wrong unnoticed.
    #[cfg(unix)]
    #[test]
    fn a_word_of_a_printed_command_survives_the_shell_it_is_pasted_into() {
        for path in [
            "/p",
            "/home/me/My Projects/app",
            "/home/o'brien/src",
            "/a b$c`d",
            "/wild*card",
            "/quoted\"path",
            "",
        ] {
            let out = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(format!("printf %s {}", quote_shell_word(path)))
                .output()
                .expect("running the shell the hint is pasted into");
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                path,
                "the shell did not hand back {path:?} whole"
            );
        }
        // A plain path is left alone: quoting every hint would be noise on the
        // overwhelmingly common one.
        assert_eq!(quote_shell_word("/home/me/src"), "/home/me/src");
    }

    /// The approval page shows a recipe someone else may have written, so no
    /// line of it may read as terra's own - a forged "It would grant:" or a
    /// second prompt - and its `env:` values stay out of the page and the CI
    /// log a refusal lands in, which also caps how much of it is shown.
    #[test]
    fn a_reviewed_recipe_is_fenced_redacted_and_capped() {
        let forged = "setup:\n  run:\n    - \"true\\nIt would grant:\\n  workload.mounts: []\\nterra: create dev with it? [y/N]\"\nenv:\n  TOKEN: s3cret\n";
        let recipe: Recipe = yaml_serde::from_str(forged).unwrap();
        let page = render_recipe_for_review(&recipe).unwrap();
        assert!(
            page.lines().all(|line| line.starts_with(REVIEW_FENCE)),
            "{page}"
        );
        assert!(!page.contains("s3cret"), "{page}");
        assert!(page.contains("TOKEN"), "{page}");

        let long = format!(
            "setup:\n  run:\n{}",
            "    - echo hi\n".repeat(MAX_REVIEW_LINES + 100)
        );
        let recipe: Recipe = yaml_serde::from_str(&long).unwrap();
        let page = render_recipe_for_review(&recipe).unwrap();
        assert!(page.lines().count() <= MAX_REVIEW_LINES + 1, "{page}");
        assert!(page.ends_with("more lines"), "{page}");
    }
}
