import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { IMPLEMENTED_PLATFORM_EVENTS, IMPLEMENTED_PLATFORM_METHODS } from "./tauriPlatform.js";

/**
 * Guards the TS capability lists against drift from the Rust platform bridge source of truth
 * (`src-tauri/src/platform/action.rs`, `browser/action.rs`, `mod.rs`), plus the Tauri command
 * registration (`src-tauri/src/lib.rs`) and main-window capability permissions.
 *
 * NOTE: this test reads the working-tree Rust sources; it must be committed together with the
 * corresponding Rust changes.
 */
const readRust = (relativePath: string): string =>
  readFileSync(new URL(relativePath, import.meta.url), "utf8");

interface RustToken {
  kind: "string" | "ident" | "punct";
  value: string;
}

/**
 * Small Rust lexer that skips whitespace, line/block comments (nested) and char literals, so
 * braces/strings inside comments or literals never confuse the structural parser below.
 */
function tokenizeRust(source: string): RustToken[] {
  const tokens: RustToken[] = [];
  let index = 0;
  while (index < source.length) {
    const ch = source[index]!;
    if (/\s/.test(ch)) {
      index += 1;
      continue;
    }
    if (ch === "/" && source[index + 1] === "/") {
      index += 2;
      while (index < source.length && source[index] !== "\n") index += 1;
      continue;
    }
    if (ch === "/" && source[index + 1] === "*") {
      let depth = 1;
      index += 2;
      while (index < source.length && depth > 0) {
        if (source[index] === "/" && source[index + 1] === "*") {
          depth += 1;
          index += 2;
        } else if (source[index] === "*" && source[index + 1] === "/") {
          depth -= 1;
          index += 2;
        } else {
          index += 1;
        }
      }
      continue;
    }
    if (ch === '"') {
      index += 1;
      let value = "";
      while (index < source.length && source[index] !== '"') {
        if (source[index] === "\\" && index + 1 < source.length) {
          value += source.slice(index, index + 2);
          index += 2;
        } else {
          value += source[index];
          index += 1;
        }
      }
      index += 1;
      tokens.push({ kind: "string", value });
      continue;
    }
    if (ch === "'") {
      const rest = source.slice(index);
      const charLiteral = rest.match(/^'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F]+\}|.)|[^\\'])'/);
      if (charLiteral) {
        index += charLiteral[0].length;
        continue;
      }
      // Lifetime (`'a`, `'static`): skip the apostrophe and identifier.
      index += 1;
      while (index < source.length && /[A-Za-z0-9_]/.test(source[index]!)) index += 1;
      continue;
    }
    if (/[A-Za-z0-9_]/.test(ch)) {
      const start = index;
      index += 1;
      while (index < source.length && /[A-Za-z0-9_]/.test(source[index]!)) index += 1;
      tokens.push({ kind: "ident", value: source.slice(start, index) });
      continue;
    }
    if (source.startsWith("=>", index) || source.startsWith("::", index)) {
      tokens.push({ kind: "punct", value: source.slice(index, index + 2) });
      index += 2;
      continue;
    }
    tokens.push({ kind: "punct", value: ch });
    index += 1;
  }
  return tokens;
}

function findMatchingToken(
  tokens: RustToken[],
  openIndex: number,
  open: string,
  close: string,
): number {
  let depth = 0;
  for (let index = openIndex; index < tokens.length; index += 1) {
    const token = tokens[index]!;
    if (token.kind !== "punct") continue;
    if (token.value === open) depth += 1;
    else if (token.value === close) {
      depth -= 1;
      if (depth === 0) return index;
    }
  }
  return -1;
}

function rustParseActionMethods(): string[] {
  const tokens = tokenizeRust(readRust("../../src-tauri/src/platform/action.rs"));
  const fnNameIndex = tokens.findIndex(
    (token, index) =>
      token.kind === "ident" &&
      token.value === "parse_action" &&
      tokens[index - 1]?.kind === "ident" &&
      tokens[index - 1]?.value === "fn",
  );
  expect(fnNameIndex).toBeGreaterThanOrEqual(0);
  let fnOpen = fnNameIndex + 1;
  while (fnOpen < tokens.length && tokens[fnOpen]!.value !== "{") fnOpen += 1;
  const fnClose = findMatchingToken(tokens, fnOpen, "{", "}");
  expect(fnClose).toBeGreaterThan(fnOpen);

  // Locate the top-level `match method { ... }` inside parse_action.
  let matchOpen = -1;
  for (let index = fnOpen + 1; index < fnClose; index += 1) {
    if (
      tokens[index]?.kind === "ident" &&
      tokens[index]?.value === "match" &&
      tokens[index + 1]?.kind === "ident" &&
      tokens[index + 1]?.value === "method" &&
      tokens[index + 2]?.value === "{"
    ) {
      matchOpen = index + 2;
      break;
    }
  }
  expect(matchOpen).toBeGreaterThan(fnOpen);
  const matchClose = findMatchingToken(tokens, matchOpen, "{", "}");
  expect(matchClose).toBeGreaterThan(matchOpen);

  const methods: string[] = [];
  let index = matchOpen + 1;
  while (index < matchClose) {
    if (tokens[index]!.value === ",") {
      index += 1;
      continue;
    }
    // Read one arm pattern until the top-level `=>`; handles `"a" | "b"` and multi-line arms.
    const patternTokens: RustToken[] = [];
    let depth = 0;
    let foundArrow = false;
    while (index < matchClose) {
      const token = tokens[index]!;
      if (token.kind === "punct") {
        if (token.value === "(" || token.value === "[" || token.value === "{") {
          depth += 1;
        } else if (token.value === ")" || token.value === "]" || token.value === "}") {
          depth = Math.max(0, depth - 1);
        } else if (depth === 0 && token.value === "=>") {
          index += 1;
          foundArrow = true;
          break;
        } else if (depth === 0 && token.value === ",") {
          index += 1;
          break;
        }
      }
      patternTokens.push(token);
      index += 1;
    }
    if (!foundArrow) continue;
    for (const token of patternTokens) {
      if (token.kind === "string") methods.push(token.value);
    }
    if (index >= matchClose) break;
    // Skip the arm body so nested matches/strings are not treated as top-level arms.
    if (tokens[index]!.value === "{") {
      const blockEnd = findMatchingToken(tokens, index, "{", "}");
      expect(blockEnd).toBeGreaterThan(index);
      index = blockEnd + 1;
      if (tokens[index]?.value === ",") index += 1;
      continue;
    }
    let bodyDepth = 0;
    while (index < matchClose) {
      const token = tokens[index]!;
      if (token.kind === "punct") {
        if (token.value === "(" || token.value === "[" || token.value === "{") {
          bodyDepth += 1;
        } else if (token.value === ")" || token.value === "]" || token.value === "}") {
          if (bodyDepth === 0) break;
          bodyDepth -= 1;
        } else if (bodyDepth === 0 && token.value === ",") {
          index += 1;
          break;
        }
      }
      index += 1;
    }
  }
  return methods;
}

function rustStringArrayConst(relativePath: string, constName: string): string[] {
  const tokens = tokenizeRust(readRust(relativePath));
  let nameIndex = -1;
  for (let index = 0; index < tokens.length; index += 1) {
    if (
      tokens[index]?.kind === "ident" &&
      tokens[index]?.value === "const" &&
      tokens[index + 1]?.kind === "ident" &&
      tokens[index + 1]?.value === constName
    ) {
      nameIndex = index + 1;
      break;
    }
  }
  expect(nameIndex).toBeGreaterThanOrEqual(0);
  // Shape: `pub const NAME: [&str; N] = [ "...", ... ];`
  expect(tokens[nameIndex + 1]?.value).toBe(":");
  expect(tokens[nameIndex + 2]?.value).toBe("[");
  expect(tokens[nameIndex + 3]?.value).toBe("&");
  expect(tokens[nameIndex + 4]?.value).toBe("str");
  expect(tokens[nameIndex + 5]?.value).toBe(";");
  const declaredLength = Number(tokens[nameIndex + 6]?.value);
  expect(Number.isSafeInteger(declaredLength)).toBe(true);
  expect(tokens[nameIndex + 7]?.value).toBe("]");
  expect(tokens[nameIndex + 8]?.value).toBe("=");
  expect(tokens[nameIndex + 9]?.value).toBe("[");
  const arrayOpen = nameIndex + 9;
  const arrayClose = findMatchingToken(tokens, arrayOpen, "[", "]");
  expect(arrayClose).toBeGreaterThan(arrayOpen);
  const values: string[] = [];
  for (let index = arrayOpen + 1; index < arrayClose; index += 1) {
    const token = tokens[index]!;
    if (token.kind === "string") values.push(token.value);
  }
  expect(values).toHaveLength(declaredLength);
  return values;
}

function rustRegisteredCommands(): Set<string> {
  const tokens = tokenizeRust(readRust("../../src-tauri/src/lib.rs"));
  let bracketIndex = -1;
  for (let index = 0; index < tokens.length; index += 1) {
    if (
      tokens[index]?.kind === "ident" &&
      tokens[index]?.value === "generate_handler" &&
      tokens[index + 1]?.value === "!" &&
      tokens[index + 2]?.value === "["
    ) {
      bracketIndex = index + 2;
      break;
    }
  }
  expect(bracketIndex).toBeGreaterThan(0);
  const closeIndex = findMatchingToken(tokens, bracketIndex, "[", "]");
  expect(closeIndex).toBeGreaterThan(bracketIndex);
  const commands = new Set<string>();
  for (let index = bracketIndex + 1; index < closeIndex; index += 1) {
    const token = tokens[index]!;
    if (token.kind === "ident" && token.value.startsWith("witcode_")) {
      commands.add(token.value);
    }
  }
  return commands;
}

interface CapabilityFile {
  permissions?: unknown;
}

function capabilityPermissions(): Set<string> {
  const parsed = JSON.parse(
    readRust("../../src-tauri/capabilities/default.json"),
  ) as CapabilityFile;
  expect(Array.isArray(parsed.permissions)).toBe(true);
  return new Set(
    (parsed.permissions as unknown[]).filter(
      (permission): permission is string => typeof permission === "string",
    ),
  );
}

/** Parseable Rust actions intentionally hidden by the Tauri Proxy as `undefined`. */
const EXCLUDED_RUST_METHODS = new Set(["createLocalMediaPreviewUrl"]);

describe("ui/shell capability lists match the Rust platform bridge source", () => {
  it("keeps IMPLEMENTED_PLATFORM_METHODS identical to parse_action + BROWSER_METHODS minus explicit exclusions", () => {
    const parseActionMethods = rustParseActionMethods();
    const browserMethods = rustStringArrayConst(
      "../../src-tauri/src/platform/browser/action.rs",
      "BROWSER_METHODS",
    );
    expect(parseActionMethods.length).toBeGreaterThan(0);
    expect(browserMethods.length).toBeGreaterThan(0);

    const rustMethods = new Set([...parseActionMethods, ...browserMethods]);
    const expected = [...rustMethods]
      .filter((method) => !EXCLUDED_RUST_METHODS.has(method))
      .sort();
    expect([...IMPLEMENTED_PLATFORM_METHODS].sort()).toEqual(expected);
    expect(new Set(IMPLEMENTED_PLATFORM_METHODS).size).toBe(IMPLEMENTED_PLATFORM_METHODS.length);
    expect(IMPLEMENTED_PLATFORM_METHODS).toContain("openUpdateStatusWindow");
    for (const excluded of EXCLUDED_RUST_METHODS) {
      expect(IMPLEMENTED_PLATFORM_METHODS).not.toContain(excluded);
    }
  });

  it("keeps IMPLEMENTED_PLATFORM_EVENTS identical to SUPPORTED_PLATFORM_EVENTS", () => {
    const rustEvents = rustStringArrayConst(
      "../../src-tauri/src/platform/mod.rs",
      "SUPPORTED_PLATFORM_EVENTS",
    );
    expect(rustEvents.length).toBeGreaterThan(0);
    expect([...IMPLEMENTED_PLATFORM_EVENTS].sort()).toEqual([...new Set(rustEvents)].sort());
    expect(new Set(IMPLEMENTED_PLATFORM_EVENTS).size).toBe(IMPLEMENTED_PLATFORM_EVENTS.length);
  });

  it("registers the platform bridge commands and main-window capabilities, including respond", () => {
    const commands = rustRegisteredCommands();
    for (const command of [
      "witcode_platform_call",
      "witcode_platform_subscribe",
      "witcode_platform_unsubscribe",
      "witcode_platform_respond",
      "witcode_hub_peer_connect",
      "witcode_hub_peer_disconnect",
      "witcode_hub_peer_respond",
      "witcode_hub_peer_status",
    ]) {
      expect(commands, `${command} must be registered in generate_handler!`).toContain(command);
    }
    const permissions = capabilityPermissions();
    for (const permission of [
      "allow-witcode-platform-call",
      "allow-witcode-platform-subscribe",
      "allow-witcode-platform-unsubscribe",
      "allow-witcode-platform-respond",
      "allow-witcode-hub-peer-connect",
      "allow-witcode-hub-peer-disconnect",
      "allow-witcode-hub-peer-respond",
      "allow-witcode-hub-peer-status",
    ]) {
      expect(permissions, `${permission} must be granted in capabilities/default.json`).toContain(
        permission,
      );
    }
  });
});
