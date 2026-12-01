#!/bin/bash
# End-to-end run of agent-gc on a fake home: real binaries, real processes,
# real git. Never touches the real ~/.claude*, launchd or the real data dir.
# Usage (macOS): cargo build -p agent-gc && BIN=$PWD/target/debug/agent-gc tests/e2e.sh
set -u
BIN=${BIN:?path to agent-gc}
ROOT=$(mktemp -d)/run
rm -rf "$ROOT"; mkdir -p "$ROOT"
export HOME=$ROOT/home AGENT_GC_DATA_DIR=$ROOT/data CLAUDE_CODE_TMPDIR=$ROOT/home/tmp
unset CLAUDE_CONFIG_DIR
mkdir -p "$HOME" "$AGENT_GC_DATA_DIR"
PASS=0 FAIL=0 SKIP=0
ok() { echo "  PASS $1"; PASS=$((PASS+1)); }
bad() { echo "  FAIL $1"; FAIL=$((FAIL+1)); }
check() { if eval "$2"; then ok "$1"; else bad "$1"; fi; }
ago() { date -v-"$1"d +%Y%m%d%H%M; }
age() { find "$2" -exec touch -h -t "$(ago "$1")" {} +; }
state() { ps -o stat= -p "$1" 2>/dev/null | tr -d ' '; }
PIDS=()
cleanup() {
  for p in "${PIDS[@]}"; do kill -CONT "$p" 2>/dev/null; kill -9 "$p" 2>/dev/null; done
  pkill -f "$ROOT" 2>/dev/null
  # Anything else the test daemons suspended goes back to running.
  for id in $("$BIN" restore 2>/dev/null | awk '/orphaned helper/ {print $1}'); do
    "$BIN" restore "$id" >/dev/null 2>&1
  done
}
trap cleanup EXIT

echo "== setup"
C=$HOME/.claude
mkdir -p "$C/projects/-code-p" "$C/plugins/cache/temp_git_1" "$HOME/tmp/-code-p/old/scratch" "$HOME/tmp/-code-p/new"
echo x > "$HOME/tmp/-code-p/old/scratch/out.txt"; age 60 "$HOME/tmp/-code-p/old"   # older than any real agent running here
echo y > "$HOME/tmp/-code-p/new/out.txt"
age 3 "$C/plugins/cache/temp_git_1"
echo '{"plugins":{}}' > "$C/plugins/installed_plugins.json"
echo '{}' > "$C/settings.json"
line='{"type":"assistant","sessionId":"s","timestamp":"'"$(date -u +%Y-%m-%dT%H:%M:%SZ)"'","entrypoint":"cli","message":{"usage":{"input_tokens":5000}}}'
echo "$line" > "$C/projects/-code-p/s.jsonl"
echo "$line" > "$C/projects/-code-p/old.jsonl"; age 40 "$C/projects/-code-p/old.jsonl"
REPO=$HOME/code/repo WT=$HOME/code/wt
mkdir -p "$REPO"; git -C "$REPO" init -q -b main; git -C "$REPO" -c user.name=t -c user.email=t@e.x commit -q --allow-empty -m a
git -C "$REPO" worktree add -q -b wt "$WT"
GD=$(git -C "$WT" rev-parse --absolute-git-dir)
touch -t "$(ago 4)" "$WT" "$GD/HEAD" "$GD/logs/HEAD"
cat > "$HOME/.claude.json" <<JSON
{"projects": {"$REPO": {}}, "mcpServers": {"vault": {"command": "sleep", "args": ["777"]},
 "srv": {"command": "npx", "args": ["-y", "fake-srv", "779", "-c", "sleep 779 & wait"]}}}
JSON
mkdir -p "$HOME/.claude/skills/demo"; printf -- '---\nname: demo\ndescription: d\n---\n' > "$HOME/.claude/skills/demo/SKILL.md"

echo "== CLI before confirmation"
check "scan --json parses" '"$BIN" scan --json | python3 -c "import json,sys; r=json.load(sys.stdin); assert r[\"installs\"][0][\"headline\"]==5000"'
check "clean refuses without --yes" '! "$BIN" clean >/dev/null 2>&1'
check "dry run lists old tmp, plugin leftover, transcript, worktree" '"$BIN" clean --dry-run | grep -q "temp files · old" && "$BIN" clean --dry-run | grep -q "interrupted plugin install" && "$BIN" clean --dry-run | grep -q "old transcript" && "$BIN" clean --dry-run | grep -q "merged worktree"'
cp "$C/settings.json" "$ROOT/settings.before"
"$BIN" toggle claude:~/.claude skill:demo off >/dev/null && "$BIN" toggle claude:~/.claude skill:demo on >/dev/null
check "toggle round trip is byte-identical" 'cmp -s "$C/settings.json" "$ROOT/settings.before"'
check "auto on refuses without agent-gc on PATH" '! PATH=/usr/bin:/bin "$BIN" auto on 2>&1 | grep -q "auto mode is on"'
check "nothing collected before confirmation" '[ -d "$HOME/tmp/-code-p/old" ]'

echo "== daemon start (catch-up)"
# An orphan of a configured MCP server, re-parented to launchd.
(sleep 777 >/dev/null 2>&1 &)
sleep 0.5; ORPHAN=$(pgrep -f "^sleep 777$" | head -1); PIDS+=("$ORPHAN")
echo '{"auto_clean_confirmed": true}' > "$AGENT_GC_DATA_DIR/settings.json"
"$BIN" daemon >> "$ROOT/daemon1.log" 2>&1 & D1=$!; PIDS+=("$D1")
sleep 6
check "old tmp quarantined" '[ ! -e "$HOME/tmp/-code-p/old" ]'
check "fresh tmp kept" '[ -e "$HOME/tmp/-code-p/new/out.txt" ]'
check "plugin leftover quarantined" '[ ! -e "$C/plugins/cache/temp_git_1" ]'
check "old transcript quarantined, live one kept" '[ ! -e "$C/projects/-code-p/old.jsonl" ] && [ -e "$C/projects/-code-p/s.jsonl" ]'
check "merged idle worktree quarantined" '[ ! -e "$WT" ]'
check "worktree record locked, not pruned" 'git -C "$REPO" worktree prune && git -C "$REPO" worktree list --porcelain | grep -q "^locked"'
check "configured-MCP orphan suspended" '[[ "$(state "$ORPHAN")" == T* ]]'
check "status sees the daemon as collector" '"$BIN" auto status | grep -q "another Agent GC"'

echo "== live: an agent starts after the daemon, then dies"
bash -c 'exec -a claude bash -c "sleep 778 & wait"' >/dev/null 2>&1 &
AGENT=$!; PIDS+=("$AGENT"); sleep 1
HELPER=$(pgrep -P "$AGENT" sleep | head -1); PIDS+=("$HELPER")
check "fake agent is seen as claude" 'ps -o command= -p "$AGENT" | grep -q "^claude"'
sleep 12   # one agent poll
kill -9 "$AGENT"; T0=$(date +%s)
for i in $(seq 1 20); do [[ "$(state "$HELPER")" == T* ]] && break; sleep 0.5; done
T1=$(date +%s)
check "its helper is suspended within 10 s of the exit ($((T1-T0)) s)" '[[ "$(state "$HELPER")" == T* ]]'

echo "== live: an MCP server started through npx (issue #3)"
# The agent runs `npx -y fake-srv …`, which shows up as `npm exec fake-srv …`
# and starts the real server as its child; the agent's shell starts a dev server.
cat > "$ROOT/agent.sh" <<'SH'
exec -a "npm exec fake-srv 779" bash -c 'sleep 779 & wait' &
bash -c 'sleep 780 & wait' &
wait
SH
bash -c "exec -a claude bash $ROOT/agent.sh" >/dev/null 2>&1 &
AGENT2=$!; PIDS+=("$AGENT2"); sleep 1
WRAP=$(pgrep -P "$AGENT2" -f "^npm exec" | head -1); PIDS+=("$WRAP")
SERVER=$(pgrep -P "$WRAP" sleep | head -1); PIDS+=("$SERVER")
SHELL_=$(pgrep -P "$AGENT2" -f "sleep 780 & wait" | head -1); PIDS+=("$SHELL_")
DEV=$(pgrep -P "$SHELL_" sleep | head -1); PIDS+=("$DEV")
check "npx tree is up (wrapper $WRAP, server $SERVER, dev $DEV)" '[ -n "$WRAP" ] && [ -n "$SERVER" ] && [ -n "$DEV" ]'
sleep 12   # one agent poll records the server's subtree
kill -9 "$AGENT2"
for i in $(seq 1 20); do [[ "$(state "$SERVER")" == T* ]] && break; sleep 0.5; done
check "the real server (agent's grandchild) is suspended" '[[ "$(state "$SERVER")" == T* ]]'
check "the npm exec wrapper is suspended" '[[ "$(state "$WRAP")" == T* ]]'
check "the dev server under the agent's shell keeps running" '[[ "$(state "$DEV")" != T* ]]'
SID=$("$BIN" restore | awk -v p="$SERVER:" '$0 ~ "orphaned helper · sleep 779" {print $1}' | head -1)
"$BIN" restore "$SID" >/dev/null
sleep 1; check "restored server runs again" '[[ "$(state "$SERVER")" != T* ]]'

echo "== restore"
LIST=$("$BIN" restore)
echo "$LIST" | sed 's/^/    /'
HID=$(echo "$LIST" | awk '/orphaned helper · sleep 778/ {print $1}')
"$BIN" restore "$HID" >/dev/null
sleep 1; check "restored helper runs again" '[[ "$(state "$HELPER")" != T* ]]'
# Watched over a whole agent poll and more, not sampled once at the end.
TAKEN=0
for i in $(seq 1 30); do [[ "$(state "$HELPER")" == T* ]] && { TAKEN=1; break; }; sleep 0.5; done
check "restored helper is not taken again" '[ "$TAKEN" -eq 0 ] && [[ "$(state "$HELPER")" != T* ]]'
WID=$(echo "$LIST" | awk '/merged worktree/ {print $1}')
"$BIN" restore "$WID" >/dev/null
check "restored worktree is whole" 'git -C "$WT" status --porcelain >/dev/null 2>&1 && ! git -C "$REPO" worktree list --porcelain | grep -qE "^(locked|prunable)"'
TID=$(echo "$LIST" | awk '/temp files · old/ {print $1}')
mkdir -p "$HOME/tmp/-code-p/old"
check "restore refuses an occupied path" '! "$BIN" restore "$TID" >/dev/null 2>&1'
rmdir "$HOME/tmp/-code-p/old"; "$BIN" restore "$TID" >/dev/null
check "restored tmp has its file" '[ "$(cat "$HOME/tmp/-code-p/old/scratch/out.txt")" = x ]'

echo "== one collector"
"$BIN" daemon >> "$ROOT/daemon2.log" 2>&1 & D2=$!; PIDS+=("$D2"); sleep 3
check "second daemon waits" '! grep -q "collecting live" "$ROOT/daemon2.log"'
CPU=$(ps -o %cpu= -p "$D1" | tr -d ' ' | tr , .)
check "idle daemon CPU under 2% (${CPU}%)" 'python3 -c "import sys; sys.exit(0 if float(\"$CPU\") < 2 else 1)"'
RSS=$(ps -o rss= -p "$D1" | tr -d ' ')
check "daemon memory under 40 MB ($((RSS/1024)) MB)" '[ "$RSS" -lt 40960 ]'
kill "$D1"; wait "$D1" 2>/dev/null
for i in $(seq 1 15); do grep -q "collecting live" "$ROOT/daemon2.log" && break; sleep 5; done
check "second daemon takes over when the first stops" 'grep -q "collecting live" "$ROOT/daemon2.log"'
kill "$D2" 2>/dev/null

echo "== automatic switch-off of unused context sources"
# Agent GC changes nothing while any agent runs on the machine, so this part
# needs a machine without a real one (the fake agents above are gone by now).
REAL_AGENTS=$(ps -axo command= | awk -v r="$ROOT" 'index($0, r) == 0 { n = split($1, a, "/"); if (a[n] == "claude" || a[n] == "codex") c++ } END { print c + 0 }')
if [ "$REAL_AGENTS" -gt 0 ]; then
  # CI machines have no real agent: a skip there would hide a broken scenario.
  if [ -n "${CI:-}" ]; then
    bad "automatic switch-off scenario skipped in CI ($REAL_AGENTS real agent(s) running)"
  else
    echo "  SKIP $REAL_AGENTS real agent(s) are running: nothing is switched off while one runs"
    SKIP=$((SKIP+1))
  fi
else
# A second, separate home: one used skill, two unused ones (first seen 60 days
# ago), automatic mode confirmed, an agent that exits.
HOME_BAK=$HOME DATA_BAK=$AGENT_GC_DATA_DIR
export HOME=$ROOT/home2 AGENT_GC_DATA_DIR=$ROOT/data2
C=$HOME/.claude
mkdir -p "$C/projects/-code-q" "$AGENT_GC_DATA_DIR"
echo '{"cleanupPeriodDays": 60}' > "$C/settings.json"
echo '{"projects": {}}' > "$HOME/.claude.json"
for n in used idle1 idle2; do
  mkdir -p "$C/skills/$n"
  { printf -- '---\nname: %s\ndescription: ' "$n"; head -c 6000 /dev/zero | tr '\0' 'x'; printf '\n---\n'; } > "$C/skills/$n/SKILL.md"
done
echo '{"type":"assistant","sessionId":"q","timestamp":"'"$(date -u +%Y-%m-%dT%H:%M:%SZ)"'","entrypoint":"cli","message":{"usage":{"input_tokens":9000},"content":[{"type":"tool_use","name":"Skill","input":{"skill":"used"}}]}}' > "$C/projects/-code-q/q.jsonl"
INST=$("$BIN" scan --json | python3 -c "import json,sys; print(json.load(sys.stdin)['installs'][0]['install']['id'])")
python3 - "$AGENT_GC_DATA_DIR" "$INST" <<'PY'
import json, os, sys, datetime
root, inst = sys.argv[1:]
at = (datetime.datetime.now(datetime.timezone.utc) - datetime.timedelta(days=60)).strftime("%Y-%m-%dT%H:%M:%SZ")
keys = {}
for s in ["skill:used", "skill:idle1", "skill:idle2"]:
    keys[f"enabled:{inst}#{s}"] = at
    keys[f"known:{inst}#{s}"] = at
open(os.path.join(root, "first_seen.json"), "w").write(json.dumps(keys))
PY
echo '{"auto_clean_confirmed": true, "auto_switch_off_confirmed": true}' > "$AGENT_GC_DATA_DIR/settings.json"
bash -c 'exec -a claude bash -c "sleep 781 & wait"' >/dev/null 2>&1 &
AGENT3=$!; PIDS+=("$AGENT3"); sleep 1
# The live collector's old collection runs at start and once a day; "the next
# day" here is a restart with the pacer cleared.
old_pass() {
  [ -n "$D3" ] && { kill "$D3" 2>/dev/null; wait "$D3" 2>/dev/null; }; rm -f "$AGENT_GC_DATA_DIR/pacer.json"
  "$BIN" daemon >> "$ROOT/daemon3.log" 2>&1 & D3=$!; PIDS+=("$D3"); sleep 6
}
src_on() { "$BIN" scan --json | python3 -c "import json,sys; r=json.load(sys.stdin); print(next(s['enabled'] for s in r['installs'][0]['sources'] if s['id']=='$1'))"; }
D3=; old_pass
check "nothing is switched off while an agent runs" '[ "$(src_on skill:idle1)" = True ] && [ "$(src_on skill:idle2)" = True ]'
kill -9 "$AGENT3"; wait "$AGENT3" 2>/dev/null; old_pass
check "both unused sources are switched off once no agent runs" '[ "$(src_on skill:idle1)" = False ] && [ "$(src_on skill:idle2)" = False ]'
check "the used source stays on" '[ "$(src_on skill:used)" = True ]'
check "scan lists the switched-off sources and restore ids" '"$BIN" scan | grep "switched off automatically" | grep idle1 | grep idle2 | grep -q "agent-gc restore"'
check "scan --json reports them as restorable and counts them" '"$BIN" scan --json | python3 -c "import json,sys; r=json.load(sys.stdin); assert sum(1 for e in r[\"restorable\"] if e.get(\"source\"))==2; assert r[\"cleaned_today\"][\"sources\"]==2"'
RID=$("$BIN" restore | awk '/idle1/ {print $1}' | head -1)
"$BIN" restore "$RID" >/dev/null
check "restore switches it back on" '[ "$(src_on skill:idle1)" = True ]'
old_pass
# idle2 still off proves this collection ran (it did not just skip everything).
check "a restored source is not taken by the next old collection" '[ "$(src_on skill:idle1)" = True ] && [ "$(src_on skill:used)" = True ] && [ "$(src_on skill:idle2)" = False ]'
kill "$D3" 2>/dev/null; wait "$D3" 2>/dev/null
export HOME=$HOME_BAK AGENT_GC_DATA_DIR=$DATA_BAK
C=$HOME/.claude
fi

echo "== repository budget"
# A third home: one repository with a budget file and two installations whose
# plugin sets differ, each with a session in that repository.
HOME_BAK=$HOME DATA_BAK=$AGENT_GC_DATA_DIR
export HOME=$ROOT/home3 AGENT_GC_DATA_DIR=$ROOT/data3
mkdir -p "$HOME" "$AGENT_GC_DATA_DIR"
RB=$HOME/code/rb; mkdir -p "$RB"; git -C "$RB" init -q -b main
printf 'repo rules\n%.0s' $(seq 1 200) > "$RB/CLAUDE.md"
printf '[budget]\nmax_start_tokens = 1000\n' > "$RB/.agent-gc.toml"
ENC=$(printf '%s' "$RB" | tr -c 'A-Za-z0-9' '-')
for spec in "light:3000:1" "heavy:9000:3"; do
  IFS=: read -r name tokens plugins <<<"$spec"
  D=$HOME/.claude-$name
  mkdir -p "$D/projects/$ENC" "$D/plugins/cache/mk/p/1.0/skills"
  echo '{}' > "$D/settings.json"
  inst='{"version":2,"plugins":{'
  for n in $(seq 1 "$plugins"); do
    mkdir -p "$D/plugins/cache/mk/p$n/1.0/skills/s$n"
    { printf -- '---\nname: s%s\ndescription: ' "$n"; head -c 6000 /dev/zero | tr '\0' 'x'; printf '\n---\n'; } > "$D/plugins/cache/mk/p$n/1.0/skills/s$n/SKILL.md"
    inst="$inst\"p$n@mk\":[{\"scope\":\"user\",\"installPath\":\"$D/plugins/cache/mk/p$n/1.0\",\"version\":\"1.0\"}],"
  done
  echo "${inst%,}}}" > "$D/plugins/installed_plugins.json"
  echo '{"enabledPlugins":{}}' > "$D/settings.json"
  python3 - "$D" "$RB" "$tokens" <<'PY'
import json, sys, datetime, os
d, repo, tokens = sys.argv[1:]
now = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
enc = "".join(c if c.isalnum() and c.isascii() else "-" for c in repo)
lines = [{"type": "user", "cwd": repo},
         {"type": "assistant", "sessionId": "rb", "timestamp": now, "entrypoint": "cli", "isSidechain": False,
          "message": {"usage": {"input_tokens": int(tokens), "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}}}]
open(os.path.join(d, "projects", enc, "rb.jsonl"), "w").write("\n".join(json.dumps(l) for l in lines) + "\n")
PY
done
echo '{"projects": {}}' > "$HOME/.claude.json"
OUT=$(cd "$RB" && "$BIN" budget repo)
part() { printf '%s\n' "$OUT" | awk -v inst="$1" -v key="$2" '$0 ~ inst {on=1} on && index($0, key) {sub(/^.*: */, ""); print; exit}'; }
check "budget repo: both installations are listed with the budget" 'printf "%s" "$OUT" | grep -q "1,000 tokens\|1000 tokens" && printf "%s" "$OUT" | grep -q claude-light && printf "%s" "$OUT" | grep -q claude-heavy'
RP_L=$(part claude-light "repo part"); RP_H=$(part claude-heavy "repo part")
YS_L=$(part claude-light "your setup"); YS_H=$(part claude-heavy "your setup")
check "same repo part for both installations ($RP_L / $RP_H)" '[ -n "$RP_L" ] && [ "$RP_L" = "$RP_H" ]'
check "different machine parts ($YS_L / $YS_H)" '[ -n "$YS_L" ] && [ -n "$YS_H" ] && [ "$YS_L" != "$YS_H" ]'
check "scan in the repository prints a repo budget line" '(cd "$RB" && "$BIN" scan | grep -q "^repo budget: ")'
check "scan --json lists the over-budget repository for the tray" '"$BIN" scan --json | python3 -c "import json,sys; r=json.load(sys.stdin); assert len(r[\"repo_budgets\"])==2, r[\"repo_budgets\"]; assert r[\"repo_budgets\"][0][\"repo\"].endswith(\"/rb\")"'
hook() { printf '{"cwd":"%s","transcript_path":"%s"}' "$RB" "$HOME/.claude-$1/projects/$ENC/rb.jsonl" | "$BIN" notice --hook; }
check "session-start hook warns for the heavier installation" 'hook heavy | grep -q "Sessions in this repo start at"'
check "the hook still exits 0" 'hook heavy >/dev/null'
printf '[budget]\nmax_start_tokens = 5000\n' > "$RB/.agent-gc.toml"
check "a lighter installation under a raised budget prints nothing" '[ -z "$(hook light)" ]'
check "the heavier one is still over the raised budget" 'hook heavy | grep -q "budget 5k"'
check "bad hook input prints nothing and exits 0" 'OUTB=$(echo "not json" | "$BIN" notice --hook); [ $? -eq 0 ] && [ -z "$OUTB" ]'
export HOME=$HOME_BAK AGENT_GC_DATA_DIR=$DATA_BAK
C=$HOME/.claude

echo "== TUI in a terminal"
# Both consents given (no daemon runs on this data dir any more): the TUI
# would otherwise first ask for the switch-off consent and take the keys
# meant for the auto-mode prompt.
python3 - "$AGENT_GC_DATA_DIR/settings.json" <<'PY'
import json, sys
p = sys.argv[1]
try: s = json.load(open(p))
except Exception: s = {}
s.update({"auto_clean_confirmed": True, "auto_switch_off_confirmed": True})
json.dump(s, open(p, "w"))
PY
python3 - "$BIN" > "$ROOT/tui.txt" 2>&1 <<'PY'
import os, pty, sys, time, select
pid, fd = pty.fork()
if pid == 0:
    import fcntl, termios, struct
    fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
    os.environ["TERM"] = "xterm-256color"
    os.execv(sys.argv[1], [sys.argv[1]])
out = b""
def read(t):
    global out
    end = time.time() + t
    while time.time() < end:
        r, _, _ = select.select([fd], [], [], 0.1)
        if r:
            try: out += os.read(fd, 65536)
            except OSError: return
read(4)
for k in [b"a", b"n", b"u", b"o", b"n", b"q"]:
    os.write(fd, k); read(1)
os.waitpid(pid, 0)
sys.stdout.write(out.decode("utf-8", "replace"))
PY
check "TUI shows auto state" 'grep -q "auto:off" "$ROOT/tui.txt"'
check "TUI asks before auto mode" 'grep -q "at login too? y/n" "$ROOT/tui.txt"'
check "TUI declines on n" 'grep -q "Auto mode stays off" "$ROOT/tui.txt"'
check "TUI asks before switching off unused" 'grep -qE "Switch off [0-9]+ unused" "$ROOT/tui.txt" && grep -q "Nothing switched off" "$ROOT/tui.txt"'
check "TUI quits cleanly" '! pgrep -f "$BIN$" >/dev/null'

echo
echo "passed $PASS, failed $FAIL, skipped $SKIP"
[ "$FAIL" -eq 0 ]
