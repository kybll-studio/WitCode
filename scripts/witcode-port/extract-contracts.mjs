#!/usr/bin/env node
// Deterministic WitCode 4.2 contract extractor.
//
// Usage:
//   node scripts/witcode-port/extract-contracts.mjs --ref <path-to-reference-checkout>
//   WITCODE_REF=<path-to-reference-checkout> node scripts/witcode-port/extract-contracts.mjs
//
// Optional: --out <dir> (default: <repo>/contracts/witcode-4.2)
// The script is read-only against the reference checkout.

import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  assertExists,
  assertFile,
  byteLength,
  compactObject,
  fail,
  loadTypeScript,
  readText,
  relPosix,
  sha256Buffer,
  sortUnique,
  toPosix,
} from "./lib/common.mjs";
import { extractStorageMigrations } from "./lib/migrations.mjs";
import { extractPreloadApi, extractPlatformMethods, extractServiceContracts } from "./lib/service-contracts.mjs";
import { extractProviderSummary, extractTools, extractV4Protocol } from "./lib/protocol-tools.mjs";
import { extractUiServiceCalls } from "./lib/ui-calls.mjs";
import { buildReadme } from "./lib/readme.mjs";

const SCRIPT_VERSION = "1.0.0";

function usage() {
  return [
    "Usage: node scripts/witcode-port/extract-contracts.mjs --ref <path-to-reference-checkout> [--out <dir>]",
    "",
    "Options:",
    "  --ref <dir>   Reference checkout root (default: env WITCODE_REF)",
    "  --out <dir>   Output directory (default: <repo>/contracts/witcode-4.2)",
    "  --help        Show this help",
  ].join("\n");
}

function parseArgs(argv) {
  const opts = { ref: null, out: null, help: false };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--help" || arg === "-h") {
      opts.help = true;
    } else if (arg === "--ref") {
      if (!argv[i + 1]) fail("--ref requires a path argument");
      opts.ref = argv[i + 1];
      i += 1;
    } else if (arg.startsWith("--ref=")) {
      opts.ref = arg.slice("--ref=".length);
    } else if (arg === "--out") {
      if (!argv[i + 1]) fail("--out requires a path argument");
      opts.out = argv[i + 1];
      i += 1;
    } else if (arg.startsWith("--out=")) {
      opts.out = arg.slice("--out=".length);
    } else if (arg.startsWith("-")) {
      fail(`Unknown option: ${arg}\n${usage()}`);
    } else if (!opts.ref) {
      opts.ref = arg;
    } else {
      fail(`Unexpected positional argument: ${arg}\n${usage()}`);
    }
  }
  return opts;
}

function readJson(absPath, label) {
  assertFile(absPath, label);
  try {
    return JSON.parse(readFileSync(absPath, "utf8"));
  } catch (error) {
    fail(`Failed to parse JSON in ${label} (${absPath}): ${error.message}`);
  }
}

function detectReferenceCommit(refRoot) {
  try {
    const out = execFileSync("git", ["-C", refRoot, "rev-parse", "HEAD"], {
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    }).trim();
    if (/^[0-9a-f]{7,64}$/.test(out)) return { commit: out, error: null };
    return { commit: null, error: `unexpected git output: ${out.slice(0, 80)}` };
  } catch (error) {
    return { commit: null, error: String(error.message).split("\n")[0] };
  }
}

function detectReadmeVersion(refRoot) {
  const readmePath = path.join(refRoot, "README.md");
  if (!existsSync(readmePath)) return null;
  const text = readFileSync(readmePath, "utf8");
  const matches = [...text.matchAll(/ZCode v(\d+\.\d+\.\d+)/g)].map((m) => m[1]);
  return matches.length > 0 ? matches[0] : null;
}

function main() {
  const opts = parseArgs(process.argv.slice(2));
  if (opts.help) {
    process.stdout.write(`${usage()}\n`);
    return;
  }
  const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../..");
  const refArg = opts.ref ?? process.env.WITCODE_REF;
  if (!refArg) {
    fail(`Reference root not provided. Pass --ref <path> or set WITCODE_REF.\n${usage()}`);
  }
  const refRoot = path.resolve(refArg);
  if (!existsSync(refRoot) || !statSync(refRoot).isDirectory()) {
    fail(`Reference root does not exist or is not a directory: ${refRoot}`);
  }
  assertFile(path.join(refRoot, "package.json"), "reference package.json");
  assertFile(
    path.join(refRoot, "packages/shared/src/channels.ts"),
    "packages/shared/src/channels.ts",
  );

  const outDir = opts.out ? path.resolve(opts.out) : path.join(repoRoot, "contracts/witcode-4.2");
  const warnings = [];

  const rootPkg = readJson(path.join(refRoot, "package.json"), "reference package.json");
  const referenceVersion = rootPkg.version;
  if (typeof referenceVersion !== "string" || referenceVersion.length === 0) {
    fail("reference package.json has no version field");
  }
  const cliPkgPath = path.join(refRoot, "apps/zcode-cli/package.json");
  const cliPkg = existsSync(cliPkgPath) ? readJson(cliPkgPath, "apps/zcode-cli/package.json") : null;
  const readmeVersion = detectReadmeVersion(refRoot);
  const { commit: referenceCommit, error: referenceCommitError } = detectReferenceCommit(refRoot);

  const { ts, tsPath } = loadTypeScript(repoRoot);
  const tsPkg = readJson(path.join(path.dirname(tsPath), "..", "package.json"), "TypeScript package.json");

  console.error("[extract-contracts] extracting service channels + platform + preload...");
  const service = extractServiceContracts({ ts, refRoot, warnings });
  const platform = extractPlatformMethods({ ts, refRoot });
  const preload = extractPreloadApi({ ts, refRoot });

  console.error("[extract-contracts] extracting V4 protocol + tools + provider...");
  const v4 = extractV4Protocol({ ts, refRoot, warnings });
  const tools = extractTools({ ts, refRoot, warnings });
  const provider = extractProviderSummary({ refRoot });

  console.error("[extract-contracts] extracting storage migrations...");
  const migrations = extractStorageMigrations({ ts, refRoot });

  console.error("[extract-contracts] scanning UI service/platform calls...");
  const ui = extractUiServiceCalls({
    ts,
    refRoot,
    warnings,
    serviceInternals: service.internals,
    platformMemberMap: platform.memberMap,
  });

  // Copy provider-builtin.json byte-for-byte.
  const providerBuiltinBuf = readFileSync(provider.providerAbs);

  const providerSummaryOutput = {
    ...provider.output,
  };

  const jsonOutputs = new Map([
    ["service-channels.json", JSON.stringify(service.output, null, 2) + "\n"],
    ["platform-methods.json", JSON.stringify(platform.output, null, 2) + "\n"],
    ["preload-api.json", JSON.stringify(preload.output, null, 2) + "\n"],
    ["v4-protocol.json", JSON.stringify(v4.output, null, 2) + "\n"],
    ["tools.json", JSON.stringify(tools.output, null, 2) + "\n"],
    ["provider-summary.json", JSON.stringify(providerSummaryOutput, null, 2) + "\n"],
    ["storage-migrations.json", JSON.stringify(migrations.output, null, 2) + "\n"],
    ["ui-service-calls.json", JSON.stringify(ui.output, null, 2) + "\n"],
  ]);

  mkdirSync(outDir, { recursive: true });

  const outputInfos = [];
  const writeOutput = (file, buffer, kind, description) => {
    const abs = path.join(outDir, file);
    writeFileSync(abs, buffer);
    const buf = Buffer.isBuffer(buffer) ? buffer : Buffer.from(buffer, "utf8");
    outputInfos.push({
      file,
      kind,
      bytes: buf.length,
      sha256: sha256Buffer(buf),
      description,
    });
    return { abs, buf };
  };

  const jsonDescriptions = {
    "service-channels.json": "ServiceChannels 常量、descriptor 频道、继承展开后的接口方法/事件、IServiceAccessor",
    "platform-methods.json": "IPlatformService 全部成员（可选性/函数/参数数量/返回类型）",
    "preload-api.json": "desktop preload window.witcode 顶层 API 与 PlatformChannels 引用",
    "v4-protocol.json": "V4 协议方法/通知/命令 payload schema/topic/schema 导出",
    "tools.json": "内置工具 ToolEntry 元数据、权限/风险字段与 session-control 工具",
    "provider-summary.json": "内置 provider 配置模板/账户 provider/规则计数",
    "storage-migrations.json": "services/CLI SQLite 迁移文件路径、版本、sha256",
    "ui-service-calls.json": "packages/ui/src 运行时服务调用与平台成员静态扫描",
  };

  for (const [file, content] of jsonOutputs) {
    writeOutput(file, content, "json", jsonDescriptions[file]);
  }
  writeOutput(
    "provider-builtin.json",
    providerBuiltinBuf,
    "verbatim-copy",
    "参考仓库内置 provider 配置原样拷贝",
  );
  // Keep deterministic output ordering: provider-summary is written above; sort later not needed.

  const sourceFiles = sortUnique([
    ...(service.output.sourceFiles ?? []),
    platform.output.sourceFile,
    preload.output.sourceFile,
    ...(v4.output.sourceFiles ?? []),
    ...(tools.output.sourceFiles ?? []),
    provider.output.sourceFile,
    ...(migrations.output.sourceFiles ?? []),
  ]);

  const checks = {
    witcodeVersion: referenceVersion,
    referenceCommit,
    serviceChannelsConstants: service.output.summary.serviceChannelsConstants,
    serviceDescriptors: service.output.summary.descriptors,
    serviceDescriptorChannels: service.output.summary.uniqueDescriptorChannels,
    serviceDescriptorMethods: service.output.summary.descriptorMethods,
    serviceDescriptorEvents: service.output.summary.descriptorEvents,
    serviceDescriptorProperties: service.output.summary.descriptorProperties,
    accessorProperties: service.output.summary.accessorProperties,
    accessorExpandedMethods: service.output.summary.accessorMethods,
    accessorExpandedEvents: service.output.summary.accessorEvents,
    platformMembers: platform.output.summary.members,
    platformRequiredMembers: platform.output.summary.required,
    platformOptionalMembers: platform.output.summary.optional,
    platformFunctions: platform.output.summary.functions,
    platformProperties: platform.output.summary.properties,
    preloadTopLevelApi: preload.output.summary.topLevelApi,
    preloadMethods: preload.output.summary.methods,
    preloadEvents: preload.output.summary.events,
    v4Methods: v4.output.summary.methods,
    v4Notifications: v4.output.summary.notifications,
    v4CommandPayloadSchemas: v4.output.summary.commandPayloadSchemas,
    v4SchemaExports: v4.output.summary.schemaExports,
    v4TopicPatterns: v4.output.summary.topicPatterns,
    toolEntryDeclarations: tools.output.summary.toolEntryDeclarations,
    toolsRegisteredInBuiltInTools: tools.output.summary.registeredInBuiltInTools,
    sessionControlTools: tools.output.summary.sessionControlTools,
    providerTemplateRules: providerSummaryOutput.counts.templateRules,
    providerAccountProviderRules: providerSummaryOutput.counts.accountProviderRules,
    providerTotalRules: providerSummaryOutput.counts.totalRules,
    tasksDatabaseBaseVersions: migrations.output.summary.tasksDatabaseBaseVersions,
    tasksDatabaseScopedVersions: migrations.output.summary.tasksDatabaseScopedVersions,
    sessionStoreVersions: migrations.output.summary.sessionStoreVersions,
    uiRuntimeFiles: ui.output.scan.runtimeFiles,
    uiParsedFiles: ui.output.scan.parsedFiles,
    uiServiceMembersCalled: ui.output.summary.serviceMembersCalled.total,
    uiServiceCallOccurrences: ui.output.summary.serviceCallOccurrences,
    uiPlatformMembersUsed: ui.output.summary.platformMembersUsed,
    uiPlatformCallOccurrences: ui.output.summary.platformCallOccurrences,
  };

  const manifestForReadme = {
    referenceVersion,
    referenceCommit,
    scriptVersion: SCRIPT_VERSION,
    typescriptVersion: tsPkg.version,
  };

  const outputInfosBeforeReadme = [...outputInfos].sort((a, b) => (a.file < b.file ? -1 : a.file > b.file ? 1 : 0));
  const readmeText = buildReadme({
    manifest: manifestForReadme,
    outputs: outputInfosBeforeReadme,
    checks,
    service: service.output,
    platform: platform.output,
    preload: preload.output,
    v4: v4.output,
    tools: tools.output,
    provider: providerSummaryOutput,
    migrations: migrations.output,
    ui: ui.output,
    warnings,
  });
  writeOutput("README.md", readmeText, "markdown", "生成物说明、口径与 Rust 验收映射");

  const sortedOutputs = [...outputInfos].sort((a, b) => (a.file < b.file ? -1 : a.file > b.file ? 1 : 0));
  const manifest = compactObject({
    schemaVersion: 1,
    generator: "scripts/witcode-port/extract-contracts.mjs",
    generatorVersion: SCRIPT_VERSION,
    generatedAt: null,
    determinism:
      "No wall-clock timestamps; arrays and file lists are deterministically sorted. Output bytes are stable for the same reference commit and TypeScript version.",
    reference: {
      witcodeVersion: referenceVersion,
      packageName: typeof rootPkg.name === "string" ? rootPkg.name : null,
      referenceCommit,
      referenceCommitSource: referenceCommit ? "git rev-parse HEAD" : null,
      referenceCommitError,
      readmeVersionMention: readmeVersion,
      cliPackageVersion: cliPkg && typeof cliPkg.version === "string" ? cliPkg.version : null,
    },
    toolchain: {
      typescriptVersion: tsPkg.version,
      nodeMajor: Number(process.versions.node.split(".")[0]),
    },
    checks,
    sourceFileCount: sourceFiles.length,
    sourceFiles,
    scanRoots: {
      "packages/ui/src": {
        runtimeFiles: ui.output.scan.runtimeFiles,
        parsedFiles: ui.output.scan.parsedFiles,
        note: "UI source files are counted, not listed individually; see ui-service-calls.json.scan",
      },
    },
    outputs: sortedOutputs.map((o) => ({
      file: o.file,
      kind: o.kind,
      bytes: o.bytes,
      sha256: o.sha256,
      description: o.description,
    })),
    warnings,
  });

  const manifestText = JSON.stringify(manifest, null, 2) + "\n";
  writeFileSync(path.join(outDir, "manifest.json"), manifestText, "utf8");

  // Self-checks: require the non-negotiable minimum surface counts.
  if (service.output.summary.descriptorsUnresolved > 0) {
    warnings.push(`service-channels: ${service.output.summary.descriptorsUnresolved} unresolved descriptors`);
  }
  if (platform.output.summary.members === 0) fail("platform-methods extraction produced zero members");
  if (preload.output.summary.topLevelApi === 0) fail("preload-api extraction produced zero APIs");
  if (v4.output.summary.methods === 0) fail("v4-protocol extraction produced zero methods");
  if (tools.output.summary.toolEntryDeclarations === 0) fail("tools extraction produced zero tools");
  if (providerSummaryOutput.counts.templateRules === 0) fail("provider summary has zero templates");

  console.log(`[extract-contracts] wrote ${outDir}`);
  console.log(`[extract-contracts] reference ${referenceVersion} @ ${referenceCommit ?? "unknown-commit"}`);
  for (const [k, v] of Object.entries(checks)) {
    if (k === "witcodeVersion" || k === "referenceCommit") continue;
    console.log(`  ${k}: ${Array.isArray(v) ? v.length : v}`);
  }
  console.log(`[extract-contracts] outputs: ${sortedOutputs.length + 1} files (incl. manifest.json)`);
  if (warnings.length > 0) {
    console.log(`[extract-contracts] warnings (${warnings.length}):`);
    for (const w of warnings) console.log(`  - ${w}`);
  }
}

try {
  main();
} catch (error) {
  console.error(`[extract-contracts] ERROR: ${error.message}`);
  if (process.env.WITCODE_DEBUG) console.error(error.stack);
  process.exit(1);
}
