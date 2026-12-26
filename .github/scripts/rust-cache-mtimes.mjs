#!/usr/bin/env node
// Keep Cargo's mtime-based fingerprints valid when a target/ directory is
// restored from a GitHub Actions cache after a fresh checkout.
//
// "prepare" hashes every tracked file into target/.ci-source-manifest.json.next.
// Files whose content matches the manifest restored with the cache are set to a
// very old mtime so Cargo reuses cached workspace-crate artifacts. New or changed
// files keep a current mtime so Cargo rebuilds them (and their dependents).
// "finalize" promotes the .next manifest after a successful build, right before
// the cache is saved.

import { execFileSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";

const mode = process.argv[2] || "prepare";
const root = process.cwd();
const targetDir = path.join(root, "target");
const manifest = path.join(targetDir, ".ci-source-manifest.json");
const nextManifest = `${manifest}.next`;
const OLD = new Date("2000-01-01T00:00:00.000Z");

function hashFile(file) {
  return crypto.createHash("sha1").update(fs.readFileSync(file)).digest("hex");
}

if (mode === "prepare") {
  const files = execFileSync("git", ["ls-files", "-z"], { encoding: "utf8" })
    .split("\0")
    .filter(Boolean);
  let previous = null;
  try {
    previous = JSON.parse(fs.readFileSync(manifest, "utf8"));
  } catch {
    previous = null;
  }
  const now = new Date(Date.now() + 2000); // strictly newer than restored files
  const current = {};
  for (const rel of files) {
    const full = path.join(root, rel);
    let stat;
    try {
      stat = fs.statSync(full);
    } catch {
      continue;
    }
    if (!stat.isFile()) continue;
    let hash;
    try {
      hash = hashFile(full);
    } catch {
      continue;
    }
    current[rel] = hash;
    const unchanged = previous && previous[rel] === hash;
    fs.utimesSync(full, unchanged ? OLD : now, unchanged ? OLD : now);
  }
  fs.mkdirSync(targetDir, { recursive: true });
  fs.writeFileSync(nextManifest, JSON.stringify(current));
  const changed = previous ? Object.keys(current).filter((f) => previous[f] !== current[f]).length : files.length;
  console.log(`rust-cache-mtimes: ${changed} changed file(s), manifest ${previous ? "reused" : "created"}`);
} else if (mode === "finalize") {
  if (fs.existsSync(nextManifest)) {
    fs.renameSync(nextManifest, manifest);
    console.log("rust-cache-mtimes: manifest committed");
  }
} else {
  throw new Error(`unknown mode: ${mode}`);
}
