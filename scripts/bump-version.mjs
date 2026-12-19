#!/usr/bin/env node
/**
 * Updates every application-version location in one shot.
 *
 * Usage: node scripts/bump-version.mjs 1.0.0
 *
 * Cargo/semver rejects four-part versions such as 4.2.0.10, so app versions are
 * plain semver (1.0.0, 1.0.1, ...). Contract/upstream versions are left alone.
 */
import { readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const next = process.argv[2];
if (!next || !/^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$/.test(next)) {
  console.error("usage: node scripts/bump-version.mjs <semver, e.g. 1.0.0>");
  process.exit(1);
}

const changed = [];

function updateFile(path, transform) {
  const before = readFileSync(path, "utf8");
  const after = transform(before);
  if (after !== before) {
    writeFileSync(path, after, "utf8");
    changed.push(path.slice(root.length + 1));
  }
}

/** Package-level version only: the first `version = "..."` line after the package section. */
function bumpCargoManifest(path) {
  updateFile(path, (text) => {
    let inPackage = false;
    return text
      .split("\n")
      .map((line) => {
        const trimmed = line.trim();
        if (trimmed === "[package]" || trimmed === "[workspace.package]") inPackage = true;
        else if (trimmed.startsWith("[") && trimmed !== "[package]" && trimmed !== "[workspace.package]") inPackage = false;
        if (inPackage && /^version = "[^"]+"$/.test(trimmed)) {
          return `version = "${next}"`;
        }
        return line;
      })
      .join("\n");
  });
}

function collectCargoManifests(dir, out = []) {
  for (const name of readdirSync(dir)) {
    if (
      name === "target" ||
      name === "node_modules" ||
      name === "tmp" ||
      name === "dist" ||
      name.startsWith(".")
    ) {
      continue;
    }
    const path = join(dir, name);
    const stat = statSync(path);
    if (stat.isDirectory()) collectCargoManifests(path, out);
    else if (name === "Cargo.toml") out.push(path);
  }
  return out;
}

for (const path of collectCargoManifests(root)) bumpCargoManifest(path);

updateFile(join(root, "src-tauri", "tauri.conf.json"), (text) =>
  text.replace(/("version":\s*)"[^"]+"/, `$1"${next}"`),
);
updateFile(join(root, "ui", "vite.config.ts"), (text) =>
  text.replace(/(__WITCODE_VERSION__:\s*JSON\.stringify\(")[^"]+("\))/, `$1${next}$2`),
);

console.log(`[bump-version] ${next}`);
for (const path of changed) console.log(`  M ${path}`);
if (changed.length === 0) console.log("  (no files changed)");