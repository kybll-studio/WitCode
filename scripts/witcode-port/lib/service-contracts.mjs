// Extracts ServiceChannels, descriptors (+ expanded interface members), IServiceAccessor,
// IPlatformService and the desktop preload bridge API exposed by the reference checkout.

import path from "node:path";
import posix from "node:path/posix";
import {
  assertFile,
  compareStrings,
  fail,
  getChainSegments,
  lineOf,
  normalizeWhitespace,
  parseTsFile,
  propertyNameText,
  readText,
  relPosix,
  sortUnique,
  toPosix,
  walkFiles,
} from "./common.mjs";

function isExcludedSource(abs) {
  const name = path.basename(abs);
  return (
    /\.(test|spec|example)\.(ts|tsx)$/.test(name) ||
    /\.test\.(ts|tsx)$/.test(name) ||
    name.endsWith(".test-d.ts")
  );
}

function findTopLevelDecls(ts, sf) {
  const interfaces = new Map();
  const typeAliases = new Map();
  const imports = new Map();
  for (const stmt of sf.statements) {
    if (ts.isInterfaceDeclaration(stmt)) {
      interfaces.set(stmt.name.text, stmt);
    } else if (ts.isTypeAliasDeclaration(stmt)) {
      typeAliases.set(stmt.name.text, stmt);
    } else if (ts.isImportDeclaration(stmt) && stmt.importClause) {
      const specifier = ts.isStringLiteral(stmt.moduleSpecifier) ? stmt.moduleSpecifier.text : null;
      if (!specifier) continue;
      const bindings = stmt.importClause.namedBindings;
      if (bindings && ts.isNamedImports(bindings)) {
        for (const el of bindings.elements) {
          const local = el.name.text;
          const imported = el.propertyName ? el.propertyName.text : local;
          imports.set(local, { imported, specifier });
        }
      }
    }
  }
  return { interfaces, typeAliases, imports };
}

function buildInterfaceEnvironment(refRoot, ts) {
  const servicesRoot = path.join(refRoot, "packages/services/src");
  const cuaRoot = path.join(refRoot, "packages/zcode-cua");
  const sourcePaths = [
    ...walkFiles(servicesRoot, (abs) => abs.endsWith(".ts") && !isExcludedSource(abs)),
    ...walkFiles(cuaRoot, (abs) => abs.endsWith(".d.ts")),
  ];
  const files = [];
  const filesByRel = new Map();
  const declarationsByName = new Map();

  for (const abs of sourcePaths) {
    const rel = relPosix(refRoot, abs);
    const sf = parseTsFile(ts, abs, readText(abs));
    const local = findTopLevelDecls(ts, sf);
    const entry = { abs, rel, sf, ...local };
    files.push(entry);
    filesByRel.set(rel, entry);
    for (const [name, node] of local.interfaces) {
      if (!declarationsByName.has(name)) declarationsByName.set(name, []);
      declarationsByName.get(name).push({ kind: "interface", name, node, file: entry });
    }
    for (const [name, node] of local.typeAliases) {
      if (!declarationsByName.has(name)) declarationsByName.set(name, []);
      declarationsByName.get(name).push({ kind: "typeAlias", name, node, file: entry });
    }
  }

  function findModuleFile(fromRel, specifier) {
    let base;
    if (specifier.startsWith(".")) {
      base = posix.normalize(posix.join(posix.dirname(fromRel), specifier));
    } else if (specifier.startsWith("#src/")) {
      base = "packages/services/src/" + specifier.slice(5);
    } else if (specifier === "@zcode/shared") {
      base = "packages/shared/src/index";
    } else if (specifier.startsWith("@zcode/shared/")) {
      base = "packages/shared/src/" + specifier.slice("@zcode/shared/".length);
    } else if (specifier.startsWith("@zcode/zcode-cua/")) {
      base = "packages/zcode-cua/" + specifier.slice("@zcode/zcode-cua/".length);
    } else {
      return null;
    }
    const candidates = [];
    const push = (p) => candidates.push(toPosix(p));
    push(base);
    if (base.endsWith(".js")) {
      const stem = base.slice(0, -3);
      push(stem + ".ts");
      push(stem + ".tsx");
      push(stem + ".d.ts");
    } else if (base.endsWith(".mjs")) {
      push(base.slice(0, -4) + ".mts");
    } else {
      push(base + ".ts");
      push(base + ".tsx");
      push(base + ".d.ts");
      if (!base.endsWith("/")) {
        push(base + "/index.ts");
        push(base + "/index.d.ts");
      }
    }
    for (const c of candidates) {
      const found = filesByRel.get(c);
      if (found) return found;
    }
    return null;
  }

  function resolveDeclaration(fromFile, typeName) {
    if (!typeName) return null;
    const localInterface = fromFile.interfaces.get(typeName);
    if (localInterface) return { kind: "interface", name: typeName, node: localInterface, file: fromFile };
    const localAlias = fromFile.typeAliases.get(typeName);
    if (localAlias) return { kind: "typeAlias", name: typeName, node: localAlias, file: fromFile };
    const imp = fromFile.imports.get(typeName);
    if (imp) {
      const mod = findModuleFile(fromFile.rel, imp.specifier);
      if (mod) {
        const iface = mod.interfaces.get(imp.imported);
        if (iface) return { kind: "interface", name: imp.imported, node: iface, file: mod };
        const alias = mod.typeAliases.get(imp.imported);
        if (alias) return { kind: "typeAlias", name: imp.imported, node: alias, file: mod };
      }
      const byImported = declarationsByName.get(imp.imported);
      if (byImported && byImported.length > 0) return pickCandidate(fromFile, imp.imported, byImported);
      return null;
    }
    const candidates = declarationsByName.get(typeName);
    if (candidates && candidates.length > 0) return pickCandidate(fromFile, typeName, candidates);
    return null;
  }

  function pickCandidate(fromFile, name, candidates) {
    const sorted = [...candidates].sort((a, b) => compareStrings(a.file.rel, b.file.rel));
    const samePkgPrefix = (rel) => rel.split("/").slice(0, 2).join("/");
    const same = sorted.filter((c) => samePkgPrefix(c.file.rel) === samePkgPrefix(fromFile.rel));
    return same[0] ?? sorted[0];
  }

  function heritageBaseName(ts, sf, typeExpr) {
    if (ts.isTypeReferenceNode(typeExpr)) return typeExpr.typeName.getText(sf).trim();
    if (ts.isExpressionWithTypeArguments(typeExpr)) return typeExpr.expression.getText(sf).trim();
    return normalizeWhitespace(typeExpr.getText(sf)).replace(/<.*$/, "").trim();
  }

  function extractMember(ts, sf, member, fileRel) {
    if (ts.isMethodSignature(member)) {
      const name = propertyNameText(ts, sf, member.name);
      if (!name) return null;
      const params = member.parameters ?? [];
      return {
        name,
        kind: /^on[A-Z]/.test(name) ? "event" : "method",
        optional: Boolean(member.questionToken),
        parameterCount: params.length,
        requiredParameterCount: params.filter(
          (p) => !p.questionToken && !p.initializer && !p.dotDotDotToken,
        ).length,
        hasRestParameter: params.some((p) => Boolean(p.dotDotDotToken)),
        inherited: false,
        declaredIn: fileRel,
      };
    }
    if (ts.isPropertySignature(member)) {
      const name = propertyNameText(ts, sf, member.name);
      if (!name) return null;
      const typeText = member.type ? normalizeWhitespace(member.type.getText(sf)) : "";
      const isEvent =
        /^on[A-Z]/.test(name) || /^(Event|RpcEvent)\b/.test(typeText) || /^Event</.test(typeText);
      if (isEvent) {
        return {
          name,
          kind: "event",
          optional: Boolean(member.questionToken),
          parameterCount: null,
          requiredParameterCount: null,
          hasRestParameter: false,
          typeText,
          inherited: false,
          declaredIn: fileRel,
        };
      }
      if (member.type && ts.isFunctionTypeNode(member.type)) {
        const params = member.type.parameters ?? [];
        return {
          name,
          kind: /^on[A-Z]/.test(name) ? "event" : "method",
          optional: Boolean(member.questionToken),
          parameterCount: params.length,
          requiredParameterCount: params.filter(
            (p) => !p.questionToken && !p.initializer && !p.dotDotDotToken,
          ).length,
          hasRestParameter: params.some((p) => Boolean(p.dotDotDotToken)),
          inherited: false,
          declaredIn: fileRel,
        };
      }
      return {
        name,
        kind: "property",
        optional: Boolean(member.questionToken),
        parameterCount: null,
        requiredParameterCount: null,
        hasRestParameter: false,
        typeText,
        inherited: false,
        declaredIn: fileRel,
      };
    }
    return null;
  }

  function expandDeclaration(decl, seen = new Set()) {
    const members = new Map();
    if (!decl) return members;
    const key = `${decl.file.rel}::${decl.name}`;
    if (seen.has(key)) return members;
    seen.add(key);

    const mergeFrom = (baseDecl, inheritedFlag) => {
      const baseMembers = expandDeclaration(baseDecl, seen);
      for (const [name, info] of baseMembers) {
        if (!members.has(name)) {
          members.set(name, { ...info, inherited: inheritedFlag || info.inherited });
        }
      }
    };

    if (decl.kind === "interface") {
      const node = decl.node;
      const sf = decl.file.sf;
      for (const m of node.members) {
        const info = extractMember(ts, sf, m, decl.file.rel);
        if (info) members.set(info.name, info);
      }
      for (const clause of node.heritageClauses ?? []) {
        if (clause.token !== ts.SyntaxKind.ExtendsKeyword) continue;
        for (const t of clause.types) {
          const baseName = heritageBaseName(ts, sf, t);
          const baseDecl = resolveDeclaration(decl.file, baseName);
          if (baseDecl) mergeFrom(baseDecl, true);
        }
      }
      return members;
    }

    if (decl.kind === "typeAlias") {
      const sf = decl.file.sf;
      let typeNode = decl.node.type;
      while (ts.isParenthesizedTypeNode(typeNode)) typeNode = typeNode.type;
      if (ts.isTypeReferenceNode(typeNode)) {
        const baseName = typeNode.typeName.getText(sf).trim();
        const baseDecl = resolveDeclaration(decl.file, baseName);
        if (baseDecl) return expandDeclaration(baseDecl, seen);
      } else if (ts.isIntersectionTypeNode(typeNode)) {
        for (const part of typeNode.types) {
          if (ts.isTypeReferenceNode(part)) {
            const baseName = part.typeName.getText(sf).trim();
            const baseDecl = resolveDeclaration(decl.file, baseName);
            if (baseDecl) mergeFrom(baseDecl, true);
          } else if (ts.isTypeLiteralNode(part)) {
            for (const m of part.members) {
              const info = extractMember(ts, sf, m, decl.file.rel);
              if (info) members.set(info.name, info);
            }
          }
        }
      } else if (ts.isTypeLiteralNode(typeNode)) {
        for (const m of typeNode.members) {
          const info = extractMember(ts, sf, m, decl.file.rel);
          if (info) members.set(info.name, info);
        }
      }
    }
    return members;
  }

  return {
    files,
    filesByRel,
    findModuleFile,
    resolveDeclaration,
    expandDeclaration,
  };
}

function extractServiceChannelsConstants(ts, refRoot) {
  const channelsAbs = path.join(refRoot, "packages/shared/src/channels.ts");
  assertFile(channelsAbs, "packages/shared/src/channels.ts");
  const sf = parseTsFile(ts, channelsAbs, readText(channelsAbs));
  let node = null;
  for (const stmt of sf.statements) {
    if (!ts.isVariableStatement(stmt)) continue;
    for (const decl of stmt.declarationList.declarations) {
      if (ts.isIdentifier(decl.name) && decl.name.text === "ServiceChannels" && decl.initializer) {
        let init = decl.initializer;
        while (ts.isAsExpression(init) || ts.isSatisfiesExpression(init)) init = init.expression;
        if (ts.isObjectLiteralExpression(init)) node = init;
      }
    }
  }
  if (!node) fail("Could not find `export const ServiceChannels = { ... }` in packages/shared/src/channels.ts");
  const entries = [];
  for (const prop of node.properties) {
    if (!ts.isPropertyAssignment(prop)) continue;
    const key = propertyNameText(ts, sf, prop.name);
    if (!key) continue;
    const init = prop.initializer;
    if (!ts.isStringLiteral(init) && !ts.isNoSubstitutionTemplateLiteral(init)) {
      fail(`ServiceChannels.${key} is not a string literal (${channelsAbs})`);
    }
    entries.push({ key, channel: init.text });
  }
  if (entries.length === 0) fail("ServiceChannels object literal is empty");
  const channelToKey = new Map();
  for (const e of entries) {
    if (channelToKey.has(e.channel)) {
      fail(`Duplicate ServiceChannels value: ${e.channel}`);
    }
    channelToKey.set(e.channel, e.key);
  }
  return {
    entries,
    channelToKey,
    sourceFile: relPosix(refRoot, channelsAbs),
  };
}

function descriptorInfoFromCall(ts, sf, call, fileEntry, env, channelMap) {
  let varDecl = null;
  let p = call.parent;
  while (p) {
    if (ts.isVariableDeclaration(p)) {
      varDecl = p;
      break;
    }
    if (ts.isStatement(p) || ts.isFunctionLike(p)) break;
    p = p.parent;
  }
  if (!varDecl) fail(`createServiceDescriptor call not bound to a variable in ${fileEntry.rel}`);
  const descriptorName = varDecl.name.getText(sf).trim();

  let typeArg = call.typeArguments?.[0] ?? null;
  let typeName = null;
  let rawTypeArgument = null;
  if (typeArg) {
    rawTypeArgument = normalizeWhitespace(typeArg.getText(sf));
    if (ts.isTypeReferenceNode(typeArg)) {
      typeName = typeArg.typeName.getText(sf).trim();
    } else {
      typeName = rawTypeArgument.replace(/<.*$/, "").trim();
    }
  }

  let channel = null;
  let serviceChannelsKey = null;
  const arg0 = call.arguments[0];
  if (!arg0) fail(`createServiceDescriptor without channel argument in ${fileEntry.rel}`);
  if (ts.isStringLiteral(arg0) || ts.isNoSubstitutionTemplateLiteral(arg0)) {
    channel = arg0.text;
  } else if (
    ts.isPropertyAccessExpression(arg0) &&
    arg0.expression.getText(sf).trim() === "ServiceChannels"
  ) {
    serviceChannelsKey = arg0.name.getText(sf).trim();
    channel = channelMap.get(serviceChannelsKey) ?? null;
    if (!channel) {
      fail(`Unknown ServiceChannels.${serviceChannelsKey} referenced in ${fileEntry.rel}`);
    }
  } else {
    fail(
      `Unsupported channel expression in ${fileEntry.rel}:${lineOf(sf, call)}: ${arg0.getText(sf)}`,
    );
  }

  const decl = typeName ? env.resolveDeclaration(fileEntry, typeName) : null;
  const members = decl ? env.expandDeclaration(decl) : new Map();
  const memberList = [...members.values()].sort((a, b) => compareStrings(a.name, b.name));
  const methods = memberList.filter((m) => m.kind === "method").map((m) => m.name);
  const events = memberList.filter((m) => m.kind === "event").map((m) => m.name);
  const properties = memberList.filter((m) => m.kind === "property").map((m) => m.name);

  return {
    entry: {
      channel,
      serviceChannelsKey,
      descriptorName,
      interfaceName: typeName,
      rawTypeArgument,
      resolvedInterfaceName: decl ? decl.name : null,
      interfaceFile: decl ? decl.file.rel : null,
      sourceFile: fileEntry.rel,
      resolved: Boolean(decl),
      methods,
      events,
      properties,
      members: memberList,
      counts: {
        methods: methods.length,
        events: events.length,
        properties: properties.length,
      },
    },
    interfaceFile: decl ? decl.file.rel : null,
    sourceFile: fileEntry.rel,
  };
}

export function extractServiceContracts({ ts, refRoot, warnings }) {
  const { entries: serviceChannels, channelToKey, sourceFile: channelsSourceFile } =
    extractServiceChannelsConstants(ts, refRoot);
  const channelMap = new Map(serviceChannels.map((e) => [e.key, e.channel]));
  const env = buildInterfaceEnvironment(refRoot, ts);

  const descriptors = [];
  const descriptorSourceFiles = new Set();
  const interfaceSourceFiles = new Set();
  for (const file of env.files) {
    if (!file.rel.startsWith("packages/services/src/")) continue;
    const visit = (node) => {
      if (
        ts.isCallExpression(node) &&
        ts.isIdentifier(node.expression) &&
        node.expression.text === "createServiceDescriptor"
      ) {
        const info = descriptorInfoFromCall(ts, file.sf, node, file, env, channelMap);
        descriptors.push(info.entry);
        descriptorSourceFiles.add(info.sourceFile);
        if (info.interfaceFile) interfaceSourceFiles.add(info.interfaceFile);
        if (!info.entry.resolved) {
          warnings.push(
            `service-channels: unresolved interface ${info.entry.interfaceName} for ${info.entry.channel} (${info.sourceFile})`,
          );
        } else if (info.entry.counts.methods + info.entry.counts.events + info.entry.counts.properties === 0) {
          warnings.push(
            `service-channels: interface ${info.entry.interfaceName} for ${info.entry.channel} has zero members`,
          );
        }
      }
      ts.forEachChild(node, visit);
    };
    visit(file.sf);
  }
  if (descriptors.length === 0) fail("No createServiceDescriptor() calls found under packages/services/src");
  descriptors.sort((a, b) => compareStrings(a.channel, b.channel) || compareStrings(a.descriptorName, b.descriptorName));

  const descriptorChannels = new Set(descriptors.map((d) => d.channel));
  const serviceChannelValues = new Set(serviceChannels.map((e) => e.channel));
  const serviceChannelsWithoutDescriptor = serviceChannels
    .filter((e) => !descriptorChannels.has(e.channel))
    .map((e) => ({ key: e.key, channel: e.channel }));
  const descriptorsOutsideServiceChannels = descriptors
    .filter((d) => !serviceChannelValues.has(d.channel))
    .map((d) => ({ channel: d.channel, descriptorName: d.descriptorName }));

  // ----- IServiceAccessor -----
  const accessorAbs = path.join(refRoot, "packages/services/src/accessor.ts");
  assertFile(accessorAbs, "packages/services/src/accessor.ts");
  const accessorFile = env.filesByRel.get(relPosix(refRoot, accessorAbs));
  if (!accessorFile) fail("accessor.ts was not indexed");
  const accessorNode = accessorFile.interfaces.get("IServiceAccessor");
  if (!accessorNode) fail("Could not find interface IServiceAccessor in packages/services/src/accessor.ts");

  const channelsByInterface = new Map();
  for (const d of descriptors) {
    if (!d.resolvedInterfaceName) continue;
    if (!channelsByInterface.has(d.resolvedInterfaceName)) channelsByInterface.set(d.resolvedInterfaceName, []);
    channelsByInterface.get(d.resolvedInterfaceName).push(d.channel);
  }
  for (const list of channelsByInterface.values()) list.sort(compareStrings);

  const accessorProperties = [];
  const serviceLookup = []; // { segments: string[], interfaceName, resolvedInterfaceName, members: Map, channels }
  const referencedAccessorFiles = new Set([accessorFile.rel]);

  for (const member of accessorNode.members) {
    if (!ts.isPropertySignature(member)) continue;
    const name = propertyNameText(ts, accessorFile.sf, member.name);
    if (!name) continue;
    const optional = Boolean(member.questionToken);
    const typeText = member.type ? normalizeWhitespace(member.type.getText(accessorFile.sf)) : "";
    const baseTypeName = typeText.replace(/<.*$/, "").trim();
    const decl = env.resolveDeclaration(accessorFile, baseTypeName);
    if (decl) referencedAccessorFiles.add(decl.file.rel);
    const members = decl ? env.expandDeclaration(decl) : new Map();
    const nestedEntries = [];
    // Detect a directory-of-services object like WindowProjectDirectoryServices.
    if (decl && decl.kind === "interface") {
      for (const [mName, mInfo] of members) {
        if (mInfo.kind !== "property" || !mInfo.typeText) continue;
        const nestedTypeName = mInfo.typeText.replace(/<.*$/, "").trim();
        const nestedDecl = env.resolveDeclaration(decl.file, nestedTypeName);
        if (!nestedDecl) continue;
        const nestedMembers = env.expandDeclaration(nestedDecl);
        if (![...nestedMembers.values()].some((m) => m.kind === "method" || m.kind === "event")) continue;
        if (nestedDecl) referencedAccessorFiles.add(nestedDecl.file.rel);
        const nestedKey = `${name}.${mName}`;
        const nestedChannels = channelsByInterface.get(nestedDecl.name) ?? [];
        nestedEntries.push({
          key: nestedKey,
          parentKey: name,
          propertyName: mName,
          interfaceName: nestedTypeName,
          resolvedInterfaceName: nestedDecl.name,
          interfaceFile: nestedDecl.file.rel,
          members: nestedMembers,
          channels: nestedChannels,
        });
        serviceLookup.push({
          segments: [name, mName],
          key: nestedKey,
          interfaceName: nestedTypeName,
          resolvedInterfaceName: nestedDecl.name,
          members: nestedMembers,
          channels: nestedChannels,
        });
      }
    }
    const isDirectory = nestedEntries.length > 0;
    const channels = isDirectory ? [] : (channelsByInterface.get(decl?.name) ?? []);
    accessorProperties.push({
      name,
      optional,
      typeText,
      interfaceName: baseTypeName || null,
      resolvedInterfaceName: decl ? decl.name : null,
      interfaceFile: decl ? decl.file.rel : null,
      nestedServices: nestedEntries.map((n) => ({
        key: n.key,
        interfaceName: n.interfaceName,
        resolvedInterfaceName: n.resolvedInterfaceName,
        interfaceFile: n.interfaceFile,
        channels: n.channels,
      })),
      channels,
    });
    if (!isDirectory) {
      serviceLookup.push({
        segments: [name],
        key: name,
        interfaceName: baseTypeName || null,
        resolvedInterfaceName: decl ? decl.name : null,
        members,
        channels,
      });
    }
  }
  accessorProperties.sort((a, b) => compareStrings(a.name, b.name));
  serviceLookup.sort((a, b) => {
    if (b.segments.length !== a.segments.length) return b.segments.length - a.segments.length;
    return compareStrings(a.segments.join("."), b.segments.join("."));
  });

  function summarizeMemberSet(members) {
    const list = [...members.values()];
    return {
      methods: list.filter((m) => m.kind === "method").length,
      events: list.filter((m) => m.kind === "event").length,
      properties: list.filter((m) => m.kind === "property").length,
    };
  }
  let accessorMethodTotal = 0;
  let accessorEventTotal = 0;
  let accessorPropertyTotal = 0;
  for (const lookup of serviceLookup) {
    const c = summarizeMemberSet(lookup.members);
    accessorMethodTotal += c.methods;
    accessorEventTotal += c.events;
    accessorPropertyTotal += c.properties;
  }

  const sourceFiles = sortUnique([
    channelsSourceFile,
    accessorAbs ? relPosix(refRoot, accessorAbs) : null,
    ...descriptorSourceFiles,
    ...interfaceSourceFiles,
    ...referencedAccessorFiles,
    ...[...internalsOfLookup(serviceLookup)].filter(Boolean),
  ].filter(Boolean));

  const totalMethods = descriptors.reduce((n, d) => n + d.counts.methods, 0);
  const totalEvents = descriptors.reduce((n, d) => n + d.counts.events, 0);
  const totalProperties = descriptors.reduce((n, d) => n + d.counts.properties, 0);

  const output = {
    schemaVersion: 1,
    summary: {
      serviceChannelsConstants: serviceChannels.length,
      descriptors: descriptors.length,
      uniqueDescriptorChannels: descriptorChannels.size,
      descriptorsResolved: descriptors.filter((d) => d.resolved).length,
      descriptorsUnresolved: descriptors.filter((d) => !d.resolved).length,
      descriptorMethods: totalMethods,
      descriptorEvents: totalEvents,
      descriptorProperties: totalProperties,
      serviceChannelsWithoutDescriptor: serviceChannelsWithoutDescriptor.length,
      descriptorsOutsideServiceChannels: descriptorsOutsideServiceChannels.length,
      accessorProperties: accessorProperties.length,
      accessorServicesExpanded: serviceLookup.length,
      accessorMethods: accessorMethodTotal,
      accessorEvents: accessorEventTotal,
      accessorPropertiesMembers: accessorPropertyTotal,
    },
    serviceChannels,
    serviceChannelsWithoutDescriptor,
    descriptorsOutsideServiceChannels,
    channels: descriptors,
    accessor: {
      interfaceName: "IServiceAccessor",
      sourceFile: relPosix(refRoot, accessorAbs),
      properties: accessorProperties,
    },
    sourceFiles,
  };

  return {
    output,
    internals: {
      serviceLookup,
      accessorProperties,
      channelsByInterface,
      serviceChannels: serviceChannels.map((e) => e.channel),
    },
  };
}

function internalsOfLookup(serviceLookup) {
  const files = [];
  for (const lookup of serviceLookup) {
    for (const m of lookup.members.values()) {
      // declaredIn is relative file path; useful for sourceFiles completeness
      if (m.declaredIn) files.push(m.declaredIn);
    }
  }
  return files;
}

// ---------------------------------------------------------------------------
// IPlatformService
// ---------------------------------------------------------------------------

export function extractPlatformMethods({ ts, refRoot }) {
  const platformAbs = path.join(refRoot, "packages/shared/src/platform.ts");
  assertFile(platformAbs, "packages/shared/src/platform.ts");
  const sf = parseTsFile(ts, platformAbs, readText(platformAbs));
  let iface = null;
  for (const stmt of sf.statements) {
    if (ts.isInterfaceDeclaration(stmt) && stmt.name.text === "IPlatformService") iface = stmt;
  }
  if (!iface) fail("Could not find interface IPlatformService in packages/shared/src/platform.ts");

  const members = [];
  for (const member of iface.members) {
    if (ts.isMethodSignature(member)) {
      const name = propertyNameText(ts, sf, member.name);
      if (!name) fail(`Unsupported IPlatformService method name at line ${lineOf(sf, member)}`);
      const params = member.parameters ?? [];
      members.push({
        name,
        optional: Boolean(member.questionToken),
        isFunction: true,
        parameterCount: params.length,
        requiredParameterCount: params.filter(
          (p) => !p.questionToken && !p.initializer && !p.dotDotDotToken,
        ).length,
        hasRestParameter: params.some((p) => Boolean(p.dotDotDotToken)),
        returnType: member.type ? normalizeWhitespace(member.type.getText(sf)) : null,
        line: lineOf(sf, member),
      });
    } else if (ts.isPropertySignature(member)) {
      const name = propertyNameText(ts, sf, member.name);
      if (!name) fail(`Unsupported IPlatformService property name at line ${lineOf(sf, member)}`);
      members.push({
        name,
        optional: Boolean(member.questionToken),
        isFunction: false,
        parameterCount: null,
        requiredParameterCount: null,
        hasRestParameter: false,
        returnType: member.type ? normalizeWhitespace(member.type.getText(sf)) : null,
        line: lineOf(sf, member),
      });
    }
  }
  if (members.length === 0) fail("IPlatformService has zero members");
  members.sort((a, b) => compareStrings(a.name, b.name));

  const output = {
    schemaVersion: 1,
    interfaceName: "IPlatformService",
    sourceFile: relPosix(refRoot, platformAbs),
    summary: {
      members: members.length,
      required: members.filter((m) => !m.optional).length,
      optional: members.filter((m) => m.optional).length,
      functions: members.filter((m) => m.isFunction).length,
      properties: members.filter((m) => !m.isFunction).length,
    },
    members,
  };
  return { output, memberMap: new Map(members.map((m) => [m.name, m])) };
}

// ---------------------------------------------------------------------------
// Desktop preload (`packages/desktop/src/preload/index.ts`)
// ---------------------------------------------------------------------------

function collectNodeRefs(ts, sf, node, platformChannelKeys) {
  const platformChannels = new Set();
  const ipcCalls = new Set();
  const visit = (n) => {
    if (ts.isPropertyAccessExpression(n)) {
      const chain = getChainSegments(ts, sf, n);
      if (chain.length >= 2 && chain[chain.length - 2] === "PlatformChannels") {
        const key = chain[chain.length - 1];
        platformChannelKeys.add(key);
        platformChannels.add(key);
      }
      if (chain.length >= 2 && chain[chain.length - 2] === "ipcRenderer") {
        ipcCalls.add(chain[chain.length - 1]);
      }
    }
    ts.forEachChild(n, visit);
  };
  visit(node);
  return {
    platformChannels: [...platformChannels].sort(compareStrings),
    ipcCalls: [...ipcCalls].sort(compareStrings),
  };
}

export function extractPreloadApi({ ts, refRoot }) {
  const preloadAbs = path.join(refRoot, "packages/desktop/src/preload/index.ts");
  assertFile(preloadAbs, "packages/desktop/src/preload/index.ts");
  const sf = parseTsFile(ts, preloadAbs, readText(preloadAbs));
  const platformChannelKeys = new Set();
  const exposures = [];

  const visit = (node) => {
    if (
      ts.isCallExpression(node) &&
      ts.isPropertyAccessExpression(node.expression) &&
      node.expression.getText(sf).trim() === "contextBridge.exposeInMainWorld"
    ) {
      const arg0 = node.arguments[0];
      const arg1 = node.arguments[1];
      const globalName =
        arg0 && (ts.isStringLiteral(arg0) || ts.isNoSubstitutionTemplateLiteral(arg0))
          ? arg0.text
          : null;
      if (globalName && globalName === "zcode") {
        let target = arg1;
        while (target && (ts.isAsExpression(target) || ts.isSatisfiesExpression(target) || ts.isParenthesizedExpression(target))) {
          target = target.expression;
        }
        if (!target || !ts.isObjectLiteralExpression(target)) {
          fail("contextBridge.exposeInMainWorld(\"zcode\", ...) does not receive an object literal");
        }
        const api = [];
        const spreads = [];
        for (const prop of target.properties) {
          if (ts.isSpreadAssignment(prop)) {
            spreads.push(normalizeWhitespace(prop.getText(sf)));
            continue;
          }
          let name = null;
          let valueNode = null;
          let isFunction = false;
          let params = [];
          if (ts.isPropertyAssignment(prop)) {
            name = propertyNameText(ts, sf, prop.name);
            valueNode = prop.initializer;
            if (ts.isArrowFunction(valueNode) || ts.isFunctionExpression(valueNode)) {
              isFunction = true;
              params = valueNode.parameters ?? [];
            }
          } else if (ts.isMethodDeclaration(prop)) {
            name = propertyNameText(ts, sf, prop.name);
            valueNode = prop;
            isFunction = true;
            params = prop.parameters ?? [];
          } else if (ts.isShorthandPropertyAssignment(prop)) {
            name = prop.name.text;
            valueNode = prop.name;
          } else {
            continue;
          }
          if (!name) continue;
          const refs = collectNodeRefs(ts, sf, valueNode, platformChannelKeys);
          api.push({
            name,
            kind: /^on[A-Z]/.test(name) ? "event" : isFunction ? "method" : "property",
            isFunction,
            parameterCount: isFunction ? params.length : null,
            requiredParameterCount: isFunction
              ? params.filter((p) => !p.questionToken && !p.initializer && !p.dotDotDotToken).length
              : null,
            platformChannelKeys: refs.platformChannels,
            ipcRendererCalls: refs.ipcCalls,
            line: lineOf(sf, prop),
          });
        }
        if (spreads.length > 0) {
          fail(`Unsupported spread in window.zcode object literal: ${spreads.join(", ")}`);
        }
        exposures.push({ globalName, kind: "object", api });
      } else {
        exposures.push({
          globalName,
          kind:
            arg1 && ts.isObjectLiteralExpression(arg1)
              ? "object"
              : arg1
                ? normalizeWhitespace(arg1.getText(sf)).slice(0, 120)
                : "undefined",
        });
      }
    }
    ts.forEachChild(node, visit);
  };
  visit(sf);

  const bridge = exposures.find((e) => e.globalName === "zcode" && e.kind === "object");
  if (!bridge) fail("Could not find contextBridge.exposeInMainWorld(\"zcode\", { ... })");
  if (bridge.api.length === 0) fail("window.zcode object literal has zero properties");
  const api = [...bridge.api].sort((a, b) => compareStrings(a.name, b.name));
  const otherExposures = exposures
    .filter((e) => e !== bridge)
    .map((e) => ({
      globalName: e.globalName,
      kind: e.kind,
      api: e.api
        ? [...e.api].map(({ name, kind, isFunction, parameterCount }) => ({
            name,
            kind,
            isFunction,
            parameterCount,
          }))
        : null,
    }));

  const output = {
    schemaVersion: 1,
    sourceFile: relPosix(refRoot, preloadAbs),
    summary: {
      topLevelApi: api.length,
      methods: api.filter((a) => a.kind === "method").length,
      events: api.filter((a) => a.kind === "event").length,
      properties: api.filter((a) => a.kind === "property").length,
      platformChannelKeysReferenced: platformChannelKeys.size,
      otherExposures: otherExposures.length,
    },
    api,
    otherExposures,
  };
  return { output, apiNames: api.map((a) => a.name) };
}
