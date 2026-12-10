const test = require("node:test");
const assert = require("node:assert");
const { binaryPackage } = require("./platform.js");

test("macOS on both CPUs uses the universal package", () => {
  assert.equal(binaryPackage("darwin", "arm64"), "agent-gc-cli-darwin");
  assert.equal(binaryPackage("darwin", "x64"), "agent-gc-cli-darwin");
});

test("Linux x64 has a package, other platforms do not", () => {
  assert.equal(binaryPackage("linux", "x64"), "agent-gc-cli-linux-x64");
  assert.equal(binaryPackage("linux", "arm64"), null);
  assert.equal(binaryPackage("win32", "x64"), null);
});

test("package.json exposes agent-gc-cli, agent-gc, and agc bins for npx", () => {
  const pkg = require("../package.json");
  assert.equal(pkg.bin["agent-gc-cli"], "bin/agent-gc.js");
  assert.equal(pkg.bin["agent-gc"], "bin/agent-gc.js");
  assert.equal(pkg.bin["agc"], "bin/agent-gc.js");
});
