---
title: "Supported agents"
description: "Claude Code, Antigravity (agy), Hermes Agent, and Codex CLI."
---

Supported today:

- **Claude Code** (including several installs via `CLAUDE_CONFIG_DIR`): full support — `agc audit`, start cost, context sources, toggling, `agc top`, `agc heap`, `agc sched`, `agc hooks`, and build-cache/worktree cleanup.
- **Antigravity (`agy`)**: `agc audit` across `~/.gemini/antigravity-cli/brain` and `~/.gemini/antigravity/brain` (per-turn tokens, cache read share, peak context, MCP/shell/read leaks).
- **Hermes Agent** (`$HERMES_HOME`): `agc audit` (from read-only `state.db`), start cost of sessions caught at their first request, `SOUL.md`, skills switched through `skills.disabled`, MCP servers switched with Hermes' own `enabled` key, and live sessions in `agc top`.
- **Codex CLI** (`$CODEX_HOME`): start cost from its session rollouts, `AGENTS.md`, skills, MCP servers switched with Codex's own `enabled` key, and orphaned MCP helpers.

[`agc run`](/agent_gc/features/run/) is not tied to any of them: it wraps a command and works from the processes and files of that run, so it works with any agent. It also sets `CLAUDE_CODE_TMPDIR`, so Claude Code's own temp files land in the run's directory.

`agc top` shows Claude Code and Hermes Agent sessions; `agc sched` works with Claude Code only. Build caches are attributed to Claude Code sessions only: a cache made in a Codex or Hermes session is not collected.

## Antigravity (`agy`)

`agc audit` discovers Antigravity conversations under `~/.gemini/antigravity-cli/brain/*/.system_generated/logs/transcript.jsonl` and `~/.gemini/antigravity/brain/*/.system_generated/logs/transcript.jsonl` (overridable via `AGY_BRAIN_DIRS`). It reads `PLANNER_RESPONSE` token counts and links subsequent tool-result steps back to `call_mcp_tool`, `run_command`, and `read_file`/`view_file` calls.

## Hermes Agent

Agent GC finds Hermes in `$HERMES_HOME` (default `~/.hermes`) and reads it the way Hermes itself does:

- **Start cost.** Hermes keeps no per-request token counts: `state.db` adds every API call into one row per session and model. A session's first request can only be read while that session has made exactly one call. The background service (`agc auto on`) checks whenever Hermes writes and records those first requests in its own data dir (`hermes-starts.jsonl`); every `scan` does too. Sessions never caught at their first call are not measured, so the median grows as you use Hermes with automatic mode on. Until then, the sources are estimates.
- **Context sources.** `SOUL.md`; skills from `skills/` and `skills.external_dirs`, with the ones named in `skills.disabled` shown as off; MCP servers from `mcp_servers`. A local skill hides an external one with the same name, and skills Hermes would not offer here are left out, as in Hermes: another OS in `platforms:`, an inactive `environments:` tag (`kanban` unless a toolset list in `config.yaml` opts into it, `docker`, `s6`), and the folders Hermes never scans (`.archive`, `node_modules`, a skill's own `references/`, …).
- **Switching.** MCP servers with Hermes' own `enabled: false` (a legacy `disabled: true` is dropped when switching on), skills by adding or removing their name in `skills.disabled`. `hermes-agent`, Hermes' own manual, cannot be switched off. The edit touches only those lines of `config.yaml`, keeps comments and every other value as written, and is parsed back before it is saved: a layout it cannot edit safely (flow style, for example) is refused, never half-written. `hermes config set` is not used, because it rewrites unrelated values (`y` becomes `true`).
- **Live sessions.** `agc top` lists the sessions in `runtime/active_sessions.json` with their title, folder, model and last activity from `state.db`; a session is *busy* while it holds a turn lease. Hermes keeps no per-request context size, so CTX stays empty. Sessions of the gateway share its process: `K` refuses to end them (it would end them all), and `s`/`c` are for Claude Code sessions only.

## Adding an agent

Each agent is one module implementing the `Agent` trait in [`crates/core/src/agent.rs`](https://github.com/Dimitreee/agent_gc/blob/main/crates/core/src/agent.rs): find its installs, measure start cost, list context sources, switch them, list its garbage. See [`crates/core/src/claude/`](https://github.com/Dimitreee/agent_gc/tree/main/crates/core/src/claude) for the reference implementation.
