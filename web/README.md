# Terrarium website

The static site uses SvelteKit, TypeScript, and [Starlight](https://github.com/alis-is/starlight).
Use Node.js 22.17 or later and the pnpm version pinned in `package.json`.

## Run locally

To download Starlight from GitHub Packages, add a classic personal access
token with `read:packages` scope to `web/.npmrc`. Git ignores this file.

```ini
//npm.pkg.github.com/:_authToken=TOKEN
```

The site generates its command reference from the `terra` executable on
your `PATH`. To document a local build, follow the
[build instructions](../README.dev.md#build) and set
`export TERRA_BIN="$PWD/dist/terra"` from the repository root.

Start the development server from the repository root.

```sh
cd web
pnpm install --frozen-lockfile
pnpm dev
```

Run the remaining commands from `web/` with the same `TERRA_BIN` setting.

```sh
pnpm build
pnpm check
pnpm test
pnpm preview
```

## Update the content

Edit `usage.md`, `recipe.md`, `manifest.md`, `security.md`, `sandboxing.md`, or
`sandbox-policy.md` in [docs/](../docs) to update the guides.
The sandboxing guide also includes `sandboxing-{linux,macos,windows}.md`.
The site serves [the generated agent skill](../skills/terra-box/SKILL.md)
at `/skill.md`. Run `make skill` from the repository root after changing
[the skill template](../packaging/agent-skill.md), the recipe reference or
the manifest guide.

Both `pnpm dev` and `pnpm build` run `pnpm generate` to build the command
reference from the CLI's `--version` and `--help` output. After rebuilding the
CLI, rerun `pnpm generate` with the same `TERRA_BIN`. Git ignores the generated
files. Search runs in the browser and covers command names, flags, and help
text.

The reference displays the CLI version. For release builds, the homepage
displays a badge that links to the release. Guides track the repository and
may describe changes newer than the published command reference.

## Deploy

Serve the static files in `build/`. Each page has its own `index.html`. At
build time, set `BASE_PATH=/terrarium` for a project site or leave it empty for
a domain root. `SITE_ORIGIN` sets the origin for canonical and Open Graph URLs,
`robots.txt`, and `sitemap.xml`. It defaults to `https://terrarium.sh`.

The [Pages workflow](../.github/workflows/pages.yml) gets the base path and
origin from GitHub Pages. It verifies the checksum of the latest stable Linux
release and sets `TERRA_RELEASE_TAG` so generation fails on a version mismatch.
Pull requests build and check the site without deploying.

Publishing or editing a release triggers a run on `main` because GitHub can
skip a deployment from a release event if the same commit already deployed.
A successful Release workflow also triggers Pages for releases created with
`GITHUB_TOKEN`.

## Theme and dependencies

Edit `src/theme.css` for the Starlight theme and `static/logo.svg` for the
header and homepage artwork. Keep examples readable without JavaScript,
retain the pause controls, and respect reduced motion preferences. The footer
fetches the GitHub star count when the page loads. The repository link works
even if the request fails.

`pnpm-workspace.yaml` maps the `@alis-is` scope to GitHub Packages. CI uses
its own `GITHUB_TOKEN` with `packages: read`. To update Starlight, run
`pnpm update --latest @alis-is/starlight`.
