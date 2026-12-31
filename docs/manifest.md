# Project manifest

`terra.yaml` is an optional manifest that maps box names to recipe files.
Commit it with the project's recipes so each clone can set up the same boxes.
Without a manifest, box `dev` uses `dev.yaml` in the project directory.

```yaml
boxes:
  dev: ./dev.yaml
  ci: ./ci.yaml
```

Box names are case-insensitive, so `Dev` and `dev` refer to the same box.
Terra follows each entry's exact recipe path. Relative paths resolve against
the project directory. A leading `~/` expands to your home directory.

You can omit the box name when the project has exactly one box, counting
manifest entries and boxes already set up. With several boxes, name the one
to set up and start.

```sh
terra dev setup
terra dev
```

Before running unattended setup, run `terra ci setup --dry-run` and review
the proposed recipe, which has the entry's variables filled in. The dry run
prints the SHA-256 hashes of the recipe and the whole `terra.yaml`, including
other entries. Without a terminal, the review hides inline `env` values, so
check those in the source. Use both printed flags to apply.

```sh
terra ci setup --trust-recipe=RECIPE_HASH --trust-manifest=MANIFEST_HASH
```

This builds a fresh root on every run. Use `terra ci reconfigure` to apply
edits while keeping the root. With only `--trust-recipe`, Terra still asks
you to approve the full recipe, because the manifest chooses the recipe and
its variables.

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
recipe, run [`reconfigure` or `setup`](recipe.md#applying-changes).
`terra <box> show` displays the applied recipe. Use `show --diff` to see the
effect of an edit to either file, or `setup --dry-run` to review the full
proposed recipe with the manifest's variables filled in.

`show --diff`, `setup` and `reconfigure` all use the manifest's entry for
the selected box. If the manifest has no entry for that box, Terra uses
its saved recipe when available and says so, even if a file matches the
box name. Use only `--trust-recipe` for the saved recipe. Add an entry to
read a source recipe again.

Before reviewing or applying a project recipe from a manifest, make sure
the manifest is readable and valid and the selected entry points to an
existing file. You can still inspect a saved recipe with `show`, start
the box, stop it and read its logs.

Keep the manifest and its recipes outside writable mounts so the guest cannot
edit them. See [where recipes live](security.md#where-recipes-live).
