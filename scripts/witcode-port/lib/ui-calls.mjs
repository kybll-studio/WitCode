// Static scan of packages/ui/src runtime sources for service method/event usage and
// IPlatformService member access. Heuristic AST scan (not full type inference); see README.

import path from "node:path";
import {
  assertExists,
  compareStrings,
  getChainSegments,
  normalizeWhitespace,
  parseTsFile,
  readText,
  relPosix,
  sortUnique,
  walkFiles,
} from "./common.mjs";

function isUiRuntimeFile(abs) {
  const base = path.basename(abs);
  if (!abs.endsWith(".ts") && !abs.endsWith(".tsx")) return false;
  if (base.endsWith(".d.ts")) return false;
  if (/\.(test|spec|example)\.(ts|tsx)$/.test(base)) return false;
  return true;
}

function suffixMatchesSegments(segments, lookupSegments) {
  // segments must end with [...lookupSegments, member]
  if (segments.length < lookupSegments.length + 1) return false;
  const start = segments.length - 1 - lookupSegments.length;
  for (let i = 0; i < lookupSegments.length; i += 1) {
    if (segments[start + i] !== lookupSegments[i]) return false;
  }
  return true;
}

function endsWithSegments(segments, targetSegments) {
  if (segments.length < targetSegments.length) return false;
  const start = segments.length - targetSegments.length;
  for (let i = 0; i < targetSegments.length; i += 1) {
    if (segments[start + i] !== targetSegments[i]) return false;
  }
  return true;
}

function unwrapExpression(ts, node) {
  let n = node;
  while (
    n &&
    (ts.isAsExpression(n) ||
      ts.isSatisfiesExpression(n) ||
      ts.isNonNullExpression(n) ||
      ts.isParenthesizedExpression(n))
  ) {
    n = n.expression;
  }
  return n;
}

export function extractUiServiceCalls({ ts, refRoot, warnings, serviceInternals, platformMemberMap }) {
  const uiRoot = path.join(refRoot, "packages/ui/src");
  assertExists(uiRoot, "packages/ui/src");
  const runtimeFiles = walkFiles(uiRoot, isUiRuntimeFile);
  if (runtimeFiles.length === 0) throw new Error("No runtime .ts/.tsx files found under packages/ui/src");

  const lookupList = serviceInternals.serviceLookup;
  if (!lookupList || lookupList.length === 0) {
    throw new Error("Service lookup table is empty; cannot scan UI calls");
  }
  // Longest segment path first for nested services.
  const sortedLookup = [...lookupList].sort((a, b) => {
    if (b.segments.length !== a.segments.length) return b.segments.length - a.segments.length;
    return compareStrings(a.segments.join("."), b.segments.join("."));
  });
  const lookupByKey = new Map(sortedLookup.map((l) => [l.key, l]));

  const parentKeys = new Set();
  for (const p of serviceInternals.accessorProperties ?? []) {
    for (const nested of p.nestedServices ?? []) {
      parentKeys.add(nested.parentKey ?? p.name);
    }
  }
  for (const l of sortedLookup) {
    if (l.segments.length > 1) parentKeys.add(l.segments[0]);
  }
  const parentKeyList = [...parentKeys].sort((a, b) => b.length - a.length || compareStrings(a, b));

  // Interface name -> primary lookup entry (prefer top-level accessor property).
  const interfaceToLookup = new Map();
  for (const l of [...sortedLookup].sort((a, b) => a.segments.length - b.segments.length || compareStrings(a.key, b.key))) {
    for (const name of [l.resolvedInterfaceName, l.interfaceName]) {
      if (name && !interfaceToLookup.has(name)) interfaceToLookup.set(name, l);
    }
  }
  const interfaceNames = [...interfaceToLookup.keys()].sort((a, b) => b.length - a.length || compareStrings(a, b));
  void interfaceNames;

  function serviceKeyFromTypeNode(typeNode, sf) {
    if (!typeNode) return null;
    let n = typeNode;
    while (ts.isParenthesizedTypeNode(n)) n = n.type;
    if (ts.isUnionTypeNode(n)) {
      for (const part of n.types) {
        const key = serviceKeyFromTypeNode(part, sf);
        if (key) return key;
      }
      return null;
    }
    if (ts.isIntersectionTypeNode(n)) return null;
    if (ts.isTypeReferenceNode(n)) {
      const name = n.typeName.getText(sf).trim();
      if (interfaceToLookup.has(name)) return interfaceToLookup.get(name).key;
      if (
        (name === "Pick" || name === "Omit" || name === "Partial" || name === "Readonly") &&
        n.typeArguments?.length >= 1
      ) {
        return serviceKeyFromTypeNode(n.typeArguments[0], sf);
      }
    }
    return null;
  }

  function extractParentAlias(expr, sf, parentAliasMap) {
    const n = unwrapExpression(ts, expr);
    if (!n) return null;
    if (
      ts.isBinaryExpression(n) &&
      (n.operatorToken.kind === ts.SyntaxKind.QuestionQuestionToken ||
        n.operatorToken.kind === ts.SyntaxKind.BarBarToken)
    ) {
      return (
        extractParentAlias(n.left, sf, parentAliasMap) ??
        extractParentAlias(n.right, sf, parentAliasMap)
      );
    }
    if (ts.isIdentifier(n)) {
      return parentAliasMap.get(n.text) ?? null;
    }
    if (ts.isPropertyAccessExpression(n) || ts.isElementAccessExpression(n)) {
      let segments = getChainSegments(ts, sf, n);
      if (segments.length === 0) return null;
      if (parentAliasMap.has(segments[0])) {
        const parentKey = parentAliasMap.get(segments[0]);
        segments = [parentKey, ...segments.slice(1)];
      }
      if (segments.length >= 1) {
        const last = segments[segments.length - 1];
        if (parentKeys.has(last)) return last;
      }
      for (const pk of parentKeyList) {
        const pkSegs = [pk];
        if (endsWithSegments(segments, pkSegs)) return pk;
      }
    }
    return null;
  }

  // Build a cross-file map of hook/helper function names whose declared return type is a service interface
  // (e.g. `function useExtensionViewsService(): IExtensionViewsService | null`).
  const functionReturnServiceMap = new Map();
  {
    const returnCandidates = new Map();
    const typeTokenRegex = /\bI[A-Z][A-Za-z0-9_]*Service\b/;
    for (const abs of runtimeFiles) {
      const text = readText(abs);
      if (!typeTokenRegex.test(text)) continue;
      const sf = parseTsFile(ts, abs, text);
      const recordReturn = (fnName, typeNode) => {
        if (!fnName || !typeNode) return;
        let key = serviceKeyFromTypeNode(typeNode, sf);
        if (!key && ts.isTypeReferenceNode(typeNode) && typeNode.typeArguments?.length === 1) {
          const wrapper = typeNode.typeName.getText(sf).trim();
          if (wrapper === "Promise" || wrapper === "Readonly") {
            key = serviceKeyFromTypeNode(typeNode.typeArguments[0], sf);
          }
        }
        if (!key) return;
        if (!returnCandidates.has(fnName)) returnCandidates.set(fnName, new Set());
        returnCandidates.get(fnName).add(key);
      };
      const visit = (node) => {
        if (
          ts.isFunctionDeclaration(node) &&
          node.name &&
          ts.isIdentifier(node.name) &&
          node.type
        ) {
          recordReturn(node.name.text, node.type);
        } else if (
          ts.isVariableDeclaration(node) &&
          ts.isIdentifier(node.name) &&
          node.initializer &&
          (ts.isArrowFunction(node.initializer) || ts.isFunctionExpression(node.initializer)) &&
          node.initializer.type
        ) {
          recordReturn(node.name.text, node.initializer.type);
        }
        ts.forEachChild(node, visit);
      };
      visit(sf);
    }
    for (const [name, set] of returnCandidates) {
      if (set.size === 1) functionReturnServiceMap.set(name, [...set][0]);
    }
  }

  function buildAliasesForFile(sf) {
    const parentAliasMap = new Map(); // local identifier -> parent service key (e.g. windowProjectDirectory)
    const serviceCandidates = new Map(); // local identifier -> Set(lookupKey | "__null__")
    const propertyAliasMap = new Map(); // "deps.bridge" -> lookupKey
    const localInterfaces = new Map();
    for (const stmt of sf.statements) {
      if (ts.isInterfaceDeclaration(stmt)) localInterfaces.set(stmt.name.text, stmt);
    }

    function addTypeLiteralProperties(prefix, typeNode, depth = 0) {
      if (!typeNode || depth > 2) return;
      let n = typeNode;
      while (ts.isParenthesizedTypeNode(n)) n = n.type;
      if (ts.isUnionTypeNode(n)) {
        for (const part of n.types) addTypeLiteralProperties(prefix, part, depth);
        return;
      }
      if (ts.isTypeReferenceNode(n)) {
        const name = n.typeName.getText(sf).trim();
        const local = localInterfaces.get(name);
        if (local && depth < 2) {
          for (const member of local.members) {
            if (!ts.isPropertySignature(member) || !member.type) continue;
            const propName = member.name && member.name.getText(sf).replace(/^["']|["']$/g, "");
            if (!propName) continue;
            const key = serviceKeyFromTypeNode(member.type, sf);
            if (key) propertyAliasMap.set(`${prefix}.${propName}`, key);
          }
        }
        return;
      }
      if (!ts.isTypeLiteralNode(n)) return;
      for (const member of n.members) {
        if (!ts.isPropertySignature(member) || !member.type) continue;
        const propName = member.name && member.name.getText(sf).replace(/^["']|["']$/g, "");
        if (!propName) continue;
        const key = serviceKeyFromTypeNode(member.type, sf);
        if (key) propertyAliasMap.set(`${prefix}.${propName}`, key);
      }
    }
    const propertyAliasEntries = () =>
      [...propertyAliasMap.entries()]
        .map(([pathKey, lookupKey]) => ({ parts: pathKey.split("."), lookupKey }))
        .sort((a, b) => b.parts.length - a.parts.length);

    // Pass 1: parent aliases (`const directoryServices = services.windowProjectDirectory ?? services`).
    const visitParents = (node) => {
      if (ts.isVariableDeclaration(node) && ts.isIdentifier(node.name) && node.initializer) {
        const pk = extractParentAlias(node.initializer, sf, parentAliasMap);
        if (pk) parentAliasMap.set(node.name.text, pk);
      }
      ts.forEachChild(node, visitParents);
    };
    visitParents(sf);

    const addCandidate = (name, key, markNull = true) => {
      if (key === null && !markNull) return;
      if (!serviceCandidates.has(name)) serviceCandidates.set(name, new Set());
      serviceCandidates.get(name).add(key ?? "__null__");
    };
    const tentativeKey = (name) => {
      const set = serviceCandidates.get(name);
      if (!set || set.size !== 1) return null;
      const [only] = set;
      return only === "__null__" ? null : only;
    };

    function resolveServiceKeyFromExpr(expr) {
      const n = unwrapExpression(ts, expr);
      if (!n) return null;
      if (
        ts.isBinaryExpression(n) &&
        (n.operatorToken.kind === ts.SyntaxKind.QuestionQuestionToken ||
          n.operatorToken.kind === ts.SyntaxKind.BarBarToken)
      ) {
        return resolveServiceKeyFromExpr(n.left) ?? resolveServiceKeyFromExpr(n.right);
      }
      if (ts.isIdentifier(n)) {
        return tentativeKey(n.text);
      }
      if (ts.isCallExpression(n)) {
        if (ts.isIdentifier(n.expression)) {
          return functionReturnServiceMap.get(n.expression.text) ?? null;
        }
        if (ts.isPropertyAccessExpression(n.expression)) {
          return functionReturnServiceMap.get(n.expression.name.text) ?? null;
        }
        return null;
      }
      if (ts.isPropertyAccessExpression(n) || ts.isElementAccessExpression(n)) {
        let segments = getChainSegments(ts, sf, n);
        if (segments.length === 0) return null;
        for (const entry of propertyAliasEntries()) {
          if (
            segments.length === entry.parts.length &&
            entry.parts.every((p, i) => segments[i] === p)
          ) {
            return entry.lookupKey;
          }
        }
        if (parentAliasMap.has(segments[0])) {
          segments = [parentAliasMap.get(segments[0]), ...segments.slice(1)];
        } else if (tentativeKey(segments[0])) {
          const aliased = lookupByKey.get(tentativeKey(segments[0]));
          if (aliased) segments = [...aliased.segments, ...segments.slice(1)];
        }
        for (const lookup of sortedLookup) {
          if (endsWithSegments(segments, lookup.segments)) return lookup.key;
        }
      }
      return null;
    }

    // Pass 2: variable aliases (initializer/type annotation), destructuring, typed parameters.
    // Variables bound to conflicting meanings in the same file are dropped; parameters only
    // participate when they carry a resolvable service type.
    const visitVars = (node) => {
      if (ts.isVariableDeclaration(node)) {
        if (ts.isIdentifier(node.name)) {
          const name = node.name.text;
          let key = node.initializer ? resolveServiceKeyFromExpr(node.initializer) : null;
          if (!key && node.type) key = serviceKeyFromTypeNode(node.type, sf);
          if (node.type) addTypeLiteralProperties(name, node.type);
          addCandidate(name, key, true);
        } else if (ts.isObjectBindingPattern(node.name)) {
          const init = node.initializer ? unwrapExpression(ts, node.initializer) : null;
          let initSegments = null;
          if (init && (ts.isPropertyAccessExpression(init) || ts.isElementAccessExpression(init))) {
            initSegments = getChainSegments(ts, sf, init);
            if (initSegments.length > 0 && parentAliasMap.has(initSegments[0])) {
              initSegments = [parentAliasMap.get(initSegments[0]), ...initSegments.slice(1)];
            }
          }
          for (const el of node.name.elements) {
            if (!ts.isIdentifier(el.name)) continue;
            let key = lookupByKey.has(el.name.text) ? el.name.text : null;
            if (!key && initSegments) {
              for (const pk of parentKeyList) {
                if (!endsWithSegments(initSegments, [pk])) continue;
                const nestedKey = `${pk}.${el.name.text}`;
                if (lookupByKey.has(nestedKey)) key = nestedKey;
              }
            }
            addCandidate(el.name.text, key, false);
          }
        }
      } else if (
        (ts.isArrowFunction(node) ||
          ts.isFunctionDeclaration(node) ||
          ts.isFunctionExpression(node) ||
          ts.isMethodDeclaration(node)) &&
        node.parameters
      ) {
        for (const param of node.parameters) {
          if (!ts.isIdentifier(param.name)) continue;
          const key = param.type ? serviceKeyFromTypeNode(param.type, sf) : null;
          if (param.type) addTypeLiteralProperties(param.name.text, param.type);
          addCandidate(param.name.text, key, false);
        }
      }
      ts.forEachChild(node, visitVars);
    };
    visitVars(sf);

    const serviceAliasMap = new Map();
    for (const [name, set] of serviceCandidates) {
      if (set.size === 1) {
        const [only] = set;
        if (only !== "__null__") serviceAliasMap.set(name, only);
      }
    }
    return { parentAliasMap, serviceAliasMap, propertyAlias: propertyAliasEntries() };
  }

  const tokenSet = new Set(["zcode", "platform"]);
  for (const name of interfaceToLookup.keys()) tokenSet.add(name);
  for (const lookup of sortedLookup) {
    for (const seg of lookup.segments) tokenSet.add(seg);
  }
  for (const pk of parentKeys) tokenSet.add(pk);
  const tokenRegex = new RegExp(
    `\\b(?:${[...tokenSet].sort(compareStrings).map((t) => t.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")).join("|")})\\b`,
  );

  const serviceRecords = new Map(); // `${serviceKey}\u0000${member}` -> record
  const unknownRecords = new Map(); // `${serviceKey}\u0000${member}` -> record
  const platformRecords = new Map(); // member -> record
  let parsedFiles = 0;

  const bump = (record, fileRel, line) => {
    record.occurrences += 1;
    let pf = record.perFile.get(fileRel);
    if (!pf) {
      pf = { count: 0, lines: new Set() };
      record.perFile.set(fileRel, pf);
    }
    pf.count += 1;
    pf.lines.add(line);
  };

  for (const abs of runtimeFiles) {
    const fileRel = relPosix(refRoot, abs);
    const text = readText(abs);
    if (!tokenRegex.test(text)) continue;
    parsedFiles += 1;
    const sf = parseTsFile(ts, abs, text);
    const { parentAliasMap, serviceAliasMap, propertyAlias } = buildAliasesForFile(sf);

    const normalizeSegments = (rawSegments) => {
      if (rawSegments.length === 0) return rawSegments;
      for (const entry of propertyAlias) {
        if (
          rawSegments.length > entry.parts.length &&
          entry.parts.every((p, i) => rawSegments[i] === p)
        ) {
          const lookup = lookupByKey.get(entry.lookupKey);
          if (lookup) {
            return [...lookup.segments, ...rawSegments.slice(entry.parts.length)];
          }
        }
      }
      let segments = rawSegments;
      if (parentAliasMap.has(segments[0])) {
        segments = [parentAliasMap.get(segments[0]), ...segments.slice(1)];
      } else if (serviceAliasMap.has(segments[0])) {
        const aliased = lookupByKey.get(serviceAliasMap.get(segments[0]));
        if (aliased) segments = [...aliased.segments, ...segments.slice(1)];
      }
      return segments;
    };

    const visit = (node) => {
      if (ts.isPropertyAccessExpression(node)) {
        const rawSegments = getChainSegments(ts, sf, node);
        if (rawSegments.length >= 2) {
          const segments = normalizeSegments(rawSegments);
          const memberName = segments[segments.length - 1];
          const line = sf.getLineAndCharacterOfPosition(node.getStart(sf)).line + 1;

          // Service call match.
          for (const lookup of sortedLookup) {
            if (!suffixMatchesSegments(segments, lookup.segments)) continue;
            const memberInfo = lookup.members.get(memberName);
            const key = `${lookup.key}\u0000${memberName}`;
            if (memberInfo) {
              let rec = serviceRecords.get(key);
              if (!rec) {
                rec = {
                  serviceKey: lookup.key,
                  accessorProperty: lookup.key.split(".")[0],
                  interfaceName: lookup.resolvedInterfaceName ?? lookup.interfaceName,
                  channels: lookup.channels ?? [],
                  member: memberName,
                  kind: memberInfo.kind,
                  occurrences: 0,
                  perFile: new Map(),
                };
                serviceRecords.set(key, rec);
              }
              bump(rec, fileRel, line);
            } else {
              let rec = unknownRecords.get(key);
              if (!rec) {
                rec = {
                  serviceKey: lookup.key,
                  interfaceName: lookup.resolvedInterfaceName ?? lookup.interfaceName,
                  member: memberName,
                  occurrences: 0,
                  perFile: new Map(),
                };
                unknownRecords.set(key, rec);
              }
              bump(rec, fileRel, line);
            }
            break;
          }

          // Platform call match: `platform.<member>` or the upstream window global `<member>`.
          if (platformMemberMap.has(memberName)) {
            const prev = segments[segments.length - 2];
            const viaWindowGlobal =
              segments.length >= 3 &&
              segments[segments.length - 3] === "window" &&
              prev === "zcode";
            if (prev === "platform" || viaWindowGlobal) {
              let rec = platformRecords.get(memberName);
              if (!rec) {
                const info = platformMemberMap.get(memberName);
                rec = {
                  member: memberName,
                  kind: info.isFunction ? "method" : "property",
                  optional: info.optional,
                  parameterCount: info.parameterCount,
                  accessVia: viaWindowGlobal ? "window.zcode" : "platform",
                  occurrences: 0,
                  perFile: new Map(),
                };
                platformRecords.set(memberName, rec);
              }
              bump(rec, fileRel, line);
            }
          }
        }
      }
      ts.forEachChild(node, visit);
    };
    visit(sf);
  }

  const finalize = (rec) => ({
    ...rec,
    files: [...rec.perFile.entries()]
      .sort(([a], [b]) => compareStrings(a, b))
      .map(([file, v]) => ({
        file,
        count: v.count,
        lines: [...v.lines].sort((a, b) => a - b),
      })),
    perFile: undefined,
  });

  const serviceCalls = [...serviceRecords.values()]
    .map(finalize)
    .sort(
      (a, b) =>
        compareStrings(a.serviceKey, b.serviceKey) || compareStrings(a.member, b.member),
    );
  const platformCalls = [...platformRecords.values()]
    .map(finalize)
    .sort((a, b) => compareStrings(a.member, b.member));
  const unknownServiceMembers = [...unknownRecords.values()]
    .map(finalize)
    .sort(
      (a, b) =>
        compareStrings(a.serviceKey, b.serviceKey) || compareStrings(a.member, b.member),
    );

  const usedAccessorProps = new Set(serviceCalls.map((c) => c.accessorProperty));
  const allAccessorProps = serviceInternals.accessorProperties
    .map((p) => p.name)
    .sort(compareStrings);
  const unusedAccessorProps = allAccessorProps.filter((p) => !usedAccessorProps.has(p));

  const methodCalls = serviceCalls.filter((c) => c.kind === "method");
  const eventCalls = serviceCalls.filter((c) => c.kind === "event");
  const propertyCalls = serviceCalls.filter((c) => c.kind === "property");

  const output = {
    schemaVersion: 1,
    scan: {
      root: "packages/ui/src",
      runtimeFiles: runtimeFiles.length,
      parsedFiles,
      method:
        "TypeScript AST heuristic: PropertyAccessExpression chains on IServiceAccessor keys (including nested windowProjectDirectory.*), local variable aliases, typed parameters, and `platform` / `window.zcode` for IPlatformService members. No full type inference; cross-file hooks/aliases and dynamic indexing are not resolved.",
      exclusions: ["*.test.*", "*.spec.*", "*.example.*", "*.d.ts"],
    },
    summary: {
      accessorProperties: allAccessorProps.length,
      accessorServicesUsed: allAccessorProps.length - unusedAccessorProps.length,
      accessorServicesUnused: unusedAccessorProps,
      serviceMembersCalled: {
        methods: methodCalls.length,
        events: eventCalls.length,
        properties: propertyCalls.length,
        total: serviceCalls.length,
      },
      serviceCallOccurrences: serviceCalls.reduce((n, c) => n + c.occurrences, 0),
      platformMembersUsed: platformCalls.length,
      platformMethodsUsed: platformCalls.filter((c) => c.kind === "method").length,
      platformPropertiesUsed: platformCalls.filter((c) => c.kind === "property").length,
      platformCallOccurrences: platformCalls.reduce((n, c) => n + c.occurrences, 0),
      unknownServiceMemberDistinct: unknownServiceMembers.length,
      unknownServiceMemberOccurrences: unknownServiceMembers.reduce((n, c) => n + c.occurrences, 0),
    },
    serviceCalls,
    platformCalls,
    unknownServiceMembers,
  };
  return { output };
}
