# Per-repo start-up budget — design

Issue: #7. Date: 2026-12-01. Builds on #11 (automatic switch-off, session-start notice hook).

## Intent

A team can agree on how much context a session in their repository may load before the first message, and each developer finds out when their sessions in that repo go over it, including how much of the overrun is the repo's and how much is their own setup.

From a user who already gates their rules file in a commit check: start-up context depends on each machine, so a commit check on all of it would let one developer's plugins block a colleague; and a character-count estimate over the repo files misses plugins, MCP schemas and hooks. What they read first is a per-item breakdown, heaviest first.

## Goals

- A budget stored in the repository.
- The real start cost of sessions in that repo, from transcripts, compared against it.
- The cost split into the repo's part and the machine's part, naming the heaviest machine sources.
- A warning in `agent-gc scan`, in the tray app, and at session start through the existing opt-in notice hook.
- Agent GC measures the project's `CLAUDE.md` (with imports) and repo skills, which it does not see today.

## Non-goals (this round)

- `agent-gc check --repo` for CI. The user who asked does not want a commit gate.
- Codex.

## Anti-goals

- The repo budget never blocks anything and never switches anything off. Plugins and MCP servers belong to the whole machine; switching them off because one repo is over budget would remove them from every other repo. The per-installation budget from #11 stays the only automatic lever.
- The warning costs the model nothing.

## Approaches considered

| Where the warning shows | Trade-off | Decision |
|---|---|---|
| `scan` + tray | Nothing to install, seen only when someone opens the tool | Always |
| The existing SessionStart notice hook (`agent-gc notify on`), JSON `systemMessage` | Seen at every session start, zero tokens; reuses a hook the user already opted into | Yes — extend it, no second hook |
| A separate budget hook | Two hooks doing the same job | Rejected |
| Claude Code status line | Conflicts with users' own status line scripts | Rejected |

## Design

### Budget file

`.agent-gc.toml` at the repository root (git top level of the session's directory):

```toml
[budget]
max_start_tokens = 40000
```

Unknown keys are ignored (a later CI round can add `max_repo_tokens`). Missing file = no budget. A file that does not parse is reported in `scan` and otherwise ignored, never fatal.

### Sessions of a repository

A session belongs to repo R if the `cwd` of its first transcript line is R or inside R. Transcripts live in `<config>/projects/<encoded cwd>/`; the encoding replaces characters outside `[A-Za-z0-9]` with `-`. Only folders whose name starts with the encoded root are read; the `cwd` check confirms each one (the encoding is lossy). Top-level transcripts only, as for start cost today.

Repo start cost = median over that repo's interactive sessions in the last 7 days; if fewer than 3, the median of its last 10; none → no verdict. Per installation (the same repo can have sessions under `~/.claude` and `~/.claude-personal`).

### Repo part and machine part

`Source` gains `scope: Scope` (`Machine` | `Repo`, `#[serde(default)]` = `Machine`).

- **Repo**: the repo's root `CLAUDE.md` with its imports; skills under `<repo>/.claude/skills`; MCP servers in `<repo>/.mcp.json`; hooks in `<repo>/.claude/settings.json`.
- **Machine**: everything else (plugins, user skills, user MCP servers including per-project entries in `~/.claude.json`, user hooks, `<config>/CLAUDE.md`, `<repo>/.claude/settings.local.json`).

Repo sources are never toggleable by Agent GC (they belong to the team) and are never objects of the context-source heap.

Repo part = sum of repo-scoped estimates. Machine part = repo start cost − repo part (≥ 0), with the three heaviest enabled machine sources named. Labelled as an estimate; the total is measured.

### Surfaces

- **`agent-gc budget repo [path]`** (default: current directory): repo, budget, measured start cost per installation, repo part, machine part, heaviest machine sources, every repo source heaviest first. Exit code 0 even when over. (The existing `agent-gc budget <install> <tokens>|off` is unchanged.)
- **`agent-gc scan`**: inside a repo with a budget file, one line per installation, e.g. `repo budget: 52k of 40k (repo 11k, yours 41k: meshy 16k, …)`.
- **Tray app**: repos seen in transcripts of the last 30 days that have a budget file and are over it, one row each with the same line.
- **Session start**: `agent-gc notice --hook` reads the hook input from stdin (`cwd`, `transcript_path`; the installation's config dir is the ancestor of `transcript_path` that contains `projects`). When that repo is over budget it adds, to the same `systemMessage`, a line: *"Sessions in this repo start at 52k tokens (budget 40k): repo 11k, your setup 41k — meshy 16k, claude-mem 7k. Run `agent-gc budget repo` for the breakdown."* Shown at every session start while over. The switch-off notice keeps its once-only behaviour. Bad or missing stdin → no budget line, everything else unchanged; still exit 0, nothing printed on error. Must stay fast: no full scan; read only that repo's project folders and the files needed for the repo part.

## Constraints

- No network, no telemetry.
- `scan --json` backward compatible: every new field `#[serde(default)]`.
- The hook stays synchronous, exits 0, prints nothing on any error.

## Calls made without the user (check these)

- The session-start budget line shows at every session start while the repo is over budget (that is what a budget warning is for); the hook is opt-in already.
- Tray lists repos from the last 30 days of transcripts only.
- Repo sources are never toggled by Agent GC.

## Tests

- Unit: path encoding and prefix matching; `cwd` check rejects an encoding collision.
- Unit: repo median uses only that repo's sessions; 7-day window with last-10 fallback.
- Unit: project `CLAUDE.md` with an import, repo skills, `.mcp.json` servers and repo hooks are measured and tagged `Repo`; user plugins tagged `Machine`; repo sources are not toggleable and not heap objects.
- Unit: budget file parsing — missing, bad, unknown keys.
- Unit: hook stdin parsing; over budget → budget line in `systemMessage`; under budget → none; switch-off notice still once-only; bad stdin → no budget line, no error output.
- e2e: generated home with one repo with a budget and two installations with different plugin sets: `agent-gc budget repo` reports the same repo part for both and different machine parts; the hook prints a budget line for the heavier one only.
