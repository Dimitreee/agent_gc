#!/bin/bash
# Set the release version everywhere it is declared.
# usage: packaging/stamp-version.sh VERSION
set -euo pipefail
v=$1
jq --arg v "$v" '.version = $v' app/src-tauri/tauri.conf.json > app/src-tauri/tauri.conf.json.tmp
mv app/src-tauri/tauri.conf.json.tmp app/src-tauri/tauri.conf.json
perl -0pi -e 's/(\[workspace\.package\][^\[]*?version = )"[^"]*"/$1"'"$v"'"/s; s/(agent-gc-core = \{ path = "crates\/core", version = )"[^"]*"/$1"'"$v"'"/' Cargo.toml
grep -E '^version = |agent-gc-core = ' Cargo.toml
