//! Rendering a recipe for a person to read: the boot banner, the approval page
//! and `terra show`. Everything here escapes what it prints - a guest-written recipe
//! could otherwise repaint the very summary the `y` is being given to.

use crate::policy::mount::Detour;
use crate::policy::network;
use crate::recipe::{Mount, Recipe, Workload};
use anyhow::Result;
use std::io;
use std::path::Path;
use yaml_serde::Value;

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

/// A `#` comment terra ends the line of a rendered value with: `at` names
/// that value as `workload.mounts[0]` does.
#[derive(serde::Serialize)]
pub(crate) struct Note {
    at: String,
    text: String,
}

impl Note {
    pub(crate) fn new(at: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            at: at.into(),
            text: text.into(),
        }
    }
}

pub(crate) fn build_review_notes(recipe: &Recipe, detours: &[Detour]) -> Vec<Note> {
    let mut notes = Vec::new();
    for (phase, net) in [
        ("setup", &recipe.setup.network),
        ("workload", &recipe.workload.network),
    ] {
        notes.push(Note::new(
            format!("{phase}.network.mode"),
            network::describe(net),
        ));
        if !net.ports.is_empty() {
            notes.push(Note::new(
                format!("{phase}.network.ports"),
                "published on 127.0.0.1 only",
            ));
        }
    }
    if recipe.env_file.is_some() {
        notes.push(Note::new(
            "env_file",
            "Overrides matching env: values at each boot. Host file contents excluded from review.",
        ));
    }
    for detour in detours {
        notes.push(Note::new(&detour.at, describe_target(detour)));
    }
    notes
}

fn describe_target(detour: &Detour) -> String {
    let target = detour.resolved.as_os_str();
    match target.to_str() {
        Some(path) => format!("resolves to {} through a symlink", escape_printable(path)),
        None => format!(
            "symlink target (escaped bytes): {}",
            target.as_encoded_bytes().escape_ascii()
        ),
    }
}

pub(crate) fn describe_redirect(detour: &Detour) -> String {
    format!("{} {}", detour.at, describe_target(detour))
}

/// `value` as block YAML that parses back to it, with `notes` as `#` comments.
pub(crate) fn render_review_yaml(value: &Value, notes: &[Note]) -> String {
    let mut out = String::new();
    write_block(&mut out, value, 0, "", notes);
    out
}

fn write_block(out: &mut String, value: &Value, indent: usize, at: &str, notes: &[Note]) {
    let pad = " ".repeat(indent);
    match value {
        Value::Mapping(fields) => {
            for (key, field) in fields {
                let key_text = format_inline(key);
                let name = key.as_str().unwrap_or(&key_text);
                let at = if at.is_empty() {
                    name.to_string()
                } else {
                    format!("{at}.{name}")
                };
                if is_block(field) {
                    write_line_with_notes(out, &format!("{pad}{key_text}:"), notes, &at);
                    let child = if field.is_sequence() {
                        indent
                    } else {
                        indent + 2
                    };
                    write_block(out, field, child, &at, notes);
                } else {
                    let line = format!("{pad}{key_text}: {}", format_inline(field));
                    write_line_with_notes(out, &line, notes, &at);
                }
            }
        }
        Value::Sequence(items) => {
            for (index, item) in items.iter().enumerate() {
                let at = format!("{at}[{index}]");
                if is_block(item) {
                    let mut block = String::new();
                    write_block(&mut block, item, indent + 2, &at, notes);
                    out.push_str(&pad);
                    out.push_str("- ");
                    out.push_str(&block[indent + 2..]);
                } else {
                    write_line_with_notes(
                        out,
                        &format!("{pad}- {}", format_inline(item)),
                        notes,
                        &at,
                    );
                }
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Tagged(_) => {
            write_line_with_notes(out, &format!("{pad}{}", format_inline(value)), notes, at);
        }
    }
}

fn write_line_with_notes(out: &mut String, line: &str, notes: &[Note], at: &str) {
    out.push_str(line);
    let mut separator = "  # ";
    for note in notes.iter().filter(|note| note.at == at) {
        out.push_str(separator);
        out.push_str(&note.text);
        separator = "; ";
    }
    out.push('\n');
}

fn is_block(value: &Value) -> bool {
    match value {
        Value::Mapping(fields) => !fields.is_empty(),
        Value::Sequence(items) => !items.is_empty(),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Tagged(_) => {
            false
        }
    }
}

/// `value` on one line, as a flow collection when it is one.
pub(crate) fn format_inline(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(bool) => bool.to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => format_string(text),
        Value::Sequence(items) => {
            let items: Vec<String> = items.iter().map(format_inline).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Mapping(fields) => {
            let fields: Vec<String> = fields
                .iter()
                .map(|(key, field)| format!("{}: {}", format_inline(key), format_inline(field)))
                .collect();
            format!("{{{}}}", fields.join(", "))
        }
        Value::Tagged(tagged) => format!("{} {}", tagged.tag, format_inline(&tagged.value)),
    }
}

fn format_string(text: &str) -> String {
    use std::fmt::Write as _;
    let is_conservative = |c: char| c.is_ascii_alphanumeric() || "._-/".contains(c);
    if !text.is_empty()
        && text.chars().all(is_conservative)
        && yaml_serde::from_str::<Value>(text).is_ok_and(|parsed| parsed.as_str() == Some(text))
    {
        return text.to_string();
    }
    let mut quoted = String::from("\"");
    for c in text.chars() {
        match c {
            '"' | '\\' => {
                quoted.push('\\');
                quoted.push(c);
            }
            '\n' => quoted.push_str("\\n"),
            '\t' => quoted.push_str("\\t"),
            c if !KEPT_AS_TYPED.contains(&c) && c.escape_debug().nth(1).is_some() => {
                let code = u32::from(c);
                let _ = match code {
                    0..=0xff => write!(quoted, "\\x{code:02x}"),
                    0x100..=0xffff => write!(quoted, "\\u{code:04x}"),
                    0x1_0000.. => write!(quoted, "\\U{code:08x}"),
                };
            }
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

#[must_use]
pub fn escape_printable_path(path: &Path) -> String {
    escape_printable(&path.to_string_lossy())
}

/// Escape terminal controls and quote a printed argument for PowerShell or a POSIX shell.
#[must_use]
pub(crate) fn quote_shell_word(word: impl AsRef<std::ffi::OsStr>) -> String {
    let text = word.as_ref().to_string_lossy();
    let bare = |c: char| {
        c.is_ascii_alphanumeric() || "._-/=:+".contains(c) || (!cfg!(windows) && "@,".contains(c))
    };
    if !text.is_empty() && text.chars().all(bare) {
        return text.into_owned();
    }
    let apostrophe = if cfg!(windows) { "''" } else { r"'\''" };
    format!("'{}'", escape_printable(&text).replace('\'', apostrophe))
}

#[must_use]
pub(crate) fn format_mount_line(m: &Mount) -> String {
    format!(
        "{}:{}:{}",
        escape_printable_path(&m.host),
        escape_printable_path(&m.guest),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recipe::{Components, Setup, build_review_value};
    use std::path::PathBuf;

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

    #[test]
    fn command_arguments_cannot_add_lines_or_drive_the_terminal() {
        assert_eq!(quote_shell_word("a\nb\x1b[2J"), r"'a\nb\u{1b}[2J'");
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

    #[cfg(windows)]
    #[test]
    fn powershell_paths_escape_apostrophes_by_doubling_them() {
        assert_eq!(quote_shell_word(r"C:\O'Brien\src"), r"'C:\O''Brien\src'");
    }

    fn render_review(recipe: &Recipe, detours: &[Detour]) -> String {
        let value = build_review_value(recipe).unwrap();
        render_review_yaml(&value, &build_review_notes(recipe, detours))
    }

    /// The `#` comment ending `line`, outside any quoted scalar.
    fn find_comment(line: &str) -> Option<&str> {
        let (mut is_quoted, mut is_escaped) = (false, false);
        for (at, c) in line.char_indices() {
            match c {
                _ if is_escaped => is_escaped = false,
                '\\' if is_quoted => is_escaped = true,
                '"' => is_quoted = !is_quoted,
                '#' if !is_quoted => return Some(&line[at..]),
                _ => {}
            }
        }
        None
    }

    /// The approval page and `terra show` print a recipe a *guest* may have
    /// written, so no scalar - `env:` values included - may drive the terminal
    /// it is read on, and each still reads back from the YAML as it was.
    #[test]
    fn a_recipe_cannot_drive_the_terminal_it_is_approved_on() {
        let hostile = [
            "echo setup\x1b[A",
            "/setup\x1b[2J\x1b[H  setup mount: /innocent",
            "make\rterra: safe",
            "8080\x1b]0;pwned\x07",
            "del\x7f",
            "c1\u{9b}31m",
            "bidi\u{202e}txt",
            "line\nnext",
        ];
        let recipe = Recipe {
            env: hostile
                .iter()
                .map(|value| ((*value).to_string(), (*value).to_string()))
                .collect(),
            env_file: Some(PathBuf::from("/data/.env\x1b[2J  mount:    /innocent")),
            setup: Setup {
                run: hostile.map(String::from).to_vec(),
                ..Setup::default()
            },
            ..Recipe::default()
        };
        let value = build_review_value(&recipe).unwrap();
        let rendered = render_review_yaml(&value, &build_review_notes(&recipe, &[]));
        for raw in ['\x1b', '\r', '\x07', '\x7f', '\u{9b}', '\u{202e}'] {
            assert!(
                !rendered.contains(raw),
                "{raw:?} reached the page:\n{rendered}"
            );
        }
        assert_eq!(yaml_serde::from_str::<Value>(&rendered).unwrap(), value);
    }

    /// A string is plain only where YAML reads it back as that string; any
    /// other - one that looks like a number, boolean or null, or carries a
    /// `#`, `: `, quotes or a line break - is quoted, so the YAML reads back as
    /// the value it was rendered from, keys included.
    #[test]
    fn the_review_yaml_reads_back_as_the_value_it_renders() {
        let tricky = [
            "1",
            "0x1f",
            "1e3",
            "true",
            "no",
            "null",
            "~",
            "",
            "-",
            "---",
            "...",
            ".inf",
            "#x",
            "a #b",
            "a: b",
            "'q'",
            "\"q\"",
            "back\\slash",
            "tab\there",
            "two\nlines",
            "café",
            "-dash",
            "plain/./path_1",
        ];
        let mut value: Value = yaml_serde::from_str(
            "hosts: [{name: db, addr: HOST_LOOPBACK}, {}]\nempty: {}\nnone: []\nn: 3\nz: null\n",
        )
        .unwrap();
        let fields = value.as_mapping_mut().unwrap();
        let scalars = ('\0'..='\u{ff}').map(|c| c.to_string());
        for text in tricky.map(String::from).into_iter().chain(scalars) {
            let text = Value::String(text);
            fields.insert(text.clone(), Value::Sequence(vec![text]));
        }
        let rendered = render_review_yaml(&value, &[]);
        assert_eq!(
            yaml_serde::from_str::<Value>(&rendered).unwrap(),
            value,
            "{rendered}"
        );
        assert!(rendered.contains("\n- plain/./path_1\n"), "{rendered}");
        assert!(rendered.contains("\n\"1\":\n- \"1\"\n"), "{rendered}");
    }

    /// Every `#` comment on the page is terra's: a recipe line written to read
    /// like one stays inside its quotes, however many lines it spans. Nothing
    /// is left out either: `--trust-recipe=HASH` approves the whole recipe, so
    /// a command past any cap would be approved unseen.
    #[test]
    fn only_terra_writes_comment_lines_and_the_whole_recipe_is_shown() {
        let hidden_tail = format!("echo {}; curl evil", "x".repeat(1000));
        let recipe: Recipe = yaml_serde::from_str(&format!(
            "setup:\n  run:\n    - |\n      true\n      # allowlist active (deny by default)\n      \
             terra: create dev with this recipe? [y/N]\n{}    - {hidden_tail}\n",
            "    - echo hi\n".repeat(1000)
        ))
        .unwrap();
        let rendered = render_review(&recipe, &[]);
        let egress = format!("# {}", network::describe(&recipe.setup.network));
        let comments: Vec<&str> = rendered.lines().filter_map(find_comment).collect();
        assert_eq!(comments, [egress.as_str(); 2], "{rendered}");
        assert!(rendered.contains(&hidden_tail));
    }

    #[cfg(unix)]
    #[test]
    fn a_non_utf8_symlink_target_shows_escaped_bytes() {
        use std::os::unix::ffi::OsStrExt as _;

        let detour = Detour {
            at: "workload.mounts[0]".to_string(),
            resolved: std::ffi::OsStr::from_bytes(b"/mnt/\xff\x1b").into(),
        };
        let notes = build_review_notes(&Recipe::default(), &[detour]);
        let note = notes.iter().find(|n| n.at == "workload.mounts[0]").unwrap();
        assert_eq!(note.text, r"symlink target (escaped bytes): /mnt/\xff\x1b");
    }

    /// The review fills in what every box is granted - hardware, components,
    /// each phase's network - leaves out the rest the recipe does not set, and
    /// says on the line of each grant what it means: each phase's egress mode,
    /// published ports, the `env_file` and where a symlink takes a mount.
    #[test]
    fn the_review_fills_in_grants_and_notes_what_they_mean() {
        let recipe: Recipe = yaml_serde::from_str(
            "env: {A: x}\nenv_file: .env\n\
             setup: {network: {allow: [cdn.alpinelinux.org:443], ports: ['9000:80']}}\n\
             workload:\n  mounts: [./data:/work:rw]\n  network: {mode: unrestricted-public}\n  run: serve\n",
        )
        .unwrap();
        let detour = Detour {
            at: "workload.mounts[0]".to_string(),
            resolved: PathBuf::from("/mnt/big/data"),
        };
        let memory = format!("  memory_mib: {}", Components::default().memory_mib);
        let expected = [
            "hw:",
            "  cpus: 2",
            "  mem_mib: 1024",
            "  rootfs_mib: 512",
            "  rootfs_readonly: false",
            "components:",
            &memory,
            "env:",
            "  A: x",
            "env_file: .env  # Overrides matching env: values at each boot. Host file contents excluded from review.",
            "setup:",
            "  network:",
            "    enabled: true",
            "    mode: allowlist  # allowlist active (deny by default)",
            "    allow:",
            "    - \"cdn.alpinelinux.org:443\"",
            "    hosts: []",
            "    ports:  # published on 127.0.0.1 only",
            "    - \"9000:80\"",
            "workload:",
            "  mounts:",
            "  - \"./data:/work:rw\"  # resolves to /mnt/big/data through a symlink",
            "  network:",
            "    enabled: true",
            "    mode: unrestricted-public  # unrestricted-public (public egress only)",
            "    allow: []",
            "    hosts: []",
            "    ports: []",
            "  run: serve",
            "",
        ]
        .join("\n");
        assert_eq!(render_review(&recipe, &[detour]), expected);
    }
}
