#!/bin/sh
# Install the agent-gc CLI from the latest GitHub release.
#   curl -fsSL https://raw.githubusercontent.com/Dimitreee/agent_gc/main/install.sh | sh
# Set AGENT_GC_INSTALL_DIR to choose where (default ~/.local/bin).
set -eu

# Everything runs from main, called on the last line: a download cut short
# by the network defines nothing and runs nothing.
main() {
  repo="Dimitreee/agent_gc"
  dir="${AGENT_GC_INSTALL_DIR:-$HOME/.local/bin}"

  case "$(uname -s)-$(uname -m)" in
    Darwin-*) asset="agent-gc-cli-macos.tar.gz" ;;
    Linux-x86_64 | Linux-amd64) asset="agent-gc-cli-linux-x86_64.tar.gz" ;;
    *) echo "agent-gc: no prebuilt binary for $(uname -s) $(uname -m); build from source: https://github.com/Dimitreee/agent_gc#build" >&2; exit 1 ;;
  esac

  base="https://github.com/$repo/releases/latest/download"
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  echo "Downloading $asset…"
  curl -fsSL "$base/$asset" -o "$tmp/$asset"
  curl -fsSL "$base/SHA256SUMS" -o "$tmp/SHA256SUMS"

  expected=$(grep " $asset\$" "$tmp/SHA256SUMS" | cut -d' ' -f1)
  if command -v sha256sum >/dev/null 2>&1; then actual=$(sha256sum "$tmp/$asset" | cut -d' ' -f1)
  else actual=$(shasum -a 256 "$tmp/$asset" | cut -d' ' -f1); fi
  if [ -z "$expected" ] || [ "$expected" != "$actual" ]; then
    echo "agent-gc: checksum mismatch for $asset; not installing" >&2
    exit 1
  fi

  tar -xzf "$tmp/$asset" -C "$tmp"
  mkdir -p "$dir"
  install -m 0755 "$tmp/agent-gc" "$dir/agent-gc"
  echo "Installed $("$dir/agent-gc" --version) to $dir/agent-gc"
  case ":$PATH:" in *":$dir:"*) ;; *) echo "Add $dir to your PATH to run agent-gc from anywhere." ;; esac
}

main "$@"
