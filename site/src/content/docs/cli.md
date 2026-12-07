---
title: "CLI reference"
description: "Every agent-gc command and flag."
---

`agent-gc` with no arguments opens the same screen as the app, in the terminal: arrows move, space switches, `o` switches off everything unused for 30 days after asking, tab changes installation, `c` cleans, `q` quits.

Installation ids look like `claude:~/.claude`; `agent-gc scan --json` lists them, and the ids of every source.

`agent-gc --help` shows every command, `agent-gc <command> --help` one of them; `--help` never runs anything. An option a command does not know is an error, so a typo such as `clean --dryrun` stops instead of cleaning.

In a terminal, `scan`, `clean`, `budget repo` and `toggle … unused off` show a progress line on stderr while they work (what they are doing and for how long, e.g. `⠹ scanning · starting MCP servers to count their tools (3/12) · 4.1s`); it is erased before the results, and never appears when stderr is not a terminal.

## agent-gc scan

```sh
agent-gc scan            # cost, top sources, cleanable items
agent-gc scan --json
```

Start cost per installation, the heaviest sources with notes, what could be cleaned, what was switched off automatically (with restore ids) and, inside a repository with a budget file, its repo budget line. Changes no config and removes nothing. To size MCP servers it starts your configured stdio servers it has not counted in the last 24 hours; a repository's `.mcp.json` servers only in a folder you trusted in Claude Code.

## agent-gc run

```
agent-gc run [options] -- <command> [arguments]

Run an agent and leave the place clean after it.

  --mode clean|strict|report   what to do with what the run left (default: clean)
  --unknown fail|warn          when something could not be checked (default: fail in CI)
  --timeout <duration>         end the command after this long: 90s, 15m, 2h
  --report <file>              write the report as JSON
  --quiet                      print nothing when the place is clean
```

Runs the command, removes what it left behind according to the mode and reports on standard error; nothing is printed on standard output. Exit status: the agent's own when it is not zero (128 + the signal's number when it was ended by a signal); otherwise 0, or 90 / 91 when the place is not clean by the mode's rule (never in `report` mode); 124 when `--timeout` was reached; 126 / 127 when the command cannot be started; 125 for the wrapper's own errors (a bad option, no command, a bad `[run]` table, a report file that cannot be written, this last one only when the status would otherwise be 0), and 125 when the exit status of the command was lost. Options are read only before `--`. See [agent-gc run](/agent_gc/features/run/).

## agent-gc hooks

```sh
agent-gc hooks on        # opt in: clean before and after every Claude Code session (asks first; --yes to skip)
agent-gc hooks status    # hooks per installation, live watches, the last session results
agent-gc hooks off       # remove the hooks; sessions already watched still finish
```

`on` adds a SessionStart and a SessionEnd hook to Claude Code's settings (backed up first); running sessions need a restart. When Claude Code exits, the processes the session left are ended, its temp files deleted and the new empty worktrees it worked in quarantined; what you started yourself (`!` commands, tmux or screen, GUI apps, `AGENT_GC_KEEP=1`) is kept and reported. Results: `agent-gc log --action sessions`. See [Session hooks](/agent_gc/features/session-hooks/).

## agent-gc clean

```sh
agent-gc clean --dry-run   # what would be removed
agent-gc clean --yes       # clean now, and confirm automatic mode
agent-gc clean             # clean now, once automatic mode is confirmed
```

Without `--yes` it refuses until automatic mode has been confirmed once. Everything removed stays restorable for a while. See [Automatic cleaning](/agent_gc/features/cleaning/).

## agent-gc restore

```sh
agent-gc restore         # what can be put back
agent-gc restore <id>    # put one back
```

## agent-gc log

```sh
agent-gc log                          # the newest 50 things Agent GC did
agent-gc log --processes --since 1d -v  # every process stopped or ended today, full command lines
agent-gc log --grep playwright        # anything mentioning it: path, label or command line
agent-gc log -f                       # follow new entries
agent-gc log --json                   # one JSON object per line
agent-gc log --daemon                 # the background service's own log
```

Every entry has the time, the action (`stop`, `end`, `quarantine`, `trash`, `delete`, `reclaim`, `worktree`, `switch-off`, `restore`, `restore-cache`, …), what it was and, for processes, the full command line, why it was taken and how it ended (`ended (SIGTERM)`, `killed (SIGKILL after 5 s)`, `already gone`, `resumed by someone else; left running`). Filters: `--since 30m|2h|3d|1w|<date>`, `--processes`, `--files`, `--sources`, `--action <a,b>`, `--grep <text>`, `-n <count>`, `--all`. The journal is rotated at 4 MB, one older file is kept.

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
agent-gc top             # live view like htop: sessions and subagents, CPU, memory, disk, context; sort, filter, end
agent-gc top --json      # one snapshot: account limits, build caches held, and the session tree
```

See [agent-gc top](/agent_gc/features/top/).

## agent-gc heap

```
agent-gc heap [<session>] [--raw | --show <id> | --grep <text> | --jumps] [--json]
agent-gc heap --all [--json]
agent-gc heap --config [<path>] [--json]
```

What is in one session's context right now, entry by entry, in raw form: the base (instructions, listings, MCP servers, Claude Code's unreadable system prompt) and the conversation since the last compaction. Sizes are exact where the session's usage records allow, `≈` otherwise. `--all` puts every live session in one table and lists the base entries that two or more of them load. See [agent-gc heap](/agent_gc/features/heap/).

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
