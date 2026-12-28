// Regression test for the cache-restore mtime ordering.
//
// Changed source files must end up newer than every restored target/ entry so
// Cargo rebuilds them. A slow "prepare" used to stamp target/ with a later
// wall-clock time than the changed sources, hiding edits from Cargo.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const scriptDir = path.dirname(fileURLToPath(import.meta.url));
const mtimesScript = path.join(scriptDir, "rust-cache-mtimes.mjs");
const repo = fs.mkdtempSync(path.join(os.tmpdir(), "rust-cache-mtimes-"));

try {
  execFileSync("git", ["init", "--quiet"], { cwd: repo });
  fs.writeFileSync(path.join(repo, "changed.txt"), "before\n");
  fs.writeFileSync(path.join(repo, "unchanged.txt"), "stable\n");
  execFileSync("git", ["add", "changed.txt", "unchanged.txt"], { cwd: repo });
  fs.mkdirSync(path.join(repo, "target"), { recursive: true });
  fs.writeFileSync(path.join(repo, "target", "restored-output"), "cached\n");

  execFileSync(process.execPath, [mtimesScript, "prepare"], { cwd: repo });
  execFileSync(process.execPath, [mtimesScript, "finalize"], { cwd: repo });

  fs.writeFileSync(path.join(repo, "changed.txt"), "after\n");
  // Simulate a prepare that finishes after `now` was computed: a no-argument
  // `new Date()` advances 5s, while explicit Date arguments stay unchanged.
  const mockClock = path.join(repo, "mock-clock.cjs");
  fs.writeFileSync(
    mockClock,
    `const RealDate = Date;
class MockDate extends RealDate {
  constructor(...args) {
    if (args.length === 0) super(RealDate.now() + 5000);
    else super(...args);
  }
  static now() { return RealDate.now(); }
}
globalThis.Date = MockDate;
`,
  );

  const beforePrepare = Date.now();
  execFileSync(process.execPath, [mtimesScript, "prepare"], {
    cwd: repo,
    env: { ...process.env, NODE_OPTIONS: `--require ${mockClock}` },
  });

  const changed = fs.statSync(path.join(repo, "changed.txt")).mtimeMs;
  const unchanged = fs.statSync(path.join(repo, "unchanged.txt")).mtimeMs;
  const restored = fs.statSync(path.join(repo, "target", "restored-output")).mtimeMs;
  assert.ok(
    changed > restored,
    `changed source (${changed}) must be newer than restored target (${restored})`,
  );
  assert.ok(
    changed <= beforePrepare + 2000,
    `changed source (${changed}) must not be stamped in the future (before prepare ${beforePrepare})`,
  );
  assert.ok(
    unchanged < restored,
    `unchanged source (${unchanged}) must be older than restored target (${restored})`,
  );
  console.log("rust-cache-mtimes: mtime ordering ok");
} finally {
  fs.rmSync(repo, { recursive: true, force: true });
}
