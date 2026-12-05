# Project manifest

`terra.yaml` optionally maps box names to recipes for setup. Commit it
so every clone sets up the same boxes.

```yaml
boxes:
  dev: ./dev.yaml
  ci: ./ci.yaml
```

An entry can also set values for the recipe's [variables](recipe.md#variables),
so boxes that share one recipe can differ. A value set here replaces the
recipe's default for that var; a list or map is replaced whole, not merged.
Setting a var the recipe does not declare is an error.

```yaml
boxes:
  dev: ./box.yaml
  big:
    recipe: ./box.yaml
    vars: {cpus: 8, mode: ci}
```

Box names are case-insensitive: `Dev` and `dev` name the same box. Each entry
names a recipe file by path, never an inline recipe. Paths are
relative to the project directory, and `~` means your own home. With one entry,
`terra setup` picks it without a box name; with several, name the box:

```sh
terra dev setup
terra ci setup --dry-run
terra dev
```

Setup applies a copy of the recipe to the box, and boots use that copy. Editing
the manifest or the recipe changes nothing until you run `terra <box> setup`
again. `terra <box> show` prints the applied recipe and says when the manifest
now gives the box a different recipe.

A project with a manifest sets its boxes up by name: `terra dev setup` applies
the `dev` entry, and a recipe path such as `terra ./dev.yaml setup` is refused.
A manifest terra cannot read is warned about and otherwise treated as absent.
A project without a manifest sets a box up from a recipe path, named after the
file. A box the manifest does not declare keeps its applied recipe; add it to
the manifest to apply recipe edits. An entry pointing at a missing file fails
setup.

Keep the manifest and its recipes out of writable shares, because the guest
could edit them. Terra asks before applying a recipe a guest could have written;
without a terminal, review both files and pass `--trust-recipe`. Terra checks
only current shares, so files left by a removed share get no warning. See
[where recipes live](security.md#where-recipes-live).
