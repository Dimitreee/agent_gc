---
title: "agent-gc top"
description: "A live view of every running Claude Code session and its subagents."
---


Start cost is half the story; the other half is how much a session piles up as it goes. `agent-gc top` is a live view of every running Claude Code session and its subagents:

```
agent-gc top · 3 sessions · 2 agents running                          h service  q quit
SESSION / AGENT                        CTX           +10m STATE   CMP MODEL      AGO
▼ blog-18      ~/blog                 712k ████████  +40k idle      1 opus-5-5    3m
    └ ac9ed17e general-purpose Fix bug 130k ██          — running   0 opus-5-5    1h
    +12 done
▶ blog-7b      ~/blog                  23k ▍           — idle      0 opus-5-5    2h
```

- **CTX** is the context the last model reply carried (input + cache read + cache write tokens): yellow from 150k, red from 300k or after a compaction (`top_warn_tokens` / `top_alert_tokens` in the settings). **+10m** is how much it grew in the last 10 minutes, **CMP** how many times it was compacted (`…` while still counting).
- Subagents hang under the session that started them; finished ones fold into one `+N done` line. Background sessions (`sdk-cli`, e.g. memory plugins' observers) are hidden until you press `h`. A session that exits stays grey for a minute.
- It reads session files, the process list and transcripts: the ends of them while it runs, plus one full pass per transcript in the background to count compactions. To find and drive terminals it runs `ps`, `tmux` and `osascript` (each call is cut off after 10 s). It never ends a session.
- Rows marked `≈` come from an older Claude Code without session files: the match to a transcript is a guess, so they are view-only (`enter` works, `s` and `c` don't).

Keys: `↑↓` move, `←/→` fold and unfold, `enter` jumps to the session's tmux pane or iTerm2 tab (on a subagent it shows the last 30 events of its transcript), `s` types a line into the session (on a subagent, into the session that owns it), `c` sends `/compact`, `q` quits.

Typing into a session:

- Only when the session is `idle` and not in the middle of a tool call (and its transcript was found, so that can be checked). A session waiting for a permission answer is never typed into, so a stray `1` can't approve anything.
- Only when Claude Code is in the foreground of its terminal: a session suspended with `ctrl+z` or sent to the background is refused, since the keys would go to the shell.
- Whatever you had half-typed there survives: `top` parks it behind a `.` in Claude Code's prompt stash (`ctrl+s`), sends the line, and removes the `.` once Claude Code has put the draft back (a second after a message; after `/compact` once the session is idle again). If `/compact` doesn't bring the session back to idle within 10 minutes, the `.` stays at the cursor in your draft. The stash holds one draft, so a draft you stashed yourself in that session is overwritten. If the stash key is rebound or vim mode is on, `top` refuses instead.
- A line must start with a letter or digit (any alphabet) or one of `" ' ( [ { < «`: `/` opens slash commands (`c` is the one exception, for `/compact`), and characters like `!`, `#` or `?` switch Claude Code's input mode or open a menu. A line whose last word starts with `@` is refused too, since Enter would pick a file from the completion list instead of sending.
- tmux and iTerm2 only. The first time, macOS asks whether your terminal may control iTerm2 (Automation); if you said no, turn it on in System Settings → Privacy & Security → Automation. For sessions in other terminals `top` shows the tty and the folder. The tmux path is implemented and unit-tested but has not been tried against a live tmux yet (iTerm2 has).

`agent-gc top --json` prints one snapshot of the same tree.

