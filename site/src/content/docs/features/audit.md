---
title: "agc audit"
description: "Find where your coding agents waste tokens across Claude Code, Antigravity (agy) and Hermes — read-only, local-only, no install needed."
---

```sh
npx agent-gc-cli          # zero-install
agc                       # default command once installed
agc audit --days 30       # custom lookback window
```

`agc audit` reads local transcripts and databases from **Claude Code**, **Antigravity (`agy`)**, and **Hermes** and shows where tokens are actually going — not just total spend, but which tools, MCP servers, repeated file reads, and bloated sessions are driving it.

```text
agc audit — last 14 days (Claude Code · Antigravity · Hermes)

Agents:
  Claude Code   144 sessions (+123 subagents) ·  6,822 turns · cache read 52% · ~$412
  Antigravity    12 sessions                  ·    190 turns · cache read 68% · ~$14.20
  Hermes          8 sessions                  ·     95 turns · cache read 41% · ~$3.80

Spend (API list-price equiv): ~$430  |  Opus 87% · Sonnet 7% · Haiku 6%  |  subagents 18% of turns
Cost share:  cache read 52%  ·  cache write 25%  ·  output 22%  ·  input 1%

Top token leaks (tool output enters context once, re-read every later turn):
  1. Verbose shell output   4.5M chars (38%) · top: git · 9 calls >20k
  2. Fat MCP responses      3.8M chars (31%) · top: mcp:atlassian · 57 calls >20k
  3. Repeated file reads    0.7M chars ( 6%) · 26 files read 2+× (31% of Read)
  4. Bloated sessions       p90 max 143k ctx · 18 sessions >100k (hermes n/a)

Next:
  • Biggest win: trim mcp:atlassian responses (3.2M chars, 26% of tool output)
  • Run `agc audit --days 30`, `agc audit --json`, or `agc scan` for start sources
```

## How to read the numbers

- **Cost share (not raw token share).** In raw tokens, `cache read` is almost always 90–98%, which hides output and cache-write spend. `Cost share` weights each bucket by API list prices (for Anthropic: input 1×, cache write 1.25×, cache read 0.1×, output 5×) so you see where your budget or plan quota actually goes.
- **API list-price equiv (`~$X`).** Calculated locally from a bundled offline price table (Claude, Gemini, OpenAI families). For Hermes, Agent GC prefers `actual_cost_usd` and `estimated_cost_usd` stored in `state.db`. Unknown models are never silently priced at `$0`: they are counted in tokens and labeled `unpriced` (`n/a` for cost share).
- **Subagent isolation.** Subagent transcripts (Claude `/subagents/*.jsonl`, Hermes child sessions) are counted separately (`+123 subagents`), included in total spend and tool leaks, and **excluded** from `Bloated sessions` p90 so short subagent runs do not dilute main-session context peaks. A subagent reading a file in its own fresh context is not flagged as a duplicate read.
- **Honest coverage.** Hermes stores cumulative per-session usage without per-turn context peaks, so `Bloated sessions` explicitly marks `(hermes n/a)` instead of guessing.

## Options

| Flag | Meaning |
|---|---|
| `--days N` | Lookback window in days (default: `14`; `0` for all history) |
| `--all` | Include all available history |
| `--agent list` | Comma-separated filter: `claude`, `agy`, `hermes` |
| `--json` | Emit the versioned machine-readable report (`"version": 1`) |
| `--no-color` | Disable ANSI colors (also respects `NO_COLOR` and non-TTY stdout) |

All flags work on bare `agc` as well (`agc --days 30`, `agc --json`).

## Privacy and speed

`agc audit` is strictly local-only and read-only:

- Never spawns subprocesses (no MCP probing, no `git`, no `ps`).
- Opens Hermes `state.db` with `SQLITE_OPEN_READ_ONLY` and a 500 ms busy timeout.
- Skips files older than `--days N` by `mtime` before opening, and ignores malformed JSONL lines or older SQLite schemas without failing.
