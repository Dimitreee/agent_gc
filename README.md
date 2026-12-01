# Agent GC

[![CI](https://github.com/Dimitreee/agent_gc/actions/workflows/ci.yml/badge.svg)](https://github.com/Dimitreee/agent_gc/actions/workflows/ci.yml) [![Release](https://img.shields.io/github/v/release/Dimitreee/agent_gc)](https://github.com/Dimitreee/agent_gc/releases/latest)

**Documentation:** https://dimitreee.github.io/agent_gc/

Your coding agent pays for everything it loads before you type a word: plugins, skills, MCP tool schemas, hook output, instructions. After a year or two of trying things, that is often 50–70k tokens per session, and a lot of it is stuff you forgot you installed.

Agent GC is a small tray app for macOS and Linux that

- **measures** what a session start really costs, from your agent's own transcripts;
- **shows where it goes**: every plugin, skill, MCP server and hook, heaviest first, with notes like *duplicate*, *not connecting*, *unused 30 days*, *loaded while disabled*;
- lets you **switch any of them off and back on**, or everything unused for 30 days at once — nothing is deleted, every config edit is backed up first. Once you turn on automatic mode, sources unused for 30 days are switched off for you, and each one can be brought back in one step;
- **quietly cleans up** what agents leave behind: old temp dirs, interrupted plugin installs, orphaned MCP server processes, merged worktrees. Everything it removes stays restorable for a while (temp files a day, the rest a week; orphaned processes are paused for an hour first).

Nothing leaves your machine. No telemetry, no network calls. The only processes Agent GC starts are `git` and your own configured MCP servers (to count their tools).

Supported today: **Claude Code** (including several installs via `CLAUDE_CONFIG_DIR`) and **Codex CLI** (`$CODEX_HOME`: start cost from its session rollouts, AGENTS.md, skills, MCP servers switched with Codex's own `enabled` key, orphaned MCP helpers). Cursor and Gemini CLI are next.

**How it works:** [Agent GC: a garbage collector for what coding agents leave behind](https://dimitreee.github.io/agent_gc/how-it-works/) — the collector's model (roots, one mark function, a barrier, generations, a pacer), the restorable quarantine, live mode, and how it is tested.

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

## Repository budget

A repository can say how many tokens a session should cost at start. Put `.agent-gc.toml` at the repository root:

```toml
[budget]
max_start_tokens = 40000
```

Unknown keys are ignored; a missing file means no budget, and a file that does not parse is reported by `agent-gc scan` and otherwise ignored.

The start cost is measured, not estimated: the median of the repository's interactive sessions in the last 7 days (its last 10 when fewer than 3 are recent), per installation, so `~/.claude` and `~/.claude-personal` can differ. It is split into the **repo part** (the repo's `CLAUDE.md`, `.claude/skills`, `.mcp.json`, project hooks) and **your part** (plugins, user skills, MCP servers, user hooks, your own `CLAUDE.md`), which is the measured total minus the repo part, with the heaviest sources named.

Where it shows:

- `agent-gc scan` inside the repository: `repo budget: 52k of 40k (repo 11k, yours 41k: meshy 16k, …)`, one line per installation.
- The tray app (and `scan --json`, as `repo_budgets`): repositories seen in the last 30 days whose budget file says they are over.
- `agent-gc budget repo [path]`: the full breakdown for one repository (exit code 0 even when over).
- Session start, after `agent-gc notify on`: one line in the same notice, every session while over budget: "Sessions in this repo start at 52k tokens (budget 40k): repo 11k, your setup 41k — meshy 16k, claude-mem 7k."

It only informs. It never blocks a session and never switches anything off: plugins and MCP servers belong to the whole machine, and switching one off because one repository is heavy would remove it from every other repository. The repository's own sources are never touched either. The per-installation budget (`agent-gc budget <install> <tokens>`) stays the only automatic lever.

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
agent-gc budget repo     # this repository's start cost against its .agent-gc.toml budget
agent-gc notify on       # opt in: one line at the next session start after an automatic switch-off
agent-gc sched on        # opt in: warn and stop runaway Claude Code agents (asks first; --yes to skip)
agent-gc sched status    # on/off, hooks per installation, the subscription window, stopped agents
agent-gc sched release <id>   # let a stopped agent continue
agent-gc sched off       # remove the hooks and restore your status line
agent-gc toggle claude:~/.claude mcp:global:meshy off
agent-gc toggle claude:~/.claude unused off    # every source not used in 30 days; each can go back on
```

## agent-gc top

Start cost is half the story; the other half is how much a session piles up as it goes. `agent-gc top` is a live view of every running Claude Code session and its subagents:

```
agent-gc top · 3 sessions · 2 agents running                          h service  q quit
SESSION / AGENT                        CTX           +10m STATE   CMP MODEL      AGO
▼ emcd-18      ~/EMCD                 712k ████████  +40k idle      1 opus-5-5    3m
    └ ac9ed17e general-purpose Geo gap 130k ██          — running   0 opus-5-5    1h
    +12 done
▶ emcd-7b      ~/EMCD                  23k ▍           — idle      0 opus-5-5    2h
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

`agent-gc top --json` prints one snapshot of the same tree.

## agent-gc sched

An opt-in scheduler for Claude Code. It watches each agent's tool calls through Claude Code hooks, and warns or stops an agent that is stuck or burning through its budget (the same error again and again, a context that has grown too large, a subscription window nearly used up). It never kills a session: it tells the agent, and for a stop it refuses the next tool calls until the agent has reported back.

Every agent is in one of four states: running (nothing to say), warned (the agent was told to wrap up soon), stopped (new tool calls are refused, except reads, until the stop is lifted), resumed (a stop was lifted and the agent carries on).

A stop is lifted by sending a new message in the session, by `agent-gc sched release <id>` (a prefix of the session id is enough), or by `agent-gc sched off`.

`agent-gc sched on` changes `settings.json` of every Claude Code installation: it adds PreToolUse, PostToolUse and UserPromptSubmit hooks and wraps your status line (which keeps working as before; the wrapper only reads the subscription usage from it). It asks before doing so, and `off` puts your settings back. Running sessions need a restart to pick the change up.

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
