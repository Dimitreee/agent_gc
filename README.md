# Agent GC

[![CI](https://github.com/Dimitreee/agent_gc/actions/workflows/ci.yml/badge.svg)](https://github.com/Dimitreee/agent_gc/actions/workflows/ci.yml) [![Release](https://img.shields.io/github/v/release/Dimitreee/agent_gc)](https://github.com/Dimitreee/agent_gc/releases/latest)

Your coding agent pays for everything it loads before you type a word: plugins, skills, MCP tool schemas, hook output, instructions. After a year or two of trying things, that is often 50–70k tokens per session, and a lot of it is stuff you forgot you installed.

Agent GC is a small tray app for macOS and Linux that

- **measures** what a session start really costs, from your agent's own transcripts;
- **shows where it goes**: every plugin, skill, MCP server and hook, heaviest first, with notes like *duplicate*, *not connecting*, *unused 30 days*, *loaded while disabled*;
- lets you **switch any of them off and back on**, or everything unused for 30 days at once — nothing is deleted, every config edit is backed up first. Once you turn on automatic mode, sources unused for 30 days are switched off for you, and each one can be brought back in one step;
- **quietly cleans up** what agents leave behind: old temp dirs, interrupted plugin installs, orphaned MCP server processes, merged worktrees. Everything it removes stays restorable for a while (temp files a day, the rest a week; orphaned processes are paused for an hour first).

Nothing leaves your machine. No telemetry, no network calls. The only processes Agent GC starts are `git` and your own configured MCP servers (to count their tools).

Supported today: **Claude Code** (including several installs via `CLAUDE_CONFIG_DIR`) and **Codex CLI** (`$CODEX_HOME`: start cost from its session rollouts, AGENTS.md, skills, MCP servers switched with Codex's own `enabled` key, orphaned MCP helpers). Cursor and Gemini CLI are next.

**How it works:** [Agent GC: a garbage collector for what coding agents leave behind](docs/how-it-works.md) — the collector's model (roots, one mark function, a barrier, generations, a pacer), the restorable quarantine, live mode, and how it is tested.

**Read the write-up on dev.to:** [I wrote a garbage collector for what my coding agents leave behind](https://dev.to/dimitreee/i-wrote-a-garbage-collector-for-what-my-coding-agents-leave-behind-45ak) — the shorter, story-style version.

## Install

```sh
brew install dimitreee/tap/agent-gc                 # CLI, macOS and Linux
brew install --cask dimitreee/tap/agent-gc-app      # menu bar app, macOS
npx agent-gc-cli                                    # or: npm i -g agent-gc-cli
curl -fsSL https://raw.githubusercontent.com/Dimitreee/agent_gc/main/install.sh | sh
```

Or download the latest build straight from CI:

| | |
|---|---|
| **macOS** (Apple Silicon and Intel) | [AgentGC-mac.dmg](https://github.com/Dimitreee/agent_gc/releases/latest/download/AgentGC-mac.dmg) |
| **Linux** AppImage | [AgentGC-linux.AppImage](https://github.com/Dimitreee/agent_gc/releases/latest/download/AgentGC-linux.AppImage) |
| **Linux** .deb | [AgentGC-linux.deb](https://github.com/Dimitreee/agent_gc/releases/latest/download/AgentGC-linux.deb) |
| **CLI** only, macOS | [agent-gc-cli-macos.tar.gz](https://github.com/Dimitreee/agent_gc/releases/latest/download/agent-gc-cli-macos.tar.gz) |
| **CLI** only, Linux x86_64 | [agent-gc-cli-linux-x86_64.tar.gz](https://github.com/Dimitreee/agent_gc/releases/latest/download/agent-gc-cli-linux-x86_64.tar.gz) |

Every green build of `main` is published as a release; checksums are in `SHA256SUMS`.

**macOS says the app can't be opened**: the build is not signed with an Apple Developer ID yet. Right-click the app → Open, or run `xattr -dr com.apple.quarantine "/Applications/Agent GC.app"`.

**Linux**: the tray icon needs `libayatana-appindicator3-1` (pulled in by the `.deb`).

## What it will and won't do on its own

On first launch it only shows what it *could* clean. Nothing is removed or switched off until you confirm automatic cleaning once: **Clean automatically** in the app or the TUI, `agent-gc clean --yes` or `agent-gc auto on`. That one-time confirmation is what this README calls **automatic mode**; it covers both lists below. After that, every hour it removes only:

| What | When |
|---|---|
| Agent temp session dirs | untouched for 3 days, no live agent could own them, no unmerged worktree inside |
| Interrupted plugin installs (`temp_git_*`) | older than a day |
| Plugin versions no install points at | untouched for 7 days |
| Transcripts | older than your agent's own `cleanupPeriodDays` |
| Orphaned helper processes | parent agent gone, and it was the agent's child, part of a configured MCP server's process tree (`npx`/`uvx` launchers included), or runs a configured MCP command |
| Worktrees | clean and fully merged into the default branch |

From then on it also switches off context sources. Context sources (plugins, skills, MCP servers) are switched off automatically only after the user has turned automatic mode on, only when unused, only between sessions, and always reversibly. Concretely: unused for 30 days (and first seen at least 30 days ago), nothing running, and hooks are excluded. The app and the TUI list what was switched off with **Bring back**, `agent-gc scan` prints it with restore ids, and a source you bring back is never taken again. An optional start-up budget (`agent-gc budget`) takes only the heaviest unused ones. A one-line notice at the next session start is opt-in (`agent-gc notify on`). Switching off sources needs its own confirmation for users who confirmed automatic mode before this version: the app, the TUI and `agent-gc scan` ask once (`agent-gc auto switch-off on`).

It never kills an agent session (idle ones get an **End** button), never touches agent memory, and never deletes a config.

## CLI

`agent-gc` with no arguments opens the same screen in the terminal (arrows move, space switches, `o` switches off everything unused for 30 days after asking, tab changes installation, `c` cleans, `q` quits).

```sh
agent-gc scan            # cost, top sources, cleanable items
agent-gc scan --json
agent-gc clean --dry-run
agent-gc restore         # what can be put back; agent-gc restore <id>
agent-gc auto on         # clean in the background, live: a login service (LaunchAgent / systemd)
agent-gc auto off
agent-gc budget claude:~/.claude 40000   # start-up budget: switch off only the heaviest unused sources until it fits; `off` removes it
agent-gc notify on       # opt in: one line at the next session start after an automatic switch-off
agent-gc limits on       # opt in: record the plan's 5-hour and 7-day limits for `top`; off / status
agent-gc toggle claude:~/.claude mcp:global:meshy off
agent-gc toggle claude:~/.claude unused off    # every source not used in 30 days; each can go back on
```

## agent-gc top

Start cost is half the story; the other half is how much a session piles up as it goes. `agent-gc top` is a live view of every running Claude Code session and its subagents:

```
agent-gc top · 3 sessions · 2 agents running                                             h service  q quit
~/.claude  5h 42% resets 17:00 · 7d 18% resets Thu · other ~8%
~/.claude-personal  limits unknown: run agent-gc limits on · %u = share of usage, last 5h
SESSION / AGENT                        CTX               5h   +10m STATE   CMP MODEL      AGO WAITING ON
▼ emcd-18      ~/EMCD                 712k ████████    ~12%   +40k busy      1 opus-5-5    4m subagent a95598f5 (general-purpose): last write 10s ago
    └ a95598f5 general-purpose Geo gap 130k ██                   — running   0 opus-5-5   10s
    +12 done
▶ emcd-7b      ~/EMCD                  23k ▍            ~1%      — idle      0 opus-5-5    2h
▼ personal-46  ~/Personal             415k ██████▌      31%u     — busy      0 opus-5-5    8m Bash: cargo test --workspace (8m) · child cargo <1% CPU, may be waiting for input
```

- **CTX** is the context the last model reply carried (input + cache read + cache write tokens): yellow from 150k, red from 300k or after a compaction (`top_warn_tokens` / `top_alert_tokens` in the settings). **+10m** is how much it grew in the last 10 minutes, **CMP** how many times it was compacted (`…` while still counting).
- Subagents hang under the session that started them; finished ones fold into one `+N done` line. Background sessions (`sdk-cli`, e.g. memory plugins' observers) are hidden until you press `h`. A session that exits stays grey for a minute.
- It reads session files, the process list and transcripts: the ends of them while it runs, plus one full pass per transcript in the background to count compactions. To find and drive terminals it runs `ps`, `tmux` and `osascript` (each call is cut off after 10 s). It never ends a session.
- Rows marked `≈` come from an older Claude Code without session files: the match to a transcript is a guess, so they are view-only (`enter` works, `s` and `c` don't).

Keys: `↑↓` move, `←/→` fold and unfold, `enter` jumps to the session's tmux pane or iTerm2 tab (on a subagent it shows the last 30 events of its transcript), `s` types a line into the session (on a subagent, into the session that owns it), `c` sends `/compact`, `q` quits.

Typing into a session:

- Only when the session is `idle` and not in the middle of a tool call (and its transcript was found, so that can be checked). A session waiting for a permission answer is never typed into, so a stray `1` can't approve anything.
- Only when Claude Code is in the foreground of its terminal: a session suspended with `ctrl+z` or sent to the background is refused, since the keys would go to the shell.
- Whatever you had half-typed there survives: `top` parks it behind a `.` in Claude Code's prompt stash (`ctrl+s`), sends the line, and removes the `.` once Claude Code has put the draft back (a second after a message; after `/compact` once the session is idle again). If `/compact` doesn't bring the session back to idle within 10 minutes, the `.` stays at the cursor in your draft. The stash holds one draft, so a draft you stashed yourself in that session is overwritten. If the stash key is rebound or vim mode is on, `top` refuses instead.
- A line must start with a letter or digit (any alphabet) or one of `" ' ( [ { < «`: `/` opens slash commands (`c` is the one exception, for `/compact`), and characters like `!`, `#` or `?` switch Claude Code's input mode or open a menu. A line whose last word starts with `@` is refused too, since Enter would pick a file from the completion list instead of sending.
- tmux and iTerm2 only. The first time, macOS asks whether your terminal may control iTerm2 (Automation); if you said no, turn it on in System Settings → Privacy & Security → Automation. For sessions in other terminals `top` shows the tty and the folder. The tmux path is implemented and unit-tested but has not been tried against a live tmux yet (iTerm2 has).

`agent-gc top --json` prints one snapshot as `{ "limits": [...], "sessions": [...] }`: one entry per account (install ids, the two windows, whether the numbers are fresh, the closed sessions' share), and the same tree with each session's `share_5h` (`{"Estimated": 12.3}` or `{"Relative": 31.0}`) and `stall` (the diagnosis by kind, plus `"text"`: the line shown in WAITING ON). It takes one process sample, so child CPU shows as unknown there. Account ids are never printed.

### Limits

On a subscription what runs out is the plan's 5-hour and 7-day limits, not dollars. Claude Code knows how much of each is used, but tells only its status line command, so `agent-gc limits on` installs one:

```sh
agent-gc limits on       # every Claude Code install: status line that shows `5h 42% · 7d 18%` and records the numbers
agent-gc limits status   # per install: installed or not, whether your own status line is wrapped, age of the last numbers
agent-gc limits off      # puts back exactly the status line that was there (or none)
```

- `on` edits each install's `settings.json` (a backup is made first). If you already have a status line, it is kept: agent-gc runs it and appends its own numbers to its output. Only the first line of your command's output is kept (a multi-line status line shows its first line). Its output is shown whatever its exit status. Your command gets up to 5 s; if it is cut off, the last line it printed in the same session is shown instead (never another session's), and `limits status` says `your status line timed out 3m ago` until it next completes. `off` restores it.
- Your status line's `padding` is kept while ours is on. If `AGENT_GC_DATA_DIR` is set when you run `limits on`, the installed command carries `--data-dir <that folder>`, since Claude Code runs the status line without your shell's environment.
- The status line writes the latest numbers to agent-gc's data folder, one file per install. Nothing goes over the network: the numbers are the ones Claude Code passes to its status line.
- Numbers from several sessions of one install are merged per window: the highest usage within the current block wins, and a session that reports nothing never erases them.
- Installs signed in to the same account share one line in `top`; different accounts have separate limits and separate lines. The account id is read from Claude Code's `.claude.json` only to group installs, and is never shown, logged or stored.
- The header shows, per account, how much of each window is used (rounded down, as in the status line) and when it resets (`5h 42% resets 17:00` local time, `7d 18% resets Thu`). When no 5-hour block has started yet the header says `5h not started · 7d 22% resets Thu`, and the column shows the share of usage (`31%u`, as without numbers). Numbers older than 15 minutes, or past their reset, count as unknown. The numbers and the closed sessions are read in the background (closed transcripts at most every 30 s), so `top` opens at once; until the first read finishes the header says `limits: loading` and the 5h column shows `—`.

The **5h** column is each session's share of its account's 5-hour window, and it is an estimate (`~12%`). Anthropic does not publish how plan usage is counted, so each assistant message is weighted by the ratios of the public API prices:

```
input + 1.25 × cache write + 0.1 × cache read + 5 × output   (tokens)
```

The weights of all transcripts (sessions and their subagents, open or closed) since the current 5-hour block started are summed per session, and the window's used percentage is split in proportion. Subagents count toward the session that started them; sessions that are no longer running are summed into `other ~8%` in the header. This assumes the account is used only from Claude Code on this machine: usage from claude.ai, the desktop app or another computer on the same account would be attributed to the local sessions. Background sessions hidden from the list (until you press `h`) still count: their share is part of the totals, so the visible rows may add up to less than the window's used percentage. A transcript is read back at most 16 MB from its end, so a very large session whose last 5 hours span more than that is undercounted.

Without fresh numbers the header says `limits unknown: run agent-gc limits on` when there are none at all, or `limits stale (last numbers 20m old)` when the status line has not run in the last 15 minutes or the window has reset since; the column then shows `31%u`: the session's share of all local usage in the last 5 hours, by the same weights. It says how the sessions compare, not how much of the plan is left. The 7-day window is shown in the header only.

### Stalled sessions

A session is stalled when it is `busy` and its own transcript has not been written for 2 minutes (`top_stall_secs` in the settings). For a stalled session the **WAITING ON** column says what it is waiting on; the first line that applies wins:

- `subagent a95598f5 (general-purpose): last write 10s ago`: a subagent of this session is still working (its own last write). `no writes yet` instead of the time: it started but has not written anything. `, also stalled: …` follows when the subagent itself has been silent past the threshold, with what that subagent is waiting on (a pending tool call, or `no local activity`).
- `hook running: <command>` / `MCP <name> busy`: a child process of Claude Code that runs one of your configured hook commands (directly or as `sh -c <command>`) is using CPU, or an MCP server is using CPU while no tool call is pending or the pending call is to that server.
- `Bash: cargo test --workspace (8m)`: a tool call has no result yet: the tool, the start of its main input (the command, file path or URL) and how long ago it was made. When the call started child processes, the busiest one follows: `· child cargo 97% CPU`. `<1% CPU` means it is barely running; `CPU ?` means it has been sampled only once so far (CPU needs two samples, 2 s apart). `, may be waiting for input` is added when the child has stayed below 1% CPU for over a minute: often a command waiting on a prompt nobody can see.
- `child sh running (started after last write, 1m) · <1% CPU`: no tool call is pending, but a process under Claude Code (other than an MCP server) started after the session's last write, so something local is still going on. agent-gc's own status line runs (`agent-gc statusline --install …`, started by Claude Code every 30 s when `limits` is on) and the commands they wrap are ignored.
- `waiting on model/API, no local activity (6m)`: none of the above. This is an inference by elimination: no process has started under Claude Code since the last write and no hook or MCP server is busy, so the session is presumably waiting on the model or the API (a long reply, a retry). Claude Code does not record API retries, so `top` cannot see them directly.

On narrower terminals WAITING ON takes the place of MODEL, then of CMP; when even that does not fit, the column is hidden and the selected session's diagnosis appears in the status line at the bottom. Diagnosis only: `top` never interrupts or ends a stalled session or its processes; `enter` takes you there.

## Build

```sh
cd app && npm ci && npm run build && cd ..
cargo test --workspace
cd app && npm run tauri dev
```

## Adding an agent

Each agent is one module implementing the `Agent` trait in [`crates/core/src/agent.rs`](crates/core/src/agent.rs): find its installs, measure start cost, list context sources, switch them, list its garbage. See `crates/core/src/claude/` for the reference implementation.

## License

MIT
