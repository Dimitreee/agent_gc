# Heap analyzer: what is in a session's context

Status: design, approach A + B (2026-12-02). Revised the same day: the
priority is understanding **one session's context now**, and in **raw
form**: what actually got in, not token accounting.

## Why

`agent-gc top` shows one number per session (`CTX 542k`). When a session
swells there is no way to see *what* it is holding, short of reading a
multi-megabyte JSONL by hand. The second use is debugging configuration:
what a session started in a given folder loads before the first message.

The person's words: "the main thing is that I understand the heap now";
"raw form is fine, tokens don't matter, what matters is what gets in".

The model is a browser debugger's heap snapshot read as a list of objects
you can open: every entry of the context in order, each one expandable to
its raw text.

## What a spike on real transcripts showed (2026-12-02)

A throwaway script over three real transcripts (153k, 950k, 79k):

- **chars/4 explains about half.** Summing the transcript left ≈78k of 153k
  and ≈616k of 950k unexplained.
- **The base dominates.** The first request after a compaction was already
  56–92k: system prompt, tools, MCP, CLAUDE.md, memory, skills, compact
  summary. None of the base except the summary is in the transcript.
- **Growth is measurable exactly.** Next request's context − this request's
  context − this request's `output_tokens` = what was added in between; in
  89 % of the growth exactly one entry was added, so its size is exact.
- **Images** in `Read` results are base64 in the JSONL; read as text they
  gave 16M instead of 950k. They are entries of their own.
- **Thinking** text is mostly not stored (signatures only).

## Goals

1. **Now, raw** (phase 1, the point of this work): for one session, the
   context as it stands, in order, as a list of entries:
   - **Base**: what loads before the first message, each source with its
     raw text where agent-gc can read it (CLAUDE.md files, memory, skill
     listing, MCP tool names and descriptions from the probe cache, hook
     output in the transcript, the compact summary). What cannot be read
     (Claude Code's own system prompt and built-in tool schemas) is one
     entry saying so, with its size = first exact total − what was read.
   - **Conversation since the last compaction**: each entry in order, one
     line (`turn · kind · label`), expandable to its raw text: the person's
     message, a `system-reminder`, a tool call with its input, a tool
     result, an image (shown as `[image 1280×720 from Read shot.png]`), a
     subagent result.
   - Sizes stay secondary: a dim column, exact where the delta method gives
     it, `≈` otherwise. Sorting by size is a key, not the default.
2. **Find things in it**: filter by kind and by text (`/schema.json` finds
   every entry that contains it), jump between big entries.
3. **Config view** for a folder: what a new session there loads (raw), with
   where each source comes from, and what is present but not loaded and why.
4. Both as a command (`agent-gc heap`, text, `--raw`, `--json`) and as a
   screen in `top` (`H`).

Phase 2 (after phase 1 ships; kept here so the core is built for it):
combined heap of all live sessions and history over a period (see the end).

## Non-goals (this version)

- Acting on it: no compact, no disabling. Read only.
- The desktop app (it can read `heap --json` later).
- Exact tokenization of single entries beyond the delta method.
- Codex sessions; subagents' own transcripts (their *result* in the parent
  is an entry).
- Reconstructing Claude Code's system prompt.

## Anti-goals

- Presenting a guess as exact: exact numbers come from `usage`, everything
  else carries `≈`; the unreadable part of the base says it is unreadable.
- Writing anywhere or any network access. The raw text goes only to the
  person's own terminal (or stdout they redirect); nothing is cached in
  phase 1.
- Making `top` slower: analysis runs off the UI thread, only on `H`.
- Starting MCP servers to show their tools.

## Approaches considered

- **A. A screen in `top`.** Right where the 542k is seen; cramped.
- **B. `agent-gc heap` command.** Simplest, scriptable, pipeable to a pager.
- **C. A panel in the Tauri app.** Closest to a browser debugger; costliest.

Picked **A + B**: one analyzer in core, rendered by a command and by a
`top` screen.

## What the transcript gives

- Each main-thread assistant line has `message.usage`; input +
  cache_creation + cache_read is the **exact** context of that request.
  One API reply may span several lines with the same `message.id`; use one.
- A compaction writes a `system` line with subtype `compact_boundary`,
  then a `user` line with `isCompactSummary: true`.
- Content blocks: `text`, `thinking`, `tool_use` (`name`, `input`, `id`),
  `tool_result` (`tool_use_id`, `content` string or blocks incl. images),
  `image`; `system-reminder` text inside user messages. `isSidechain` lines
  are subagents' and not in the parent's context.

## Design

### Core: `agent_gc_core::heap`

```text
heap/
  mod.rs        Heap, Entry, Turn; analyze(transcript, base) -> Heap
  parse.rs      streaming JSONL walk from the last compaction
  classify.rs   block -> Kind + label
  base.rs       session/folder -> base entries (raw text + origin), not-loaded list
```

**Entry** = `{ id, kind, label, turn, at, raw, size, size_exact, origin }`.

- `raw`: the text as it entered context. For a tool result, its text
  blocks; for a tool call, the input JSON pretty-printed; images become a
  placeholder with size and source; stored in memory only while the view is
  open.
- `label`: path for Read/Edit/Write, first 60 chars of a Bash command,
  pattern for Grep/Glob, URL for WebFetch, description for Task/Agent, MCP
  as `mcp:<server>/<tool>`, first words for text.
- `origin`: for a tool result, the call that produced it (turn, tool, label);
  for a base entry, the file and key that brought it in.

**Kinds**: `base:*` (system-unreadable, mcp:<server>, claude_md, memory,
skills, hook), `compact_summary`, `user`, `injected` (system-reminder),
`assistant`, `tool_call`, `tool_result`, `subagent_result`, `image`.

**Sizes.** Per reply pair, `added = ctx[n+1] − ctx[n] − output[n]`. If one
entry arrived in between, its size is `added`, exact. If several, `added` is
split in proportion to `estimate_tokens(raw)` and marked `≈`. Images:
`added` when alone, else ≈1.6k. Base sources: `estimate_tokens(raw)`; the
unreadable base entry is first exact total − readable base − first message,
floored at 0.

**Timeline**: one `Turn` per reply `{ index, at, ctx_exact, added, entries }`;
"jumps" = turns by `added`.

**Cost**: one streaming pass; parse only non-sidechain lines; restart at
each compaction line. Target: 50 MB transcript in < 1 s (release).

### Base and config: `base.rs`

Built from `sources_with(.., Depth::Cheap)` and `repo_sources` with
`McpApproval::read`, extended to return raw text and origin per source, and
skipped sources with a reason (disabled plugin, untrusted repo `.mcp.json`,
skill override off). New function; existing callers unchanged. MCP tools
come from the probe cache only; an unprobed server shows `tools unknown
(never probed)`. Hook output is taken from the transcript where present.

### Command: `agent-gc heap`

```text
agent-gc heap [<session>]               the list: one line per entry
agent-gc heap [<session>] --raw         every entry with its raw text, in order
agent-gc heap [<session>] --show <id>   one entry raw
agent-gc heap [<session>] --grep <text> entries containing text
agent-gc heap [<session>] --jumps       biggest turns with their entries
agent-gc heap --config [<path>]         what a new session in the folder loads
... --json                              all of it as data
```

- `<session>`: name as in `top`, id prefix, or pid. Default: most recently
  active session in the current directory; none → error listing names.
- Header: `emcd-91 · ctx 542,118 exact · compacted 14:02 · base 92k`.
- `--raw` is meant for `| less`; each entry starts with a ruled header line
  (`── #37 turn 12 · tool_result Read src/huge.json · 60,214 exact ──`).
- Registered in `args.rs` `COMMANDS`; docs `site/.../features/heap.md`, `cli.md`.

### `top`: `H`

- `H` on a session (or its subagent row) opens a full-width overlay;
  analysis on a worker thread with a running-command line meanwhile.
- **List** (default): base entries, then the conversation in order; each
  line `#id turn kind label` and a dim size. `enter` opens the entry's raw
  text in a scrollable pane (`esc` back); `/` filters by text in raw;
  `f` cycles a kind filter; `s` toggles order ↔ by size; `n`/`N` next/prev
  big entry (≥ 5k).
- `tab` switches to **Jumps** and **Config**. `r` re-analyzes, `esc` closes.

## Phase 2: combined and history (not in this version)

- `heap --all`: every live session, entries keyed by `(kind, label)`;
  repeats across sessions (same file read in 3 sessions, same MCP server
  loaded in 5).
- `heap --days N`: all transcripts in the period, whole (across
  compactions), peak per session, by folder, by day, repeats; a 0600 cache
  in the data dir keyed by path + length + mtime.
- In `top`: `H` on the header line.

## Testing

- Fixture transcripts for: each block kind, sidechain skipping, restart at
  a compaction, one-reply-many-lines dedup, exact vs split sizes, images in
  tool results, raw text of each kind.
- Base: fixtures per source kind and per not-loaded reason.
- CLI: arg checks, list and `--raw` snapshots at width 100, `--json` shape.
- `top`: render tests for list, raw pane, filter; `H` does not block the UI.
- Performance: generated 50 MB transcript (ignored test, run by hand).

## Left to the builder

- Column widths and truncation (follow `log` and `top`).
- Field names in JSON (snake_case, like `top --json`).
- Raw pane wrapping and scroll keys (follow the transcript tail pane).

## Found while planning (2026-12-02)

- Claude Code writes `attachment` lines into the transcript with much of the
  base in raw form: `instructions` (CLAUDE.md files with content),
  `nested_memory`, `skill_listing`, `agent_listing_delta`,
  `deferred_tools_delta`, `mcp_instructions_delta`, `session_context`, plus
  hook output and file-change notices. The base is read from these (latest of
  each, over the whole file); configuration adds MCP servers and the
  not-loaded list. Attachment types not sent to the model (`environment`,
  `prompt_snapshot`, …) are counted and named in a footer, not hidden silently.
- The MCP probe cache keeps only a tool count and schema size, not tool
  names: an MCP entry shows its config and tool count; names appear only when
  the transcript carries them (`deferred_tools_delta`).
- Image placeholders show media type and byte size, not pixel dimensions.

## Calls made without asking (check these)

1. The list is in context order; sorting by size is a key, not the default.
2. Sizes: exact when one entry arrived between two replies, otherwise
   split ≈; images ≈1.6k when not alone.
3. Claude Code's own system prompt and tool schemas are one "unreadable"
   entry sized by the exact first total minus what was read.
4. MCP tools come only from the probe cache; nothing is started.
5. Default session: most recently active in the current directory.
6. Only after the last compaction; earlier history is the summary entry.
7. Combined heap and history moved to phase 2.
