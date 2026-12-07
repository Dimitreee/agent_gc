#!/bin/sh
# Drive an interactive Claude Code inside GNU screen (tmux is not installed
# on the test machine; screen is a terminal multiplexer too).
#   drive.sh start <name> <dir> <cmd...>   start detached screen running cmd in dir
#   drive.sh send  <name> <text>           type text, then Enter
#   drive.sh keys  <name> <raw>            type raw bytes (no Enter)
#   drive.sh show  <name>                  print the current screen
set -e
op="$1"; name="$2"; shift 2
case "$op" in
  start) dir="$1"; shift; cd "$dir"; screen -dmS "$name" "$@" ;;
  send)  screen -S "$name" -p 0 -X stuff "$1"; sleep 0.5; screen -S "$name" -p 0 -X stuff "$(printf '\r')" ;;
  keys)  screen -S "$name" -p 0 -X stuff "$1" ;;
  show)  f="${TMPDIR:-/tmp}/screen-$name.txt"; screen -S "$name" -p 0 -X hardcopy "$f"; sleep 1; LC_ALL=C tr -d '\000' < "$f" | LC_ALL=C grep -av '^[[:space:]]*$' ;;
esac
