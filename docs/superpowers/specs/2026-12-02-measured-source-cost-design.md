# Measured per-source context cost

Status: approved 2026-12-02.

## Why

`agent-gc scan` shows a measured session-start total (from API usage in the
transcript) but per-source numbers that are estimates, and the estimates are
wrong by 4–10x. A controlled A/B run on 2026-12-02 (`~/.claude-personal`,
headless `claude -p`, second request after `sleep 12` so every MCP server is
connected, baseline stable at 35,046 tokens over 4 runs) measured:

| switched off | measured | agent-gc estimate |
|---|---|---|
| all 92 unused | −3.9k | ~15.8k |
| 11 unused MCP servers | −3.2k | 7.5k |
| 81 unused skills | −0.8k | 8.3k |
| meshy alone | −2.5k | 15–19k |

Causes:
- MCP tool schemas are deferred: at session start only tool names are in
  context, plus each server's instructions block. agent-gc counts full schemas.
- Claude Code's skill listing had 101 skills; agent-gc counted skills that
  never appear in it at ~100 tokens each.
- `chars / 4` undercounts: in both A/B diffs the removed attachment text was
  ~2 characters per token (meshy 4,985 chars → 2.5k; all unused 8,124 → 3.9k).

The numbers are used in public posts and the landing page; they must survive
someone re-measuring them.

## Goal

Each source's tokens come from what Claude Code actually put in context, read
from transcript attachments. Estimates remain only where nothing was observed,
and are labeled as such.

Non-goals: an A/B `verify` command (rejected by owner); token counting via the
API (needs a key and network, costs tokens); changing the measured headline.

Anti-goal: numbers that look precise but are not measured. Anything not
measured is shown as an estimate.

## Approaches

1. **Read transcript attachments (chosen).** Claude Code records per-source
   context in attachments: `mcp_instructions_delta` (`addedNames` +
   `addedBlocks`), `deferred_tools_delta` (`addedLines`, `mcp__<server>__*`;
   `surfacedDefinitions` for tools loaded with full schema),
   `skill_listing` (`names` + `content` lines), `agent_listing_delta`
   (`addedTypes` + `addedLines`). Real, offline, free.
2. Count tokens with the API — needs a key, network and spends tokens.
3. Keep static estimates but make them deferred-aware — still a guess.

## Design

1. **Source of data.** For each installation, the recent main (non-subagent)
   sessions already read for hook output (`RECENT_SESSIONS = 5`). Parse
   attachments over the whole session, not only before the first request, so
   servers that connect late are counted. Per source, use the newest recent
   session in which it appears (project-scoped MCP servers only appear in
   their projects).
2. **Attribution.**
   - MCP server (user scope or plugin): its instructions block + its deferred
     tool lines + its surfaced full definitions. Server name in instructions
     is the display name (`plugin:claude-mem:mcp-search`, `claude.ai X`);
     tool lines use the `tool_name_part` form (`plugin_claude-mem_mcp-search`).
     Match both forms.
   - Skill: its line in `skill_listing.content` (by `names`). A skill absent
     from every observed listing while a listing exists costs 0.
   - Plugin row: its agents' lines + its MCP servers (when not listed as
     separate rows) + hook output (already measured).
   - Hooks, CLAUDE.md: unchanged.
3. **Chars → tokens.** `measured_tokens(chars) = chars / 2.05`, rounded up.
   Constant documented with the A/B data above. Regression test: a fixture
   cut from the 2026-12-02 transcripts (baseline vs all-unused-off vs
   meshy-off); computed cost of meshy within 2.5k ±20%, of the all-unused
   set within 3.9k ±20%.
4. **Fallback.** A source not seen in any recent session keeps an estimate,
   deferred-aware for MCP (tool names + nothing for instructions), and keeps
   `approx = true`; measured sources get `approx = false`. Output shows `≈`
   only for `approx` sources (scan, TUI, app if it renders the field).
5. **Remainder.** `system & other` = measured headline − sum of sources;
   existing `calibrate` stays.

`Depth::Cheap` (session-start hook) reads the same attachments from its
`recent` list; no extra I/O beyond files it already opens.

## Left to the builder

Exact struct names, where the attachment parser lives (`measure.rs` is the
natural home), fixture trimming, and how the fallback picks the tool-name
estimate when a server was never probed.

Already on main, not part of this work: subagent transcripts in `last_used`,
human-readable flag text. They ship with the next release.
