// Shared utilities for the WitCode contract extraction scripts.
// Node 22 ESM, read-only against the reference checkout.

import { createHash } from "node:crypto";
import { existsSync, readFileSync, readdirSync, statSync } from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";

export function fail(message) {
  throw new Error(message);
}

export function toPosix(p) {
  return p.replace(/\\/g, "/");
}

export function relPosix(root, abs) {
  return toPosix(path.relative(root, abs));
}

export function assertExists(filePath, label) {
  if (!existsSync(filePath)) {
    fail(`Missing required ${label ?? "path"}: ${filePath}`);
  }
}

export function assertFile(filePath, label) {
  assertExists(filePath, label);
  if (!statSync(filePath).isFile()) {
    fail(`Expected file for ${label ?? "path"}: ${filePath}`);
  }
}

export function readText(filePath, label) {
  assertFile(filePath, label);
  return readFileSync(filePath, "utf8");
}

export function sha256Buffer(buf) {
  return createHash("sha256").update(buf).digest("hex");
}

export function sha256File(filePath) {
  return sha256Buffer(readFileSync(filePath));
}

/**
 * Deterministic recursive file walk. Returns absolute paths sorted by posix relative path.
 */
export function walkFiles(dir, predicate = () => true, options = {}) {
  assertExists(dir, "directory");
  const root = dir;
  const out = [];
  const skipDirs = new Set(options.skipDirs ?? ["node_modules", "dist", ".git", "coverage"]);
  function visit(current) {
    const entries = readdirSync(current, { withFileTypes: true }).sort((a, b) =>
      a.name < b.name ? -1 : a.name > b.name ? 1 : 0,
    );
    for (const entry of entries) {
      const abs = path.join(current, entry.name);
      if (entry.isDirectory()) {
        if (skipDirs.has(entry.name)) continue;
        visit(abs);
      } else if (entry.isFile()) {
        if (predicate(abs, entry.name)) out.push(abs);
      }
    }
  }
  visit(root);
  out.sort((a, b) => {
    const ra = relPosix(root, a);
    const rb = relPosix(root, b);
    return ra < rb ? -1 : ra > rb ? 1 : 0;
  });
  return out;
}

export function normalizeAbs(p) {
  return toPosix(path.resolve(p)).toLowerCase();
}

const TS_CANDIDATES = (repoRoot) => [
  process.env.WITCODE_TS_PATH,
  path.join(repoRoot, "ui/node_modules/typescript/lib/typescript.js"),
  path.join(repoRoot, "node_modules/typescript/lib/typescript.js"),
].filter(Boolean);

export function loadTypeScript(repoRoot) {
  for (const candidate of TS_CANDIDATES(repoRoot)) {
    if (existsSync(candidate)) {
      const require = createRequire(import.meta.url);
      const ts = require(candidate);
      if (!ts || !ts.createSourceFile) fail(`Loaded TypeScript module is invalid: ${candidate}`);
      return { ts, tsPath: candidate };
    }
  }
  fail(
    "TypeScript compiler API not found. Expected ui/node_modules/typescript/lib/typescript.js " +
      "(run `pnpm install` in ui/) or set WITCODE_TS_PATH to typescript.js.",
  );
}

export function parseTsFile(ts, absPath, text) {
  const kind = absPath.endsWith(".tsx")
    ? ts.ScriptKind.TSX
    : absPath.endsWith(".jsx")
      ? ts.ScriptKind.JSX
      : absPath.endsWith(".js") || absPath.endsWith(".mjs")
        ? ts.ScriptKind.JS
        : ts.ScriptKind.TS;
  return ts.createSourceFile(absPath, text, ts.ScriptTarget.Latest, true, kind);
}

export function lineOf(sf, node) {
  return sf.getLineAndCharacterOfPosition(node.getStart(sf)).line + 1;
}

export function normalizeWhitespace(text) {
  return String(text).replace(/\s+/g, " ").trim();
}

export function propertyNameText(ts, sf, name) {
  if (!name) return null;
  if (ts.isIdentifier(name) || ts.isPrivateIdentifier(name)) return name.text;
  if (ts.isStringLiteral(name) || ts.isNoSubstitutionTemplateLiteral(name)) return name.text;
  if (ts.isNumericLiteral(name)) return name.text;
  return normalizeWhitespace(name.getText(sf));
}

export function getPropertyAssignment(obj, ts, sf, name) {
  for (const p of obj.properties) {
    if (
      (ts.isPropertyAssignment(p) || ts.isMethodDeclaration(p) || ts.isShorthandPropertyAssignment(p)) &&
      propertyNameText(ts, sf, p.name) === name
    ) {
      return p;
    }
  }
  return null;
}

export function getPropertyInitializer(obj, ts, sf, name) {
  const p = getPropertyAssignment(obj, ts, sf, name);
  if (!p) return null;
  if (ts.isPropertyAssignment(p)) return p.initializer;
  if (ts.isShorthandPropertyAssignment(p)) return p.name;
  return null;
}

/**
 * Flatten a property-access / element-access chain into identifier names.
 * Returns [] when the root is not a plain identifier.
 */
export function getChainSegments(ts, sf, node) {
  const parts = [];
  let cur = node;
  for (;;) {
    if (ts.isParenthesizedExpression(cur) || ts.isNonNullExpression(cur) || ts.isAsExpression(cur)) {
      cur = cur.expression;
      continue;
    }
    if (ts.isPropertyAccessExpression(cur)) {
      parts.unshift(cur.name.getText(sf));
      cur = cur.expression;
      continue;
    }
    if (ts.isElementAccessExpression(cur)) {
      const arg = cur.argumentExpression;
      if (arg && (ts.isStringLiteral(arg) || ts.isNoSubstitutionTemplateLiteral(arg))) {
        parts.unshift(arg.text);
        cur = cur.expression;
        continue;
      }
      return [];
    }
    if (ts.isIdentifier(cur)) {
      parts.unshift(cur.text);
      return parts;
    }
    // Non-identifier root (e.g. `useServices()?.fileService.stat`).
    return parts;
  }
}

export function sortUnique(values) {
  return [...new Set(values)].sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));
}

export function compactObject(obj) {
  const out = {};
  for (const key of Object.keys(obj)) {
    if (obj[key] !== undefined) out[key] = obj[key];
  }
  return out;
}

export function compareStrings(a, b) {
  return a < b ? -1 : a > b ? 1 : 0;
}

export function byteLength(text) {
  return Buffer.byteLength(text, "utf8");
}
