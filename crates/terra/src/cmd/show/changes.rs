//! How a recipe differs from the one a box has applied, one line per field.

use crate::approval::REDACTED;
use crate::recipe::Recipe;
use crate::render::format_inline;
use anyhow::{Context as _, Result};
use serde::Serialize;
use std::fmt;
use yaml_serde::Value;

#[derive(Serialize)]
pub(crate) struct FieldChange {
    field: String,
    before: Option<Value>,
    after: Option<Value>,
}

impl fmt::Display for FieldChange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let render =
            |value: &Option<Value>| value.as_ref().map_or("(none)".to_string(), format_inline);
        write!(
            f,
            "{}: {} -> {}",
            self.field,
            render(&self.before),
            render(&self.after)
        )
    }
}

/// The value of an `env` variable is never shown, only that it changed.
pub(crate) fn list_field_changes(applied: &Recipe, written: &Recipe) -> Result<Vec<FieldChange>> {
    let to_value = |recipe| yaml_serde::to_value(recipe).context("comparing the recipes");
    let mut changes = Vec::new();
    let (applied, written) = (to_value(applied)?, to_value(written)?);
    collect_changes(
        String::new(),
        None,
        Some(&applied),
        Some(&written),
        &mut changes,
    );
    Ok(changes)
}

fn collect_changes(
    field: String,
    root_key: Option<&str>,
    old: Option<&Value>,
    new: Option<&Value>,
    changes: &mut Vec<FieldChange>,
) {
    match (old, new) {
        (Some(Value::Mapping(old)), Some(Value::Mapping(new))) => {
            let removed = old.keys().filter(|key| !new.contains_key(*key));
            for key in new.keys().chain(removed) {
                let root_key = root_key.or_else(|| key.as_str());
                let separator = if field.is_empty() { "" } else { "." };
                let path = format!("{field}{separator}{}", format_inline(key));
                collect_changes(path, root_key, old.get(key), new.get(key), changes);
            }
        }
        (Some(Value::Sequence(old)), Some(Value::Sequence(new))) => {
            // Without skipping the shared start and end, one inserted item would be a change of
            // every item after it.
            let start = count_equal(old.iter().zip(new));
            let (old, new) = (&old[start..], &new[start..]);
            let kept_at_end = count_equal(old.iter().rev().zip(new.iter().rev()));
            let old = &old[..old.len() - kept_at_end];
            let new = &new[..new.len() - kept_at_end];
            for index in 0..old.len().max(new.len()) {
                let path = format!("{field}[{}]", start + index);
                collect_changes(path, root_key, old.get(index), new.get(index), changes);
            }
        }
        _ if old != new => {
            let visible = |value: Option<&Value>| match value {
                None | Some(Value::Null) => None,
                Some(_) if root_key == Some("env") => Some(Value::String(REDACTED.to_string())),
                Some(value) => Some(value.clone()),
            };
            changes.push(FieldChange {
                field,
                before: visible(old),
                after: visible(new),
            });
        }
        _ => {}
    }
}

fn count_equal<'a>(pairs: impl Iterator<Item = (&'a Value, &'a Value)>) -> usize {
    pairs.take_while(|(old, new)| old == new).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAVED: &str = "\
hw: {cpus: 2}
env: {TOKEN: old-secret, GONE: gone-secret}
setup: {run: [apk add git, apk add make]}
workload: {run: serve, mounts: ['./src:/src:ro'], network: {allow: ['a.test:443', 'b.test:443']}}
volumes: [{name: kept, guest: /kept, size_mib: 16}]
";

    fn list_changes(saved: &str, written: &str) -> Vec<String> {
        let parse = |text| crate::recipe::parse_recipe(text, "dev.yaml".as_ref()).unwrap();
        list_field_changes(&parse(saved), &parse(written))
            .unwrap()
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    /// One line names one field and both its values, and a field written out with its default is
    /// no change.
    #[test]
    fn a_change_is_one_line_per_field() {
        for (from, to, expected) in [
            ("cpus: 2", "cpus: 1", &["hw.cpus: 2 -> 1"][..]),
            ("hw: {cpus: 2}", "hw: {cpus: 2, mem_mib: 1024}", &[]),
            ("hw: {cpus: 2}\n", "", &[]),
            (
                "hw: {cpus: 2}",
                "hw: {rootfs_readonly: true, mem_mib: 2048}",
                &[
                    "hw.mem_mib: 1024 -> 2048",
                    "hw.rootfs_readonly: false -> true",
                ],
            ),
            (
                "run: serve",
                "run: serve --port 80, workdir: /srv",
                &[
                    "workload.workdir: (none) -> /srv",
                    r#"workload.run: serve -> "serve --port 80""#,
                ],
            ),
            ("{run: serve, ", "{", &["workload.run: serve -> (none)"]),
            (
                "/src:ro",
                "/src:rw",
                &[r#"workload.mounts[0]: "./src:/src:ro" -> "./src:/src:rw""#],
            ),
            (
                "allow: ['a.test:443', ",
                "ports: ['8080'], allow: [",
                &[
                    r#"workload.network.allow[0]: "a.test:443" -> (none)"#,
                    r#"workload.network.ports[0]: (none) -> "8080""#,
                ],
            ),
            (
                "size_mib: 16",
                "size_mib: 24",
                &["volumes[0].size_mib: 16 -> 24"],
            ),
            (
                "volumes: [",
                "volumes: [{name: new, guest: /new, size_mib: 8}, ",
                &["volumes[0]: (none) -> {name: new, guest: /new, size_mib: 8, lifetime: box}"],
            ),
        ] {
            assert!(SAVED.contains(from), "{from}");
            let changes = list_changes(SAVED, &SAVED.replace(from, to));
            assert_eq!(changes, expected, "{to}");
        }
    }

    /// Adding or removing one list item is one line, wherever in the list it is.
    #[test]
    fn a_list_edit_names_only_the_items_that_changed() {
        let list = |items: &str| format!("setup: {{run: [{items}]}}\n");
        for (saved, written, expected) in [
            ("a, b", "x, a, b", &["setup.run[0]: (none) -> x"][..]),
            ("a, b, c", "a, c", &["setup.run[1]: b -> (none)"]),
            ("a, a", "a", &["setup.run[1]: a -> (none)"]),
            (
                "a, b",
                "b, a",
                &["setup.run[0]: a -> b", "setup.run[1]: b -> a"],
            ),
            ("a", "", &["setup.run[0]: a -> (none)"]),
        ] {
            let changes = list_changes(&list(saved), &list(written));
            assert_eq!(changes, expected, "{saved} -> {written}");
        }
    }

    /// Hiding keeps the variables' names and whether each was added, changed or removed.
    #[test]
    fn hidden_env_values_leave_only_the_names() {
        let written = SAVED.replace("cpus: 2", "cpus: 3").replace(
            "{TOKEN: old-secret, GONE: gone-secret}",
            "{TOKEN: new-secret, ADDED: added-secret}",
        );
        assert_eq!(
            list_changes(SAVED, &written),
            [
                "hw.cpus: 2 -> 3",
                r#"env.ADDED: (none) -> "(redacted)""#,
                r#"env.TOKEN: "(redacted)" -> "(redacted)""#,
                r#"env.GONE: "(redacted)" -> (none)"#,
            ]
        );
        for (saved, written, expected) in [
            ("{}", "env: {A: secret}", r#"env.A: (none) -> "(redacted)""#),
            ("env: {A: secret}", "{}", r#"env.A: "(redacted)" -> (none)"#),
        ] {
            assert_eq!(
                list_changes(saved, written),
                [expected],
                "the first or last variable"
            );
        }
    }

    #[test]
    fn env_redaction_is_independent_of_the_displayed_path() {
        let mut changes = Vec::new();
        let secret = Value::String("secret".into());
        collect_changes(
            "env[TOKEN]".into(),
            Some("env"),
            None,
            Some(&secret),
            &mut changes,
        );
        assert_eq!(changes[0].after, Some(Value::String(REDACTED.into())));
    }

    /// A guest that can write the recipe must not repaint the page or fake a second change.
    #[test]
    fn a_value_cannot_drive_the_terminal_or_pose_as_another_line() {
        let written = "workload: {run: \"x\\e[2K\\nhw.cpus: 2 -> 1\"}\n";
        assert_eq!(
            list_changes("{}", written),
            [r#"workload.run: (none) -> "x\x1b[2K\nhw.cpus: 2 -> 1""#]
        );
        assert_eq!(
            list_changes("{}", "workload: {run: (none)}"),
            [r#"workload.run: (none) -> "(none)""#]
        );
    }
}
