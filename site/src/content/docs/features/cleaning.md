---
title: "Automatic cleaning"
description: "What Agent GC removes and switches off on its own, and what it never touches."
---


This page is about cleaning in the background, on a machine where agents come and go. To clean up after one run of an agent, in CI or by hand, see [agent-gc run](/agent_gc/features/run/); after every Claude Code session, [session hooks](/agent_gc/features/session-hooks/). Background cleaning stays on as their backstop and leaves alone what a live session watch is handling.

On first launch it only shows what it *could* clean. Nothing is removed or switched off until you confirm automatic cleaning once: **Clean automatically** in the app or the TUI, `agent-gc clean --yes` or `agent-gc auto on`. That one-time confirmation is what these docs call **automatic mode**; it covers both lists below. After that it collects as things happen — an agent exiting, files settling, an object reaching its age — and at least daily; it removes only:

| What | When |
|---|---|
| Agent temp session dirs | untouched for 3 days, no live agent could own them, no unmerged worktree inside |
| Interrupted plugin installs (`temp_git_*`) | older than a day |
| Plugin versions no install points at | untouched for 7 days |
| Transcripts | older than your agent's own `cleanupPeriodDays` |
| Orphaned helper processes | parent agent gone, and it was the agent's child, part of a configured MCP server's process tree (`npx`/`uvx` launchers included), or runs a configured MCP command |
| Worktrees | clean, fully merged into the default branch, and untouched for 3 days with no live session inside (ignored files such as `.env` go to the graveyard with it) |
| Build caches of agent sessions | every session that made the cache has ended, and no live process works in the directory it sits in (see below) |

From then on it also switches off context sources. Context sources (plugins, skills, MCP servers) are switched off automatically only after the user has turned automatic mode on, only when unused, only between sessions, and always reversibly. Concretely: unused for 30 days (and first seen at least 30 days ago), nothing running, and hooks are excluded. The app and the TUI list what was switched off with **Bring back**, `agent-gc scan` prints it with restore ids, and a source you bring back is never taken again. An optional start-up budget (`agent-gc budget`) takes only the heaviest unused ones. A one-line notice at the next session start is opt-in (`agent-gc notify on`). Switching off sources needs its own confirmation for users who confirmed automatic mode before this version: the app, the TUI and `agent-gc scan` ask once (`agent-gc auto switch-off on`).

## Build caches

An agent that builds a Rust project leaves a `target/` of several gigabytes in every worktree it touched. Agent GC does not guess from a directory's age whether it is still needed; it works from who made it:

- **What counts.** A directory that holds a `CACHEDIR.TAG` file, the standard mark tools (cargo, pytest, ruff and others) put on a cache that can be rebuilt. The name does not matter: a `target-limits/` or a shared `CARGO_TARGET_DIR` in a session's temp directory is found the same way. `node_modules` and `.next` carry no such mark and are not touched; a Python virtual environment is never touched, even when its tool marks it (uv does).
- **Before and after.** A session's start and every directory it worked in come from its transcript. A cache in those directories that was created while the session was at work (after its first line and no later than five minutes after its last) is the session's; one that was there before, or was made after the session went quiet, is not, and is never taken. A cache several sessions built in lives until the last of them ends.
- **When.** Once every session that made the cache has ended, and nobody is in its worktree (no process has its working directory there, yours included, and no live session is there), it goes to the graveyard for 24 hours and is then deleted. The graveyard may hold a tenth of the free disk space: when caches would take more, the oldest of them are deleted sooner, before anything that cannot be rebuilt. If Agent GC cannot tell which session a running Claude Code process belongs to, it keeps every cache.
- **Coming back.** When a session that made the cache runs again (`--resume`), or any session starts in that worktree, Agent GC puts the cache back within seconds, as long as it is still in the graveyard. If a build got there first and a new cache already stands in its place, the old one is left to expire. `agent-gc restore` brings one back by hand.
- **Only agents' own places are automatic.** That is a linked git worktree and a session's own temp directory. A cache anywhere else (a repository's main checkout, a submodule, a directory outside any repository) is shown by `agent-gc scan` and never collected automatically: that is where you build yourself.
- **Told first.** Nothing is collected until `agent-gc scan`, `agent-gc clean` or `agent-gc auto on`, run in a terminal, has printed a one-time line about it (with how many caches and how much space, when there are any). Output that goes to a pipe or a script does not count.

Not covered yet: Codex and Hermes sessions, caches made only inside a subagent's own directory, and caches whose session transcript is already gone. Those are left alone.

It never kills an agent session (idle ones get an **End** button), never touches agent memory, and never deletes a config.

