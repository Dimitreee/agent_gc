# agent-gc top: limit share and stall diagnosis

Date: 2026-12-01 · Status: approved · Builds on: [agent-gc top](2026-12-01-agent-top-design.md)

## Why

The user runs several Claude Code sessions on a Claude Team subscription. Two things hurt:

1. **Limits.** Dollars are notional on a subscription; what runs out is the plan's 5-hour and 7-day limits. Nothing shows which session is eating them.
2. **Stalls.** A session sits in `busy`, the token counter is frozen, there is no output, and it is unclear what is happening in the background.

Data from the user's machine (two installs, 14 days, 632 transcripts, ~9,200 tool calls):

- Literal loops are rare: 1 run of 3+ identical consecutive tool calls, 3 streaks of 3+ consecutive failing tool results. A "same action repeated" detector would almost never fire. The real problem is stalls, not loops.
- Usage is dominated by context re-reads: ~5.6 billion cache-read tokens vs ~115 million cache-write and ~33 million output tokens. Every turn of a 700k-context session re-reads 700k tokens, so a bloated session is both worse and more expensive.
- Claude Code passes the plan limits to its status line command: `rate_limits.five_hour.used_percentage`, `rate_limits.five_hour.resets_at` (Unix seconds), the same for `seven_day`. Hooks do not receive them. Neither install has a status line configured today.
- Claude Code does not write API retries into transcripts; only final API errors appear (6 in 14 days).
- The two installs (`~/.claude`, `~/.claude-personal`) are signed in to **different accounts in different organizations**, so they have separate plan limits.

## Goals

1. **Limit share in `top`.** Header shows the plan windows per account (`~/.claude  5h 42% resets 17:00 · 7d 18% resets Thu`, one line per account). Each session row shows its estimated share of its own account's 5-hour window (`~12%`).
2. **`agent-gc limits on|off|status`.** Opt-in: installs a status line in Claude Code that shows `5h 42% · 7d 18%` inside the session and records the latest `rate_limits` snapshot to agent-gc's data dir. `off` restores the previous setting.
3. **Fallback without the status line.** `top` shows each session's share of recent usage across all sessions (`31% of usage, last 5h`) and a header hint `limits unknown: run agent-gc limits on`.
4. **Stall diagnosis.** For a `busy` session with no transcript write for at least 2 minutes, a one-line diagnosis of what it is waiting on (see below), shown in a `WAITING ON` column and in `top --json`.

## Non-goals

- Any action on a stalled session (interrupt, kill a child process). Diagnosis only; the user acts by focusing the session (`enter`).
- Dollar cost.
- Loop detection by repeated identical actions (the data shows it would not fire).
- Exact per-session limit accounting (Anthropic does not publish the weights).
- Codex.

## Anti-goals

- Presenting the per-session split as exact. It is labelled an estimate everywhere (`~12%`, README explains the weights).
- Breaking the user's own status line. If one is configured when `limits on` runs, it is wrapped, not replaced (see below); `limits off` puts back exactly what was there, from the backup.
- Network calls. agent-gc still makes none; the numbers come from Claude Code's own status line input.
- A diagnosis that guesses without saying so. "waiting on model/API" is an inference by elimination and says so (`no local activity`).
- Emoji or non-English text in the UI.

## Approaches

1. **A + B (chosen).** A: agent-gc's own opt-in status line records the server's limit numbers; `top` splits the 5-hour percentage across sessions by weighted tokens. B: without it, `top` shows relative shares only.
2. B alone. Rejected as the main path: it cannot answer "how much is left".
3. Hooks. Rejected: no hook receives `rate_limits`.

## Part 1: Limits

### Status line command

`agent-gc statusline` (hidden subcommand, run by Claude Code):

- Reads the status line JSON from stdin (bounded: at most 1 MB; malformed input prints nothing and exits 0).
- If `rate_limits` is present, writes `<data_dir>/limits/<install-id-slug>.json` atomically (one file per install, so two accounts never overwrite each other): `{ "at": <now>, "session_id": ..., "five_hour": {"used_percentage", "resets_at"}, "seven_day": {...} }`. Writes are skipped if the same values were written less than 10 s ago (the status line runs often).
- Prints one line: `5h 42% · 7d 18%` (omits a window that is absent). If a wrapped user command exists (below), runs it with the same stdin and prints its output followed by ` · 5h 42% · 7d 18%`.
- Never fails the status line: any error prints what it can and exits 0. agent-gc's own work stays under 50 ms. A wrapped user command gets up to 5 s (a safety net only; user status lines that read git or usage data can be slow); if it is cut off, its last good output is reused and `limits status` reports it (builder-check call). (Final review: the wrapped command's first stdout line is used whenever it is not empty, whatever its exit status; the last good line is cached per `session_id` and reused only after a timeout, so one session never shows another's line; `limits status` reports a timeout until the command next completes.)

### `agent-gc limits on|off|status`

- `on`: for each Claude install (same discovery as the rest of agent-gc), edit `<config_dir>/settings.json` via the existing `config_edit::edit_json` (backup first) to set `statusLine` to `{"type": "command", "command": "<abs path to agent-gc> statusline --install <install-id>", "refreshInterval": 30}`. If a `statusLine` already exists and is not ours, store it in agent-gc's settings (`wrapped_status_line[install_id]`) and run it from inside `agent-gc statusline`.
- `off`: restore the previous `statusLine` (or remove the key if there was none), per install.
- `status`: per install, whether ours is installed, whether a user command is wrapped, and the age of `limits.json`.
- Same path rules as `notify on` (absolute path that survives upgrades; refuse when run through `npx` without a permanent install).

### Accounts

Installs are grouped by account: `oauthAccount.accountUuid` from the install's global config (`~/.claude.json` for `~/.claude`, `<config_dir>/.claude.json` otherwise), read for that one key only and never shown or logged. Installs with the same account share one snapshot (the newest) and one split; unknown accounts are treated as separate. Shares are always computed within one account. (Builder-check call: the user's two installs are different accounts.)

### Per-session share (estimate)

- Weighted tokens of one assistant message = `input + 1.25 * cache_creation + 0.1 * cache_read + 5 * output` (ratios of the public API prices; documented as an approximation of how plan usage is counted).
- Window = the plan's current 5-hour block, `five_hour.resets_at - 5h` .. now, when a fresh snapshot exists; the last 5 hours otherwise (fallback). (Builder-check call: a rolling window would mis-attribute usage right after a reset.) For every transcript (sessions and subagents, live or closed) with writes in the window, sum the weights of its messages with timestamps in the window. Subagent weight is added to its parent session.
- Session share of the 5-hour window = `five_hour.used_percentage * session_weight / total_weight`. Proportional assignment is correct for this user: they use each account only from Claude Code on this machine (user decision). The README states the assumption: usage from claude.ai, the desktop app or another machine on the same account would be attributed to local sessions. Closed sessions are summed into one `other sessions` line in the header (`other ~9%`).
- If `limits.json` is missing, older than 15 minutes, or past its `resets_at`, the fallback applies: rows show `share` = `session_weight / total_weight` as `31% of usage`, and the header shows the hint.
- Implementation note: in the table the relative share renders as `31%u` (the 5h column is too narrow for `31% of usage`), and each account's header line carries the legend `%u = share of usage, last 5h`. When a snapshot exists but is not fresh, the header says `limits stale (last numbers 20m old)` instead of the hint; the hint is kept for when there is no snapshot at all.
- The 7-day window is shown in the header only (per-session 7-day split would need a full scan of a week of transcripts on every start; not worth it).

### Reading token history

The incremental transcript reader already keeps a short `history` of context size. It gains a per-message weighted-token log for the last 5 hours (timestamp, weight), filled from the tail on first open (the adaptive tail window is extended back to 5 hours of timestamps or the 16 MB cap, whichever comes first) and from appended lines afterwards. Closed transcripts touched in the last 5 hours are read once per `top` start, tail only, and cached.

## Part 2: Stall diagnosis

A session is **stalled** when its status is `busy` and its own transcript has not been written for at least 2 minutes (threshold in agent-gc settings, `top_stall_secs`, default 120). Subagent activity does not clear the stall: from the user's seat the session looks frozen either way, and "waiting on a subagent that wrote 10 s ago" is exactly the answer they need. (Builder-check call.)

For a stalled session, the diagnosis is the first of these that applies (order is a builder-check call: specific causes before the generic "tool running"):

0. **Waiting on a subagent** comes first when the pending `tool_use` is an `Agent`/`Task` call or a subagent of this session is unfinished (rule 2 below).
0. **Hook or MCP busy** comes next when a child process running a configured hook command or MCP server is using CPU (rule 3 below).
1. **Tool running.** The transcript ends with a `tool_use` without its result: `Bash: cargo test --workspace (8m)` — tool name, the first 60 characters of its main input (`command` for Bash, `file_path` for edits, `url` for fetches, the tool name alone otherwise), and time since the call. If the claude process has child processes started after that call, add the busiest one: `· child cargo 0% CPU` / `· child node 97% CPU`. 0% CPU for over a minute adds `idle child: may be waiting for input`.
2. **Waiting on a subagent.** A subagent of this session is not finished: `subagent a95598f5 (general-purpose): last write 10s ago`. If every running subagent is itself stalled, say so and apply the same diagnosis to the most recent one (one level deep).
3. **Waiting on hooks or MCP.** A child process of claude that runs a configured hook command or MCP server is using CPU: `hook running: <command first 40 chars>` / `MCP <name> busy`.
4. **No local activity.** None of the above: `waiting on model/API, no local activity (6m)`.

Child processes come from the existing process table (`procs.rs`), filtered to descendants of the session's claude pid; CPU % needs two samples, which `top`'s 2-second refresh provides (the first frame shows `CPU ?`). Long-lived MCP servers started with the session are excluded from rule 1 (they predate the tool call).

Display:

```
SESSION / AGENT          CTX            5h     STATE   AGO   WAITING ON
emcd-18     ~/EMCD       713k ######## ~12%   busy    4m    subagent a95598f5 (general-purpose): last write 10s ago
personal-46 ~/Personal   415k ######   ~8%    busy    8m    Bash: cargo test --workspace (8m) · child cargo 0% CPU, may be waiting for input
personal-42 ~/Personal   601k ######## ~21%   busy    6m    waiting on model/API, no local activity (6m)
```

On narrow terminals `WAITING ON` replaces `MODEL` and `CMP` first; below that width the diagnosis moves to the status line when the row is selected.

## What changes in code

- `crates/core`: a `limits` module (status line snapshot read/write, share computation); the transcript reader gains the weighted-token log; a `stall` module (diagnosis from row + process descendants + config'd hook/MCP commands); `Settings` gains `top_stall_secs` and `wrapped_status_line`.
- `crates/cli`: `statusline` and `limits on|off|status` commands; `top` header and the two new columns; `top --json` gains `limits` (header numbers, `estimated: true`) and per-row `share_5h`, `stall`.
- README: limits (what is measured, that the split is an estimate, how to turn it off), stall diagnosis (what each line means, that "waiting on model/API" is an inference).

## Tests

- Status line: stdin samples with and without `rate_limits`, malformed and oversized input, wrapped command output joined, wrapped command killed past the budget, `limits.json` written atomically and debounced.
- `limits on/off` round trip on a fixture install with and without an existing `statusLine`, backups made, `off` restores byte-identical JSON values.
- Share: fixture transcripts with known usage → expected weights and split; stale/missing snapshot → fallback; subagent weight added to its parent; closed sessions summed as `other`.
- Stall: each diagnosis rule from fixture rows plus a fake process table (child after the tool call, child before it, CPU 0/97, hook command, MCP command), the 2-minute threshold, subagent recursion depth 1.
- No real Claude Code, iTerm, tmux, or HOME in tests.

## Left to the builder

- File and module names inside `top/`.
- Exact column widths and truncation.
- How the 5-hour weighted log is stored (ring buffer or vector with pruning).
