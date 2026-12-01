# Agent GC

Your coding agent pays for everything it loads before you type a word: plugins, skills, MCP tool schemas, hook output, instructions. After a year or two of trying things, that is often 50–70k tokens per session, and a lot of it is stuff you forgot you installed.

Agent GC is a small tray app for macOS and Linux that

- **measures** what a session start really costs, from your agent's own transcripts;
- **shows where it goes**: every plugin, skill, MCP server and hook, heaviest first, with notes like *duplicate*, *not connecting*, *unused 30 days*, *loaded while disabled*;
- lets you **switch any of them off and back on** — nothing is deleted, every config edit is backed up first;
- **quietly cleans up** what agents leave behind: old temp dirs, interrupted plugin installs, orphaned MCP server processes, merged worktrees. Anything outside temp goes to the Trash.

Nothing leaves your machine. No telemetry, no network calls. The only processes Agent GC starts are `git` and your own configured MCP servers (to count their tools).

Supported today: **Claude Code** (including several installs via `CLAUDE_CONFIG_DIR`). Codex, Cursor and Gemini CLI are next.

## Install

Download the `.dmg`, `.AppImage` or `.deb` from [Releases](../../releases).

**macOS says the app can't be opened**: the build is not signed with an Apple Developer ID yet. Right-click the app → Open, or run `xattr -dr com.apple.quarantine "/Applications/Agent GC.app"`.

**Linux**: the tray icon needs `libayatana-appindicator3-1` (pulled in by the `.deb`).

## What it will and won't do on its own

On first launch it only shows what it *could* clean. Nothing is removed until you press **Clean automatically** once. After that, every hour it removes only:

| What | When |
|---|---|
| Agent temp session dirs | untouched for 3 days, no live agent could own them, no unmerged worktree inside |
| Interrupted plugin installs (`temp_git_*`) | older than a day |
| Plugin versions no install points at | untouched for 7 days |
| Transcripts | older than your agent's own `cleanupPeriodDays` |
| Orphaned helper processes | parent agent gone, and it was the agent's child or matches a configured MCP command exactly |
| Worktrees | clean and fully merged into the default branch |

It never kills an agent session (idle ones get an **End** button), never touches agent memory, and never deletes a config.

## CLI

```sh
agent-gc scan            # cost, top sources, cleanable items
agent-gc scan --json
agent-gc clean --dry-run
agent-gc toggle claude:~/.claude mcp:global:meshy off
```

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
