# Token Waste Audit & Wave 1 Strategy

Date: 2026-12-10. Status: draft (pending owner approval).

Supersedes `docs/superpowers/specs/2026-12-05-strategy-design.md` as the
product roadmap driver. Existing CI/hygiene features (`run`, `hooks`,
`clean`, `top`, `heap`, `sched`, `limits`, tray app) stay and keep
working, but are frozen to bugfixes until Wave 1 ships and Wave 2 is
validated.

## Intent and Why

The owner wants Agent GC to be two things at once:

1. **A personal tool for saving tokens** across the coding agents they
   actually use every day (**Claude Code**, **Antigravity (`agy`)**, and
   **Hermes**).
2. **A broad-audience open-source tool** that reaches **100–200+ GitHub
   stars within 1–2 months**.

### Why the previous plan stalled

After 10 days and 45 PRs, the repo had 6 stars and no external issues.
Two reasons showed up in the data:

1. **Wrong leverage point.** Measured session-start savings from switching
   off unused sources were ~4k tokens (almost always served from prompt
   cache at ~10% of base price). A 14-day audit of the owner's own Claude
   Code transcripts (144 sessions, 6,822 API turns, 123 subagents) showed
   where tokens actually go:
   - **77% of weighted cost** is context re-read on every turn
     (`cache_read` 52%, `cache_creation` 25%, `output` 22%, uncached
     `input` 0%).
   - **87% of cost** is on Opus.
   - Median first-turn context is 14.6k, while p90 max session context is
     **143k**.
   - **12.4M chars** of tool results entered context:
     - `mcp:atlassian`: **25.6%** (3.19M chars, 51 responses >20k chars)
     - `Bash`: **~38%** combined (even with `rtk` installed)
     - `Read`: **18.6%** (2.31M chars, 46 calls >20k), with **31% of all
       `Read` output** coming from re-reading the same file in the same
       session.
2. **No zero-friction "aha" moment.** Running the tool required installing
   a CLI/tray app and reading a multi-feature README led by CI hygiene.
   Tools that earn stars quickly in this space (e.g. `ccusage`) give a
   developer a startling, personal number in 2 seconds from one `npx`
   command.

## Approaches Considered

1. **Passive X-ray only (`agc audit`).** Build a fast zero-install audit
   that diagnoses token leaks and suggests/applies config fixes. Great for
   stars and zero risk to agent behavior, but does not cut in-session MCP
   or tool-output bloat on its own.
2. **Active context GC first (MCP proxy / tool-output trimmer).** Build a
   live proxy/hook that trims or offloads fat MCP responses and blocks
   duplicate reads immediately. Highest personal token savings, but high
   engineering risk and high adoption friction — developers will not put a
   proxy in front of their agent until they see proof they have a leak.
3. **Two-wave plan: Wave 1 X-ray + distribution → Wave 2 Active MCP
   compression (chosen by owner).**
   - **Wave 1 (this design, 1–2 weeks):** Ship a fast, zero-install
     multi-agent token-waste audit (`npx agent-gc-cli` / `agc`), refocus
     the README around it, and run targeted distribution (r/ClaudeAI,
     Show HN, dev.to, X) using real audit output.
   - **Wave 2 (separate design, after Wave 1 feedback):** Build active
     compression/offloading for the biggest leak Wave 1 exposes — fat MCP
     responses (starting with Atlassian, GitLab, and generic JSON
     payloads) — with measured before/after savings.

Wave 1 is sized as a project: it spans a new core audit engine across
three agent formats, a CLI/default-command change, an npm bin fix, and a
README/distribution refresh.

## Goals (Wave 1)

- **One-command zero-install audit:** `npx agent-gc-cli` (and bare `agc`)
  scans local logs and prints a clear token-waste report in under ~2–3
  seconds for typical 14-day history.
- **Multi-agent out of the box:** Reads **Claude Code**, **Antigravity
  (`agy`)**, and **Hermes** in one unified report, with a per-agent
  summary and combined top leaks. Filterable via `--agent`.
- **Actionable leak diagnosis, not just a spend counter:** Ranks the
  concrete causes of token waste:
  1. Fat MCP responses (grouped by MCP server, total chars/tokens, count
     of responses >20k chars).
  2. Verbose shell/command outputs (`Bash` / `run_command` / Hermes shell
     tools, grouped by command prefix, count >20k chars).
  3. Repeated file reads (same file read 2+ times in one session, wasted
     chars and % of all file-read output).
  4. Bloated sessions (p90 max context, count of sessions exceeding 100k
     context tokens, which multiply `cache_read`).
  5. Subagent / model mix (share of cost by model and subagent turns).
  6. Unused start sources (if readable purely from local config/state
     without spawning MCP processes; otherwise omitted or shown only when
     cached).
- **Dollar-equivalent visibility:** Shows API list-price equivalent (`~$X`)
  alongside token counts and percentages so waste is immediately legible
  even on flat-rate subscriptions (Max/Pro).
- **Machine-readable output:** `agc audit --json` emits a versioned JSON
  report (`"version": 1`) suitable for scripts or screenshots/dashboards.
- **Distribution-ready positioning:** README leads with `npx agent-gc-cli`
  and a real terminal output snippet; launch posts prepared for
  r/ClaudeAI, Show HN, dev.to, and X.

## Non-Goals (Wave 1)

- Active interception, MCP proxying, or modifying tool outputs in flight
  (Wave 2).
- Adding Codex CLI, Cursor, or Gemini CLI to `audit` in Wave 1 (design the
  adapter boundary cleanly so they can be added later without refactoring).
- Network calls, telemetry, or fetching live model pricing.
- Replacing `ccusage`'s billing-window / 5-hour rate-limit block tracker.
- Any new feature work on `top`, `heap`, `limits`, `sched`, `run`, `hooks`,
  or the Tauri tray app.

## Anti-Goals

- **Spawning external processes during `audit` or default `scan`.**
  Probing stdio MCP servers can invoke `npx`/`uvx`, touch the network,
  and stall for 10+ seconds. `agc audit` MUST NEVER spawn MCP servers,
  `git`, or any subprocess — strictly local file/SQLite reading. `agc
  scan` ALSO stops spawning MCP subprocesses by default (uses existing
  `Probing::Cached`; live probing becomes opt-in via `agc scan --probe`).
- **Fabricated numbers.** If an agent does not record a field (for example,
  Antigravity does not separate `cache_creation` from `input_tokens`, or
  Hermes does not record file paths for re-read detection, or a model is
  missing from the bundled price table), show `n/a` / `unpriced` or exclude
  that agent from that specific leak row and note it. Never invent data.
- **Breaking existing subcommands.** Every existing subcommand (`scan`,
  `top`, `heap`, `run`, `hooks`, `clean`, `restore`, `log`, `toggle`,
  `budget`, `auto`, `notify`, `limits`, `sched`) keeps its CLI and
  behavior, with two intentional improvements: bare `agc` runs `audit`
  (previous interactive TUI moves to `agc tui`), and `agc scan` defaults
  to cached MCP data instead of spawning stdio servers (opt-in `--probe`).
- **Failing on partial or evolving schemas.** Missing directories, locked
  or older SQLite schemas, or malformed JSONL lines must be skipped
  gracefully, never crash the audit.

## Constraints

- **Local-only, read-only:** Opens all transcripts and Hermes `state.db`
  read-only (`SQLITE_OPEN_READ_ONLY` + busy timeout for WAL). Never
  modifies agent files.
- **Fast on large histories:** Filter JSONL files by `mtime` before
  opening/parsing when `--days N` is set.
- **Cross-platform:** Works on macOS (`darwin`) and Linux (`linux-x64`),
  matching existing npm optional binary packages.
- **npm zero-install requirement:** `npm/agent-gc-cli/package.json`
  currently defines `"bin": { "agent-gc": ..., "agc": ... }` without an
  `"agent-gc-cli"` key, so `npx agent-gc-cli` fails to resolve an
  executable. Must add `"agent-gc-cli": "bin/agent-gc.js"` to `bin`.

## Decisions

### Decided by the owner
- **Two-wave strategy:** Wave 1 (X-ray audit + README + distribution)
  before Wave 2 (active MCP compression).
- **Agents in Wave 1:** Claude Code, Antigravity (`agy`), and Hermes.
- **Default command (Option A):** Bare `agc` and `npx agent-gc-cli` run
  the audit report directly. The existing interactive TUI moves to
  `agc tui`. `agc audit` is also accepted as an explicit subcommand (so
  flags like `agc audit --days 30` and `agc --days 30` both work).
- **No subprocess spawning in `scan` by default:** `agc scan` uses
  `Probing::Cached` unless `--probe` is explicitly passed.

### Calls made by the designer (check these)

1. **CLI interface:**
   - `agc` / `agc audit` — prints the audit report (default: last 14 days,
     all detected agents).
   - `--days <N>` — lookback window in days (default `14`; `0` or `--all`
     for all available history).
   - `--agent <list>` — comma-separated filter: `claude`, `agy`, `hermes`.
   - `--json` — machine-readable JSON output (`version: 1`).
   - `agc tui` — launches the existing interactive TUI.
2. **Data sources per agent:**
   - **Claude Code:** Uses existing `claude::discover` (`~/.claude` and
     `CLAUDE_CONFIG_DIR`), reading `projects/**/*.jsonl` (including
     `/subagents/*.jsonl`). Extracts `assistant.message.usage`
     (`input_tokens`, `cache_creation_input_tokens`,
     `cache_read_input_tokens`, `output_tokens`, `model`), `tool_use`
     calls, and matching `tool_result` sizes. Detects `mcp__*` servers,
     `Bash` command prefixes, and `Read` duplicate `(session_id, path)`.
   - **Antigravity (`agy`):** Scans
     `~/.gemini/antigravity-cli/brain/*/.system_generated/logs/transcript.jsonl`
     and (if present)
     `~/.gemini/antigravity/brain/*/.system_generated/logs/transcript.jsonl`.
     Extracts `PLANNER_RESPONSE` rows (`model`, `input_tokens`,
     `cache_read_tokens`, `output_tokens`, `tool_calls`) and subsequent
     tool-result steps (`content` length). Maps `call_mcp_tool` (using
     `ServerName` arg) to MCP leaks, `run_command` to shell leaks, and
     `read_file` / `view_file` (using `Path` arg) to repeated-read leaks.
   - **Hermes:** Uses existing `$HERMES_HOME` (`~/.hermes`) `state.db`.
     Reads `session_model_usage` filtered by `last_seen` (tokens,
     `model`, `api_call_count`, `estimated_cost_usd` / `actual_cost_usd`)
     and `messages` filtered by `timestamp` (`tool_name`, `content` length)
     for MCP/shell/tool leak attribution.
3. **Leak ranking, aggregation, and thresholds:**
   - Fat tool response threshold: `>20,000` chars (~10k tokens).
   - Bloated session threshold: peak single-turn context `>100,000` tokens.
   - Tool-output leak categories (`Fat MCP responses`, `Verbose shell
     output`, `Repeated file reads`) are ranked dynamically by total chars
     entering context; each row displays the **category total** (with `%`
     of all tool-result chars) and names the **#1 offender** inside that
     category (e.g., `top: mcp:atlassian`). `Bloated sessions` and
     (when cheaply available) `Unused start sources` follow as structural
     rows because their units are sessions/start-tokens rather than tool
     output chars.
   - `Next: Biggest win` highlights the single largest named offender
     (specific MCP server, shell command prefix, or repeated-read share)
     by total tool-result chars.
4. **Pricing model & cost-weighted shares:**
   - `Where tokens go` and per-agent `cache read %` are **cost-weighted
     shares** (using list-price weights: input 1×, cache write 1.25×,
     cache read 0.1×, output 5× for Anthropic; equivalent ratios per
     provider), NOT raw token shares (which would always be ~95% cache
     read and hide output/write spend).
   - Static bundled price table (per-1M input, cache write, cache read,
     output) covering current Claude (Opus/Sonnet/Haiku), Gemini, and
     OpenAI families by prefix match.
   - For Hermes, prefer `actual_cost_usd` then `estimated_cost_usd` from
     `state.db` for the `$` spend total; derive per-bucket cost shares
     (`cache read / write / output`) from Hermes's token counts using the
     bundled weight ratios so the breakdown stays consistent across agents.
   - Unknown models are counted in raw tokens/turns, excluded from
     cost-weighted shares, and surfaced explicitly (e.g., `~$142 (+2
     unpriced models)`).
   - Always label `$` output explicitly as `API list-price equiv` so Max/Pro
     subscription users understand what the number means.
5. **Subagents, windowing, and per-leak coverage:**
   - **Subagents** (Claude `/subagents/*.jsonl`, Hermes rows with
     `parent_session_id IS NOT NULL`) are counted separately from
     top-level sessions (`144 sessions, 123 subagents`) and their turn/cost
     share is shown on the summary line. They ARE included in total spend,
     model mix, and tool-output leaks, but EXCLUDED from `Bloated
     sessions` (`p90 max ctx` / `>100k`) so short subagents do not dilute
     main-session p90.
   - **Repeated file reads** are keyed by `(transcript_id, file_path)` —
     re-reading the same file inside the same context window counts as a
     duplicate; a subagent reading a file in its own fresh context does
     not.
   - **Windowing (`--days N`):** JSONL adapters (`claude`, `agy`) use file
     `mtime` as a fast pre-filter and then filter individual entries by
     timestamp (`>= cutoff`). Hermes filters `messages` by `timestamp >=
     cutoff` and `session_model_usage` by `last_seen >= cutoff` (cumulative
     per-session rows spanning the cutoff are included as-is and noted in
     JSON metadata).
   - **Partial coverage:** Because Hermes `session_model_usage` has no
     per-turn context peak, Hermes is excluded from `Bloated sessions` and
     the report model carries per-leak coverage metadata so the CLI prints
     `(claude, agy; hermes n/a)` instead of fabricating numbers.
6. **JSON contract (`--json`, `"version": 1`):**
   - Emits a full normalized structure (not just the top-5 terminal lines)
     so scripts and Wave 2 before/after diffs do not require a breaking
     `v2`: `version`, `window_days`, `agents[]` (per-agent sessions,
     subagents, turns, tokens, cost_usd, unpriced_models, cost_shares),
     `models[]`, `mcp_servers[]`, `shell_commands[]`, `repeated_reads`,
     `bloated_sessions` (with `covered_agents` / `unavailable_agents`),
     and `top_leaks[]` / `next_actions[]`.
7. **Unused start sources in `audit`:**
   - Only included if computable purely from local files/transcripts in
     milliseconds (never spawning MCP probes). If not cheaply available,
     omit rather than slow down `audit` — `agc scan` remains the deep
     start-source inspector.
8. **README & distribution scope inside Wave 1:**
   - Update `README.md` so the top fold shows `npx agent-gc-cli`, a real
     multi-agent audit output block, and a 3-line explanation; move `agc
     run`, `hooks`, and tray app below the fold.
   - Update `npm/agent-gc-cli/package.json` description/bin and verify
     `npx agent-gc-cli` works end-to-end before publishing a release.

## Output Sketch

```text
agc audit — last 14 days (Claude Code · Antigravity · Hermes)

Agents:
  Claude Code   144 sessions (+123 subagents) · 6,822 turns · cache read 52% · ~$XX
  Antigravity    12 sessions                  ·   190 turns · cache read 68% · ~$XX
  Hermes          8 sessions                  ·    95 turns · cache read 41% · ~$XX

Spend (API list-price equiv): ~$XX  |  Opus 87% · Haiku 7% · Sonnet 6%  |  subagents 18% of turns
Cost share:  cache read 52%  ·  cache write 25%  ·  output 22%

Top token leaks (tool output enters context once, re-read every later turn):
  1. Verbose shell output   4.5M chars (38%) · top: git/sed      ·  9 calls >20k
  2. Fat MCP responses      3.8M chars (31%) · top: mcp:atlassian · 57 calls >20k
  3. Repeated file reads    0.7M chars (31% of Read) · 26 files read 2+×
  4. Bloated sessions       p90 max 143k ctx · 18 sessions >100k (hermes n/a)

Next:
  • Biggest win: trim mcp:atlassian responses (3.2M chars, 26% of all tool output)
  • Run `agc audit --days 30` or `agc audit --json`
```

## Left to the Builder

- Internal Rust module structure (`crates/core/src/audit/` adapters +
  aggregator, `crates/cli/src/audit.rs` renderer) and test fixtures.
- Exact streaming JSONL parsing and whether to parallelize file reads.
- Exact terminal formatting, column alignment, and ANSI color handling
  (respecting `NO_COLOR` and non-TTY).
- Exact mapping of Antigravity `GENERIC` tool-result steps back to their
  preceding `PLANNER_RESPONSE` `tool_calls` (inspecting real `agy`
  transcripts to confirm ordering/linking).
- Exact wording of README sections and launch posts.
