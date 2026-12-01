#!/bin/bash
# Stage the npm packages for one version from release artifacts.
# usage: npm/stage.sh VERSION DIST_DIR OUT_DIR
set -euo pipefail
version=$1 dist=$2 out=$3
here=$(cd "$(dirname "$0")" && pwd)
rm -rf "$out" && mkdir -p "$out"

platform() { # name os cpus-json tarball
  local dir="$out/$1"
  mkdir -p "$dir/bin"
  tar -xzf "$dist/$4" -C "$dir/bin"
  chmod +x "$dir/bin/agent-gc"
  sed -e "s/__NAME__/$1/" -e "s/__VERSION__/$version/" -e "s/__OS__/$2/g" -e "s/__CPUS__/$3/" -e "s/__CPU__/$(echo "$3" | tr -d '[]"')/" \
    "$here/platform/package.json.tmpl" > "$dir/package.json"
}
platform agent-gc-cli-darwin darwin '["arm64", "x64"]' agent-gc-cli-macos.tar.gz
platform agent-gc-cli-linux-x64 linux '["x64"]' agent-gc-cli-linux-x86_64.tar.gz

cp -R "$here/agent-gc-cli" "$out/agent-gc-cli"
rm -f "$out/agent-gc-cli/bin/"*.test.js
cp "$here/../README.md" "$here/../LICENSE" "$out/agent-gc-cli/"
node -e '
  const fs = require("fs"); const f = process.argv[1]; const v = process.argv[2];
  const p = JSON.parse(fs.readFileSync(f)); p.version = v;
  for (const k of Object.keys(p.optionalDependencies)) p.optionalDependencies[k] = v;
  fs.writeFileSync(f, JSON.stringify(p, null, 2) + "\n");
' "$out/agent-gc-cli/package.json" "$version"
echo "staged $(ls "$out" | tr '\n' ' ')"
