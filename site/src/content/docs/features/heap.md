---
title: "agent-gc heap"
description: "What is in one Claude Code session's context right now, entry by entry, in raw form."
---

`agent-gc top` shows one number per session (`CTX 272k`). `agent-gc heap` shows what that number is made of: every entry of the session's context, in the order it entered, each one readable in raw form.

```
blog-18 · ctx 272,174 exact · base ≈52.3k · 245 entries
BASE
#1       -  unreadable      Claude Code system prompt and built-in tools…  ≈37.0k
#6       -  listing         skills (105)                                    ≈7.5k
#9       -  listing         MCP instructions (6)                            ≈3.6k
#11      -  mcp_server      meshy                                            ≈438
CONVERSATION
#17      1  injected        hook SessionStart:startup                        ≈852
#22      1  assistant       Here is what I think of the analysis            2,677
#86     22  tool_result     Bash git show origin/main:README.md            10,614
```

## Forms

```text
agent-gc heap [<session>]               one line per entry
agent-gc heap [<session>] --raw         every entry with its raw text (pipe it to less)
agent-gc heap [<session>] --show <id>   one entry raw
agent-gc heap [<session>] --grep <text> entries whose raw text contains text
agent-gc heap [<session>] --jumps       the 10 turns that added the most, with their entries
agent-gc heap --all                     every live session in one table
agent-gc heap --config [<path>]         what a new session in a folder loads, per install
any form with --json                    the same as JSON
```

`<session>` is a name as `agent-gc top` shows it, a session id prefix (4 characters or more), a pid, or a path to a transcript (`.jsonl`). Without one, the most recently active session in the current directory is used.

## All sessions at once

`agent-gc heap --all` reads every live Claude Code session and prints one line for each, the largest context first:

```
SESSION        CTX     BASE     TEXT    TOOLS  RESULTS INJECTED  BIGGEST ENTRY
blog-18     409.8k   ≈51.7k   ≈15.9k  ≈126.0k  ≈212.2k    ≈4.9k  22.6k #483 tool_result Read src/render.rs
api-3       200.3k   ≈67.1k    ≈9.1k    ≈9.7k  ≈103.4k   ≈13.1k  11.2k #212 tool_result Bash cargo test
total       610.1k  ≈118.8k   ≈25.0k  ≈135.7k  ≈315.6k   ≈18.0k

SHARED BASE (loaded by two or more sessions)
unreadable    Claude Code system prompt and built-in tools   ×2     ≈73.4k
listing       skills                                         ×2     ≈15.0k
listing       MCP instructions                               ×2      ≈7.2k
mcp_server    meshy                                          ×2       ≈876
```

- `CTX` is the exact context of the session's last reply; `?` when it has not replied yet.
- `BASE` is everything loaded before the conversation. `TEXT` is your messages, the agent's replies, the compaction summary and images. `TOOLS` is tool calls with their input, `RESULTS` is tool and subagent results, `INJECTED` is system reminders, hook output and file-change notices. Every entry is counted in exactly one column.
- `BIGGEST ENTRY` is the heaviest entry of the conversation, with the number to pass to `agent-gc heap <session> --show <id>`.
- **Shared base** lists what two or more sessions load, with the number of sessions and the cost summed over them, the costliest first: the same skill listing in nine sessions is paid for nine times. Listings are matched by name, whatever the count in them (`skills (105)` and `skills (98)` are one line). Entries with no measurable size are left out.
- A column is marked `≈` as soon as one of its parts is an estimate. The columns do not add up to `CTX` exactly, for the same reason.
- `--all` takes `--json` and nothing else.

## What the list contains

- **Base**: what loads before the conversation.
  - CLAUDE.md files and memory, the skill listing, agent listing, deferred tool names and MCP server instructions, as Claude Code recorded them in the transcript;
  - the MCP servers of the install, with their configuration and the tool count from the probe cache (servers are never started for this);
  - one **unreadable** entry for Claude Code's own system prompt and built-in tool schemas: they are sent to the model but written nowhere, so their size is the first request's exact context minus everything that could be read.
- **Conversation** since the last compaction (earlier history is the compaction summary entry): your messages, injected text (system reminders, hook output, file-change notices), the agent's replies, tool calls with their input, tool results, subagent results and images (shown as `[image image/png, 48211 bytes, from Read shot.png]`, never as data).
- **Not loaded**: sources that are configured but held back, with the reason (switched off in settings.json, a repository's `.mcp.json` server in a folder that is not trusted, or not approved).
- A footer names attachments Claude Code records but does not send to the model (`environment`, `prompt_snapshot`, …).

## Sizes

Sizes are secondary to the text, but they are there:

- **exact** (`10,614`): Claude Code records the exact context of every request. When exactly one entry arrived between two replies, its size is the difference, minus the previous reply's output.
- **estimated** (`≈1.2k`): when several entries arrived together, the difference is split between them by length; base entries are estimated from their text.
- When the context shrank between two replies (a rewind, a model switch), the entries keep their estimates.

`--jumps` lists the turns that added the most, so a sudden jump in `top` can be traced to the file read or command output behind it.

## Privacy

Raw text is printed only to your terminal (or wherever you redirect it). Nothing is stored, nothing is sent, and control characters are neutralised so that tool output cannot rewrite your screen.
