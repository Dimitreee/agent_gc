---
title: "Quick start"
description: "Install Agent GC, run an agent through it, see your own start cost, and switch off what you don't use — in five minutes."
---

## 1. Install

```sh
brew install dimitreee/tap/agent-gc
```

No Homebrew? `npm i -g agent-gc-cli`. To try it without installing, `npx agent-gc-cli scan` — but the steps below need a permanent install. All options: [Install](/agent_gc/install/).

## 2. Run an agent and leave the place clean

Put `agent-gc run --` in front of the command that starts your agent:

```sh
agent-gc run -- claude -p "fix the failing test"
```

The agent runs as usual. When it exits, Agent GC ends the processes the run left running, deletes its temp files, removes the new worktrees with no work in them, and prints on standard error what it found and what it did:

```
agent-gc run 7c3f992b: clean
checked: processes (by marker), temp files, worktrees, build caches
not checked: files outside the project, shared stores (Docker, uv, npm)
```

Commits, branches and files in the project are never touched. To only look, add `--mode report`; to make a job fail when the agent left anything, `--mode strict`. In CI, `--report agent-gc.json` writes the same report for a machine. [agent-gc run](/agent_gc/features/run/)

For the sessions you start yourself, `agent-gc hooks on` does the same before and after every Claude Code session, without a wrapper. [Session hooks](/agent_gc/features/session-hooks/)

The rest of this page is about your own machine.

## 3. See your receipt

```sh
agent-gc scan
```

```
~/.claude — 68k tokens at session start
  [on ] ≈   39k  system & other
  [on ]      9k  superpowers-ccg@superpowers-ccg-marketplace  duplicate
  [on ]      3k  claude-mem@thedotmack
  [on ]      2k  meshy  unused 30 days
  [on ]      2k  serena  unused 30 days

0 items to clean, 0 B
```

- The first line is what every new session costs before you type anything, measured from your agent's own transcripts.
- Each line below is one context source — a plugin, skill, MCP server or hook — heaviest first, with notes like *unused 30 days* or *duplicate*. [What the notes mean](/agent_gc/features/start-cost/#see-where-it-goes).
- The last line is what Agent GC could clean up: old temp dirs, interrupted plugin installs, orphaned processes, merged worktrees, build caches of sessions that have ended.

Nothing has been changed yet. `scan` only looks.

## 4. Switch something off

The easiest way is the terminal screen:

```sh
agent-gc
```

Arrows move, space switches a source off or on, `o` switches off everything unused for 30 days (after asking), `q` quits. The next session starts without it.

Changed your mind? Switch it back on the same way (space again), or from the shell:

```sh
agent-gc toggle claude:~/.claude mcp:global:meshy on
```

`agent-gc scan --json` lists the installation and source ids.

## 5. Let it run on its own (optional)

```sh
agent-gc auto on
```

This is the one-time confirmation for automatic mode: Agent GC then cleans up in the background as agents come and go and switches off sources unused for 30 days — always reversibly. [What it will and won't do](/agent_gc/features/cleaning/).

Whatever automatic mode cleaned or switched off is listed by `restore`:

```sh
agent-gc restore         # what can be put back
agent-gc restore <id>    # put one back
```

`agent-gc notify on` adds one line at the next session start when something was switched off.
