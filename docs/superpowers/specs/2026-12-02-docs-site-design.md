# Documentation site — design

Date: 2026-12-02 · Branch: `docs/site`

## Intent

People arrive from X, dev.to and (later) HN, and decide in about a minute whether to install Agent GC. Today the only page they land on is the GitHub README: long, reference-first, and the strongest arguments (the numbers, the safety promises) are mixed in with install tables and CLI flags. The site's first job is to **convince a newcomer to install**; its second job is to be the reference for people who already did.

What convinced people so far (owner's words): **the numbers plus the problem** — seeing "your agent pays 50–70k tokens before you type a word" and recognising the problem as their own.

## Goals

1. A landing page that, in one scroll, shows the problem, the numbers, a one-line install and what the tool will not do without asking.
2. A Quick start that gets a new user to their own "receipt" (`agent-gc scan`) in five minutes.
3. Feature pages and a CLI reference that replace reading the whole README.
4. Deployed automatically from `main`, with zero ongoing cost.

## Non-goals (v1)

- Animated terminal / live demo on the landing page (later; Astro allows it without changing the framework).
- Custom domain (start on `https://dimitreee.github.io/agent_gc/`; a domain can be added later without changing the site).
- Translations. The site is English, like the README and all promo.
- The OS-analogy / roadmap page (`docs/os-analogy.md` is not on `main` and is a planning frame, not user docs).
- Shortening the README. It stays as is in v1 and gains a link to the site; trimming it is a follow-up.
- API docs (docs.rs) — there is no library audience.

## Anti-goals

- **Any analytics, tracking pixels or third-party scripts on the site.** The product promises "no telemetry, no network calls"; the site must not contradict that. Fonts self-hosted or system fonts.
- Claims the tool does not back with measurement. Every number on the landing page comes from a real `agent-gc scan` and says so.
- Docs changes cutting a release (see Constraints).
- Red or orange primary call-to-action buttons.

## Constraints

- **CI and releases:** `ci.yml` runs on every push to `main`, and `release.yml` publishes a release (`0.1.<run_number>`) after every green CI run. A docs-only commit would therefore build all platforms and cut a release. `ci.yml` must get `paths-ignore: ['site/**', 'docs/**', '*.md', '.github/workflows/docs.yml']` on both `push` and `pull_request`.
  `main` has no branch protection or rulesets (checked 2026-12-02), so skipped CI on docs-only PRs blocks nothing.
- Node is already used in the repo (`npm/`), so the Astro toolchain adds no new language. Pin Node and Astro versions.
- GitHub Pages is currently off for the repo; it must be enabled with source "GitHub Actions".
- The facts already live in the README and `docs/how-it-works.md`; the site must not drift from the code.

## Approaches considered

| | Picked? | Trade-off |
|---|---|---|
| **Astro Starlight on GitHub Pages** | **Yes** (owner's choice) | Landing hero from frontmatter, fully custom Astro pages when needed, Pagefind search, stable; adds a `site/` Node project. |
| VitePress | No | Quick, nice default home, but a custom landing means writing Vue against the theme. |
| Zensical | No | Best-looking pure docs, but pre-1.0, needs Python in CI, and a custom landing fights the theme. |
| mdBook | No | Rust-standard and stable, but no landing page — the main goal. |

## Design

### Layout in the repo

```
site/                      Astro + Starlight project
  astro.config.mjs         site: https://dimitreee.github.io, base: /agent_gc
  package.json, package-lock.json
  src/content/docs/        all pages (Markdown/MDX)
  src/components/Receipt.astro
  public/                  images, og-image
.github/workflows/docs.yml build + deploy to Pages
```

### Pages and sidebar

1. **Home** (`index.mdx`, Starlight `splash` template, no sidebar)
   1. Hero: the problem in one line — "Your coding agent pays for everything it loads before you type a word." Sub-line: often 50–70k tokens per session, much of it forgotten plugins, skills, MCP schemas.
   2. **Receipt**: a `Receipt.astro` component styled like a till receipt — start cost before/after, top sources by tokens, items cleaned. Real numbers from the owner's own scan, labelled "from a real `agent-gc scan`".
   3. Install: tabs (Homebrew CLI / Homebrew app / npx / curl), each one copyable line.
   4. "What it won't do without asking" — four short points: nothing removed until you confirm once; everything restorable; never kills a session or touches memory/configs it can't restore; nothing leaves your machine.
   5. Feature cards: Measure · Switch off & bring back · Clean up · Repo budget · `top` · `sched`.
   6. Buttons: **Quick start** (primary) and **GitHub** (secondary). Links to the dev.to write-up.
2. **Quick start** — install, `agent-gc scan`, reading the output, switching one source off and bringing it back, `agent-gc auto on`.
3. **Install** — the full install table, direct downloads, macOS unsigned-app note, Linux tray dependency.
4. **Features**
   - Start cost & context sources (measuring, notes like *duplicate*, switching off, unused-30-days, budget per installation)
   - Automatic cleaning (the "what it will and won't do" table, quarantine/restore)
   - Repository budget (`.agent-gc.toml`)
   - `agent-gc top`
   - `agent-gc sched`
   - Supported agents (Claude Code, Codex CLI; Cursor, Gemini next)
5. **How it works** — `docs/how-it-works.md` moved into the site as is.
6. **CLI reference** — every command and flag, one section each.
7. Links: GitHub, Releases, dev.to.

### Source of truth

- Long-form docs move into `site/src/content/docs/`. `docs/how-it-works.md` becomes a two-line stub linking to the site page (it is linked from the README and possibly from outside).
- README stays complete in v1 and gets a "Documentation" link near the top; the repo's homepage field is set to the site URL.

### Look

Starlight default theme with a custom accent colour (cool/neutral, not red/orange), dark and light. Monospace receipt as the one distinctive visual. Social card (`og-image`) built from the receipt so links shared on X/LinkedIn show the numbers.

### Deployment

`docs.yml`: on push to `main` touching `site/**` or the workflow, plus `workflow_dispatch`. Build with `withastro/action` (pinned), deploy with `actions/deploy-pages`. Permissions `pages: write`, `id-token: write`. Pull requests touching `site/**` run the build only (no deploy), so broken links fail before merge (enable Starlight's link validation).

## Left to the builder

- Exact copy for feature pages, condensed from the README (keep facts identical).
- Accent colour choice within the constraint above.
- Receipt component markup and styling.
- Splitting the CLI reference when the README's list is not complete (read `crates/*/src/main.rs` USAGE for the full list).

## Receipt numbers

From the owner's `agent-gc scan` (v0.1.13, 2026-12-02, install `~/.claude`):

- Start cost: **68k tokens** per session.
- Heaviest: meshy 19k (unused 30 days), system & other 18k, serena 5k (unused), repomix 5k (unused), a duplicate superpowers plugin 4k, claude-mem 4k, obsidian-vault 3k (unused).
- Unused for 30 days + duplicate: ≈ 37k → after switching them off ≈ **31k (−55%)**.

"After" is computed from the measured per-source costs, not measured from a later session; the receipt says so ("if you switch off what you haven't used in 30 days"). Rounding and labels on the page must match the scan output.
