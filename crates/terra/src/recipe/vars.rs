//! Filling a recipe's `${{ name }}` placeholders from its vars.

use super::{MANIFEST_FILE, MAX_RECIPE_BYTES, Recipe, escape_parse_error, read_recipe_yaml};
use crate::render::escape_printable;
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize as _;
use std::cell::Cell;
use std::collections::BTreeMap;
use yaml_serde::{Mapping, Value};

pub type Vars = BTreeMap<String, Value>;

const VARS_KEY: &str = "vars";
const PLACEHOLDER_OPEN: &str = "${{";
const PLACEHOLDER_CLOSE: &str = "}}";
const SPREAD: &str = "...";

/// Fill `text`'s placeholders from its `vars:`, `overrides` replacing the defaults, and drop
/// `vars:`. Returns the filled text and its unchecked recipe, or `None` without vars to fill.
pub(crate) fn render_vars(text: &str, overrides: &Vars) -> Result<Option<(String, Recipe)>> {
    let mut recipe: Value = read_recipe_yaml(text)?;
    let declared = recipe
        .as_mapping_mut()
        .and_then(|recipe| recipe.shift_remove(VARS_KEY));
    if declared.is_none() && overrides.is_empty() {
        return Ok(None);
    }
    let mut vars = deserialize_vars(declared.unwrap_or_default())
        .map_err(|error| escape_parse_error(&error))
        .context(VARS_KEY)?;
    refuse_unquoted_decimals(&recipe)?;
    for (name, value) in vars.iter().chain(overrides) {
        refuse_unquoted_decimals(value)
            .with_context(|| format!("var '{}'", escape_printable(name)))?;
    }
    for (name, value) in overrides {
        let Some(default) = vars.get_mut(name) else {
            bail!(
                "{MANIFEST_FILE} sets var '{}', which the recipe does not declare in {VARS_KEY}",
                escape_printable(name)
            );
        };
        default.clone_from(value);
    }
    let fill = Fill {
        vars,
        remaining_bytes: Cell::new(MAX_RECIPE_BYTES),
    };
    let mut filled = fill.fill_value(recipe)?;
    drop_nulls(&mut filled);
    let rendered = yaml_serde::to_string(&filled)?;
    ensure!(
        rendered.len() as u64 <= MAX_RECIPE_BYTES,
        describe_oversize()
    );
    let recipe = read_recipe_yaml(&rendered).context(
        "the recipe with its vars filled in is invalid (the position counts its lines, \
         not the file's)",
    )?;
    Ok(Some((rendered, recipe)))
}

/// The vars placeholders take, and what filling may still add.
struct Fill {
    vars: Vars,
    /// `terra.yaml` is guest-writable, and one large var repeated by many
    /// placeholders would otherwise be copied until the host runs out of memory.
    remaining_bytes: Cell<u64>,
}

impl Fill {
    fn look_up(&self, name: &str) -> Result<&Value> {
        self.vars.get(name).with_context(|| {
            format!(
                "'{PLACEHOLDER_OPEN} {} {PLACEHOLDER_CLOSE}' names no var declared in {VARS_KEY}",
                escape_printable(name)
            )
        })
    }

    fn spend(&self, bytes: usize) -> Result<()> {
        let remaining = self.remaining_bytes.get().checked_sub(bytes as u64);
        self.remaining_bytes
            .set(remaining.with_context(describe_oversize)?);
        Ok(())
    }

    fn copy_var(&self, name: &str) -> Result<Value> {
        let var = untag(self.look_up(name)?);
        self.spend(yaml_serde::to_string(var)?.len())?;
        Ok(var.clone())
    }

    fn fill_value(&self, value: Value) -> Result<Value> {
        Ok(match value {
            Value::String(text) if text.contains(PLACEHOLDER_OPEN) => {
                match get_whole_placeholder(&text) {
                    Some(name) if name.starts_with(SPREAD) => bail!(
                        "'{}' spreads a list or map, so it must be one item of a list or a \
                         key of a mapping",
                        escape_printable(&text)
                    ),
                    Some(name) => self.copy_var(name)?,
                    None => Value::String(self.fill_text(&text)?),
                }
            }
            Value::Sequence(items) => {
                let mut filled = Vec::new();
                for item in items {
                    let Some(name) = get_spread_name(&item) else {
                        filled.push(self.fill_value(item)?);
                        continue;
                    };
                    let Value::Sequence(spread) = self.copy_var(name)? else {
                        bail!(
                            "var '{}' is not a list, so it cannot be spread in a list",
                            escape_printable(name)
                        );
                    };
                    filled.extend(spread);
                }
                Value::Sequence(filled)
            }
            Value::Mapping(entries) => {
                let mut filled = Mapping::new();
                for (key, value) in entries {
                    let Some(name) = get_spread_name(&key) else {
                        ensure!(
                            !key.as_str()
                                .is_some_and(|key| key.contains(PLACEHOLDER_OPEN)),
                            "{}: a key takes a placeholder only as a whole \
                             '{PLACEHOLDER_OPEN} {SPREAD}name {PLACEHOLDER_CLOSE}' spread",
                            describe_key(&key)
                        );
                        let value = self.fill_value(value).with_context(|| describe_key(&key))?;
                        filled.insert(write_key_as_text(key), value);
                        continue;
                    };
                    let Value::Mapping(spread) = self.copy_var(name)? else {
                        bail!(
                            "var '{}' is not a map, so it cannot be spread in a mapping",
                            escape_printable(name)
                        );
                    };
                    ensure!(
                        value.is_null(),
                        "'{PLACEHOLDER_OPEN} {SPREAD}{} {PLACEHOLDER_CLOSE}' spreads a map, so \
                         it takes no value",
                        escape_printable(name)
                    );
                    filled.extend(write_keys_as_text(spread));
                }
                Value::Mapping(filled)
            }
            Value::Tagged(mut tagged) => {
                tagged.value = self.fill_value(std::mem::take(&mut tagged.value))?;
                Value::Tagged(tagged)
            }
            untouched @ (Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)) => {
                untouched
            }
        })
    }

    fn fill_text(&self, text: &str) -> Result<String> {
        let mut filled = String::new();
        let mut rest = text;
        while let Some((before, placeholder)) = rest.split_once(PLACEHOLDER_OPEN) {
            let (name, after) = placeholder.split_once(PLACEHOLDER_CLOSE).with_context(|| {
                format!("'{PLACEHOLDER_OPEN}' has no closing '{PLACEHOLDER_CLOSE}'")
            })?;
            let name = name.trim();
            ensure!(
                !name.starts_with(SPREAD),
                "'{PLACEHOLDER_OPEN} {} {PLACEHOLDER_CLOSE}' spreads a list or map, so it must be \
                 one item of a list or a key of a mapping",
                escape_printable(name)
            );
            let value = match untag(self.look_up(name)?) {
                Value::String(text) => text.clone(),
                Value::Number(number) => number.to_string(),
                Value::Bool(flag) => flag.to_string(),
                Value::Null => String::new(),
                Value::Sequence(_) | Value::Mapping(_) | Value::Tagged(_) => bail!(
                    "var '{}' is a list or map, so its placeholder must be a whole value",
                    escape_printable(name)
                ),
            };
            self.spend(value.len())?;
            filled.push_str(before);
            filled.push_str(&value);
            rest = after;
        }
        filled.push_str(rest);
        Ok(filled)
    }
}

fn refuse_unquoted_decimals(value: &Value) -> Result<()> {
    match value {
        Value::Number(number) => ensure!(
            !number.is_f64(),
            "{number} is an unquoted decimal, which filling would rewrite as YAML reads it \
             (3.10 as 3.1); quote it"
        ),
        Value::Sequence(items) => items.iter().try_for_each(refuse_unquoted_decimals)?,
        Value::Mapping(entries) => {
            for (key, value) in entries {
                refuse_unquoted_decimals(key)?;
                refuse_unquoted_decimals(value).with_context(|| describe_key(key))?;
            }
        }
        Value::Tagged(tagged) => refuse_unquoted_decimals(&tagged.value)?,
        Value::Null | Value::Bool(_) | Value::String(_) => {}
    }
    Ok(())
}

/// A var's value without its tags, which typed parsing ignores too.
fn untag(mut value: &Value) -> &Value {
    while let Value::Tagged(tagged) = value {
        value = &tagged.value;
    }
    value
}

fn drop_nulls(value: &mut Value) {
    match value {
        Value::Mapping(entries) => entries.retain(|_, value| {
            drop_nulls(value);
            !value.is_null()
        }),
        Value::Sequence(items) => items.retain_mut(|item| {
            drop_nulls(item);
            !item.is_null()
        }),
        Value::Tagged(tagged) => drop_nulls(&mut tagged.value),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

/// Read `vars:` by name, as a recipe and `terra.yaml` both write them.
pub(crate) fn deserialize_vars<'de, D: serde::Deserializer<'de>>(
    written: D,
) -> Result<Vars, D::Error> {
    use serde::de::Error as _;
    let mut vars = Vars::new();
    for (name, value) in Mapping::deserialize(written)? {
        let Value::String(name) = write_key_as_text(name) else {
            return Err(D::Error::custom("a var name is not text; quote it"));
        };
        if vars.contains_key(&name) {
            return Err(D::Error::custom(format!("var '{name}' is declared twice")));
        }
        vars.insert(name, value);
    }
    Ok(vars)
}

/// A number or boolean key as the text a typed read would see; a decimal stays
/// a number, since its text would not be what was written.
pub(super) fn write_key_as_text(key: Value) -> Value {
    match key {
        Value::Number(number) if !number.is_f64() => Value::String(number.to_string()),
        Value::Bool(flag) => Value::String(flag.to_string()),
        other => other,
    }
}

fn write_keys_as_text(entries: Mapping) -> Mapping {
    entries
        .into_iter()
        .map(|(key, value)| (write_key_as_text(key), value))
        .collect()
}

fn describe_key(key: &Value) -> String {
    let key = yaml_serde::to_string(key).unwrap_or_default();
    escape_printable(key.trim_end())
}

fn describe_oversize() -> String {
    format!("the recipe with its vars filled in is larger than the {MAX_RECIPE_BYTES}-byte limit")
}

/// The var a node names when it is exactly `${{ ...name }}`.
fn get_spread_name(written: &Value) -> Option<&str> {
    let name = written.as_str().and_then(get_whole_placeholder)?;
    name.strip_prefix(SPREAD).map(str::trim)
}

fn get_whole_placeholder(text: &str) -> Option<&str> {
    match text
        .strip_prefix(PLACEHOLDER_OPEN)?
        .split_once(PLACEHOLDER_CLOSE)?
    {
        (name, "") => Some(name.trim()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recipe::MountMode;
    use crate::recipe::{Mount, NetworkMode, VolumeLifetime};
    use std::path::Path;

    fn render(text: &str, overrides: &str) -> Result<Recipe> {
        let overrides = yaml_serde::from_str::<Vars>(overrides).unwrap();
        match render_vars(text, &overrides)? {
            Some((rendered, _)) => parse(&rendered),
            None => parse(text),
        }
    }

    fn parse(text: &str) -> Result<Recipe> {
        crate::recipe::tests::parse_in_project(text, Path::new("/p"), "r.yaml".as_ref())
    }

    fn render_error(text: &str, overrides: &str) -> String {
        format!("{:#}", render(text, overrides).unwrap_err())
    }

    const RECIPE: &str = "vars: {cpus: 1, port: 8080, greeting: hi}\n\
                          hw: {cpus: '${{ cpus }}'}\n\
                          workload: {network: {ports: ['${{port}}:80']}, \
                          run: 'echo ${{ greeting }} ${{ cpus }}; echo ${HOME}'}\n";

    /// A placeholder that is the whole value takes the var's value; one inside
    /// other text becomes text; shell `${HOME}` is left alone.
    #[test]
    fn defaults_fill_placeholders() {
        let recipe = render(RECIPE, "{}").unwrap();
        assert_eq!(recipe.hw.cpus, 1);
        assert_eq!(recipe.workload.network.ports, ["8080:80"]);
        assert_eq!(
            recipe.workload.run.as_deref(),
            Some("echo hi 1; echo ${HOME}")
        );
    }

    #[test]
    fn overrides_replace_defaults() {
        let recipe = render(RECIPE, "{cpus: 4, greeting: hello}").unwrap();
        assert_eq!(recipe.hw.cpus, 4);
        assert_eq!(
            recipe.workload.run.as_deref(),
            Some("echo hello 4; echo ${HOME}")
        );
    }

    /// A whole-value placeholder puts the var's own YAML value in place, quoted
    /// or not: a number fills a number field and reads as its digits in a text
    /// field, a boolean fills a flag, text fills an enum or a path, and a null
    /// var leaves its key out. A quoted number is text, which a number field refuses.
    #[test]
    fn a_whole_placeholder_takes_its_vars_own_type() {
        let text = "vars: {n: 3, on: true, mode: unrestricted-public, dir: /srv, life: boot, \
                    empty: }\n\
                    hw:\n  cpus: ${{ n }}\n  rootfs_readonly: '${{ on }}'\n\
                    volumes: [{name: v, guest: /v, size_mib: 8, lifetime: '${{ life }}'}]\n\
                    env:\n  N: '${{ n }}'\n  ON: ${{ on }}\n  EMPTY: '${{ empty }}'\n\
                    workload:\n  network: {mode: \"${{ mode }}\"}\n  workdir: '${{ dir }}'\n  \
                    run: ${{ empty }}\n";
        let recipe = render(text, "{}").unwrap();
        assert_eq!(recipe.hw.cpus, 3);
        assert!(recipe.hw.rootfs_readonly);
        assert_eq!(
            recipe.workload.network.mode,
            NetworkMode::UnrestrictedPublic
        );
        assert_eq!(recipe.volumes[0].lifetime, VolumeLifetime::Boot);
        assert_eq!(recipe.env["N"], "3");
        assert_eq!(recipe.env["ON"], "true");
        assert!(!recipe.env.contains_key("EMPTY"));
        assert_eq!(recipe.workload.workdir.as_deref(), Some(Path::new("/srv")));
        assert_eq!(recipe.workload.run, None);

        let error = render_error("vars: {n: '3'}\nhw: {cpus: '${{ n }}'}\n", "{}");
        assert!(
            error.contains("invalid type: string \"3\", expected u8"),
            "{error}"
        );
    }

    /// `${{ ...name }}` puts a list var's items where it stands, in dash and
    /// bracket lists alike; an empty list leaves nothing, wherever it stands.
    #[test]
    fn a_spread_puts_a_lists_items_in_its_place() {
        let vars = "vars: {none: [], some: [a.test:1, b.test:2], rest: [b.test:2, c.test:3]}\n";
        for allow in [
            "workload:\n  network:\n    allow:\n      - ${{ ...none }}\n      - ${{ ...some }}\n      - c.test:3\n",
            "workload:\n  network:\n    allow:\n    - a.test:1\n    - '${{ ...rest }}'\n    - \"${{ ...none }}\"\n",
            "workload:\n  network:\n    allow: ['${{ ...none }}', '${{ ...some }}', c.test:3, '${{ ...none }}']\n",
            "workload:\n  network:\n    allow: [!t a.test:1, !t '${{ ...rest }}']\n",
            "workload:\n  network:\n    allow:\n    - &first a.test:1\n    - ${{ ...rest }}\n",
        ] {
            assert_eq!(
                render(&format!("{vars}{allow}"), "{}")
                    .unwrap()
                    .workload
                    .network
                    .allow,
                ["a.test:1", "b.test:2", "c.test:3"],
                "{allow}"
            );
        }
        for alone in [
            "workload: {network: {allow: ['${{ ...none }}']}}\n",
            "workload:\n  network:\n    allow:\n      - ${{ ...none }}\n",
        ] {
            let recipe = render(&format!("{vars}{alone}"), "{}").unwrap();
            assert!(recipe.workload.network.allow.is_empty(), "{alone}");
        }
    }

    const FORM_VARS: &str = "vars:\n  s: a.test:1\n  l: [b.test:2, c.test:3]\n  e: []\n  n:\n  \
                             m: {K: v, J: w}\n  em: {}\n  net: {allow: [d.test:4]}\n";

    /// Every way a var meets a list: text as an item, a list spread among
    /// items, a list as the whole field, text inside an item, an empty list or
    /// an empty var adding nothing. A list as one item nests (which a list of
    /// text refuses), and a spread needs a list var and a place among items.
    #[test]
    fn every_form_of_a_var_in_a_list() {
        for (allow, filled) in [
            ("['${{ s }}']", Ok(&["a.test:1"][..])),
            (
                "['${{ ...l }}', z.test:9]",
                Ok(&["b.test:2", "c.test:3", "z.test:9"][..]),
            ),
            ("'${{ l }}'", Ok(&["b.test:2", "c.test:3"][..])),
            ("['x${{ s }}']", Ok(&["xa.test:1"][..])),
            ("['${{ ...e }}']", Ok(&[][..])),
            ("['${{ n }}', z.test:9]", Ok(&["z.test:9"][..])),
            ("['${{ l }}']", Err("sequence, expected a string")),
            ("['${{ m }}']", Err("map, expected a string")),
            ("'${{ s }}'", Err("expected a sequence")),
            ("['x${{ l }}']", Err("must be a whole value")),
            ("['${{ ...s }}']", Err("var 's' is not a list")),
            ("['${{ ...m }}']", Err("var 'm' is not a list")),
            ("['${{ ...n }}']", Err("var 'n' is not a list")),
            ("'${{ ...l }}'", Err("must be one item of a list")),
        ] {
            let text = format!("{FORM_VARS}workload: {{network: {{allow: {allow}}}}}\n");
            match (render(&text, "{}"), filled) {
                (Ok(recipe), Ok(items)) => {
                    assert_eq!(recipe.workload.network.allow, items, "{allow}");
                }
                (Err(error), Err(wanted)) => {
                    assert!(format!("{error:#}").contains(wanted), "{allow}: {error:#}");
                }
                (outcome, wanted) => {
                    panic!("{allow}: {:?} instead of {wanted:?}", outcome.map(|_| ()))
                }
            }
        }
    }

    /// Every way a var meets a mapping: a map as the whole value, a map spread
    /// among keys (a later key wins), text as a value, an empty map adding
    /// nothing, and a map filling a struct. A map as one value nests (which a
    /// text value refuses); a spread needs a map var and no value, and a key
    /// takes no other placeholder.
    #[test]
    fn every_form_of_a_var_in_a_map() {
        let env = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(key, value)| ((*key).into(), (*value).into()))
                .collect()
        };
        for (field, filled) in [
            ("env: '${{ m }}'", Ok(env(&[("J", "w"), ("K", "v")]))),
            (
                "env: {'${{ ...m }}': , K: x}",
                Ok(env(&[("J", "w"), ("K", "x")])),
            ),
            ("env: {A: '${{ s }}'}", Ok(env(&[("A", "a.test:1")]))),
            ("env: {'${{ ...em }}': }", Ok(env(&[]))),
            ("env: {A: '${{ m }}'}", Err("map, expected a string")),
            ("env: '${{ l }}'", Err("sequence, expected a map")),
            ("env: {A: 'x${{ m }}'}", Err("must be a whole value")),
            ("env: {'${{ ...l }}': }", Err("var 'l' is not a map")),
            ("env: {'${{ ...s }}': }", Err("var 's' is not a map")),
            ("env: {'${{ ...n }}': }", Err("var 'n' is not a map")),
            ("env: {'${{ ...m }}': x}", Err("takes no value")),
            (
                "env: {'${{ s }}': x}",
                Err("only as a whole '${{ ...name }}' spread"),
            ),
        ] {
            let text = format!("{FORM_VARS}{field}\n");
            match (render(&text, "{}"), filled) {
                (Ok(recipe), Ok(pairs)) => assert_eq!(recipe.env, pairs, "{field}"),
                (Err(error), Err(wanted)) => {
                    assert!(format!("{error:#}").contains(wanted), "{field}: {error:#}");
                }
                (outcome, wanted) => {
                    panic!("{field}: {:?} instead of {wanted:?}", outcome.map(|_| ()))
                }
            }
        }
        for (network, allow, ports) in [
            ("'${{ net }}'", &["d.test:4"][..], &[][..]),
            (
                "{'${{ ...net }}': , ports: ['1:2']}",
                &["d.test:4"][..],
                &["1:2"][..],
            ),
            (
                "{'${{ ...net }}': , allow: [y.test:5]}",
                &["y.test:5"][..],
                &[][..],
            ),
        ] {
            let text = format!("{FORM_VARS}workload: {{network: {network}}}\n");
            let recipe = render(&text, "{}").unwrap();
            assert_eq!(recipe.workload.network.allow, allow, "{network}");
            assert_eq!(recipe.workload.network.ports, ports, "{network}");
        }
        let text = format!("{FORM_VARS}workload: {{network: {{'${{{{ ...m }}}}': }}}}\n");
        assert!(render_error(&text, "{}").contains("unknown field `K`"));
    }

    /// One var can feed both phases' network rules, as a whole value in one
    /// and a spread in the other.
    #[test]
    fn one_var_fills_both_phases_network_rules() {
        let text = "vars: {allow: [a.test:443]}\n\
                    setup: {network: {allow: '${{ allow }}'}}\n\
                    workload: {network: {allow: ['${{ ...allow }}']}}\n";
        let recipe = render(text, "{}").unwrap();
        assert_eq!(recipe.setup.network.allow, ["a.test:443"]);
        assert_eq!(recipe.workload.network.allow, ["a.test:443"]);
    }

    /// `${{ ...name }}:` as a key puts a map var's entries where it stands, in a
    /// struct and a map alike, and a key written later wins over an earlier one,
    /// whichever of the two came from the spread. A number-like key in a map
    /// var spreads as text.
    #[test]
    fn a_map_spread_puts_its_entries_in_place_and_later_keys_win() {
        let text = "vars:\n  base_env: {LANG: C.UTF-8, TZ: UTC, PY: '3.10', 8080: web}\n  \
                    hw_base: {cpus: 3, mem_mib: 512}\n  none: {}\n\
                    hw:\n  ${{ ...hw_base }}:\n  mem_mib: 2048\n\
                    env:\n  TZ: Europe/Prague\n  ${{ ...base_env }}:\n  LANG: en_US.UTF-8\n  \
                    '${{ ...none }}':\n";
        let recipe = render(text, "{}").unwrap();
        assert_eq!((recipe.hw.cpus, recipe.hw.mem_mib), (3, 2048));
        assert_eq!(
            recipe.env,
            BTreeMap::from(
                [
                    ("LANG", "en_US.UTF-8"),
                    ("TZ", "UTC"),
                    ("PY", "3.10"),
                    ("8080", "web")
                ]
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
            )
        );
        let recipe = render(text, "{base_env: {EXTRA: x}}").unwrap();
        assert_eq!(recipe.env["TZ"], "Europe/Prague");
        assert_eq!(recipe.env["EXTRA"], "x");
    }

    /// One list of mounts fills a phase as the whole field and is spread beside
    /// another phase's own mount; a box's own list replaces it in both places.
    #[test]
    fn one_structured_var_fills_several_fields() {
        let text = "vars:\n  shared_mounts:\n    - ./src:/src:rw\n    \
                    - ./data:/data:ro\n\
                    setup:\n  mounts: ${{ shared_mounts }}\n\
                    workload:\n  mounts:\n    - ${{ ...shared_mounts }}\n    \
                    - ./out:/out:rw\n";
        let list_guests = |mounts: &[Mount]| -> Vec<String> {
            let guests = mounts.iter().map(|mount| mount.guest.display().to_string());
            guests.collect()
        };
        let recipe = render(text, "{}").unwrap();
        assert_eq!(list_guests(&recipe.setup.mounts), ["/src", "/data"]);
        assert_eq!(
            list_guests(&recipe.workload.mounts),
            ["/src", "/data", "/out"]
        );
        assert_eq!(recipe.workload.mounts[1].mode, MountMode::ReadOnly);

        let recipe = render(text, "{shared_mounts: [./ci:/ci:rw]}").unwrap();
        assert_eq!(list_guests(&recipe.setup.mounts), ["/ci"]);
        assert_eq!(list_guests(&recipe.workload.mounts), ["/ci", "/out"]);
    }

    /// Existing recipes keep their exact text, so applying them again reads as unchanged,
    /// and a `${{` there is literal.
    #[test]
    fn a_recipe_without_vars_is_untouched() {
        for text in [
            "# kept\nworkload: {run: 'echo ${{ github.sha }}'}\n",
            "- a list\n",
            "",
        ] {
            assert!(render_vars(text, &Vars::new()).unwrap().is_none(), "{text}");
        }
    }

    /// `vars` is found wherever it sits among the recipe's keys, written with
    /// dashes or between brackets, and quoted or not.
    #[test]
    fn vars_are_read_wherever_they_are_declared() {
        for text in [
            "hw:\n  cpus: ${{ cpus }}   # filled\nvars:\n  cpus: 3   # how many\nenv: {A: b}\r\n",
            "{hw: {cpus: '${{ cpus }}'}, vars: {cpus: 3}, env: {A: b}}\n",
            "{env: {A: b}, hw: {cpus: '${{ cpus }}'}, \"vars\": {cpus: 3}}\n",
        ] {
            let recipe = render(text, "{}").unwrap();
            assert_eq!(
                (recipe.hw.cpus, recipe.env["A"].as_str()),
                (3, "b"),
                "{text}"
            );
        }
    }

    /// Text is combined after YAML decoding, so a var holding quotes, `#`, `: `
    /// or a line break lands intact inside single and double quotes, plain text
    /// and a block, and adds no key or item the recipe never had.
    #[test]
    fn placeholders_fill_text_in_every_scalar_style() {
        let text = "vars:\n  who: \"it's #1: \\\"x\\\"\"\n  n: 2\n  lines: \"a\\nb\"\n  \
                    commas: hi, there [x]\n  mark: ---\n\
                    env:\n  SINGLE: 'echo ${{ who }}'\n  DOUBLE: \"esc\\t${{ n }}\"\n  \
                    PLAIN: plain ${{ who }} ${{ lines }}\n  WHOLE: ${{ who }}\n  \
                    KEEP: |+ # header comment\n    k${{ n }}\n\n  \
                    FOLDED: >\n    folded ${{ n }}\n    line\n\
                    workload:\n  run: |\n    echo ${{ who }}\n    nproc --all=${{ n }}\n  \
                    on_start: [\n'${{ mark }}',\n'${{ commas }}']\n";
        let recipe = render(text, "{}").unwrap();
        let who = "it's #1: \"x\"";
        assert_eq!(recipe.env["SINGLE"], format!("echo {who}"));
        assert_eq!(recipe.env["DOUBLE"], "esc\t2");
        assert_eq!(recipe.env["PLAIN"], format!("plain {who} a\nb"));
        assert_eq!(recipe.env["WHOLE"], who);
        assert_eq!(recipe.env["KEEP"], "k2\n\n");
        assert_eq!(recipe.env["FOLDED"], "folded 2 line\n");
        assert_eq!(
            recipe.workload.run.as_deref(),
            Some(format!("echo {who}\nnproc --all=2\n").as_str())
        );
        assert_eq!(recipe.workload.on_start, ["---", "hi, there [x]"]);
    }

    /// A recipe being filled is written back out from what YAML read, so an
    /// unquoted decimal would lose its spelling (`3.10` becomes `3.1`) without a
    /// word. It is refused wherever it stands, named with where it was found.
    #[test]
    fn an_unquoted_decimal_is_refused_wherever_it_stands() {
        for (text, overrides, expected) in [
            ("vars: {}\nenv: {PY: 3.10}\n", "{}", "env: PY: 3.1 is"),
            ("vars: {}\nenv: {1.50: x}\n", "{}", "env: 1.5 is"),
            (
                "vars: {}\nworkload: {on_start: [a, 1e3]}\n",
                "{}",
                "workload: on_start: 1000.0 is",
            ),
            ("vars: {py: 3.10}\n", "{}", "var 'py': 3.1 is"),
            ("vars: {py: '3'}\n", "{py: 3.10}", "var 'py': 3.1 is"),
            ("vars: {l: [[.5]]}\n", "{}", "var 'l': 0.5 is"),
            ("vars: {m: {a: {b: 2.0}}}\n", "{}", "var 'm': a: b: 2.0 is"),
            ("vars: {py: x}\n", "{py: .inf}", "var 'py': .inf is"),
        ] {
            let error = render_error(text, overrides);
            assert!(error.contains(expected), "{text}: {error}");
            assert!(
                error.contains("is an unquoted decimal") && error.ends_with("; quote it"),
                "{error}"
            );
        }
        let unfilled = "env: {PY: 3.10}\n";
        assert!(render_vars(unfilled, &Vars::new()).unwrap().is_none());
    }

    /// In a recipe being filled, a quoted scalar keeps its spelling, and an
    /// unquoted one is YAML's own value: `True`, `0x1F` and `+5` arrive as
    /// `true`, `31` and `5`, in the body and in vars alike.
    #[test]
    fn quoted_text_keeps_its_spelling_and_unquoted_scalars_are_read_by_yaml() {
        let text = "vars: {py: '3.10', flag: 'True', lead: '007', hex: 0x1F, plus: +5}\n\
                    env: {PY: '${{ py }}', FLAG: '${{ flag }}', LEAD: '${{ lead }}', \
                    HEX: '${{ hex }}', PLUS: 'v${{ plus }}', BODY: 'True', BOOL: True}\n\
                    workload: {run: 'python${{ py }} --debug=${{ flag }}'}\n";
        let recipe = render(text, "{}").unwrap();
        assert_eq!(
            recipe.env,
            BTreeMap::from(
                [
                    ("PY", "3.10"),
                    ("FLAG", "True"),
                    ("LEAD", "007"),
                    ("HEX", "31"),
                    ("PLUS", "v5"),
                    ("BODY", "True"),
                    ("BOOL", "true"),
                ]
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
            )
        );
        assert_eq!(
            recipe.workload.run.as_deref(),
            Some("python3.10 --debug=True")
        );
        let recipe = render(text, "{py: '3.20', hex: 0x2}").unwrap();
        assert_eq!(recipe.env["PY"], "3.20");
        assert_eq!(recipe.env["HEX"], "2");
    }

    /// The filled recipe is written back out, where an empty value would be
    /// `null`: a section refuses that and a text field reads it as the text
    /// "null". So a key or list item left empty is left out, whether it was
    /// written empty, filled from an empty var, spread or inside a var's map,
    /// and an empty section reads as its defaults.
    #[test]
    fn an_empty_value_leaves_its_key_or_item_out() {
        let text = "vars: {none: , blank: {SPREAD: , SET: x}}\n\
                    hw:\nsetup:\n  workdir:\n\
                    env:\n  EMPTY:\n  TILDE: ~\n  FILLED: ${{ none }}\n  ${{ ...blank }}:\n\
                    workload:\n  on_start: [a, ~, '${{ none }}']\n";
        let only_set = BTreeMap::from([("SET".to_owned(), "x".to_owned())]);
        let recipe = render(text, "{}").unwrap();
        assert_eq!(recipe.hw, Recipe::default().hw);
        assert_eq!(recipe.setup.workdir, None);
        assert_eq!(recipe.env, only_set);
        assert_eq!(recipe.workload.on_start, ["a"]);
        let whole = "vars: {blank: {EMPTY: , SET: x}}\nenv: ${{ blank }}\n";
        assert_eq!(render(whole, "{}").unwrap().env, only_set);
    }

    /// A mount is one string, so `~` there is text and keeps meaning your home
    /// in a recipe with vars, written or filled; flow lists read `:` as text too.
    #[test]
    fn a_home_mount_survives_filling() {
        let home = crate::sys::resolve_home_dir().unwrap();
        for text in [
            "vars: {n: 1}\nworkload:\n  mounts:\n    - ~:/home:rw\n",
            "vars: {home: '~'}\nworkload: {mounts: ['${{ home }}:/home:rw']}\n",
            "vars: {m: [~:/home:rw]}\nworkload: {mounts: ['${{ ...m }}']}\n",
        ] {
            let recipe = render(text, "{}").unwrap();
            assert_eq!(recipe.workload.mounts[0].host, home, "{text}");
        }
    }

    /// `8080:` and `'8080':` are one key to the typed read, so a spread map's
    /// number key is replaced by a written one, not written twice; and a number
    /// names a var in a recipe as it does in terra.yaml.
    #[test]
    fn a_number_key_is_one_key_with_its_text() {
        let text = "vars: {ports: {8080: web}, 7: seven}\n\
                    env:\n  ${{ ...ports }}:\n  '8080': api\n  N: '${{ 7 }}'\n";
        let (rendered, _) = render_vars(text, &Vars::new()).unwrap().unwrap();
        assert_eq!(rendered.matches("8080").count(), 1, "{rendered}");
        let recipe = parse(&rendered).unwrap();
        assert_eq!(recipe.env["8080"], "api");
        assert_eq!(recipe.env["N"], "seven");
    }

    #[test]
    fn a_var_value_is_not_filled_again() {
        let text = "vars: {literal: '${{ github.sha }}', n: 1}\n\
                    workload: {run: '${{ literal }}', pre_stop: ['x${{ literal }}']}\n";
        let recipe = render(text, "{}").unwrap();
        assert_eq!(recipe.workload.run.as_deref(), Some("${{ github.sha }}"));
        assert_eq!(recipe.workload.pre_stop, ["x${{ github.sha }}"]);

        let spread = "vars: {lines: ['${{ github.sha }}', '${{ ...lines }}'], n: 1}\n\
                      workload: {on_start: ['${{ ...lines }}', 'x${{ n }}']}\n";
        assert_eq!(
            render(spread, "{}").unwrap().workload.on_start,
            ["${{ github.sha }}", "${{ ...lines }}", "x1"]
        );
        let cycle = "vars: {a: '${{ b }}', b: '${{ a }}'}\nenv: {A: '${{ a }}', B: 'x${{ b }}'}\n";
        let recipe = render(cycle, "{}").unwrap();
        assert_eq!(recipe.env["A"], "${{ b }}");
        assert_eq!(recipe.env["B"], "x${{ a }}");
    }

    /// An alias reads as the node its anchor named, and a placeholder under the
    /// anchor is filled in each copy. A comment is no value, so a placeholder in
    /// one is never read.
    #[test]
    fn an_alias_repeats_a_placeholder_and_a_comment_holds_none() {
        let text = "vars: {a: 5, m: &m [x, y]}\n\
                    env: {A: &e 'v${{ a }}', B: *e}  # ${{ nowhere }}\n\
                    setup: {mounts: &s [.:/w:rw]}\n\
                    # workload: {run: ${{ ...m }}}\n\
                    workload: {mounts: *s, on_start: ['${{ ...m }}']}\n";
        let recipe = render(text, "{}").unwrap();
        assert_eq!(recipe.env["B"], "v5");
        assert_eq!(recipe.workload.mounts, recipe.setup.mounts);
        assert_eq!(recipe.workload.on_start, ["x", "y"]);
    }

    /// A tag on a var is ignored, as typed parsing ignores it: a tagged scalar
    /// fills text and a tagged map spreads.
    #[test]
    fn a_tag_never_keeps_a_var_out() {
        let text = "vars: {v: !tag 5, base: !cfg {cpus: 4}}\n\
                    hw: {'${{ ...base }}': }\nworkload: {run: 'x${{ v }}'}\n";
        let recipe = render(text, "{}").unwrap();
        assert_eq!(recipe.workload.run.as_deref(), Some("x5"));
        assert_eq!(recipe.hw.cpus, 4);
    }

    /// A decimal var name would lose its spelling, and `7` and `'7'` are one name.
    #[test]
    fn a_var_name_is_one_unambiguous_text() {
        for (text, expected) in [
            (
                "vars: {3.10: x}\n",
                "vars: a var name is not text; quote it",
            ),
            ("vars: {7: a, '7': b}\n", "vars: var '7' is declared twice"),
        ] {
            let error = render_error(text, "{}");
            assert!(error.contains(expected), "{text}: {error}");
        }
    }

    /// Each mistake is named with the keys leading to it. The filled recipe is
    /// checked before it is returned, because the recipe's own parse would label
    /// a position in the filled text with the source file's name.
    #[test]
    fn mistakes_are_named() {
        let cases = [
            (
                RECIPE,
                "{cpu: 4}",
                "terra.yaml sets var 'cpu', which the recipe does not declare in vars",
            ),
            ("hw: {cpus: 1}\n", "{cpus: 4}", "does not declare in vars"),
            ("", "{cpus: 4}", "does not declare"),
            ("# only a comment\n", "{cpus: 4}", "does not declare"),
            (
                "vars: {a: x}\nworkload: {run: '${{ b }}'}\n",
                "{}",
                "workload: run: '${{ b }}' names no var declared in vars",
            ),
            (
                "vars: {a: 1}\nworkload: {run: 'x ${{ a'}\n",
                "{}",
                "workload: run: '${{' has no closing '}}'",
            ),
            (
                "vars: {l: [x]}\nworkload: {run: 'a ${{ l }}'}\n",
                "{}",
                "workload: run: var 'l' is a list or map, so its placeholder must be a whole value",
            ),
            (
                "vars: {a: x}\nworkload: {on_start: ['${{ ...a }}']}\n",
                "{}",
                "workload: on_start: var 'a' is not a list, so it cannot be spread in a list",
            ),
            (
                "vars: {l: [x]}\nenv: {'${{ ...l }}': }\n",
                "{}",
                "env: var 'l' is not a map, so it cannot be spread in a mapping",
            ),
            (
                "vars: {m: {A: b}}\nenv: {'${{ ...m }}': x}\n",
                "{}",
                "env: '${{ ...m }}' spreads a map, so it takes no value",
            ),
            (
                "vars: {l: [x]}\nworkload: {on_start: '${{ ...l }}'}\n",
                "{}",
                "workload: on_start: '${{ ...l }}' spreads a list or map, so it must be one item \
                 of a list or a key of a mapping",
            ),
            (
                "vars: {l: [x]}\nworkload: {run: 'args ${{ ...l }}'}\n",
                "{}",
                "workload: run: '${{ ...l }}' spreads a list or map, so it must be one item of a \
                 list or a key of a mapping",
            ),
            ("vars: [a]\n", "{}", "vars: invalid type: sequence"),
            (
                "vars: {name: x}\nenv: {'${{ name }}': y}\n",
                "{}",
                "env: ${{ name }}: a key takes a placeholder only as a whole '${{ ...name }}' \
                 spread",
            ),
            (
                "vars: {name: x}\nenv:\n  prefix-${{ name }}: y\n",
                "{}",
                "env: prefix-${{ name }}: a key takes",
            ),
            ("vars: {}\nenv: {A: 1, A: 2}\n", "{}", "duplicate entry"),
            ("env: {A: 1, A: 2}\n", "{}", "duplicate entry"),
            (
                "vars: {}\nworkload: [unparsed\n",
                "{}",
                "did not find expected",
            ),
        ];
        for (text, overrides, expected) in cases {
            let error = render_error(text, overrides);
            assert!(error.contains(expected), "{text}: {error}");
        }

        for (text, expected) in [
            (
                "vars: {m: {nope: 1}}\nhw: {'${{ ...m }}': }\n",
                "hw: unknown field `nope`",
            ),
            (
                "vars: {l: [x]}\nworkload: {on_start: ['${{ l }}']}\n",
                "workload.on_start[0]: invalid type: sequence, expected a string",
            ),
            (
                "vars: {cpus: two}\nhw: {cpus: '${{ cpus }}'}\n",
                "hw.cpus: invalid type: string \"two\", expected u8 at line 2 column 9",
            ),
        ] {
            let error = render_error(text, "{}");
            let detail = error.strip_prefix(
                "the recipe with its vars filled in is invalid (the position counts its \
                 lines, not the file's): ",
            );
            assert!(
                detail.is_some_and(|detail| detail.starts_with(expected)),
                "{text}: {error}"
            );
        }
    }

    /// One large var repeated by many placeholders is refused before it is copied
    /// past the recipe size limit, whether each placeholder is a whole value, part
    /// of one string, or a spread.
    #[test]
    fn filling_is_bounded_by_the_recipe_limit() {
        let big = "x".repeat((MAX_RECIPE_BYTES / 2) as usize);
        let whole_values = ["'${{ big }}'"; 9].join(", ");
        let one_string = format!("'{}'", ["${{ big }}"; 9].join(" "));
        let spreads = ["'${{ ...big }}'"; 9].join(", ");
        for (var, on_start) in [
            (big.clone(), &whole_values),
            (big.clone(), &one_string),
            (format!("[{big}]"), &spreads),
        ] {
            let text = format!("vars: {{big: {var}}}\nworkload: {{on_start: [{on_start}]}}\n");
            let error = format!("{:#}", render_vars(&text, &Vars::new()).unwrap_err());
            assert!(error.contains("larger than"), "{error}");
        }
    }

    /// Aliases repeating aliases would expand a few lines into gigabytes, so the
    /// read that finds the vars refuses them.
    #[test]
    fn an_alias_bomb_is_refused() {
        let levels = (1..10).map(|level| {
            let row = vec![format!("*a{}", level - 1); 10].join(", ");
            format!("a{level}: &a{level} [{row}]\n")
        });
        let text = "vars: {n: 1}\na0: &a0 [x, x, x, x, x, x, x, x, x, x]\n".to_owned()
            + &levels.collect::<String>();
        let error = render_error(&text, "{}");
        assert!(error.contains("repetition limit exceeded"), "{error}");
    }

    /// terra.yaml is guest-writable, so nesting without end must be an error, not
    /// a stack overflow, with vars or without.
    #[test]
    fn nesting_is_bounded() {
        let deep = format!("a: {}1{}\n", "[".repeat(200), "]".repeat(200));
        let overrides = yaml_serde::from_str::<Vars>("{a: 1}").unwrap();
        for overrides in [Vars::new(), overrides] {
            let error = format!("{:#}", render_vars(&deep, &overrides).unwrap_err());
            assert!(error.contains("recursion limit exceeded"), "{error}");
        }
    }

    /// Every recipe field takes a placeholder, and the applied copy holds only
    /// what the author wrote, filled: it reads as the same recipe written out by
    /// hand, with no `vars` key and no placeholder left.
    #[test]
    fn a_recipe_filled_in_every_field_reads_as_one_written_by_hand() {
        let text = "vars: {n: 2, path: ./box.env, dir: /srv, word: hi, list: [a, b], on: true}\n\
                    hw: {cpus: '${{ n }}', mem_mib: 512, rootfs_mib: 600, \
                    rootfs_readonly: '${{ on }}'}\n\
                    components: {memory_mib: 64}\n\
                    volumes:\n  - {name: v, guest: /v, size_mib: 8, lifetime: boot}\n  \
                    - {name: o, rootfs_overlay: true, size_mib: 8}\n\
                    env: {A: '${{ word }}'}\nenv_file: '${{ path }}'\n\
                    setup: {run: ['echo ${{ word }}'], workdir: '${{ dir }}', \
                    mounts: [.:/s:rw], network: {allow: ['${{ ...list }}']}}\n\
                    workload: {network: {enabled: true, mode: unrestricted-public, \
                    allow: ['${{ ...list }}'], hosts: [{name: db.local, addr: 10.0.0.5}], \
                    ports: ['80${{ n }}0']}, workdir: /w, mounts: [./o:/o:ro], \
                    on_start: [a], pre_stop: [b], daemons: [c], sudo: [d], run: '${{ word }}'}\n";
        let by_hand = "hw: {cpus: 3, mem_mib: 512, rootfs_mib: 600, rootfs_readonly: true}\n\
                       components: {memory_mib: 64}\n\
                       volumes:\n  - {name: v, guest: /v, size_mib: 8, lifetime: boot}\n  \
                       - {name: o, rootfs_overlay: true, size_mib: 8}\n\
                       env: {A: hi}\nenv_file: ./box.env\n\
                       setup: {run: [echo hi], workdir: /srv, mounts: [.:/s:rw], \
                       network: {allow: [a, b]}}\n\
                       workload: {network: {enabled: true, mode: unrestricted-public, \
                       allow: [a, b], hosts: [{name: db.local, addr: 10.0.0.5}], \
                       ports: ['8030']}, workdir: /w, mounts: [./o:/o:ro], \
                       on_start: [a], pre_stop: [b], daemons: [c], sudo: [d], run: hi}\n";
        let overrides = yaml_serde::from_str::<Vars>("{n: 3}").unwrap();
        let (applied, recipe) = render_vars(text, &overrides).unwrap().unwrap();
        assert!(
            !applied.contains("vars") && !applied.contains("${{"),
            "{applied}"
        );
        assert_eq!(recipe, read_recipe_yaml::<Recipe>(&applied).unwrap());
        assert_eq!(recipe, read_recipe_yaml::<Recipe>(by_hand).unwrap());
    }
}
