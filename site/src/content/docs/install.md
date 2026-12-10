---
title: "Install"
description: "Homebrew, npm, curl or a direct download for macOS and Linux."
---


```sh
npx agent-gc-cli                                    # try once without installing (token audit)
brew install dimitreee/tap/agent-gc                 # CLI, macOS and Linux
npm i -g agent-gc-cli                               # CLI via npm
brew install --cask dimitreee/tap/agent-gc-app      # menu bar app, macOS
curl -fsSL https://raw.githubusercontent.com/Dimitreee/agent_gc/main/install.sh | sh
```

The command is `agc` (`agc` for token audit, `agc tui`, `agc scan`, `agc top`, `agc run -- claude`); every permanent way of installing gives you it. `agent-gc` is its full name and does the same, and settings that Agent GC writes for Claude Code always name `agent-gc`.

Or download the latest build straight from CI:

| | |
|---|---|
| **macOS** (Apple Silicon and Intel) | [AgentGC-mac.dmg](https://github.com/Dimitreee/agent_gc/releases/latest/download/AgentGC-mac.dmg) |
| **Linux** AppImage | [AgentGC-linux.AppImage](https://github.com/Dimitreee/agent_gc/releases/latest/download/AgentGC-linux.AppImage) |
| **Linux** .deb | [AgentGC-linux.deb](https://github.com/Dimitreee/agent_gc/releases/latest/download/AgentGC-linux.deb) |
| **CLI** only, macOS | [agent-gc-cli-macos.tar.gz](https://github.com/Dimitreee/agent_gc/releases/latest/download/agent-gc-cli-macos.tar.gz) |
| **CLI** only, Linux x86_64 | [agent-gc-cli-linux-x86_64.tar.gz](https://github.com/Dimitreee/agent_gc/releases/latest/download/agent-gc-cli-linux-x86_64.tar.gz) |

Every green build of `main` is published as a release; checksums are in `SHA256SUMS`.

**macOS says the app can't be opened**: the build is not signed with an Apple Developer ID yet. Right-click the app → Open, or run `xattr -dr com.apple.quarantine "/Applications/Agent GC.app"`.

**Linux**: the tray icon needs `libayatana-appindicator3-1` (pulled in by the `.deb`).

