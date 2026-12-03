#!/usr/bin/env node
// Runs the prebuilt rust-blender-mcp binary for this platform (installed as an optional dependency).
"use strict";
const { spawnSync } = require("node:child_process");
const fs = require("node:fs");

const pkg = `@el4cteo/rust-blender-mcp-${process.platform}-${process.arch}`;
const exe = process.platform === "win32" ? "rust-blender-mcp.exe" : "rust-blender-mcp";
let bin;
try {
  bin = require.resolve(`${pkg}/bin/${exe}`);
} catch {
  console.error(
    `rust-blender-mcp: no prebuilt binary for ${process.platform}-${process.arch} (${pkg} isn't installed).\n` +
      "Reinstall without --omit=optional, or build it: cargo install rust-blender-mcp",
  );
  process.exit(1);
}
// npm can unpack the binary without its execute bit.
if (process.platform !== "win32") {
  try {
    fs.chmodSync(bin, 0o755);
  } catch {
    // spawnSync reports EACCES if the file still isn't executable
  }
}
const run = spawnSync(bin, process.argv.slice(2), { stdio: "inherit" });
if (run.error) {
  console.error(`rust-blender-mcp: ${run.error.message}`);
  process.exit(1);
}
process.exit(run.status ?? 1);
