/**
 * WitCode Computer Use runtime path resolution.
 *
 * Priority for the plugin root:
 *   1. WITCODE_CUA_PLUGIN_ROOT
 *   2. WITCODE_PLUGIN_ROOT
 *   3. legacy compatibility variables (ZCODE_CUA_PLUGIN_ROOT, ZCODE_PLUGIN_ROOT, CLAUDE_PLUGIN_ROOT)
 *   4. the parent directory of this scripts/ folder
 *
 * Priority for component binaries:
 *   1. WITCODE_CUA_COMPONENT_ROOT (explicit override, exclusive)
 *   2. <WITCODE_DATA_BASE_DIR or home>/.witcode/computer-use
 *   3. <home>/.witcode/computer-use
 *   4. <home>/.minimax/computer-use (read-only compatibility with components already on the machine)
 *
 * Component directories are validated structurally and by SHA-256 of the declared executable
 * before being returned. No component binaries are bundled in this repository.
 */

import { createHash } from "node:crypto";
import {
  existsSync,
  lstatSync,
  readFileSync,
  readdirSync,
  statSync,
} from "node:fs";
import { homedir } from "node:os";
import { delimiter, join, resolve, sep } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

export const WITCODE_CUA_PLUGIN_ROOT_ENV = "WITCODE_CUA_PLUGIN_ROOT";
export const WITCODE_PLUGIN_ROOT_ENV = "WITCODE_PLUGIN_ROOT";
export const WITCODE_CUA_COMPONENT_ROOT_ENV = "WITCODE_CUA_COMPONENT_ROOT";
export const LEGACY_PLUGIN_ROOT_ENVS = Object.freeze([
  "ZCODE_CUA_PLUGIN_ROOT",
  "ZCODE_PLUGIN_ROOT",
  "CLAUDE_PLUGIN_ROOT",
]);

function trimmed(value) {
  return typeof value === "string" ? value.trim() : "";
}

function isDirectory(path) {
  try {
    return statSync(path).isDirectory();
  } catch {
    return false;
  }
}

function isRegularFileNoSymlink(path) {
  try {
    const stat = lstatSync(path);
    return stat.isFile() && !stat.isSymbolicLink();
  } catch {
    return false;
  }
}

function isDirectoryNoSymlink(path) {
  try {
    const stat = lstatSync(path);
    return stat.isDirectory() && !stat.isSymbolicLink();
  } catch {
    return false;
  }
}

function naturalCompare(left, right) {
  const leftParts = left.match(/\d+|\D+/g) ?? [left];
  const rightParts = right.match(/\d+|\D+/g) ?? [right];
  const length = Math.max(leftParts.length, rightParts.length);
  for (let index = 0; index < length; index += 1) {
    const leftPart = leftParts[index] ?? "";
    const rightPart = rightParts[index] ?? "";
    if (leftPart === rightPart) continue;
    const leftNumeric = /^\d+$/.test(leftPart);
    const rightNumeric = /^\d+$/.test(rightPart);
    if (leftNumeric && rightNumeric) {
      return Number(leftPart) - Number(rightPart);
    }
    if (leftNumeric) return 1;
    if (rightNumeric) return -1;
    return leftPart.toLowerCase().localeCompare(rightPart.toLowerCase());
  }
  return 0;
}

function isTransientEntry(name) {
  return (
    name.startsWith(".") ||
    name.includes(".backup") ||
    name.includes(".tmp-") ||
    name.includes(".seed-lock")
  );
}

function resolveHome(env = process.env) {
  return (
    trimmed(env.WITCODE_DESKTOP_HOME_DIR) ||
    trimmed(env.HOME) ||
    trimmed(env.USERPROFILE) ||
    homedir()
  );
}

/**
 * Resolves the Computer Use plugin root used to load `computer-use-client.mjs`.
 */
export function resolveComputerUsePluginRoot(options = {}) {
  const env = options.env ?? process.env;
  const candidates = [
    WITCODE_CUA_PLUGIN_ROOT_ENV,
    WITCODE_PLUGIN_ROOT_ENV,
    ...LEGACY_PLUGIN_ROOT_ENVS,
  ];
  for (const key of candidates) {
    const value = trimmed(env[key]);
    if (value) return resolve(value);
  }
  if (typeof options.fallbackRoot === "string" && options.fallbackRoot.trim()) {
    return resolve(options.fallbackRoot.trim());
  }
  const moduleUrl = options.moduleUrl ?? import.meta.url;
  return resolve(fileURLToPath(new URL("..", moduleUrl)));
}

/**
 * Returns component root directories in priority order. An explicit override is exclusive;
 * otherwise WitCode locations are searched before the legacy `~/.minimax/computer-use` cache.
 */
export function resolveComputerUseComponentRoots(options = {}) {
  const env = options.env ?? process.env;
  const explicit = trimmed(env[WITCODE_CUA_COMPONENT_ROOT_ENV]);
  if (explicit) {
    return explicit
      .split(delimiter)
      .map((entry) => entry.trim())
      .filter(Boolean)
      .map((entry) => resolve(entry));
  }
  const home = resolve(options.homeDir ?? resolveHome(env));
  const dataBase = trimmed(env.WITCODE_DATA_BASE_DIR);
  const roots = [];
  if (dataBase) roots.push(resolve(dataBase, ".witcode", "computer-use"));
  roots.push(join(home, ".witcode", "computer-use"));
  roots.push(join(home, ".minimax", "computer-use"));
  return [...new Set(roots)];
}

function platformToken(platform) {
  if (platform === "win32" || platform === "darwin" || platform === "linux") return platform;
  return platform;
}

function isPathInside(root, candidate) {
  const normalizedRoot = resolve(root);
  const normalizedCandidate = resolve(candidate);
  return normalizedCandidate === normalizedRoot || normalizedCandidate.startsWith(normalizedRoot + sep);
}

function sha256File(path) {
  return createHash("sha256").update(readFileSync(path)).digest("hex");
}

function readComponent(path) {
  let raw;
  try {
    raw = JSON.parse(readFileSync(path, "utf8"));
  } catch {
    return null;
  }
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return null;
  if (raw.schemaVersion !== 1) return null;
  if (typeof raw.version !== "string" || !raw.version.trim()) return null;
  if (typeof raw.bundleId !== "string" || !raw.bundleId.trim()) return null;
  if (typeof raw.executablePath !== "string" || !raw.executablePath.trim()) return null;
  return raw;
}

function resolveValidatedComponent({
  componentDir,
  componentJsonPath,
  root,
  source,
  expectedPlatform,
  expectedArch,
  expectedVersion,
}) {
  if (!isRegularFileNoSymlink(componentJsonPath)) return null;
  const component = readComponent(componentJsonPath);
  if (!component) return null;
  if (component.platform !== expectedPlatform || component.arch !== expectedArch) return null;
  if (component.version.trim() !== expectedVersion) return null;
  const declaredSha =
    typeof component.sha256 === "string" ? component.sha256.trim().toLowerCase() : "";
  if (!/^[0-9a-f]{64}$/.test(declaredSha)) return null;
  const executablePath = resolve(componentDir, component.executablePath);
  if (!isPathInside(componentDir, executablePath)) return null;
  if (!isRegularFileNoSymlink(executablePath)) return null;
  if (!isDirectoryNoSymlink(componentDir)) return null;
  let actualSha;
  try {
    actualSha = sha256File(executablePath);
  } catch {
    return null;
  }
  if (actualSha !== declaredSha) return null;
  return {
    source,
    root,
    componentDir,
    componentJsonPath,
    version: component.version,
    platform: component.platform,
    arch: component.arch,
    bundleId: component.bundleId,
    executablePath,
    sha256: declaredSha,
  };
}

/**
 * Finds the newest valid component under the resolved component roots.
 *
 * @param {object} [options]
 * @param {string} [options.kind] `"components"` (default CUA helper) or `"shadow-desktop-host"`.
 */
export function resolveComputerUseComponent(options = {}) {
  const env = options.env ?? process.env;
  const platform = platformToken(options.platform ?? process.platform);
  const arch = options.arch ?? process.arch;
  const kind = options.kind ?? "components";
  const platformArch = `${platform}-${arch}`;
  const roots = resolveComputerUseComponentRoots({ env, homeDir: options.homeDir });
  for (const root of roots) {
    const source = root.includes(`${sep}.minimax${sep}`) || root.endsWith(`${sep}.minimax${sep}computer-use`)
      ? "legacy-minimax"
      : "witcode";
    const kindDir = join(root, kind);
    if (!isDirectory(kindDir)) continue;
    let versions;
    try {
      versions = readdirSync(kindDir, { withFileTypes: true })
        .filter((entry) => entry.isDirectory() && !isTransientEntry(entry.name))
        .map((entry) => entry.name)
        .sort((left, right) => naturalCompare(right, left));
    } catch {
      continue;
    }
    for (const version of versions) {
      const platformDir = join(kindDir, version, platformArch);
      if (!isDirectory(platformDir)) continue;
      let hashes;
      try {
        hashes = readdirSync(platformDir, { withFileTypes: true })
          .filter((entry) => entry.isDirectory() && !isTransientEntry(entry.name))
          .map((entry) => entry.name)
          .sort();
      } catch {
        continue;
      }
      for (const hash of hashes) {
        const componentDir = join(platformDir, hash);
        const componentJsonPath = join(componentDir, "component.json");
        if (!existsSync(componentJsonPath)) continue;
        const resolved = resolveValidatedComponent({
          componentDir,
          componentJsonPath,
          root,
          source,
          expectedPlatform: platform,
          expectedArch: arch,
          expectedVersion: version,
        });
        if (resolved) {
          return {
            ...resolved,
            kind,
            detectedVersion: version,
            hash,
          };
        }
      }
    }
  }
  return null;
}

/**
 * Resolves the helper and optional shadow-desktop-host components used on Windows/macOS.
 */
export function resolveComputerUseRuntimeComponents(options = {}) {
  return {
    helper: resolveComputerUseComponent({ ...options, kind: "components" }),
    shadowDesktopHost: resolveComputerUseComponent({
      ...options,
      kind: "shadow-desktop-host",
    }),
    componentRoots: resolveComputerUseComponentRoots(options),
  };
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  const result = resolveComputerUseRuntimeComponents({
    env: process.env,
    platform: process.argv[2] || process.platform,
    arch: process.argv[3] || process.arch,
  });
  process.stdout.write(`${JSON.stringify(result, null, 2)}\n`);
}
