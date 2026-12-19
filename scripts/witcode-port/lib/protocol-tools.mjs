// Extracts V4 protocol contract (methods/notifications/commands/topics/schemas),
// built-in tool entries (+ session-control tools), and provider-builtin summary.

import { readFileSync } from "node:fs";
import path from "node:path";
import posix from "node:path/posix";
import {
  assertExists,
  assertFile,
  compareStrings,
  compactObject,
  fail,
  getPropertyAssignment,
  getPropertyInitializer,
  lineOf,
  normalizeWhitespace,
  parseTsFile,
  propertyNameText,
  readText,
  relPosix,
  sha256File,
  sortUnique,
  walkFiles,
} from "./common.mjs";

function isTestOrExample(abs) {
  const name = path.basename(abs);
  return /\.(test|spec|example)\.(ts|tsx)$/.test(name) || name.endsWith(".test-d.ts");
}

// ---------------------------------------------------------------------------
// V4 protocol
// ---------------------------------------------------------------------------

export function extractV4Protocol({ ts, refRoot, warnings }) {
  const rootAbs = path.join(refRoot, "packages/shared/src/zcode-protocol-v4");
  assertFile(path.join(rootAbs, "transport.ts"), "packages/shared/src/zcode-protocol-v4/transport.ts");
  const filePaths = walkFiles(
    rootAbs,
    (abs) => abs.endsWith(".ts") && !abs.endsWith(".d.ts") && !isTestOrExample(abs),
  );
  if (filePaths.length === 0) fail("No TypeScript sources found in the V4 protocol directory");

  const files = filePaths.map((abs) => {
    const rel = relPosix(refRoot, abs);
    const sf = parseTsFile(ts, abs, readText(abs));
    return { abs, rel, sf };
  });

  // Global string constants within protocol-v4 (top-level const literal).
  const globalStrings = new Map();
  for (const file of files) {
    for (const stmt of file.sf.statements) {
      if (!ts.isVariableStatement(stmt)) continue;
      for (const decl of stmt.declarationList.declarations) {
        if (!ts.isIdentifier(decl.name) || !decl.initializer) continue;
        let init = decl.initializer;
        while (ts.isAsExpression(init) || ts.isSatisfiesExpression(init)) init = init.expression;
        if (ts.isStringLiteral(init) || ts.isNoSubstitutionTemplateLiteral(init)) {
          if (!globalStrings.has(decl.name.text)) globalStrings.set(decl.name.text, new Set());
          globalStrings.get(decl.name.text).add(init.text);
        }
      }
    }
  }

  function resolveString(node, sf, seen = new Set()) {
    if (!node) return null;
    let n = node;
    while (ts.isAsExpression(n) || ts.isSatisfiesExpression(n) || ts.isParenthesizedExpression(n)) {
      n = n.expression;
    }
    if (ts.isStringLiteral(n) || ts.isNoSubstitutionTemplateLiteral(n)) return n.text;
    if (ts.isIdentifier(n)) {
      if (seen.has(n.text)) return null;
      const nextSeen = new Set(seen);
      nextSeen.add(n.text);
      for (const stmt of sf.statements) {
        if (!ts.isVariableStatement(stmt)) continue;
        for (const decl of stmt.declarationList.declarations) {
          if (ts.isIdentifier(decl.name) && decl.name.text === n.text && decl.initializer) {
            const v = resolveString(decl.initializer, sf, nextSeen);
            if (v !== null) return v;
          }
        }
      }
      const candidates = globalStrings.get(n.text);
      if (candidates && candidates.size === 1) return [...candidates][0];
      return null;
    }
    if (ts.isBinaryExpression(n) && n.operatorToken.kind === ts.SyntaxKind.PlusToken) {
      const l = resolveString(n.left, sf, seen);
      const r = resolveString(n.right, sf, seen);
      return l !== null && r !== null ? l + r : null;
    }
    if (ts.isTemplateExpression(n)) {
      let out = n.head.text;
      for (const span of n.templateSpans) {
        const inner = resolveString(span.expression, sf, seen);
        if (inner === null) return null;
        out += inner + span.literal.text;
      }
      return out;
    }
    return null;
  }

  function findExportedObjectVar(relFile, varName) {
    const file = files.find((f) => f.rel === relFile);
    if (!file) fail(`Missing V4 protocol file: ${relFile}`);
    for (const stmt of file.sf.statements) {
      if (!ts.isVariableStatement(stmt)) continue;
      for (const decl of stmt.declarationList.declarations) {
        if (ts.isIdentifier(decl.name) && decl.name.text === varName && decl.initializer) {
          let init = decl.initializer;
          while (ts.isAsExpression(init) || ts.isSatisfiesExpression(init)) init = init.expression;
          if (ts.isObjectLiteralExpression(init)) return { node: init, file };
        }
      }
    }
    fail(`Could not find object literal ${varName} in ${relFile}`);
  }

  function readStringMapObject(relFile, varName) {
    const { node, file } = findExportedObjectVar(relFile, varName);
    const entries = [];
    for (const prop of node.properties) {
      if (ts.isSpreadAssignment(prop)) {
        warnings.push(`v4-protocol: spread inside ${varName} ignored (${relFile})`);
        continue;
      }
      const key = propertyNameText(ts, file.sf, prop.name);
      if (!key) continue;
      const init = ts.isPropertyAssignment(prop) ? prop.initializer : null;
      const value = resolveString(init, file.sf);
      if (value === null) {
        fail(`v4-protocol: could not statically resolve value of ${varName}.${key} in ${relFile}`);
      }
      entries.push({ key, value, line: lineOf(file.sf, prop) });
    }
    return { entries, file, node };
  }

  const methodsMap = readStringMapObject(
    "packages/shared/src/zcode-protocol-v4/transport.ts",
    "V4_METHODS",
  );
  const notificationsMap = readStringMapObject(
    "packages/shared/src/zcode-protocol-v4/transport.ts",
    "V4_NOTIFICATIONS",
  );

  const commandSchemas = findExportedObjectVar(
    "packages/shared/src/zcode-protocol-v4/command.ts",
    "commandPayloadSchemas",
  );
  const commandPayloadSchemaNames = [];
  for (const prop of commandSchemas.node.properties) {
    if (ts.isSpreadAssignment(prop)) {
      warnings.push("v4-protocol: spread inside commandPayloadSchemas ignored");
      continue;
    }
    const key = propertyNameText(ts, commandSchemas.file.sf, prop.name);
    if (key) commandPayloadSchemaNames.push(key);
  }
  commandPayloadSchemaNames.sort(compareStrings);
  if (commandPayloadSchemaNames.length === 0) fail("commandPayloadSchemas has zero keys");

  const methods = methodsMap.entries
    .map(({ key, value, line }) => ({ key, method: value, line }))
    .sort((a, b) => compareStrings(a.method, b.method) || compareStrings(a.key, b.key));
  const notifications = notificationsMap.entries
    .map(({ key, value, line }) => ({ key, notification: value, line }))
    .sort((a, b) => compareStrings(a.notification, b.notification));

  // Schema exports: top-level exported const names ending in "Schema".
  const schemaExports = [];
  for (const file of files) {
    for (const stmt of file.sf.statements) {
      if (!ts.isVariableStatement(stmt)) continue;
      const exported = stmt.modifiers?.some((m) => m.kind === ts.SyntaxKind.ExportKeyword);
      if (!exported) continue;
      for (const decl of stmt.declarationList.declarations) {
        if (!ts.isIdentifier(decl.name)) continue;
        if (!/Schema$/.test(decl.name.text)) continue;
        schemaExports.push({
          name: decl.name.text,
          file: file.rel,
          line: lineOf(file.sf, decl),
        });
      }
    }
  }
  schemaExports.sort((a, b) => compareStrings(a.name, b.name) || compareStrings(a.file, b.file));

  // Topic constants and patterns.
  const staticTopics = [];
  for (const file of files) {
    for (const stmt of file.sf.statements) {
      if (!ts.isVariableStatement(stmt)) continue;
      const exported = stmt.modifiers?.some((m) => m.kind === ts.SyntaxKind.ExportKeyword);
      if (!exported) continue;
      for (const decl of stmt.declarationList.declarations) {
        if (!ts.isIdentifier(decl.name) || !decl.initializer) continue;
        const value = resolveString(decl.initializer, file.sf);
        if (value === null) continue;
        if (/_TOPIC$/.test(decl.name.text) || /^controller\//.test(value)) {
          staticTopics.push({
            name: decl.name.text,
            topic: value,
            file: file.rel,
            line: lineOf(file.sf, decl),
          });
        }
      }
    }
  }
  staticTopics.sort((a, b) => compareStrings(a.topic, b.topic) || compareStrings(a.name, b.name));

  function functionTopicRole(fnName) {
    if (/^parse[A-Za-z0-9]*Topic$/.test(fnName)) return "parser";
    if (/Topic$/.test(fnName)) return "builder";
    return null;
  }

  const topicPatternMap = new Map(); // prefix -> { pattern, prefix, builderFunctions, parserFunctions, file }
  for (const file of files) {
    const visit = (node) => {
      if (
        ts.isFunctionDeclaration(node) &&
        node.name &&
        ts.isIdentifier(node.name) &&
        node.body &&
        /Topic/.test(node.name.text)
      ) {
        const role = functionTopicRole(node.name.text);
        if (role) {
          const collectReturnTemplates = (n) => {
            if (
              ts.isReturnStatement(n) &&
              n.expression &&
              ts.isTemplateExpression(n.expression)
            ) {
              const tpl = n.expression;
              let pattern = tpl.head.text;
              for (const span of tpl.templateSpans) {
                pattern += `<${normalizeWhitespace(span.expression.getText(file.sf))}>${span.literal.text}`;
              }
              const prefix = tpl.head.text;
              if (!topicPatternMap.has(prefix)) {
                topicPatternMap.set(prefix, {
                  pattern,
                  prefix,
                  builderFunctions: [],
                  parserFunctions: [],
                  file: file.rel,
                });
              }
              const entry = topicPatternMap.get(prefix);
              entry.builderFunctions = sortUnique([...entry.builderFunctions, node.name.text]);
            }
            ts.forEachChild(n, collectReturnTemplates);
          };
          const collectParsePrefixes = (n) => {
            if (
              ts.isCallExpression(n) &&
              ts.isPropertyAccessExpression(n.expression) &&
              n.expression.name.text === "startsWith" &&
              n.arguments[0] &&
              (ts.isStringLiteral(n.arguments[0]) || ts.isNoSubstitutionTemplateLiteral(n.arguments[0]))
            ) {
              const prefix = n.arguments[0].text;
              const { pattern } = {
                pattern: `${prefix}<${node.parameters?.[0]?.name?.getText(file.sf) ?? "id"}>`,
              };
              if (!topicPatternMap.has(prefix)) {
                topicPatternMap.set(prefix, {
                  pattern,
                  prefix,
                  builderFunctions: [],
                  parserFunctions: [],
                  file: file.rel,
                });
              }
              const entry = topicPatternMap.get(prefix);
              entry.parserFunctions = sortUnique([...entry.parserFunctions, node.name.text]);
            }
            ts.forEachChild(n, collectParsePrefixes);
          };
          if (role === "builder") collectReturnTemplates(node.body);
          if (role === "parser") collectParsePrefixes(node.body);
        }
      }
      ts.forEachChild(node, visit);
    };
    visit(file.sf);
  }
  const topicPatterns = [...topicPatternMap.values()].sort((a, b) => compareStrings(a.pattern, b.pattern));
  if (topicPatterns.length === 0) {
    warnings.push("v4-protocol: no topic patterns discovered from *Topic functions");
  }

  const wireProtocolVersionEntry = (() => {
    for (const file of files) {
      for (const stmt of file.sf.statements) {
        if (!ts.isVariableStatement(stmt)) continue;
        for (const decl of stmt.declarationList.declarations) {
          if (!ts.isIdentifier(decl.name) || decl.name.text !== "V4_WIRE_PROTOCOL_VERSION") continue;
          let init = decl.initializer;
          while (init && (ts.isAsExpression(init) || ts.isSatisfiesExpression(init))) init = init.expression;
          if (init && (ts.isNumericLiteral(init) || ts.isStringLiteral(init))) {
            return ts.isNumericLiteral(init) ? Number(init.text) : init.text;
          }
        }
      }
    }
    return null;
  })();

  const baseFiles = [
    "packages/shared/src/zcode-protocol-v4/transport.ts",
    "packages/shared/src/zcode-protocol-v4/command.ts",
    "packages/shared/src/zcode-protocol-v4/controller.ts",
    "packages/shared/src/zcode-protocol-v4/sessions-index.ts",
    "packages/shared/src/zcode-protocol-v4/workspace-config.ts",
  ];

  const commandSchemaEntries = [];
  for (const prop of commandSchemas.node.properties) {
    if (ts.isSpreadAssignment(prop)) continue;
    const key = propertyNameText(ts, commandSchemas.file.sf, prop.name);
    if (key) commandSchemaEntries.push(key);
  }
  commandSchemaEntries.sort(compareStrings);

  const output = {
    schemaVersion: 1,
    summary: {
      methods: methods.length,
      notifications: notifications.length,
      commandPayloadSchemas: commandPayloadSchemaNames.length,
      schemaExports: schemaExports.length,
      staticTopics: staticTopics.length,
      topicPatterns: topicPatterns.length,
      wireProtocolVersion: wireProtocolVersionEntry,
    },
    wireProtocolVersion: wireProtocolVersionEntry,
    methods,
    notifications,
    commandPayloadSchemas: commandSchemaEntries,
    topics: {
      static: staticTopics,
      patterns: topicPatterns,
    },
    schemaExports,
    sourceFiles: sortUnique([...baseFiles, ...files.map((f) => f.rel)]),
  };
  return { output };
}

// ---------------------------------------------------------------------------
// Built-in tools
// ---------------------------------------------------------------------------

export function extractTools({ ts, refRoot, warnings }) {
  const handlersAbs = path.join(refRoot, "apps/zcode-cli/packages/core/src/tool/handlers");
  assertExists(handlersAbs, "apps/zcode-cli/packages/core/src/tool/handlers");
  const coreToolRoot = path.join(refRoot, "apps/zcode-cli/packages/core/src/tool");
  const contractsRoot = path.join(refRoot, "apps/zcode-cli/packages/contracts/src");

  const allToolFiles = [
    ...walkFiles(coreToolRoot, (abs) => abs.endsWith(".ts") && !isTestOrExample(abs)),
    ...walkFiles(contractsRoot, (abs) => abs.endsWith(".ts") && !isTestOrExample(abs)),
  ];
  const parsedAll = allToolFiles.map((abs) => {
    const rel = relPosix(refRoot, abs);
    const sf = parseTsFile(ts, abs, readText(abs));
    return { abs, rel, sf };
  });

  // Global unique string/primitive constants across core/src/tool + contracts/src.
  const globalStrings = new Map();
  const globalPrimitives = new Map();
  for (const file of parsedAll) {
    for (const stmt of file.sf.statements) {
      if (!ts.isVariableStatement(stmt)) continue;
      for (const decl of stmt.declarationList.declarations) {
        if (!ts.isIdentifier(decl.name) || !decl.initializer) continue;
        let init = decl.initializer;
        while (ts.isAsExpression(init) || ts.isSatisfiesExpression(init)) init = init.expression;
        if (ts.isStringLiteral(init) || ts.isNoSubstitutionTemplateLiteral(init)) {
          if (!globalStrings.has(decl.name.text)) globalStrings.set(decl.name.text, new Set());
          globalStrings.get(decl.name.text).add(init.text);
          if (!globalPrimitives.has(decl.name.text)) globalPrimitives.set(decl.name.text, new Set());
          globalPrimitives.get(decl.name.text).add(init.text);
        } else if (ts.isNumericLiteral(init)) {
          if (!globalPrimitives.has(decl.name.text)) globalPrimitives.set(decl.name.text, new Set());
          globalPrimitives.get(decl.name.text).add(Number(init.text.replace(/_/g, "")));
        } else if (init.kind === ts.SyntaxKind.TrueKeyword || init.kind === ts.SyntaxKind.FalseKeyword) {
          if (!globalPrimitives.has(decl.name.text)) globalPrimitives.set(decl.name.text, new Set());
          globalPrimitives.get(decl.name.text).add(init.kind === ts.SyntaxKind.TrueKeyword);
        }
      }
    }
  }
  const ambiguousStrings = new Set();
  for (const [name, vals] of globalStrings) if (vals.size > 1) ambiguousStrings.add(name);

  const handlerFiles = parsedAll.filter(
    (f) => f.rel.startsWith("apps/zcode-cli/packages/core/src/tool/handlers/"),
  );
  if (handlerFiles.length === 0) fail("No files found under tool/handlers");

  function makeFileContext(file) {
    const topLevelVars = new Map();
    const topLevelFunctions = new Map();
    const localStrings = new Map();
    for (const stmt of file.sf.statements) {
      if (ts.isVariableStatement(stmt)) {
        for (const decl of stmt.declarationList.declarations) {
          if (!ts.isIdentifier(decl.name) || !decl.initializer) continue;
          topLevelVars.set(decl.name.text, decl.initializer);
          let init = decl.initializer;
          while (ts.isAsExpression(init) || ts.isSatisfiesExpression(init)) init = init.expression;
          if (ts.isStringLiteral(init) || ts.isNoSubstitutionTemplateLiteral(init)) {
            localStrings.set(decl.name.text, init.text);
          }
        }
      } else if (ts.isFunctionDeclaration(stmt) && stmt.name) {
        topLevelFunctions.set(stmt.name.text, stmt);
      }
    }
    return { ...file, topLevelVars, topLevelFunctions, localStrings };
  }

  function unwrapExpression(ts, node) {
    let n = node;
    while (
      n &&
      (ts.isAsExpression(n) ||
        ts.isSatisfiesExpression(n) ||
        ts.isParenthesizedExpression(n) ||
        ts.isNonNullExpression(n))
    ) {
      n = n.expression;
    }
    return n;
  }

  function resolveStringValue(node, file, seen = new Set()) {
    if (!node) return null;
    const n = unwrapExpression(ts, node);
    if (ts.isStringLiteral(n) || ts.isNoSubstitutionTemplateLiteral(n)) return n.text;
    if (ts.isIdentifier(n)) {
      if (seen.has(n.text)) return null;
      if (file.localStrings.has(n.text)) return file.localStrings.get(n.text);
      const next = new Set(seen);
      next.add(n.text);
      if (file.topLevelVars.has(n.text)) {
        const localExpr = file.topLevelVars.get(n.text);
        const v = resolveStringValue(localExpr, file, next);
        if (v !== null) return v;
        const p = resolvePrimitiveValue(localExpr, file, next);
        if (p.resolved && (typeof p.value === "number" || typeof p.value === "boolean")) {
          return String(p.value);
        }
      }
      if (globalStrings.has(n.text) && !ambiguousStrings.has(n.text)) {
        return [...globalStrings.get(n.text)][0];
      }
      if (globalPrimitives.has(n.text) && globalPrimitives.get(n.text).size === 1) {
        const [value] = globalPrimitives.get(n.text);
        if (typeof value === "number" || typeof value === "boolean") return String(value);
      }
      return null;
    }
    if (
      ts.isCallExpression(n) &&
      ts.isPropertyAccessExpression(n.expression) &&
      n.expression.name.text === "join"
    ) {
      const arrExpr = unwrapExpression(ts, n.expression.expression);
      let arrNode = null;
      if (ts.isArrayLiteralExpression(arrExpr)) arrNode = arrExpr;
      else if (ts.isIdentifier(arrExpr) && file.topLevelVars.has(arrExpr.text)) {
        const init = unwrapExpression(ts, file.topLevelVars.get(arrExpr.text));
        if (ts.isArrayLiteralExpression(init)) arrNode = init;
      }
      if (arrNode && n.arguments.length <= 1) {
        const sep = n.arguments[0] ? resolveStringValue(n.arguments[0], file, seen) : ",";
        if (sep !== null) {
          const parts = [];
          let ok = true;
          for (const el of arrNode.elements) {
            if (ts.isSpreadElement(el)) {
              ok = false;
              break;
            }
            const v = resolveStringValue(el, file, seen);
            if (v === null) {
              ok = false;
              break;
            }
            parts.push(v);
          }
          if (ok) return parts.join(sep);
        }
      }
    }
    if (ts.isBinaryExpression(n) && n.operatorToken.kind === ts.SyntaxKind.PlusToken) {
      const l = resolveStringValue(n.left, file, seen);
      const r = resolveStringValue(n.right, file, seen);
      return l !== null && r !== null ? l + r : null;
    }
    if (ts.isTemplateExpression(n)) {
      let out = n.head.text;
      for (const span of n.templateSpans) {
        const inner = resolveStringValue(span.expression, file, seen);
        if (inner === null) return null;
        out += inner + span.literal.text;
      }
      return out;
    }
    return null;
  }

  function resolvePrimitiveValue(node, file, seen = new Set()) {
    if (!node) return { resolved: false, value: null };
    const n = unwrapExpression(ts, node);
    if (n.kind === ts.SyntaxKind.TrueKeyword) return { resolved: true, value: true };
    if (n.kind === ts.SyntaxKind.FalseKeyword) return { resolved: true, value: false };
    if (ts.isNumericLiteral(n)) return { resolved: true, value: Number(n.text.replace(/_/g, "")) };
    if (ts.isPrefixUnaryExpression(n) && n.operator === ts.SyntaxKind.MinusToken && ts.isNumericLiteral(n.operand)) {
      return { resolved: true, value: -Number(n.operand.text.replace(/_/g, "")) };
    }
    if (ts.isStringLiteral(n) || ts.isNoSubstitutionTemplateLiteral(n)) {
      return { resolved: true, value: n.text };
    }
    if (ts.isIdentifier(n)) {
      if (seen.has(n.text)) return { resolved: false, value: null };
      const next = new Set(seen);
      next.add(n.text);
      const localInit = file.topLevelVars.get(n.text);
      if (localInit) return resolvePrimitiveValue(localInit, file, next);
      const s = resolveStringValue(n, file, next);
      if (s !== null) return { resolved: true, value: s };
      if (globalPrimitives.has(n.text) && globalPrimitives.get(n.text).size === 1) {
        return { resolved: true, value: [...globalPrimitives.get(n.text)][0] };
      }
      return { resolved: false, value: null };
    }
    if (ts.isPropertyAccessExpression(n)) {
      const obj = resolveObjectExpression(n.expression, file, seen);
      if (obj) {
        const prop = getPropertyAssignment(obj.node, ts, obj.file.sf, propertyNameText(ts, obj.file.sf, n.name));
        if (prop && ts.isPropertyAssignment(prop)) {
          return resolvePrimitiveValue(prop.initializer, obj.file, seen);
        }
      }
    }
    const s = resolveStringValue(n, file, seen);
    if (s !== null) return { resolved: true, value: s };
    return { resolved: false, value: null };
  }

  function resolveStringArray(node, file) {
    if (!node) return { present: false, resolved: false, value: null };
    const n = unwrapExpression(ts, node);
    if (!ts.isArrayLiteralExpression(n)) return { present: true, resolved: false, value: null };
    const out = [];
    for (const el of n.elements) {
      if (ts.isSpreadElement(el)) return { present: true, resolved: false, value: null };
      const v = resolveStringValue(el, file);
      if (v === null) return { present: true, resolved: false, value: null };
      out.push(v);
    }
    return { present: true, resolved: true, value: out };
  }

  function resolveObjectExpression(node, file, seen = new Set()) {
    if (!node) return null;
    const n = unwrapExpression(ts, node);
    if (ts.isObjectLiteralExpression(n)) return { node: n, file };
    if (ts.isIdentifier(n)) {
      if (seen.has(n.text)) return null;
      const init = file.topLevelVars.get(n.text);
      if (!init) return null;
      const next = new Set(seen);
      next.add(n.text);
      return resolveObjectExpression(init, file, next);
    }
    if (ts.isPropertyAccessExpression(n)) {
      const obj = resolveObjectExpression(n.expression, file, seen);
      if (!obj) return null;
      const prop = getPropertyAssignment(obj.node, ts, obj.file.sf, propertyNameText(ts, obj.file.sf, n.name));
      if (!prop || !ts.isPropertyAssignment(prop)) return null;
      return resolveObjectExpression(prop.initializer, obj.file, seen);
    }
    if (ts.isCallExpression(n)) {
      const fn = resolveFactoryObject(n, file);
      if (fn) return fn;
    }
    return null;
  }

  function resolveFactoryObject(callNode, file) {
    if (!ts.isCallExpression(callNode)) return null;
    let fnName = null;
    if (ts.isIdentifier(callNode.expression)) fnName = callNode.expression.text;
    if (!fnName) return null;
    const fn = file.topLevelFunctions.get(fnName);
    if (!fn || !fn.body) return null;
    let found = null;
    const visitFn = (n) => {
      if (found) return;
      if (n !== fn && ts.isFunctionLike(n)) return;
      if (ts.isReturnStatement(n) && n.expression) {
        const target = unwrapExpression(ts, n.expression);
        if (ts.isObjectLiteralExpression(target)) {
          found = { node: target, file };
          return;
        }
      }
      ts.forEachChild(n, visitFn);
    };
    visitFn(fn.body);
    return found;
  }

  function mergeObjectProperties(objNode, file, seen = new Set()) {
    const props = new Map();
    const unresolvedSpreads = [];
    for (const prop of objNode.properties) {
      if (ts.isSpreadAssignment(prop)) {
        const target = resolveObjectExpression(prop.expression, file);
        if (target) {
          const nested = mergeObjectProperties(target.node, target.file, seen);
          for (const [k, v] of nested.props) props.set(k, v);
          unresolvedSpreads.push(...nested.unresolvedSpreads);
        } else {
          unresolvedSpreads.push(normalizeWhitespace(prop.expression.getText(file.sf)));
        }
        continue;
      }
      if (ts.isPropertyAssignment(prop)) {
        const key = propertyNameText(ts, file.sf, prop.name);
        if (key) props.set(key, { node: prop.initializer, kind: "property" });
      } else if (ts.isShorthandPropertyAssignment(prop)) {
        props.set(prop.name.text, { node: prop.name, kind: "shorthand" });
      } else if (ts.isMethodDeclaration(prop)) {
        const key = propertyNameText(ts, file.sf, prop.name);
        if (key) props.set(key, { node: prop, kind: "method" });
      }
    }
    return { props, unresolvedSpreads };
  }

  function extractMetadataFields(metadataProps, file) {
    const unresolvedFields = [];
    const fieldMap = {};
    const readPrimitive = (field) => {
      const p = metadataProps.get(field);
      if (!p) return null;
      const r = resolvePrimitiveValue(p.node, file);
      if (!r.resolved) unresolvedFields.push(field);
      return r.resolved ? r.value : null;
    };
    const readString = (field) => {
      const p = metadataProps.get(field);
      if (!p) return { value: null, status: "absent" };
      const v = resolveStringValue(p.node, file);
      if (v === null) {
        unresolvedFields.push(field);
        return { value: null, status: "unresolved" };
      }
      return { value: v, status: "resolved" };
    };

    const nameRes = readString("name");
    const descRes = readString("description");
    const metadata = {
      name: nameRes.value,
      description: descRes.value,
      readOnly: readPrimitive("readOnly"),
      destructive: readPrimitive("destructive"),
      concurrentSafe: readPrimitive("concurrentSafe"),
      needsApproval: readPrimitive("needsApproval"),
      riskLevel: readPrimitive("riskLevel"),
      sideEffectScope: readPrimitive("sideEffectScope"),
      timeoutMs: readPrimitive("timeoutMs"),
      maxOutputBytes: readPrimitive("maxOutputBytes"),
      shouldDefer: readPrimitive("shouldDefer"),
      alwaysLoad: readPrimitive("alwaysLoad"),
      providerVisible: readPrimitive("providerVisible"),
      allowedInPlanMode: readPrimitive("allowedInPlanMode"),
      requiresUserInteraction: readPrimitive("requiresUserInteraction"),
      stopTurnOnSuccess: readPrimitive("stopTurnOnSuccess"),
      searchHint: readString("searchHint").value,
    };
    return {
      metadata,
      metadataName: metadata.name,
      description: metadata.description,
      descriptionStatus: descRes.status,
      unresolvedFields,
    };
  }

  function extractPermission(rootProps, file) {
    const permEntry = rootProps.get("permission");
    if (!permEntry) return { value: null, unresolvedFields: [], spreads: [] };
    let permObj = null;
    const unwrapped = unwrapExpression(ts, permEntry.node);
    if (ts.isObjectLiteralExpression(unwrapped)) permObj = { node: unwrapped, file };
    else permObj = resolveObjectExpression(permEntry.node, file);
    if (!permObj) {
      return {
        value: null,
        unresolvedFields: ["permission"],
        spreads: [],
        expression: normalizeWhitespace(permEntry.node.getText(file.sf)),
      };
    }
    const merged = mergeObjectProperties(permObj.node, permObj.file);
    const unresolvedFields = [];
    const readPrimitive = (field) => {
      const p = merged.props.get(field);
      if (!p) return null;
      const r = resolvePrimitiveValue(p.node, permObj.file);
      if (!r.resolved) unresolvedFields.push(field);
      return r.resolved ? r.value : null;
    };
    const readArray = (field) => {
      const p = merged.props.get(field);
      if (!p) return null;
      const r = resolveStringArray(p.node, permObj.file);
      if (!r.resolved) unresolvedFields.push(field);
      return r.resolved ? r.value : null;
    };
    const value = {
      permission: readPrimitive("permission"),
      riskLevel: readPrimitive("riskLevel"),
      sideEffectScope: readPrimitive("sideEffectScope"),
      needsApproval: readPrimitive("needsApproval"),
      alwaysAsk: readPrimitive("alwaysAsk"),
      denyPriority: readPrimitive("denyPriority"),
      patternSources: readArray("patternSources"),
      alwaysAllowPatternSources: readArray("alwaysAllowPatternSources"),
      reason: readPrimitive("reason"),
      unresolvedFields: sortUnique(unresolvedFields),
      unresolvedSpreads: merged.unresolvedSpreads,
      ...(merged.spreads ? { spreads: merged.spreads } : {}),
    };
    return { value, unresolvedFields: value.unresolvedFields, spreads: merged.unresolvedSpreads };
  }

  function extractToolFromObjectLiteral(objNode, file, meta) {
    const rootProps = mergeObjectProperties(objNode, file);
    const merged = rootProps.props;
    const metadataEntry = merged.get("metadata");
    let metadataProps = new Map();
    let metadataUnresolvedSpreads = [];
    if (metadataEntry) {
      let metaObj = null;
      const unwrapped = unwrapExpression(ts, metadataEntry.node);
      if (ts.isObjectLiteralExpression(unwrapped)) metaObj = { node: unwrapped, file };
      else metaObj = resolveObjectExpression(metadataEntry.node, file);
      if (metaObj) {
        const m = mergeObjectProperties(metaObj.node, metaObj.file);
        metadataProps = m.props;
        metadataUnresolvedSpreads = m.unresolvedSpreads;
      } else {
        warnings.push(`tools: unresolved metadata object for ${meta.exportName} (${file.rel})`);
      }
    }
    const metaFields = extractMetadataFields(metadataProps, file);
    const capabilityEntry = merged.get("capability");
    const capability = capabilityEntry ? resolveStringValue(capabilityEntry.node, file) : null;
    const aliasesEntry = merged.get("aliases");
    const aliasesRes = aliasesEntry
      ? resolveStringArray(aliasesEntry.node, file)
      : { present: false, resolved: false, value: null };
    const permission = extractPermission(merged, file);

    const unresolvedFields = [...metaFields.unresolvedFields];
    if (capabilityEntry && capability === null) unresolvedFields.push("capability");
    if (aliasesEntry && !aliasesRes.resolved) unresolvedFields.push("aliases");

    return {
      exportName: meta.exportName,
      sourceFile: file.rel,
      line: meta.line,
      definitionForm: meta.definitionForm,
      ...(meta.factoryName ? { factoryName: meta.factoryName } : {}),
      metadataName: metaFields.metadataName,
      name: metaFields.metadataName,
      description: metaFields.description,
      descriptionStatus: metaFields.descriptionStatus,
      capability,
      aliases: aliasesRes.resolved ? aliasesRes.value : null,
      metadata: metaFields.metadata,
      permission: permission.value,
      unresolvedFields: sortUnique(unresolvedFields),
      unresolvedSpreads: sortUnique([...rootProps.unresolvedSpreads, ...metadataUnresolvedSpreads]),
    };
  }

  // Parse builtInTools registry first.
  const builtInToolsFile = handlerFiles.find(
    (f) => f.rel === "apps/zcode-cli/packages/core/src/tool/handlers/index.ts",
  );
  if (!builtInToolsFile) fail("Missing tool/handlers/index.ts");
  const builtInCtx = makeFileContext(builtInToolsFile);
  let builtInToolsArray = null;
  for (const stmt of builtInToolsFile.sf.statements) {
    if (!ts.isVariableStatement(stmt)) continue;
    for (const decl of stmt.declarationList.declarations) {
      if (ts.isIdentifier(decl.name) && decl.name.text === "builtInTools" && decl.initializer) {
        const init = unwrapExpression(ts, decl.initializer);
        if (ts.isArrayLiteralExpression(init)) builtInToolsArray = init;
      }
    }
  }
  if (!builtInToolsArray) fail("Could not find builtInTools array in tool/handlers/index.ts");
  const registeredExports = new Set();
  const builtInSpreads = [];
  let builtInEntryCount = 0;
  for (const el of builtInToolsArray.elements) {
    if (ts.isIdentifier(el)) {
      registeredExports.add(el.text);
      builtInEntryCount += 1;
    } else if (ts.isSpreadElement(el)) {
      builtInSpreads.push(normalizeWhitespace(el.getText(builtInToolsFile.sf)));
    }
  }

  const tools = [];
  const toolDeclFiles = new Set();
  for (const rawFile of handlerFiles) {
    const file = makeFileContext(rawFile);
    for (const stmt of file.sf.statements) {
      if (!ts.isVariableStatement(stmt)) continue;
      for (const decl of stmt.declarationList.declarations) {
        if (!ts.isIdentifier(decl.name) || !decl.initializer) continue;
        const typeText = decl.type ? normalizeWhitespace(decl.type.getText(file.sf)) : "";
        if (typeText !== "ToolEntry") continue;
        const exportName = decl.name.text;
        let init = unwrapExpression(ts, decl.initializer);
        let objNode = null;
        let definitionForm = null;
        let factoryName = null;
        if (ts.isObjectLiteralExpression(init)) {
          objNode = init;
          definitionForm = "object-literal";
        } else if (ts.isCallExpression(init)) {
          factoryName = normalizeWhitespace(init.expression.getText(file.sf));
          const resolved = resolveFactoryObject(init, file);
          if (resolved) {
            objNode = resolved.node;
            // resolveFactoryObject returns the top-level function's object literal in same file
            if (resolved.file.rel !== file.rel) objNode = null;
          }
          definitionForm = "factory-call";
        }
        if (!objNode) {
          warnings.push(`tools: could not resolve initializer of ${exportName} (${file.rel})`);
          toolDeclFiles.add(file.rel);
          tools.push({
            exportName,
            sourceFile: file.rel,
            line: lineOf(file.sf, decl),
            definitionForm: definitionForm ?? ts.SyntaxKind[init.kind],
            ...(factoryName ? { factoryName } : {}),
            metadataName: null,
            name: null,
            description: null,
            descriptionStatus: "unresolved",
            capability: null,
            aliases: null,
            metadata: null,
            permission: null,
            unresolvedFields: ["initializer"],
            unresolvedSpreads: [],
            registeredInBuiltInTools: registeredExports.has(exportName),
          });
          continue;
        }
        const tool = extractToolFromObjectLiteral(objNode, file, {
          exportName,
          line: lineOf(file.sf, decl),
          definitionForm,
          factoryName,
        });
        tool.registeredInBuiltInTools = registeredExports.has(exportName);
        tool.registrationBasis = tool.registeredInBuiltInTools
          ? "listed in builtInTools array"
          : "not listed directly in builtInTools array (may be conditional, factory, legacy, or commented out)";
        tools.push(tool);
        toolDeclFiles.add(file.rel);
        if (!tool.metadataName) {
          warnings.push(`tools: unresolved metadata.name for ${exportName} (${file.rel})`);
        }
      }
    }
  }
  if (tools.length === 0) fail("No `: ToolEntry =` declarations found in tool/handlers");
  tools.sort(
    (a, b) =>
      compareStrings(a.metadataName ?? a.exportName, b.metadataName ?? b.exportName) ||
      compareStrings(a.exportName, b.exportName),
  );

  // Session-control dynamically generated tool names.
  const scAbs = path.join(refRoot, "apps/zcode-cli/packages/core/src/tool/session-control/index.ts");
  assertFile(scAbs, "apps/zcode-cli/packages/core/src/tool/session-control/index.ts");
  const scSf = parseTsFile(ts, scAbs, readText(scAbs));
  const collectNameProps = (node) => {
    const out = [];
    const visit = (n) => {
      if (
        ts.isPropertyAssignment(n) &&
        propertyNameText(ts, scSf, n.name) === "name" &&
        n.initializer &&
        ts.isStringLiteral(n.initializer)
      ) {
        out.push(n.initializer.text);
      }
      ts.forEachChild(n, visit);
    };
    visit(node);
    return sortUnique(out);
  };
  let commonDefsNode = null;
  let appOnlyNode = null;
  for (const stmt of scSf.statements) {
    if (ts.isFunctionDeclaration(stmt) && stmt.name?.text === "commonDefinitions") commonDefsNode = stmt.body;
    if (ts.isVariableStatement(stmt)) {
      for (const decl of stmt.declarationList.declarations) {
        if (!ts.isIdentifier(decl.name) || !decl.initializer) continue;
        if (decl.name.text === "commonDefinitions") commonDefsNode = decl.initializer;
        if (decl.name.text === "appOnlyTools") appOnlyNode = decl.initializer;
      }
    }
  }
  const commonNames = commonDefsNode ? collectNameProps(commonDefsNode) : [];
  const appOnlyNames = appOnlyNode ? collectNameProps(appOnlyNode) : [];
  const allScNames = sortUnique([...commonNames, ...appOnlyNames]);
  const cliScNames = allScNames.filter((n) => !appOnlyNames.includes(n));
  if (allScNames.length === 0) {
    warnings.push("tools: could not extract session-control tool names");
  }

  const fieldUnresolvedCounts = {};
  for (const t of tools) {
    for (const f of t.unresolvedFields ?? []) {
      fieldUnresolvedCounts[f] = (fieldUnresolvedCounts[f] ?? 0) + 1;
    }
  }
  const sortedFieldCounts = Object.fromEntries(
    Object.entries(fieldUnresolvedCounts).sort(([a], [b]) => compareStrings(a, b)),
  );

  const output = {
    schemaVersion: 1,
    summary: {
      toolEntryDeclarations: tools.length,
      namesResolved: tools.filter((t) => Boolean(t.metadataName)).length,
      descriptionsResolved: tools.filter((t) => t.descriptionStatus === "resolved").length,
      descriptionsUnresolved: tools.filter((t) => t.descriptionStatus === "unresolved").length,
      registeredInBuiltInTools: tools.filter((t) => t.registeredInBuiltInTools).length,
      builtInToolsListedIdentifiers: builtInEntryCount,
      builtInToolsSpreads: builtInSpreads,
      sessionControlTools: allScNames.length,
      sessionControlCliTools: cliScNames.length,
      sessionControlAppOnlyTools: appOnlyNames.length,
    },
    sourceFiles: sortUnique([
      relPosix(refRoot, path.join(handlersAbs, "index.ts")),
      relPosix(refRoot, scAbs),
      ...toolDeclFiles,
    ]),
    tools,
    registration: {
      sourceFile: relPosix(refRoot, builtInToolsFile.abs),
      listedIdentifiers: [...registeredExports].sort(compareStrings),
      spreads: builtInSpreads,
    },
    sessionControlTools: {
      sourceFile: relPosix(refRoot, scAbs),
      all: allScNames,
      cli: cliScNames,
      appOnly: appOnlyNames,
    },
    unresolvedFieldCounts: sortedFieldCounts,
  };
  return { output };
}

// ---------------------------------------------------------------------------
// Provider built-in summary
// ---------------------------------------------------------------------------

export function extractProviderSummary({ refRoot }) {
  let providerAbs = path.join(refRoot, "config/provider/zcode-builtin.json");
  assertFile(providerAbs, "config/provider/zcode-builtin.json");
  const raw = readFileSync(providerAbs);
  const data = JSON.parse(raw.toString("utf8"));
  const config = data.config ?? {};
  const providerConfigRules = config.providerConfigRules ?? {};
  const modelConfigRules = config.modelConfigRules ?? {};

  function countArray(value) {
    return Array.isArray(value) ? value.length : null;
  }

  const providerRuleGroups = {};
  for (const [k, v] of Object.entries(providerConfigRules)) {
    providerRuleGroups[k] = countArray(v);
  }
  const templateRules = Array.isArray(providerConfigRules.templateRules)
    ? providerConfigRules.templateRules
    : [];
  const accountProviderRules = Array.isArray(providerConfigRules.providerRules)
    ? providerConfigRules.providerRules
    : [];

  const modelRuleGroups = {};
  const nonArrayModelRuleGroups = [];
  for (const [k, v] of Object.entries(modelConfigRules)) {
    if (Array.isArray(v)) modelRuleGroups[k] = v.length;
    else {
      modelRuleGroups[k] = null;
      nonArrayModelRuleGroups.push(k);
    }
  }

  let totalRules = 0;
  for (const v of Object.values(providerRuleGroups)) if (typeof v === "number") totalRules += v;
  for (const v of Object.values(modelRuleGroups)) if (typeof v === "number") totalRules += v;

  const output = {
    schemaVersion: 1,
    sourceFile: relPosix(refRoot, providerAbs),
    sourceSha256: sha256File(providerAbs),
    sourceBytes: raw.length,
    witcodeConfig: {
      schemaVersion: data.schemaVersion ?? null,
      revision: data.revision ?? null,
    },
    counts: {
      templateRules: templateRules.length,
      accountProviderRules: accountProviderRules.filter(
        (r) => typeof r?.providerId === "string" && r.providerId.startsWith("account:"),
      ).length,
      providerRules: accountProviderRules.length,
      totalRules,
    },
    providerRuleGroups,
    modelRuleGroups,
    nonArrayModelRuleGroups,
    templateIds: templateRules
      .map((r) => r?.templateId)
      .filter((v) => typeof v === "string")
      .sort(compareStrings),
    accountProviderIds: accountProviderRules
      .map((r) => r?.providerId)
      .filter((v) => typeof v === "string")
      .sort(compareStrings),
  };
  return { output, providerAbs };
}
