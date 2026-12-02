# Heap analyzer: what fills a session's context

Status: design, approved approach A + B (2026-12-02).

## Why

`agent-gc top` shows one number per session (`CTX 542k`, `+10m`). When a
session swells there is no way to see *what* it is holding or *when* it got
there, short of reading a multi-megabyte JSONL by hand. The second use is
debugging configuration: what a session started in a given folder loads
before the first message, and why each piece is there (or is not).

The model is a browser debugger's heap snapshot: a **Summary** grouped by
kind, the biggest **items** with what **retains** them (the tool call that
produced them, its turn and time), a **Comparison** between two moments, and
the **startup** part (system, tools, instructions) as its own root.

## Goals

- For one session: where its current context went, by kind and by item,
  in under a second for a typical transcript, without starting anything.
- A timeline of the exact context size per model reply, with the items that
  arrived in each jump (`turn 37 +60k ← Read src/huge.json`).
- A comparison: what was added since a moment (`--since 10m`).
- For a folder: the configuration a new session there loads, each source
  with its size and where it comes from, plus what is present but not loaded
  and why.
- Both as a command (`agent-gc heap`, text and `--json`) and as a screen in
  `top` (`H` on the selected session).

## Non-goals (this version)

- Acting on what it finds: no compact, no disabling, no ignore lists. Read
  only. (`top` already has `c` and `K`.)
- The desktop app. It can read `heap --json` later.
- Exact tokenization. Sizes of single items are estimates.
- Codex sessions; subagents' own heaps (a subagent's *result* in the parent
  is an item; its own transcript is not analyzed).
- Anything before the last compaction beyond one "compact summary" item.

## Anti-goals

- Presenting an estimate as exact. Every estimated number carries `≈`;
  only the per-reply totals from `usage` are exact.
- Leaking content: the output carries labels (tool, path, command, first
  words), never the payloads.
- Making `top` slower: the analysis runs off the UI thread and only when `H`
  is pressed.
- Writing anywhere, or any network access.

## Approaches considered

- **A. A screen in `top`.** Right where the 542k is seen; cramped.
- **B. `agent-gc heap` command.** Simplest, scriptable, diffable; static.
- **C. A panel in the Tauri app.** Closest to a browser debugger; costliest,
  and away from where the problem is noticed.

Picked **A + B**: one analyzer in core, rendered by a command and by a `top`
screen. C stays possible on top of `--json`.

## What the transcript gives (facts the design rests on)

- Each main-thread assistant line has `message.usage`; input +
  cache_creation + cache_read is the **exact** context of that request
  (`measure::start_cost` and `top/transcript.rs` already use this).
- A compaction writes a `system` line with a `compact…` subtype, then a
  `user` line with `isCompactSummary: true` (`transcript.rs:is_compaction`).
- Content blocks: `text`, `thinking`, `tool_use` (`name`, `input`, `id`),
  `tool_result` (`tool_use_id`, `content` string or blocks, may include
  images), plus `system-reminder` text injected into user messages (hook
  output, file change notices). `isSidechain: true` lines belong to
  subagents and are not part of the parent's context.
- The system prompt and tool definitions are not in the transcript. Their
  size is what `sources` (installation) and `repo_sources` (repository)
  already estimate and calibrate against the measured start cost.

## Design

### Core: `agent_gc_core::heap`

```text
heap/
  mod.rs        Heap, Group, Item, Turn types; analyze(transcript, startup) -> Heap
  parse.rs      streaming JSONL walk from the last compaction
  classify.rs   block -> Kind + label
  config.rs     folder -> ConfigView (sources with origin, and not-loaded reasons)
```

**Kinds** (the "constructors"), in this order on screen:

| Kind | What | Label |
|---|---|---|
| `startup` | system prompt, tool schemas, MCP tools, skills, CLAUDE.md, memory | source name (from `sources` / `repo_sources`) |
| `compact_summary` | the summary that replaced older history | `compacted at 14:02` |
| `tool_result:<Tool>` | one group per tool; MCP tools grouped per server (`mcp:github`) | tool input digest: path for Read/Edit/Write, first 60 chars of a Bash command, pattern for Grep/Glob, URL for WebFetch, description for Task |
| `tool_input` | large `tool_use` inputs (Write/Edit payloads, long prompts to Task) | same digest |
| `subagent_result` | `Task`/`Agent` results | agent type + description |
| `injected` | `system-reminder` blocks, hook output, attachments | first line |
| `user` | the person's messages | first words |
| `assistant` | assistant text | first words |
| `thinking` | thinking blocks (marked "may not be resent") | — |
| `image` | image blocks | source tool or "pasted" |
| `unattributed` | exact total − everything above (≥ 0, else 0) | — |

**Item** = `{ kind, label, tokens_est, turn, at, retainer }` where
`retainer` is the `tool_use` that produced it (`tool`, digest, `id`). Item
text is measured and dropped; only sizes and labels are kept.

**Sizing.** Each item: `tokens::estimate_tokens` on its text (images: a fixed
1.6k each, the documented typical cost; my call). The startup root comes
from the installation's calibrated sources for that session's install plus
`repo_sources` for its cwd. Then **calibration**: the last exact total `T`
minus startup is distributed over the transcript items in proportion to
their raw estimates when the raw sum is within ±40 % of it; otherwise raw
estimates are shown and the gap goes to `unattributed`. The view always
shows `exact T` and `≈` for the rest.

**Timeline.** One `Turn` per main-thread assistant reply after the last
compaction: `{ index, at, ctx_exact, delta, added: [item ids] }`, where
`added` is the items between the previous reply and this one. The
"jumps" list is the turns sorted by `delta`.

**Comparison** (`--since <dur|time>`): the items with `at` after the moment,
grouped by kind, and the exact delta between the last reply before the
moment and the latest reply.

**Cost.** One streaming pass over the file (`BufReader`, lines parsed with
`serde_json::Value` only when they are not sidechain); the pass starts
fresh at each compaction line, so memory is bounded by items after it.
Target: 50 MB transcript in < 1 s release build. Transcript chosen by
session id, like `top` does.

### Config view: `heap --config [<path>]`

For the folder (default: current directory), per Claude Code install:

```text
~/.claude → session in ~/Personal/agent-gc starts with ≈41k
  loaded
    system & tools (calibrated)       ≈14.2k
    mcp github      user .claude.json             ≈21.0k
    CLAUDE.md       ~/.claude/CLAUDE.md            ≈1.1k
    CLAUDE.md       repo ./CLAUDE.md               ≈2.3k
    skill brainstorming  plugin superpowers        ≈0.3k
    hook SessionStart  ~/.claude/settings.json     ≈1.9k (last output)
  not loaded
    mcp figma       .mcp.json — repo not trusted (hasTrustDialogAccepted)
    plugin foo      disabled in settings.json enabledPlugins
    skill bar       skillOverrides: off
```

Built from `sources_with(.., Depth::Cheap)` (cached MCP probes only; an
unprobed server shows `?`, my call: no process is started by a viewer) plus
`repo_sources` with `McpApproval::read`. Each source gets an **origin**:
the file and key that brought it in; sources the code currently drops
silently (disabled, unapproved, overridden) are returned with a reason
instead. This is the one change outside the new module: `sources` /
`repo_sources` return skipped entries with a reason alongside the loaded
ones (behind a new function so existing callers are unchanged).

### Command: `agent-gc heap`

```text
agent-gc heap [<session>] [--since <dur>] [--items N] [--json]
agent-gc heap --config [<path>] [--json]
```

- `<session>`: the name `top` shows (`emcd-91`), a session id prefix, or a
  pid. Default: the most recently active session whose cwd is the current
  directory; none → error listing `agent-gc top --json` names.
- Output (text): header (`emcd-91 · exact 542k after turn 212 · last
  compacted 14:02 · ≈ means estimated`), Summary table (kind, ≈tokens, %,
  count, biggest item), top N items (default 15) with retainer and turn,
  top 5 jumps from the timeline. `--since` replaces Summary with the
  comparison. Wraps to terminal width like `log`.
- `--json`: the full `Heap` (all items, all turns) / `ConfigView`.
- Long reads show the existing progress line (`progress::while_running`).
- Registered in `args.rs` `COMMANDS` with its help text and per-command
  options; docs: `site/src/content/docs/features/heap.md` and `cli.md`.

### `top`: `H` heap screen

- `H` on a session (or a subagent row: its session) opens an overlay like
  the transcript tail: analysis on a worker thread, `analyzing…` meanwhile
  (a running command line, as in PR #30).
- Three tabs, `tab` cycles: **Summary** (groups; `enter`/`→` expands to its
  items sorted by size, `←` folds), **Timeline** (jumps, newest first, with
  their items), **Config** (the config view for the session's cwd and
  install). `r` re-analyzes, `esc` closes. Sort and filter keys work as in
  the main list where they make sense (`/` filters items by label).
- Uses full width; the bar column from the main screen shows each group's
  share.

## Testing

- Fixture transcripts (JSONL built in tests, as `transcript.rs` does) for:
  classification of each block kind, sidechain skipping, restart at a
  compaction, calibration within and outside the ±40 % band, timeline
  deltas, `--since`.
- Config view fixtures reuse `sources.rs` / `repo_sources.rs` fixtures and
  add one per not-loaded reason.
- CLI: arg checks, text output snapshot at width 100, `--json` shape.
- `top`: render tests for the three tabs on `TestBackend`, and that `H` does
  not block the UI thread (worker + channel, as focus/kill do).
- Performance check on a generated 50 MB transcript (ignored test, run by
  hand).

## Left to the builder

- Exact column widths and truncation in the text and `top` views (follow
  `log` and `top` conventions).
- How the worker result is cached between `r` presses.
- Naming of the JSON fields (snake_case, consistent with `top --json`).

## Calls made without asking (check these)

1. Images count a fixed ≈1.6k each.
2. Calibration only when the raw estimate is within ±40 % of the exact
   remainder; otherwise raw numbers plus `unattributed`.
3. The config view never starts MCP servers; unprobed ones show `?`.
4. Default session for `heap` without arguments: the most recently active
   one in the current directory.
5. Nothing before the last compaction is itemized.
