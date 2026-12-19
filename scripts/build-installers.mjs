#!/usr/bin/env node
/**
 * WitCode Windows 打包脚本（Velopack 流程）
 *
 * 1.0.0 起，WitCode 统一使用 Velopack 发布 Windows 安装器与自动更新包，替代旧 NSIS 双安装器
 * （WitCode_<version>_x64-setup.exe / WitCode_<version>_x64-update.exe）：
 *
 *   - WitCode-win-Setup.exe      安装向导（crates/witcode-installer 原生 Win32 程序，内嵌下面的 MSI
 *                                与 uninstall.exe）：让用户选择“为所有用户安装 / 仅为我安装”与安装位置，
 *                                安装后写入 <目录>\uninstall.exe 并把应用和功能里的卸载入口指向它
 *   - WitCode-win.msi            Velopack 生成的双范围（perUserOrMachine）MSI，由安装向导内嵌并静默调用，
 *                                也单独发布供管理员用 msiexec 部署
 *   - WitCode-<version>-full.nupkg  应用更新包（完整包；同一输出目录存在旧版本时 vpk 可按需生成 delta 包）
 *   - releases.win.json          应用自动检查更新读取的 feed 清单（版本、nupkg 哈希与更新说明）
 *   - assets.win.json、RELEASES  兼容输出清单
 *   - WitCode-win-Portable.zip   便携版
 *
 * 应用主程序必须集成 Velopack（Rust 侧 VelopackApp::build().run()）；vpk pack 默认会校验主 exe。
 * 仅在本地用未集成 Velopack 的旧 exe 试打包时，才可临时设置 VELOPACK_SKIP_APP_CHECK=1，
 * 脚本会把该开关转换为 --skipVeloAppCheck；正式构建不要设置。
 *
 * 流程：
 *   1) pnpm tauri build --no-bundle（可用 --skip-build 跳过并复用现有
 *      src-tauri/target/release/witcode-desktop.exe）
 *   2) 组装 staging 目录（默认 tmp/velopack/stage-<version>）：
 *      witcode-desktop.exe + tauri.conf.json bundle.resources 映射的内置 whitelist 插件
 *      plugins/{browser-use,computer-use,node-repl-host} +
 *      native/windows-browser-import-helper/dist/witcode-browser-import-helper.exe
 *   3) 清理输出目录（默认 dist/<version>）内旧的 Velopack / 旧 NSIS 产物，不递归删除目录
 *   4) vpk pack：packId=WitCode、runtime=win-x64、channel=win、图标 src-tauri/icons/icon.ico、
 *      --msi --instLocation Either，发布说明自动探测 data/qa/v<version>/RELEASE-NOTES.md（或 QA/...），
 *      不存在则不传
 *   5) 构建并组装安装向导：cargo 构建 crates/witcode-installer 的卸载器与安装器
 *      （--features embedded-payload，把输出目录里的 WitCode-win.msi 与已签名的 uninstall.exe 静态内嵌），
 *      用其覆盖 vpk 生成的 WitCode-win-Setup.exe
 *   6) 如配置了签名（--sign-sha1 / WITCODE_SIGN_SHA1）：依次签名主程序、WitCode-win.msi、临时
 *      uninstall.exe 与最终 WitCode-win-Setup.exe（嵌入式 payload 必须在签名后组装，保证内嵌的
 *      卸载器/MSI 已带签名）
 *   7) 对输出目录内全部 Velopack 产物计算 SHA-256，写入 SHA256SUMS.txt（<hex> *<filename>）
 *
 * 依赖与外部工具：
 *   - Node.js >= 20 + pnpm + Tauri CLI（仅正常构建时需要）
 *   - Rust/Cargo（构建 crates/witcode-installer 的安装向导与卸载器；使用 --offline 复用本地缓存）
 *   - Velopack CLI 1.x（vpk）：优先环境变量 VPK_BIN，否则在 PATH 中查找 vpk.exe / vpk。
 *     安装方式：dotnet tool install -g vpk；或下载 vpk 后设置 VPK_BIN。
 *     若 vpk 需要独立 .NET 运行时，请在外部设置 DOTNET_ROOT 与 PATH；脚本原样继承环境变量。
 *     本脚本不捆绑、不下载 WebView2（Windows 11 自带；未传 vpk 的 -f/--framework 参数）。
 *   - signtool.exe（可选签名时；优先 WITCODE_SIGNTOOL，其次 PATH，再找 Windows Kits 安装目录）
 *
 * 更新源关系：
 *   输出目录（默认 dist/<version>/）即发布目录。把其中全部文件（releases.win.json、assets.win.json、
 *   RELEASES、*.nupkg、*-Setup.exe、*-Portable.zip 等）上传到 GitHub Releases / Gitea Releases 等
 *   更新 feed 位置后，应用即可通过 releases.win.json 自动判断是否有更新。上传可用：
 *     vpk upload gitea  --outputDir <dir> --channel win --repoUrl <url> --token <token> --publish
 *     vpk upload github --outputDir <dir> --channel win --repoUrl <url> --token <token> --publish
 *   token 请通过环境变量或 CI 注入，本脚本不保存、不打印任何凭据，也不执行上传。
 *
 * 用法：
 *   node scripts/build-installers.mjs [--skip-build] [--version <semver>] [--out <dir>]
 *        [--stage-dir <dir>] [--release-notes <md>] [--sign-sha1 <thumbprint>] [--help]
 *
 * 环境变量：
 *   VPK_BIN                     vpk 可执行文件路径（未设置时从 PATH 查找 vpk.exe / vpk）
 *   DOTNET_ROOT / PATH          外部为 vpk 准备的 .NET 运行时位置（脚本原样继承）
 *   WITCODE_OUT_DIR / OUT_DIR   等价于 --out
 *   WITCODE_STAGE_DIR           等价于 --stage-dir
 *   WITCODE_RELEASE_NOTES       等价于 --release-notes
 *   WITCODE_SIGN_SHA1           等价于 --sign-sha1（代码签名证书 SHA-1 指纹）
 *   WITCODE_SIGNTOOL            指定 signtool.exe（默认从 PATH / Windows Kits 查找）
 *   VELOPACK_SKIP_APP_CHECK=1   仅本地旧 exe 试验：给 vpk 加 --skipVeloAppCheck（正式构建不要设置）
 *   VPK_SIGN_PARAMS / VPK_SIGN_TEMPLATE   vpk 原生识别的签名环境变量（脚本原样继承）
 */
import { createHash } from "node:crypto";
import { spawnSync } from "node:child_process";
import {
  closeSync,
  copyFileSync,
  cpSync,
  existsSync,
  mkdirSync,
  openSync,
  readFileSync,
  readSync,
  readdirSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { homedir } from "node:os";
import { basename, dirname, isAbsolute, join, parse, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const isWindows = process.platform === "win32";

const MAIN_EXE = isWindows ? "witcode-desktop.exe" : "witcode-desktop";
const PACK_ID = "WitCode";
const PACK_TITLE = "WitCode";
const PACK_AUTHORS = "杭州空雨不流泪个人工作室 KYBLL .Inc";
const PACK_CHANNEL = "win";
const MSI_NAME = "WitCode-win.msi";
const INSTALLER_PACKAGE = "witcode-installer";
// Tauri release 主程序为 x86_64；vpk 不传 --runtime 会默认按 x86 处理并告警。
const PACK_RUNTIME = "win-x64";
const BUILTIN_PLUGINS = ["browser-use", "computer-use", "node-repl-host"];
const HELPER_RESOURCE_REL = "native/windows-browser-import-helper/dist/witcode-browser-import-helper.exe";

const configPath = join(root, "src-tauri", "tauri.conf.json");
const srcTauriDir = join(root, "src-tauri");
const mainExePath = join(root, "src-tauri", "target", "release", MAIN_EXE);
const iconPath = join(root, "src-tauri", "icons", "icon.ico");

const HELP = `WitCode Velopack Windows 打包脚本

用法:
  node scripts/build-installers.mjs [选项]

选项:
  --skip-build             跳过 pnpm tauri build --no-bundle，复用已有的
                           src-tauri/target/release/${MAIN_EXE}
  --version <semver>       覆盖版本号（默认读取 src-tauri/tauri.conf.json 的 version）
  --out, --out-dir <dir>   覆盖输出目录（默认 dist/<version>；也可用 WITCODE_OUT_DIR / OUT_DIR）
  --stage-dir <dir>        覆盖 staging 临时目录（默认 tmp/velopack/stage-<version>；
                           也可用 WITCODE_STAGE_DIR）
  --release-notes <file>   指定更新说明 Markdown（默认探测 data/qa/v<version>/RELEASE-NOTES.md、
                           data/qa/<version>/RELEASE-NOTES.md、QA/v<version>/RELEASE-NOTES.md、
                           QA/<version>/RELEASE-NOTES.md；也可用 WITCODE_RELEASE_NOTES）
  --sign-sha1 <thumbprint> 代码签名证书 SHA-1 指纹（也可用 WITCODE_SIGN_SHA1）；启用后签名主程序、
                           MSI、内嵌卸载器与最终安装向导
  -h, --help               显示本帮助

环境变量:
  VPK_BIN                  vpk 可执行文件路径（默认从 PATH 查找 vpk.exe / vpk）
  DOTNET_ROOT / PATH       外部为 vpk 准备的 .NET 运行时（脚本原样继承）
  WITCODE_SIGN_SHA1        等价于 --sign-sha1
  WITCODE_SIGNTOOL         指定 signtool.exe（默认从 PATH / Windows Kits 查找）
  VELOPACK_SKIP_APP_CHECK=1  仅本地旧 exe 试验：添加 --skipVeloAppCheck（正式构建不要设置）
  VPK_SIGN_PARAMS / VPK_SIGN_TEMPLATE  vpk 原生识别的代码签名参数（脚本原样继承）

产物（输出目录内）:
  ${PACK_ID}-${PACK_CHANNEL}-Setup.exe（安装向导：可选所有用户/仅当前用户 + 安装位置 + uninstall.exe）、
  ${PACK_ID}-${PACK_CHANNEL}.msi、${PACK_ID}-<version>-full.nupkg、
  ${PACK_ID}-${PACK_CHANNEL}-Portable.zip、releases.${PACK_CHANNEL}.json、
  assets.${PACK_CHANNEL}.json、RELEASES、SHA256SUMS.txt

说明:
  自动更新 feed 即输出目录中的 releases.${PACK_CHANNEL}.json 与 nupkg 等文件；发布到
  GitHub Releases / Gitea Releases 可用 vpk upload（本脚本不执行上传、不保存任何 token）。
`;

function fail(message) {
  console.error(`[installers] 错误：${message}`);
  process.exit(1);
}

function log(message) {
  console.log(`[installers] ${message}`);
}

function warn(message) {
  console.warn(`[installers] 注意：${message}`);
}

function isFile(path) {
  try {
    return statSync(path).isFile();
  } catch {
    return false;
  }
}

function isDirectory(path) {
  try {
    return statSync(path).isDirectory();
  } catch {
    return false;
  }
}

function parseCli(argv) {
  const options = {
    skipBuild: false,
    version: undefined,
    outDir: undefined,
    stageDir: undefined,
    releaseNotes: undefined,
    signSha1: undefined,
    help: false,
  };

  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    const eq = arg.startsWith("--") ? arg.indexOf("=") : -1;
    const flag = eq === -1 ? arg : arg.slice(0, eq);
    const inline = eq === -1 ? undefined : arg.slice(eq + 1);

    const takeValue = (name) => {
      if (inline !== undefined) {
        if (!inline) fail(`参数 ${name} 需要值`);
        return inline;
      }
      const next = argv[i + 1];
      if (next === undefined || next.startsWith("--")) fail(`参数 ${name} 需要值`);
      i += 1;
      return next;
    };

    switch (flag) {
      case "-h":
      case "--help":
        options.help = true;
        break;
      case "--skip-build":
        if (inline !== undefined) fail("--skip-build 不接受值");
        options.skipBuild = true;
        break;
      case "--version":
        options.version = takeValue(flag);
        break;
      case "--out":
      case "--out-dir":
        options.outDir = takeValue(flag);
        break;
      case "--stage":
      case "--stage-dir":
        options.stageDir = takeValue(flag);
        break;
      case "--release-notes":
        options.releaseNotes = takeValue(flag);
        break;
      case "--sign-sha1":
        options.signSha1 = takeValue(flag);
        break;
      default:
        fail(`未知参数：${arg}（使用 --help 查看用法）`);
    }
  }

  return options;
}

function sha256(path) {
  const hash = createHash("sha256");
  const fd = openSync(path, "r");
  try {
    const buffer = Buffer.allocUnsafe(1024 * 1024);
    let bytesRead;
    while ((bytesRead = readSync(fd, buffer, 0, buffer.length, null)) > 0) {
      hash.update(buffer.subarray(0, bytesRead));
    }
  } finally {
    closeSync(fd);
  }
  return hash.digest("hex");
}

function formatSize(bytes) {
  if (bytes >= 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
  if (bytes >= 1024) return `${(bytes / 1024).toFixed(2)} KB`;
  return `${bytes} B`;
}

function quoteArg(value) {
  return /[\s"]/.test(value) ? `"${value.replaceAll('"', '\\"')}"` : value;
}

function assertSafeRemovalDir(dir) {
  const resolved = resolve(dir);
  const forbidden = new Set([
    parse(resolved).root.toLowerCase(),
    resolve(root).toLowerCase(),
    resolve(dirname(root)).toLowerCase(),
    resolve(homedir()).toLowerCase(),
    resolve(process.cwd()).toLowerCase(),
  ]);
  if (basename(resolved) === "" || forbidden.has(resolved.toLowerCase())) {
    fail(`拒绝清理不安全的 staging 目录：${resolved}`);
  }
}

function probeVpk(command) {
  const result = spawnSync(command, ["--help"], {
    cwd: root,
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
    timeout: 20_000,
    windowsHide: true,
  });
  return { ok: !result.error && result.status === 0, result };
}

function resolveVpkBin() {
  const configuredRaw = (process.env.VPK_BIN || "").trim();
  if (configuredRaw) {
    const configured = configuredRaw.replace(/^"(.*)"$/, "$1");
    const looksLikePath = isAbsolute(configured) || configured.includes("/") || configured.includes("\\");
    const candidate = looksLikePath ? resolve(process.cwd(), configured) : configured;
    if (looksLikePath) {
      if (!existsSync(candidate)) {
        fail(`VPK_BIN 指向的文件不存在：${candidate}。请检查 VPK_BIN，或删除它让脚本从 PATH 查找 vpk。`);
      }
      if (isDirectory(candidate)) {
        fail(`VPK_BIN 指向的是目录而非可执行文件：${candidate}`);
      }
    }
    const probe = probeVpk(candidate);
    if (probe.ok) return candidate;
    const detail = [probe.result.error?.message, (probe.result.stderr || "").trim(), (probe.result.stdout || "").trim()]
      .filter(Boolean)
      .join(" | ");
    fail(
      `无法执行 vpk（VPK_BIN=${configuredRaw}）${detail ? `：${detail}` : ""}。` +
        "若提示缺少 .NET 运行时，请设置 DOTNET_ROOT 并确认 PATH 包含 dotnet；也可执行 dotnet tool install -g vpk 后删除 VPK_BIN。",
    );
  }

  const candidates = isWindows ? ["vpk.exe", "vpk"] : ["vpk"];
  for (const candidate of candidates) {
    if (probeVpk(candidate).ok) return candidate;
  }
  fail(
    "未找到 Velopack CLI（vpk）。请安装 .NET 运行时与 vpk（例如 `dotnet tool install -g vpk`），" +
      "或设置环境变量 VPK_BIN 指向 vpk 可执行文件；便携版 vpk 还需设置 DOTNET_ROOT 并把 dotnet 加入 PATH。",
  );
}

function runBuild() {
  log("构建桌面主程序：pnpm tauri build --no-bundle");
  const result = spawnSync("pnpm", ["tauri", "build", "--no-bundle"], {
    cwd: root,
    stdio: "inherit",
    shell: isWindows,
  });
  if (result.error) fail(`无法启动 pnpm：${result.error.message}`);
  if (result.status !== 0) {
    fail(`pnpm tauri build --no-bundle 失败（退出码 ${result.status ?? "unknown"}）`);
  }
}

function normalizeResources(resources) {
  if (!resources) return [];
  if (Array.isArray(resources)) {
    return resources.map((entry) => {
      if (typeof entry === "string") return { source: entry, dest: entry };
      if (entry && typeof entry === "object") {
        const [[source, dest]] = Object.entries(entry);
        if (typeof source === "string" && typeof dest === "string") return { source, dest };
      }
      fail("tauri.conf.json 的 bundle.resources 数组元素无法识别");
    });
  }
  if (typeof resources === "object") {
    return Object.entries(resources).map(([source, dest]) => {
      if (typeof dest !== "string") fail(`bundle.resources[${JSON.stringify(source)}] 的目标路径必须是字符串`);
      return { source, dest };
    });
  }
  fail("tauri.conf.json 的 bundle.resources 格式无法识别");
}

function isInside(parentDir, candidatePath) {
  const rel = relative(parentDir, candidatePath);
  return rel === "" || (!rel.startsWith("..") && !isAbsolute(rel));
}

function copyResource(sourceRel, destRel, stagingDir) {
  // Tauri 的 bundle.resources 源路径相对 src-tauri/tauri.conf.json 所在目录解析。
  const sourcePath = resolve(srcTauriDir, sourceRel);
  const destPath = resolve(stagingDir, destRel);
  if (!isInside(stagingDir, destPath) || destPath === stagingDir) {
    fail(`bundle.resources 的目标路径越出 staging 目录：${sourceRel} -> ${destRel}`);
  }
  if (!existsSync(sourcePath)) {
    fail(`内置资源缺失：${sourcePath}（来自 tauri.conf.json bundle.resources：${sourceRel}）`);
  }
  const stat = statSync(sourcePath);
  mkdirSync(dirname(destPath), { recursive: true });
  if (stat.isDirectory()) {
    cpSync(sourcePath, destPath, { recursive: true, force: true });
  } else if (stat.isFile()) {
    copyFileSync(sourcePath, destPath);
  } else {
    fail(`不支持的内置资源类型：${sourcePath}`);
  }
  log(`复制资源：${relative(root, sourcePath)} -> staging/${destRel.split(/[\\/]/).join("/")}`);
}

function prepareStaging(stagingDir, config) {
  assertSafeRemovalDir(stagingDir);
  rmSync(stagingDir, { recursive: true, force: true });
  mkdirSync(stagingDir, { recursive: true });

  copyFileSync(mainExePath, join(stagingDir, MAIN_EXE));

  const resources = normalizeResources(config.bundle?.resources);
  if (resources.length === 0) {
    fail("tauri.conf.json 未声明 bundle.resources，无法组装内置插件与浏览器导入 helper");
  }
  for (const { source, dest } of resources) copyResource(source, dest, stagingDir);

  for (const plugin of BUILTIN_PLUGINS) {
    const pluginDir = join(stagingDir, "plugins", plugin);
    if (!isDirectory(pluginDir)) {
      fail(`staging 缺少内置 whitelist 插件：plugins/${plugin}（请检查 tauri.conf.json bundle.resources）`);
    }
  }
  const helperPath = join(stagingDir, ...HELPER_RESOURCE_REL.split("/"));
  if (!isFile(helperPath)) {
    fail(`staging 缺少浏览器导入 helper：${HELPER_RESOURCE_REL}`);
  }
  // 运行时按“主程序同目录或 resources/ 子目录”查找该 helper；资源映射保留原路径，
  // 同时在主程序同目录放一份，确保 Velopack 安装后的 chrome import 可执行。
  const helperRootCopy = join(stagingDir, basename(helperPath));
  copyFileSync(helperPath, helperRootCopy);

  log(
    `staging 已组装：${stagingDir}` +
      `（${MAIN_EXE} + plugins/{${BUILTIN_PLUGINS.join(",")}} + ${HELPER_RESOURCE_REL}）`,
  );
}

// 旧流程（NSIS 双安装器 / 裸 exe）与 Velopack 可能产生的顶层文件。
// 仅清理输出目录顶层的已知打包产物，不删除子目录或未知文件。
const STALE_FILE_PATTERNS = [
  /^SHA256SUMS\.txt$/i,
  /^RELEASES$/i,
  /^releases\..+\.json$/i,
  /^assets\..+\.json$/i,
  /\.nupkg$/i,
  /\.msi$/i,
  /-Setup\.exe$/i,
  /-Portable\.zip$/i,
  /^WitCode_.+\.exe$/i,
  /^witcode-desktop\.exe$/i,
];

const VELOPACK_ARTIFACT_PATTERNS = [
  /-Setup\.exe$/i,
  /-Portable\.zip$/i,
  /\.msi$/i,
  /\.nupkg$/i,
  /^releases\..+\.json$/i,
  /^assets\..+\.json$/i,
  /^RELEASES$/i,
];

function prepareOutDir(outDir) {
  mkdirSync(outDir, { recursive: true });
  const removed = [];
  const kept = [];
  for (const entry of readdirSync(outDir, { withFileTypes: true })) {
    const full = join(outDir, entry.name);
    if (!entry.isFile()) {
      kept.push(`${entry.name}/`);
      continue;
    }
    if (STALE_FILE_PATTERNS.some((pattern) => pattern.test(entry.name))) {
      rmSync(full, { force: true });
      removed.push(entry.name);
    } else {
      kept.push(entry.name);
    }
  }
  if (removed.length > 0) {
    log(`已清理输出目录中的旧打包产物（${removed.length} 个）：${removed.sort().join("、")}`);
  }
  if (kept.length > 0) {
    warn(`输出目录中存在未识别的文件/目录（已保留，未纳入 SHA256SUMS.txt）：${kept.sort().join("、")}`);
  }
}

function runVpkPack(vpkBin, stageDir, outDir, version, releaseNotesPath) {
  const args = [
    "pack",
    "-u",
    PACK_ID,
    "-v",
    version,
    "-r",
    PACK_RUNTIME,
    "-p",
    stageDir,
    "-e",
    MAIN_EXE,
    "-o",
    outDir,
    "-c",
    PACK_CHANNEL,
    "--packTitle",
    PACK_TITLE,
    "--packAuthors",
    PACK_AUTHORS,
    "--icon",
    iconPath,
    "--shortcuts",
    "Desktop,StartMenuRoot",
    "--msi",
    "--instLocation",
    "Either",
    "-x",
  ];
  if (releaseNotesPath) args.push("--releaseNotes", releaseNotesPath);

  const skipFlag = String(process.env.VELOPACK_SKIP_APP_CHECK ?? "")
    .trim()
    .toLowerCase();
  if (skipFlag === "1" || skipFlag === "true") {
    warn(
      "已设置 VELOPACK_SKIP_APP_CHECK=1，将传入 --skipVeloAppCheck 跳过主程序 VelopackApp 集成检查；" +
        "仅限本地用旧 exe 试打包，正式构建切勿设置。",
    );
    args.push("--skipVeloAppCheck");
  }

  log(`执行 vpk pack（packId=${PACK_ID}，version=${version}，runtime=${PACK_RUNTIME}，channel=${PACK_CHANNEL}）：`);
  log(`  ${quoteArg(vpkBin)} ${args.map(quoteArg).join(" ")}`);
  const result = spawnSync(vpkBin, args, {
    cwd: root,
    stdio: "inherit",
    env: process.env,
  });
  if (result.error) {
    if (result.error.code === "ENOENT") {
      fail(`无法启动 vpk：${vpkBin}（文件不存在或不在 PATH 中）`);
    }
    fail(`无法启动 vpk：${result.error.message}`);
  }
  if (result.status !== 0) {
    fail(
      `vpk pack 失败（退出码 ${result.status ?? "unknown"}）。` +
        "若提示 VelopackApp 未运行，请先确认主程序已集成 velopack 并重新构建 release 主 exe；" +
        "正式构建请勿设置 VELOPACK_SKIP_APP_CHECK。",
    );
  }
}

function collectArtifacts(outDir) {
  const names = readdirSync(outDir)
    .filter((name) => isFile(join(outDir, name)))
    .filter((name) => VELOPACK_ARTIFACT_PATTERNS.some((pattern) => pattern.test(name)))
    .sort();
  if (!names.some((name) => /-Setup\.exe$/i.test(name))) {
    fail("vpk pack 未生成安装器（*-Setup.exe）");
  }
  if (!names.some((name) => /\.nupkg$/i.test(name))) {
    fail("vpk pack 未生成更新包（*.nupkg）");
  }
  if (!names.some((name) => /\.msi$/i.test(name))) {
    fail("vpk pack --msi 未生成 MSI 安装包（*.msi）");
  }
  if (!names.some((name) => /^releases\..+\.json$/i.test(name))) {
    fail("vpk pack 未生成更新 feed 清单（releases.*.json）");
  }
  return names;
}

function probeExecutable(command, args) {
  const result = spawnSync(command, args, {
    cwd: root,
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
    timeout: 20_000,
    windowsHide: true,
  });
  return { ok: !result.error && result.status === 0, result };
}

function resolveSignTool() {
  const configured = (process.env.WITCODE_SIGNTOOL || "").trim().replace(/^"(.*)"$/, "$1");
  if (configured) {
    if (!isFile(configured)) fail(`WITCODE_SIGNTOOL 指向的文件不存在：${configured}`);
    return configured;
  }

  // PATH 中的 signtool.exe
  const probes = isWindows ? ["signtool.exe", "signtool"] : ["signtool"];
  for (const candidate of probes) {
    if (probeExecutable(candidate, ["/?"]).result.error?.code !== "ENOENT") return candidate;
  }

  // Windows Kits 默认安装位置：取版本号最大的 x64 signtool.exe
  const kitsRoot = join(process.env["ProgramFiles(x86)"] || "C:\\Program Files (x86)", "Windows Kits", "10", "bin");
  if (isDirectory(kitsRoot)) {
    const versions = readdirSync(kitsRoot, { withFileTypes: true })
      .filter((entry) => entry.isDirectory())
      .map((entry) => entry.name)
      .filter((name) => /^\d+\.\d+\.\d+\.\d+$/.test(name))
      .sort((a, b) => {
        const pa = a.split(".").map(Number);
        const pb = b.split(".").map(Number);
        for (let i = 0; i < 4; i += 1) {
          if (pa[i] !== pb[i]) return pb[i] - pa[i];
        }
        return 0;
      });
    for (const version of versions) {
      for (const arch of ["x64", "x86"]) {
        const candidate = join(kitsRoot, version, arch, "signtool.exe");
        if (isFile(candidate)) return candidate;
      }
    }
  }
  fail(
    "已启用代码签名，但找不到 signtool.exe。请安装 Windows SDK，或设置 WITCODE_SIGNTOOL 指向 signtool.exe。",
  );
}

function signFile(signTool, thumbprint, filePath) {
  if (!isFile(filePath)) fail(`待签名文件不存在：${filePath}`);
  log(`签名：${filePath}`);
  const args = ["sign", "/sha1", thumbprint, "/fd", "sha256", "/v", filePath];
  const result = spawnSync(signTool, args, {
    cwd: root,
    stdio: "inherit",
    timeout: 180_000,
    windowsHide: true,
  });
  if (result.error) fail(`无法启动 signtool（${signTool}）：${result.error.message}`);
  if (result.status !== 0) {
    fail(`signtool 签名失败（退出码 ${result.status ?? "unknown"}）：${filePath}`);
  }
  log(`签名完成：${filePath}`);
}

function runCargo(args, envExtra = {}) {
  const cargo = isWindows ? "cargo.exe" : "cargo";
  log(`执行 cargo ${args.join(" ")}`);
  const result = spawnSync(cargo, args, {
    cwd: root,
    stdio: "inherit",
    env: { ...process.env, ...envExtra },
  });
  if (result.error) {
    fail(`无法启动 cargo：${result.error.message}`);
  }
  if (result.status !== 0) {
    fail(`cargo ${args.join(" ")} 失败（退出码 ${result.status ?? "unknown"}）`);
  }
}

function buildInstallerBundle(outDir, version, signConfig) {
  const msiPath = join(outDir, MSI_NAME);
  if (!isFile(msiPath)) {
    fail(`输出目录缺少 MSI 安装包：${msiPath}（需要 vpk pack --msi）`);
  }

  if (signConfig.signTool) {
    signFile(signConfig.signTool, signConfig.signSha1, msiPath);
  }

  // 1) 卸载器（安装后复制到 <安装目录>\uninstall.exe）
  runCargo(["build", "--release", "--offline", "-p", INSTALLER_PACKAGE, "--bin", "witcode-uninstaller"]);
  const uninstallerBuilt = join(root, "target", "release", isWindows ? "witcode-uninstaller.exe" : "witcode-uninstaller");
  if (!isFile(uninstallerBuilt)) {
    fail(`crates/${INSTALLER_PACKAGE} 未生成卸载器：${uninstallerBuilt}`);
  }
  const installerWorkDir = join(root, "tmp", "velopack", `installer-${version}`);
  mkdirSync(installerWorkDir, { recursive: true });
  const uninstallerStaged = join(installerWorkDir, "uninstall.exe");
  copyFileSync(uninstallerBuilt, uninstallerStaged);
  if (signConfig.signTool) {
    signFile(signConfig.signTool, signConfig.signSha1, uninstallerStaged);
  }

  // 2) 安装向导：内嵌带签名的 MSI 与卸载器，覆盖 vpk 生成的默认 Setup.exe
  runCargo(
    [
      "build",
      "--release",
      "--offline",
      "-p",
      INSTALLER_PACKAGE,
      "--bin",
      "witcode-setup",
      "--features",
      "embedded-payload",
    ],
    {
      WITCODE_SETUP_MSI_PATH: msiPath,
      WITCODE_SETUP_UNINSTALLER_PATH: uninstallerStaged,
      WITCODE_SETUP_VERSION: version,
    },
  );
  const setupBuilt = join(root, "target", "release", isWindows ? "witcode-setup.exe" : "witcode-setup");
  if (!isFile(setupBuilt)) {
    fail(`crates/${INSTALLER_PACKAGE} 未生成安装向导：${setupBuilt}`);
  }
  const setupOut = join(outDir, "WitCode-win-Setup.exe");
  copyFileSync(setupBuilt, setupOut);
  log(`安装向导已组装：${setupOut}（内嵌 ${MSI_NAME} 与 uninstall.exe）`);
  if (signConfig.signTool) {
    signFile(signConfig.signTool, signConfig.signSha1, setupOut);
  }
}

function writeChecksums(outDir, names) {
  const rows = [];
  const details = [];
  for (const name of names) {
    const full = join(outDir, name);
    const hash = sha256(full);
    const size = statSync(full).size;
    rows.push(`${hash} *${name}`);
    details.push({ name, size, hash, full });
  }
  const sumsPath = join(outDir, "SHA256SUMS.txt");
  writeFileSync(sumsPath, `${rows.join("\n")}\n`, "utf8");
  return { sumsPath, details };
}

function main() {
  const options = parseCli(process.argv.slice(2));
  if (options.help) {
    process.stdout.write(HELP);
    return;
  }

  if (!existsSync(configPath)) fail(`缺少 Tauri 配置：${configPath}`);
  let config;
  try {
    config = JSON.parse(readFileSync(configPath, "utf8"));
  } catch (error) {
    fail(`无法解析 ${configPath}：${error.message}`);
  }

  const version = options.version ?? config.version;
  if (!version || !/^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$/.test(version)) {
    fail(`版本号无效：${version ?? "(空)"}（应为 semver，例如 1.0.0）`);
  }
  if (options.version && config.version && options.version !== config.version) {
    warn(`--version=${options.version} 覆盖了 tauri.conf.json 中的版本 ${config.version}`);
  }

  const envOutDir = (process.env.WITCODE_OUT_DIR || process.env.OUT_DIR || "").trim();
  const outDir = options.outDir
    ? resolve(process.cwd(), options.outDir)
    : envOutDir
      ? resolve(process.cwd(), envOutDir)
      : join(root, "dist", version);

  const envStageDir = (process.env.WITCODE_STAGE_DIR || "").trim();
  const stageDir = options.stageDir
    ? resolve(process.cwd(), options.stageDir)
    : envStageDir
      ? resolve(process.cwd(), envStageDir)
      : join(root, "tmp", "velopack", `stage-${version}`);

  let releaseNotesPath = null;
  if (options.releaseNotes) {
    releaseNotesPath = resolve(process.cwd(), options.releaseNotes);
    if (!isFile(releaseNotesPath)) fail(`指定的发布说明不存在：${releaseNotesPath}`);
  } else if ((process.env.WITCODE_RELEASE_NOTES || "").trim()) {
    const candidate = resolve(process.cwd(), process.env.WITCODE_RELEASE_NOTES.trim());
    if (isFile(candidate)) releaseNotesPath = candidate;
    else warn(`WITCODE_RELEASE_NOTES 指向的文件不存在，已忽略：${candidate}`);
  }
  if (!releaseNotesPath) {
    const candidates = [
      join(root, "data", "qa", `v${version}`, "RELEASE-NOTES.md"),
      join(root, "data", "qa", version, "RELEASE-NOTES.md"),
      join(root, "QA", `v${version}`, "RELEASE-NOTES.md"),
      join(root, "QA", version, "RELEASE-NOTES.md"),
    ];
    releaseNotesPath = candidates.find(isFile) ?? null;
  }
  if (!releaseNotesPath) {
    warn(`未找到发布说明（data/qa/v${version}/RELEASE-NOTES.md 或 QA/...），本次打包不写入更新说明`);
  }

  log(`版本：${version}`);
  log(`输出目录：${outDir}`);
  log(`staging 目录：${stageDir}`);
  log(`发布说明：${releaseNotesPath ?? "（未使用）"}`);

  const signSha1Raw = options.signSha1 ?? (process.env.WITCODE_SIGN_SHA1 || "").trim();
  let signConfig = { signTool: null, signSha1: null };
  if (signSha1Raw) {
    const thumbprint = signSha1Raw.replace(/[^0-9A-Fa-f]/g, "");
    if (!/^[0-9A-Fa-f]{40}$/.test(thumbprint)) {
      fail(`签名证书指纹无效：${signSha1Raw}（应为 40 位十六进制 SHA-1 指纹）`);
    }
    signConfig = { signTool: resolveSignTool(), signSha1: thumbprint };
    log(`已启用代码签名：signtool=${signConfig.signTool} sha1=${signConfig.signSha1}`);
  }

  // 先确认 vpk 与图标可用，避免长时间构建后才发现打包依赖缺失。
  const vpkBin = resolveVpkBin();
  if (!isFile(iconPath)) fail(`缺少安装器图标：${iconPath}`);

  if (options.skipBuild) {
    log("已指定 --skip-build，跳过 pnpm tauri build --no-bundle，复用现有 release 主程序");
  } else {
    runBuild();
  }
  if (!isFile(mainExePath)) {
    fail(
      `未找到主程序：${mainExePath}。` +
        (options.skipBuild
          ? "请先执行 pnpm tauri build --no-bundle，或去掉 --skip-build。"
          : "构建未产出预期的主程序。"),
    );
  }
  if (signConfig.signTool) {
    signFile(signConfig.signTool, signConfig.signSha1, mainExePath);
  }

  prepareStaging(stageDir, config);
  prepareOutDir(outDir);
  runVpkPack(vpkBin, stageDir, outDir, version, releaseNotesPath);
  buildInstallerBundle(outDir, version, signConfig);

  const artifactNames = collectArtifacts(outDir);
  const { sumsPath, details } = writeChecksums(outDir, artifactNames);

  log("打包完成，产物清单：");
  for (const item of details) {
    log(`  ${item.name}  ${formatSize(item.size)} (${item.size} bytes)  sha256=${item.hash}`);
  }
  log(`校验文件：${sumsPath}`);
  log(
    `下一步：按需进行代码签名；通过 vpk upload gitea / vpk upload github（或 CI）把输出目录内全部文件上传到 Release 更新源，` +
      `使 releases.${PACK_CHANNEL}.json 与 *-full.nupkg 可被应用自动更新检查访问。`,
  );
}

main();
