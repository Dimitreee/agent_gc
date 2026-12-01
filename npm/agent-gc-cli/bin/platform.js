// Which prebuilt package holds the binary for this machine.
const PACKAGES = {
  "darwin-arm64": "agent-gc-cli-darwin",
  "darwin-x64": "agent-gc-cli-darwin",
  "linux-x64": "agent-gc-cli-linux-x64",
};

function binaryPackage(platform, arch) {
  return PACKAGES[`${platform}-${arch}`] ?? null;
}

module.exports = { binaryPackage, PACKAGES };
