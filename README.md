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
agent-gc sched on        # opt in: warn and stop runaway Claude Code agents (asks first; --yes to skip)
agent-gc sched status    # on/off, hooks per installation, the subscription window, stopped agents
agent-gc sched release <id>   # let a stopped agent continue
agent-gc sched off       # remove the hooks and restore your status line
agent-gc toggle claude:~/.claude mcp:global:meshy off
agent-gc toggle claude:~/.claude unused off    # every source not used in 30 days; each can go back on
```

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
