# Project manifest

`terra.yaml` is an optional manifest that maps box names to recipe files.
Commit it with the project's recipes so each clone can set up the same boxes.

```yaml
boxes:
  dev: ./dev.yaml
  ci: ./ci.yaml
```

Box names are case-insensitive, so `Dev` and `dev` refer to the same box.
Relative recipe paths resolve against the project directory. A leading `~/`
expands to your home directory.

Terra considers both manifest entries and boxes already set up in the project
when choosing a default box. If there is exactly one box, `terra setup`
selects it automatically. For a project with several boxes, name the box to
set up and start.

```sh
terra dev setup
terra dev
```

Before running unattended setup, run `terra ci setup --dry-run` in a terminal.
Review the recipe, including inline `env` values, and use the review hash
Terra prints in place of `HASH`.

```sh
terra ci setup --trust-recipe=HASH
```

## Override recipe variables

An entry can override the recipe's [variables](recipe.md#variables). Each
override replaces the entire value, including lists and mappings. The recipe
must declare each variable the manifest overrides.

```yaml
boxes:
  dev: ./box.yaml
  big:
    recipe: ./box.yaml
    vars: {cpus: 8, mode: ci}
```

## Apply changes

Terra boots the box with its applied recipe. After changing the manifest or
recipe, run [`reconfigure` or `setup`](recipe.md#applying-changes). For a box
already set up, `terra <box> show` displays its applied recipe and reports when
the manifest resolves to a different recipe.

In a project with a manifest, setup takes a box name. `terra dev setup` loads
the recipe from the `dev` entry and fails if the entry points to a missing
file. If a box is already set up and has no entry, setup reuses its applied
recipe. Add an entry to read the source recipe again. `reconfigure` finds its
recipe the same way.

In a project without a manifest, `terra ./dev.yaml setup` reads the recipe
relative to the current directory and names the box `dev`. If Terra cannot
read or parse a manifest, it warns and proceeds as if the file were absent.

Keep the manifest and its recipes outside writable mounts so the guest cannot
edit them. See [where recipes live](security.md#where-recipes-live).
