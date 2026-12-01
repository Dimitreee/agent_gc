---
title: "agent-gc sched"
description: "An opt-in scheduler that warns or stops stuck and runaway Claude Code agents."
---


An opt-in scheduler for Claude Code. It watches each agent's tool calls through Claude Code hooks, and warns or stops an agent that is stuck or burning through its budget (the same error again and again, a context that has grown too large, a subscription window nearly used up). It never kills a session: it tells the agent, and for a stop it refuses the next tool calls until the agent has reported back.

Every agent is in one of four states: running (nothing to say), warned (the agent was told to wrap up soon), stopped (new tool calls are refused, except reads, until the stop is lifted), resumed (a stop was lifted and the agent carries on).

A stop is lifted by sending a new message in the session, by `agent-gc sched release <id>` (a prefix of the session id is enough), or by `agent-gc sched off`.

`agent-gc sched on` changes `settings.json` of every Claude Code installation: it adds PreToolUse, PostToolUse and UserPromptSubmit hooks and wraps your status line (which keeps working as before; the wrapper only reads the subscription usage from it). It asks before doing so, and `off` puts your settings back. Running sessions need a restart to pick the change up.

