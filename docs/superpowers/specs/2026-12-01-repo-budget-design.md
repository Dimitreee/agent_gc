# Per-repo start-up budget — design

Issue: #7. Date: 2026-12-01.

## Intent

A team can agree on how much context a session in their repository may load before the first message, and each developer finds out when their sessions in that repo go over it, including how much of the overrun is the repo's and how much is their own setup.

This came from a user who already gates their rules file in a commit check and pointed out two things: start-up context depends on each machine, so a commit check on all of it would let one developer's plugins block a colleague; and a character-count estimate over the repo files misses plugins, MCP schemas and hooks entirely.

## Goals

- A budget stored in the repository.
- The real start cost of sessions in that repo, from transcripts, compared against it.
- A split of the cost into the repo's part and the machine's part, naming the heaviest machine sources.
- A warning in `agent-gc scan`, in the tray app, and optionally at the start of each Claude Code session.

## Non-goals (this round)

- `agent-gc check --repo` for CI. Next round; the user who asked does not want a commit gate.
- Codex. Same model later; this round is Claude Code only.
- Budgets per developer or per installation.

## Anti-goals

- Never block anything: no failing exit code, no refusing to start a session.
- Never switch a source off because of the budget. Agent GC shows and measures; the user decides.
- The warning itself must cost the model nothing.

## Approaches considered

| Where the warning shows | Trade-off | Decision |
|---|---|---|
| `scan` + tray only | Nothing to install, but only seen when someone opens the tool | Always on |
| SessionStart hook, JSON `systemMessage` | Seen at every session start; shown to the user, not the model, so zero tokens; needs a hook added to Claude Code settings | Opt-in via `agent-gc budget hook on` |
| Claude Code status line | Always visible, but many users already have their own status line script | Rejected |

## Design

### Budget file

`.agent-gc.toml` in the repository root (the git top level of the directory a session ran in):

```toml
[budget]
max_start_tokens = 40000
```

Unknown keys are ignored so the CI round can add `max_repo_tokens` later. A missing or unparsable file means "no budget" (parse errors are reported in `scan`, never fatal).

### Sessions of a repository

A session belongs to repo R if the `cwd` on its first transcript line is R or inside R. Claude Code stores transcripts in `<config>/projects/<encoded cwd>/`, where the encoding replaces every non-alphanumeric character with `-`. To stay fast, only project folders whose name starts with the encoded repo root are read, and the `cwd` check confirms each one (the encoding is lossy).

Repo start cost = median over that repo's sessions in the last 7 days; if there are fewer than 3, the median of its last 10 sessions; with none, no verdict.

Computed per installation: the same repo can have sessions under `~/.claude` and `~/.claude-personal`, with different setups.

### Repo part and machine part

Sources tagged with a new `scope` field on `Source`: `repo` or `machine`.

- **repo**: `CLAUDE.md` at the repo root with its imports; skills under `<repo>/.claude/skills`; MCP servers in `<repo>/.mcp.json`; hooks in `<repo>/.claude/settings.json`.
- **machine**: everything else (plugins, user skills, user MCP servers including per-project entries in `~/.claude.json`, user hooks, `<config>/CLAUDE.md`, `<repo>/.claude/settings.local.json`).

Today the project `CLAUDE.md` and repo skills are not measured at all; adding them also improves the existing installation-wide breakdown.

Repo part = sum of repo-scoped estimates. Machine part = repo start cost − repo part (never below 0), with the three heaviest enabled machine sources named. The split is an estimate and is labelled as one; the total is measured.

### Surfaces

- **`agent-gc budget [path]`** (default: current directory): repo, budget, measured start cost per installation, repo part, machine part, heaviest machine sources. Exit code 0 even when over.
- **`agent-gc scan`**: when run inside a repo with a budget file, one line per installation, e.g. `budget: 52k of 40k (repo 11k, yours 41k: meshy 16k, …)`.
- **Tray app**: repos seen in recent transcripts that have a budget file and are over it, one row each with the same line.
- **SessionStart hook** (opt-in): `agent-gc budget hook on|off` adds or removes, in every installation's `settings.json`, a SessionStart hook running `agent-gc budget --hook`. It reads the hook input from stdin (`cwd`, `transcript_path`, from which the installation's config dir follows), and prints `{"systemMessage": "..."}` only when that repo is over budget; otherwise nothing. Settings are edited with the existing atomic edit + backup. Must finish well under 200 ms on a large `projects/` folder.

The message says what was measured: *"Sessions in this repo start at 52k tokens (budget 40k): repo 11k, your setup 41k — meshy 16k, superpowers-ccg 14k. `agent-gc` to inspect."*

## Constraints

- No network, no telemetry (unchanged).
- The hook must not slow session start noticeably and must exit 0 on every error, printing nothing.
- Existing `scan --json` stays backward compatible: `scope` is a new field with a default.

## Calls made without the user (check these)

- The hook command uses the absolute path of the running `agent-gc` binary, so it works when `agent-gc` is not on the PATH Claude Code sees; `budget hook on` rewrites it after an upgrade moves the binary.
- Tray lists repos from transcripts of the last 30 days only.
- Two facts to confirm against the Claude Code docs before coding, with a test pinned to each: that a SessionStart hook's JSON `systemMessage` is shown to the user and not added to context, and the exact project-folder encoding.

## Left to the builder

- Module layout (a `budget` module in core is the obvious place).
- TOML parsing crate (`toml` is fine).
- Tray UI details, following the existing source list styling.

## Tests

- Unit: path encoding and prefix matching; `cwd` check rejects a lossy-encoding collision.
- Unit: repo median uses only that repo's sessions; 7-day window with last-10 fallback.
- Unit: project `CLAUDE.md` with an import is measured and tagged `repo`; user plugins tagged `machine`.
- Unit: budget file parsing, missing file, bad file, unknown keys.
- Unit: hook output is empty under budget, a single `systemMessage` JSON over budget, empty on any error.
- Unit: `budget hook on` then `off` leaves `settings.json` byte-identical apart from the backup.
- e2e (`tests/e2e.sh`): generated home, one repo with a budget, two installations with different plugin sets: `agent-gc budget` reports the same repo part for both and different machine parts; the hook prints a message for the heavier one only.
