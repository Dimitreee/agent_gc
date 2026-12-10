# Agent GC

[![CI](https://github.com/Dimitreee/agent_gc/actions/workflows/ci.yml/badge.svg)](https://github.com/Dimitreee/agent_gc/actions/workflows/ci.yml) [![Release](https://img.shields.io/github/v/release/Dimitreee/agent_gc)](https://github.com/Dimitreee/agent_gc/releases/latest)

Find where your coding agents actually waste tokens — across **Claude Code**, **Antigravity (`agy`)**, and **Hermes** — switch off unused context sources, and clean up what agents leave behind. Local-only, read-only, zero telemetry.

```sh
npx agent-gc-cli
```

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

- **Zero install:** `npx agent-gc-cli` (or `agc` once installed) reads local transcripts and SQLite state read-only and never spawns subprocesses.
- **Flags:** `--days N` (default 14), `--all`, `--agent claude,agy,hermes`, `--json` (version 1 schema).
- **Interactive screen:** `agc tui`.

**Documentation:** https://dimitreee.github.io/agent_gc/

## Run an agent and leave the place clean

```sh
agc run -- claude -p "fix the failing test"
```

`agc run` runs the agent's command, ends the processes it left running, deletes its temp files, removes the new worktrees with no work in them, and reports on standard error what it found and what it did. In the default mode the exit status is the agent's own unless something could not be removed (then 90) or something could not be checked (then 91, by default only when `CI` is set and not empty); with `--mode strict` the run also fails when the agent left anything at all, so a CI job can act on it; the agent's own output passes through untouched. What it does not look at, it says so: files outside the project, shared stores such as Docker or npm caches, and on macOS the processes started through the system's own programs are found by place and reported rather than ended. Details: [agc run](https://dimitreee.github.io/agent_gc/features/run/).

`agc hooks on` does the same before and after every Claude Code session, however it was started, with nothing asked of the agent. Details: [session hooks](https://dimitreee.github.io/agent_gc/features/session-hooks/).

## On your machine

Your coding agent pays for everything it loads before you type a word: plugins, skills, MCP servers, hook output, instructions. After a year or two of trying things, that is often 50–70k tokens per session, and a lot of it is stuff you forgot you installed.

Agent GC is a small tray app for macOS and Linux that

- **measures** what a session start really costs, from your agent's own transcripts;
- **shows where it goes**: every plugin, skill, MCP server and hook, heaviest first, with notes like *duplicate*, *not connecting*, *unused 30 days*, *loaded while disabled*;
- lets you **switch any of them off and back on**, or everything unused for 30 days at once — nothing is deleted, every config edit is backed up first. Once you turn on automatic mode, sources unused for 30 days are switched off for you, and each one can be brought back in one step;
- **quietly cleans up** what agents leave behind: old temp dirs, interrupted plugin installs, orphaned MCP server processes, merged worktrees, and the build caches (a cargo `target/`, say) of agent sessions that have ended. Everything it removes stays restorable for a while (temp files and build caches a day, the rest a week; orphaned processes are paused for an hour first).

Agent GC looks only at what agents leave behind; for cleaning the rest of a Mac, Mole is a good general cleaner.

Nothing leaves your machine. No telemetry, no network calls of its own. `agc` (audit) reads local transcripts and SQLite databases read-only and never spawns subprocesses. `agc scan` uses cached MCP probe results by default; pass `--probe` to start configured stdio MCP servers to size uncached tool schemas (a repository's `.mcp.json` servers only in folders you trusted in Claude Code; remote servers are never contacted). Opt-in features also run your own status line command (`limits`), `osascript`/`tmux` to type into a session you chose (`top`), and `launchctl`/`systemctl` for the login service (`auto on`).

Supported today: **Claude Code** (including several installs via `CLAUDE_CONFIG_DIR`), **Codex CLI** (`$CODEX_HOME`: start cost from its session rollouts, AGENTS.md, skills, MCP servers switched with Codex's own `enabled` key, orphaned MCP helpers) and **Hermes Agent** (`$HERMES_HOME`: start cost of sessions caught at their first request, `SOUL.md`, skills switched through `skills.disabled`, MCP servers switched with Hermes' own `enabled` key, live sessions in `agc top`). Cursor and Gemini CLI are next.

**How it works:** [Agent GC: a garbage collector for what coding agents leave behind](https://dimitreee.github.io/agent_gc/how-it-works/) — the collector's model (roots, one mark function, a re-check before every action), the restorable quarantine that makes it safe, live mode, how it is tested, and which runtime GC terms it borrows and how loosely.

**Read the write-up on dev.to:** [I wrote a garbage collector for what my coding agents leave behind](https://dev.to/dimitreee/i-wrote-a-garbage-collector-for-what-my-coding-agents-leave-behind-45ak) — the shorter, story-style version.

## Install

```sh
brew install dimitreee/tap/agent-gc                 # CLI, macOS and Linux
brew install --cask dimitreee/tap/agent-gc-app      # menu bar app, macOS
npm i -g agent-gc-cli                               # or try once: npx agent-gc-cli
curl -fsSL https://raw.githubusercontent.com/Dimitreee/agent_gc/main/install.sh | sh
```

The command is `agc` (`agc top`, `agc scan`, `agc run -- claude`); every way of installing gives you it. `agent-gc` is its full name and does the same, and settings that Agent GC writes for Claude Code always name `agent-gc`.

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

## What it won't do without asking

- **Nothing is removed or switched off** until you confirm automatic mode once (**Clean automatically** in the app or the TUI, `agc clean --yes` or `agc auto on`). `agc run` removes without that confirmation, and only what the run you started with it left behind; so do session hooks once you switch them on with `agc hooks on`, and only what that session left.
- **Everything is reversible**: removed items stay restorable for a while (temp files and build caches a day, the rest a week), and a switched-off source can be switched back on at any time.
- **It never ends an agent session**, never touches agent memory and never deletes a config.

The full rules, what is cleaned and when: [Automatic cleaning](https://dimitreee.github.io/agent_gc/features/cleaning/).

## Documentation

`agc --help` lists every command; `agc <command> --help` explains one.

**https://dimitreee.github.io/agent_gc/**

- [agc audit](https://dimitreee.github.io/agent_gc/features/audit/) — multi-agent token-waste audit across Claude Code, Antigravity (`agy`), and Hermes
- [agc run](https://dimitreee.github.io/agent_gc/features/run/) — run an agent, end and delete what it left behind, report it with an exit status for CI
- [Quick start](https://dimitreee.github.io/agent_gc/quick-start/) — install, see your own start cost, switch something off, in five minutes
- [Start cost & context sources](https://dimitreee.github.io/agent_gc/features/start-cost/) — what the notes mean, switching off and back on, per-installation budget
- [Repository budget](https://dimitreee.github.io/agent_gc/features/repo-budget/) — `.agent-gc.toml`: how many tokens a session in this repo should cost
- [agc top](https://dimitreee.github.io/agent_gc/features/top/) — live view of running Claude Code sessions and subagents, what each holds on disk in build caches, plan limits per session, why a stalled session is stuck
- [Session hooks](https://dimitreee.github.io/agent_gc/features/session-hooks/) — the same cleanup before and after every Claude Code session; what you started yourself is kept
- [agc sched](https://dimitreee.github.io/agent_gc/features/sched/) — warn and stop stuck or runaway agents
- [CLI reference](https://dimitreee.github.io/agent_gc/cli/) — every command and flag
- [How it works](https://dimitreee.github.io/agent_gc/how-it-works/) — the collector's design, safety argument and evaluation

The site's source is in [`site/`](site/).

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
