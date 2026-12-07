---
title: "Session hooks"
description: "Clean up before and after every Claude Code session, however it was started, with one switch and nothing asked of the agent."
---

`agent-gc hooks on` makes every Claude Code session start and end on a clean place. Agent GC takes a note of what exists when a session starts. When Claude Code exits, it ends the processes the session left, deletes its temp files and quarantines the new worktrees with no work in them. It does not depend on how the session was started: from a terminal and from scripts it is tested; from an editor or the desktop app it should work the same way (one Claude Code process per session) but has not been verified. The agent is asked nothing and never sees it.

```sh
agent-gc hooks on      # asks first; --yes skips the question
agent-gc hooks status  # hooks per installation, live watches, the last 5 results
agent-gc hooks off     # removes the hooks; sessions already watched still finish
```

`on` adds a SessionStart and a SessionEnd hook to Claude Code's `settings.json` (backed up first). Running sessions need a restart to pick it up.

## What is cleaned

The same rules as [agent-gc run](/agent_gc/features/run/): processes the session started are ended, its temp files are deleted, new empty worktrees are quarantined (restorable with `agent-gc restore`). A worktree is only touched where the session worked in it.

A new worktree is left, and reported with why, when:

- nothing shows this session made it: no process of the session was seen working in it;
- a kept process is working in it: something kept (see below) still runs inside it.

## What is kept, and reported

- Processes started with `AGENT_GC_KEEP=1`.
- A tmux or screen session the Claude session started, and what runs in it.
- GUI apps the session opened, and their helper processes.
- Commands you typed yourself with `!` in Claude Code, and what they started.

Automation browsers are not kept: a headless one, one with remote debugging, or one driven by Playwright or Puppeteer is ended.

What you start with `!` is found in the session's transcript, matched by its command line, kept, and reported. To keep anything else, start it with `AGENT_GC_KEEP=1`.

On `/clear` and `/resume` the session does not end, so only part of the cleanup happens then; the rest waits for the real exit.

A Claude Code started from inside a session (in a kept tmux, a terminal or an editor the session opened, or `claude -p` run by the agent) is watched on its own. While it runs, the outer session's cleanup leaves it and what it started alone.

## Limits

- macOS hides the environment of its own system programs, so `AGENT_GC_KEEP` and Agent GC's marker cannot be read for them. One started during the session in the project or its temp dir is found by place and reported, never ended.
- The macOS `mktemp` ignores `TMPDIR`, so the files it makes cannot be attributed to a session.
- MCP servers are found only through the process tree.
- A Claude Code started inside `agent-gc run` is not watched on its own: the run cleans after it.
- `!` commands are recognised by their words; one with quoted arguments containing spaces may not be. Use `AGENT_GC_KEEP=1` for that.

Whatever cannot be checked is named in the result, not silently skipped.

## Relation to `run` and `auto`

[agent-gc run](/agent_gc/features/run/) wraps one command and gives CI an exit status; the hooks cover sessions you start any other way. [Automatic cleaning](/agent_gc/features/cleaning/) stays on as the backstop and leaves what a live watch is handling to the watch.

See the results with `agent-gc log --action sessions` or `agent-gc hooks status`.
