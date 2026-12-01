---
title: "Supported agents"
description: "Claude Code and Codex CLI today; Cursor and Gemini CLI next."
---

Supported today: **Claude Code** (including several installs via `CLAUDE_CONFIG_DIR`) and **Codex CLI** (`$CODEX_HOME`: start cost from its session rollouts, AGENTS.md, skills, MCP servers switched with Codex's own `enabled` key, orphaned MCP helpers). Cursor and Gemini CLI are next.

`agent-gc top` and `agent-gc sched` work with Claude Code only.

## Adding an agent

Each agent is one module implementing the `Agent` trait in [`crates/core/src/agent.rs`](https://github.com/Dimitreee/agent_gc/blob/main/crates/core/src/agent.rs): find its installs, measure start cost, list context sources, switch them, list its garbage. See [`crates/core/src/claude/`](https://github.com/Dimitreee/agent_gc/tree/main/crates/core/src/claude) for the reference implementation.
