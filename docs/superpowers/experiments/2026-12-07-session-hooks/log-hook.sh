#!/bin/sh
# Logging hook for the session-boundaries experiments (2026-12-07).
# Usage (from settings.json): log-hook.sh <EventName>
# Writes one file per call to $HOOKEXP_LOG (default /tmp/hookexp-log):
# the hook input, the hook's environment, its ancestor chain and the
# CLAUDE_ENV_FILE path. On SessionStart it also writes probe exports to
# CLAUDE_ENV_FILE and, if HOOKEXP_DETACH=1, starts a detached sleeper.
event="${1:-unknown}"
log="${HOOKEXP_LOG:-/tmp/hookexp-log}"
mkdir -p "$log"
out="$log/$(date +%H%M%S)-$$-$event.txt"
{
  echo "== event: $event  hook pid: $$"
  echo "== input:"
  cat
  echo
  echo "== CLAUDE_ENV_FILE: ${CLAUDE_ENV_FILE:-<unset>}"
  echo "== ancestors (pid ppid lstart command):"
  pid=$$
  while [ -n "$pid" ] && [ "$pid" -gt 1 ]; do
    ps -o pid=,ppid=,lstart=,command= -p "$pid" | cut -c1-300
    pid=$(ps -o ppid= -p "$pid" | tr -d ' ')
  done
  echo "== env:"
  env | sort
} > "$out" 2>&1

if [ "$event" = SessionStart ] && [ -n "$CLAUDE_ENV_FILE" ]; then
  echo "export AGENT_GC_PROBE=1" >> "$CLAUDE_ENV_FILE"
  if [ -n "$HOOKEXP_TMPDIR" ]; then
    mkdir -p "$HOOKEXP_TMPDIR"
    echo "export TMPDIR=$HOOKEXP_TMPDIR" >> "$CLAUDE_ENV_FILE"
  fi
fi

if [ "$event" = SessionStart ] && [ "${HOOKEXP_DETACH:-0}" = 1 ]; then
  # macOS has no setsid(1); perl's POSIX::setsid gives a new session,
  # nohup ignores SIGHUP, stdio goes to /dev/null so the hook returns.
  /usr/bin/nohup /usr/bin/perl -e 'use POSIX; POSIX::setsid(); exec "/bin/sleep", "600"' \
    </dev/null >/dev/null 2>&1 &
  echo "detached sleeper started: $!" >> "$out"
fi
exit 0
