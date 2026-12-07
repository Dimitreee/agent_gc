#!/bin/bash
# Write the Homebrew formula (CLI) and cask (app) for one release.
# usage: packaging/homebrew.sh VERSION DIST_DIR TAP_DIR
set -euo pipefail
version=$1 dist=$2 tap=$3
repo=https://github.com/Dimitreee/agent_gc
sha() { shasum -a 256 "$dist/$1" | cut -d' ' -f1; }
mkdir -p "$tap/Formula" "$tap/Casks"

cat > "$tap/Formula/agent-gc.rb" <<RUBY
class AgentGc < Formula
  desc "See and trim what your coding agents load before you type"
  homepage "$repo"
  version "$version"
  license "MIT"

  on_macos do
    url "$repo/releases/download/v$version/agent-gc-cli-macos.tar.gz"
    sha256 "$(sha agent-gc-cli-macos.tar.gz)"
  end

  on_linux do
    on_intel do
      url "$repo/releases/download/v$version/agent-gc-cli-linux-x86_64.tar.gz"
      sha256 "$(sha agent-gc-cli-linux-x86_64.tar.gz)"
    end
  end

  def install
    bin.install "agent-gc"
    bin.install_symlink bin/"agent-gc" => "agc"
  end

  def caveats
    <<~EOS
      Clean in the background, live, at login too:
        agent-gc auto on
      If you turn it on, run \`agent-gc auto off\` before uninstalling.
      agc is the short name: agc top, agc scan, ...
    EOS
  end

  test do
    assert_match "agent-gc #{version}", shell_output("#{bin}/agent-gc --version")
    assert_match "agent-gc #{version}", shell_output("#{bin}/agc --version")
  end
end
RUBY

cat > "$tap/Casks/agent-gc-app.rb" <<RUBY
cask "agent-gc-app" do
  version "$version"
  sha256 "$(sha AgentGC-mac.dmg)"

  url "$repo/releases/download/v#{version}/AgentGC-mac.dmg"
  name "Agent GC"
  desc "Menu bar app that trims what coding agents load before you type"
  homepage "$repo"

  depends_on macos: :big_sur

  app "Agent GC.app"

  zap trash: "~/Library/Application Support/agent-gc"

  caveats <<~EOS
    Agent GC is not signed with an Apple Developer ID yet. If macOS refuses
    to open it, install with --no-quarantine or run:
      xattr -dr com.apple.quarantine "/Applications/Agent GC.app"
  EOS
end
RUBY
echo "wrote $tap/Formula/agent-gc.rb and $tap/Casks/agent-gc-app.rb"
