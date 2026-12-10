---
title: "Quick start"
description: "Run a zero-install token-waste audit in two seconds, inspect your start cost, and switch off unused sources."
---

## 1. Run a token audit (no install needed)

```sh
npx agent-gc-cli
```

In about two seconds, Agent GC scans local logs from **Claude Code**, **Antigravity (`agy`)**, and **Hermes** and prints where your tokens actually leaked over the last 14 days: fat MCP responses, verbose shell output, repeated file reads, and bloated sessions. Nothing is modified and no subprocesses are started. [agc audit](/agent_gc/features/audit/)

## 2. Install the CLI

To use `agc` across commands (`scan`, `tui`, `toggle`, `run`, `hooks`, `auto`), install it permanently:

```sh
brew install dimitreee/tap/agent-gc
```

No Homebrew? `npm i -g agent-gc-cli`. All options: [Install](/agent_gc/install/).

## 3. See your start-cost receipt

```sh
agc scan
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

Nothing has been changed yet. `scan` only looks and uses cached MCP probe data by default (pass `--probe` to size uncached stdio servers).

## 4. Switch something off

The easiest way is the terminal screen:

```sh
agc tui
```

Arrows move, space switches a source off or on, `o` switches off everything unused for 30 days (after asking), `q` quits. The next session starts without it.

Changed your mind? Switch it back on the same way (space again), or from the shell:

```sh
agc toggle claude:~/.claude mcp:global:meshy on
```

`agc scan --json` lists the installation and source ids.

## 5. Run an agent and leave the place clean (optional)

Put `agc run --` in front of the command that starts your agent:

```sh
agc run -- claude -p "fix the failing test"
```

When the agent exits, Agent GC ends the processes the run left running, deletes its temp files, removes empty worktrees, and prints what it found on standard error. [agc run](/agent_gc/features/run/)

For sessions you start yourself, `agc hooks on` does the same before and after every Claude Code session without a wrapper. [Session hooks](/agent_gc/features/session-hooks/)

## 6. Let it run on its own (optional)

```sh
agc auto on
```

This is the one-time confirmation for automatic mode: Agent GC then cleans up in the background as agents come and go and switches off sources unused for 30 days — always reversibly. [What it will and won't do](/agent_gc/features/cleaning/).

Whatever automatic mode cleaned or switched off is listed by `restore`:

```sh
agc restore         # what can be put back
agc restore <id>    # put one back
```

`agc notify on` adds one line at the next session start when something was switched off.
