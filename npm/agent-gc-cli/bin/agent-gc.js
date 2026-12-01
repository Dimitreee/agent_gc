#!/usr/bin/env node
// Runs the prebuilt agent-gc binary shipped in a platform package.
const { spawnSync } = require("node:child_process");
const { binaryPackage } = require("./platform.js");

const pkg = binaryPackage(process.platform, process.arch);
if (!pkg) {
  console.error(`agent-gc: no prebuilt binary for ${process.platform}-${process.arch}. See https://github.com/Dimitreee/agent_gc#build to build it from source.`);
  process.exit(1);
}
let binary;
try {
  binary = require.resolve(`${pkg}/bin/agent-gc`);
} catch {
  console.error(`agent-gc: the package ${pkg} is missing. Reinstall without --no-optional / --omit=optional.`);
  process.exit(1);
}
const result = spawnSync(binary, process.argv.slice(2), { stdio: "inherit" });
if (result.error) {
  console.error(`agent-gc: ${result.error.message}`);
  process.exit(1);
}
process.exit(result.status ?? 1);
