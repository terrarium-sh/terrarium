# Project manifest

Use a `terra.yaml` manifest to name a project's boxes, choose their recipe
files and override recipe variables for individual boxes.

The manifest is optional. Without one, `terra dev setup` looks for `dev.yaml`
in the project directory. With a manifest, you can keep recipes together in
a subdirectory. Save this example as `terra.yaml` in the project directory.

```yaml
boxes:
  dev: ./recipes/dev.yaml
  ci: ./recipes/ci.yaml
```

Run these commands from the project directory to set up and start `dev`.

```sh
terra dev setup
terra dev
```

Box names are case-insensitive. `Dev` and `dev` select the same entry.
Terra uses the recipe path exactly as written. A leading `~/` expands to
your home directory. Relative paths in both the manifest and the recipe
start at the **project directory**. In this example, a mount of `./app`
in `recipes/dev.yaml` shares `app/` next to `terra.yaml`.

You can omit the name when Terra knows just one box in the project.
It counts the distinct names in the manifest and in local box storage.

Keep the manifest and recipes outside writable mounts so the guest cannot
edit them. See [where recipes live](security.md#where-recipes-live).

## Override recipe variables

Two boxes can use the same recipe with different settings. Save the
[variables example](recipe.md#variables) as `box.yaml`. With this manifest,
`dev` uses the recipe's defaults of two vCPUs and `dev` mode, while `ci`
uses eight vCPUs and `ci` mode.

```yaml
boxes:
  dev: ./box.yaml
  ci:
    recipe: ./box.yaml
    vars: {cpus: 8, mode: ci}
```

Declare each variable in the recipe's `vars` section. An override replaces
the entire value, including all items in a list or keys in a mapping.

## Apply changes

Editing either file leaves existing boxes unchanged. Each box boots with
its own **applied recipe**, the copy Terra saved with variables filled in.
After editing a shared recipe, review and apply the changes to each box
separately.

Run `terra dev show --diff` to compare the proposed recipe with the applied
one. Stop the box before running [`reconfigure` or `setup`](recipe.md#applying-changes).
`reconfigure` keeps the root filesystem. Every `setup` replaces it.

While `terra.yaml` exists, `show --diff`, `reconfigure` and `setup` use its
entries for recipe lookup.

- **Missing entry.** Terra uses the applied recipe if one exists and tells
  you so. It skips any matching `dev.yaml`. Add the entry to use a project
  recipe again.
- **Invalid manifest or missing recipe file in an entry.** Fix the error
  before reviewing or applying changes. You can still name an existing box
  to start it, stop it, read its logs or inspect its applied recipe with
  `terra dev show`.

## Unattended setup

Run `terra ci setup --dry-run` and review the proposed recipe with the
overrides applied. Without a terminal, Terra hides inline `env` values.
Check those in the source files.

For a manifest entry, copy **both** flags from the dry run. The first hash
covers the recipe file before variable expansion. The second covers all of
`terra.yaml`, including other entries.

```sh
terra ci setup --trust-recipe=RECIPE_HASH --trust-manifest=MANIFEST_HASH
```

With only `--trust-recipe`, Terra still needs approval for the manifest.
When Terra uses the saved copy because there is no entry, only
`--trust-recipe` applies. See [unattended runs](usage.md#trust-files-in-unattended-runs).
