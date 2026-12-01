---
title: "CLI reference"
description: "Every agent-gc command and flag."
---

`agent-gc` with no arguments opens the same screen as the app, in the terminal: arrows move, space switches, `o` switches off everything unused for 30 days after asking, tab changes installation, `c` cleans, `q` quits.

Installation ids look like `claude:~/.claude`; `agent-gc scan --json` lists them, and the ids of every source.

## agent-gc scan

```sh
agent-gc scan            # cost, top sources, cleanable items
agent-gc scan --json
```

Start cost per installation, the heaviest sources with notes, what could be cleaned, what was switched off automatically (with restore ids) and, inside a repository with a budget file, its repo budget line. Changes nothing.

## agent-gc clean

```sh
agent-gc clean --dry-run   # what would be removed
agent-gc clean --yes       # clean now, and confirm automatic mode
```

Without `--yes` it refuses until automatic mode has been confirmed once. Everything removed stays restorable for a while. See [Automatic cleaning](/agent_gc/features/cleaning/).

## agent-gc restore

```sh
agent-gc restore         # what can be put back
agent-gc restore <id>    # put one back
```

## agent-gc auto

```sh
agent-gc auto on                # clean in the background, live: a login service (LaunchAgent / systemd)
agent-gc auto off
agent-gc auto status
agent-gc auto switch-off on     # also switch off sources unused for 30 days
```

`agent-gc auto switch-off on` is the separate confirmation for switching off sources, needed once by users who confirmed automatic mode before that feature existed.

## agent-gc toggle

```sh
agent-gc toggle claude:~/.claude mcp:global:meshy off
agent-gc toggle claude:~/.claude unused off    # every source not used in 30 days; each can go back on
```

`on` switches a source back on.

## agent-gc budget

```sh
agent-gc budget claude:~/.claude 40000   # start-up budget: switch off only the heaviest unused sources until it fits
agent-gc budget claude:~/.claude off     # remove it
agent-gc budget repo [path]              # this repository's start cost against its .agent-gc.toml budget
```

`agent-gc budget repo` exits 0 even when over. See [Repository budget](/agent_gc/features/repo-budget/).

## agent-gc notify

```sh
agent-gc notify on       # opt in: one line at the next session start after an automatic switch-off
agent-gc notify off
```

## agent-gc top

```sh
agent-gc top             # live view of running Claude Code sessions and subagents
agent-gc top --json      # one snapshot: account limits and the session tree
```

See [agent-gc top](/agent_gc/features/top/).

## agent-gc limits

```sh
agent-gc limits on       # opt in: record the plan's 5-hour and 7-day limits for `top` (wraps your status line; shared with sched)
agent-gc limits status   # per installation: installed or not, who uses it (limits, sched), whether your own status line is wrapped, age of the last numbers
agent-gc limits off      # puts back exactly the status line that was there (or none); kept while sched is on
```

See [Limits](/agent_gc/features/top/#limits).

## agent-gc sched

```sh
agent-gc sched on        # opt in: warn and stop runaway Claude Code agents (asks first; --yes to skip)
agent-gc sched status    # on/off, hooks per installation, the subscription window, stopped agents
agent-gc sched release <id>   # let a stopped agent continue
agent-gc sched off       # remove the hooks; your status line is restored unless limits is still on
```

See [agent-gc sched](/agent_gc/features/sched/).
