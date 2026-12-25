# Terrarium website

Static SvelteKit, TypeScript, and [Starlight](https://github.com/alis-is/starlight).
Requires Node 22.17+ and pnpm (the version is pinned in `package.json`).

Starlight comes from GitHub Packages, which needs a token even for public
packages. Put a classic token with the `read:packages` scope in `web/.npmrc`,
which Git ignores:

```ini
//npm.pkg.github.com/:_authToken=TOKEN
```

```sh
cd web
pnpm install --frozen-lockfile
TERRA_BIN=../target/debug/terra pnpm dev
```

Set `TERRA_BIN` to an existing Terra binary, or leave it unset to use `terra`
from `PATH`. Build the local binary with `cargo build -p terra` from the
repository root when documenting current source changes.

```sh
TERRA_BIN=../target/debug/terra pnpm build
pnpm check
pnpm test
pnpm preview
```

Deploy the contents of `build/`. All pages are prerendered, with local styles,
scripts, and assets; no runtime server, external fonts, or search service is
required. Client JavaScript powers platform detection, command search,
click-to-copy code controls, and the live GitHub star count. All content
is readable without JavaScript.
Set `BASE_PATH=/terrarium` at build time for a GitHub Pages project site;
leave it empty for a domain root. Deep links use directory `index.html` files.
`SITE_ORIGIN` (default `https://terrarium.sh`) makes canonical,
Open Graph, `robots.txt` and `sitemap.xml` URLs absolute.

## Content

The setup section detects desktop Linux, macOS, or Windows in the browser and
selects the appropriate installer. Visitors can switch platforms manually.
Mobile and unknown clients get a choice; without JavaScript both installers
remain visible. The installers themselves select the native architecture.

Guides read `../docs/{usage,recipe,manifest,security,sandboxing,sandbox-policy}.md`
during the build. The sandboxing guide also shows `../docs/sandboxing-{linux,macos,windows}.md`
as platform sections, preselected for the visitor's desktop platform like the
installers; without JavaScript every section stays visible. Edit those source
documents to update their website pages.

`pnpm generate` recursively reads the binary's `--help` and `--version`.
Both `dev` and `build` regenerate the command index before starting; generated
files are ignored by Git. Re-run the command after rebuilding a local binary.
Search runs entirely in the browser and matches command names, flags, and help
text. The reference shows which binary version generated it. The homepage links
the release identified by that binary; development binaries omit the release
badge. CI sets `TERRA_RELEASE_TAG` and generation rejects a mismatched binary.

The Pages workflow rebuilds on website/documentation changes and releases.
It downloads the latest stable Linux release, verifies its checksum, and
generates the reference from that binary. Guides track the repository;
the command reference tracks the displayed release version. Each guide labels
this distinction so unreleased features are not mistaken for released commands.
Prereleases stay off the site, as they do for the installers, until they are
promoted to the latest release. Publishing or editing a release starts a second
Pages run on `main`, which deploys: GitHub silently drops a deployment made from
the release event itself when `main` already deployed that commit. A successful
Release workflow also triggers Pages, which covers stable releases created by
`GITHUB_TOKEN`. Pull requests build and check the site without deploying.
GitHub's Pages configuration supplies the deployment base path and origin.

## Theme and dependencies

`src/theme.css` defines the custom Starlight theme with a `#f8f5ee` background,
forest-green actions, and blue-green glass accents. The landing page pairs the
logo with the main introduction, then shows interactive examples, the isolation
diagram, and a three-step setup. On phones the logo sits beside the headline;
the remaining content stacks, and code examples wrap within their panels.
Fonts are system fonts; the favicon is local SVG.
`static/logo.svg` supplies the header and homepage illustration. Its plants
bend, the frog blinks, and a dragonfly loops back to the flower. CSS provides
short entrance animations and hover transitions.
The examples and isolation diagram have pause controls and stop advancing while
hovered or focused. All motion respects reduced-motion settings. With JavaScript
disabled, the examples appear as a static list and both installers stay visible.

`pnpm-workspace.yaml` points the `@alis-is` scope at GitHub Packages. The Pages workflow
installs with its own `GITHUB_TOKEN` (`packages: read`), so no secret is stored.
Update Starlight with `pnpm update --latest @alis-is/starlight`.

The footer fetches the current star count from GitHub’s public API when opened.
It keeps the GitHub link without a count while loading, when JavaScript is disabled,
or if GitHub is unavailable or rate-limits the request. No token or build-time
star lookup is needed; the website remains statically hosted.
