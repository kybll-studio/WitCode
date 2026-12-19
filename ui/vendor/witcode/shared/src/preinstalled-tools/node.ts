import { isAbsolute, join } from "node:path";
import {
  preinstalledToolsReleaseSchema,
  preinstalledToolIdSchema,
  resolvePreinstalledToolsRelease,
  type PreinstalledToolsRelease,
} from "@witcode/shared/preinstalled-tools";

/** 发布根与 catalog 无关，Host 在资源准备前即可注入固定目录。 */
export function resolvePreinstalledToolsPaths(input: {
  dataRoot: string;
  release: PreinstalledToolsRelease;
}) {
  if (!isAbsolute(input.dataRoot)) throw new Error("预装工具数据根目录必须是绝对路径");
  const rootDir = join(
    input.dataRoot,
    "preinstalled-tools",
    preinstalledToolsReleaseSchema.parse(input.release),
  );
  return { rootDir, binDir: join(rootDir, "bin"), toolsDir: join(rootDir, "tools") };
}
export function resolvePreinstalledToolsBinDir(input: {
  dataRoot: string;
  release: PreinstalledToolsRelease;
}): string {
  return resolvePreinstalledToolsPaths(input).binDir;
}

/** Resolves the release from `WITCODE_RUNTIME_ENV` with the caller-provided product flavor. */
export function resolvePreinstalledToolsReleaseFromEnvironment(
  input: {
    env?: Record<string, string | undefined>;
    productFlavor?: "production" | "preview";
  } = {},
): PreinstalledToolsRelease {
  const env = input.env ?? process.env;
  return resolvePreinstalledToolsRelease({
    runtimeEnv: env.WITCODE_RUNTIME_ENV ?? "",
    productFlavor: input.productFlavor ?? "production",
  });
}

/** Resolves `<dataRoot>/preinstalled-tools/<release>/bin` using the runtime env release rule. */
export function resolvePreinstalledToolsBinDirFromEnvironment(input: {
  dataRoot: string;
  env?: Record<string, string | undefined>;
  productFlavor?: "production" | "preview";
}): string {
  return resolvePreinstalledToolsBinDir({
    dataRoot: input.dataRoot,
    release: resolvePreinstalledToolsReleaseFromEnvironment({
      env: input.env,
      productFlavor: input.productFlavor,
    }),
  });
}

/**
 * Local desktop host preinstalled bin dir: explicit injection wins, otherwise
 * `<WITCODE_PREINSTALLED_TOOLS_DATA_ROOT>/preinstalled-tools/<release>/bin` with the release
 * resolved from `WITCODE_RUNTIME_ENV`. Returns `undefined` when no local release target is
 * configured; remote/web hosts must not receive this directory.
 */
export function resolveLocalPreinstalledToolsBinDir(input: {
  configuredBinDir?: string;
  dataRoot?: string;
  env?: Record<string, string | undefined>;
  productFlavor?: "production" | "preview";
}): string | undefined {
  const configured = input.configuredBinDir?.trim();
  if (configured) {
    return configured;
  }
  const env = input.env ?? process.env;
  const dataRoot = input.dataRoot?.trim() || env.WITCODE_PREINSTALLED_TOOLS_DATA_ROOT?.trim();
  if (!dataRoot) {
    return undefined;
  }
  return resolvePreinstalledToolsBinDirFromEnvironment({
    dataRoot,
    env,
    productFlavor: input.productFlavor,
  });
}
/** 每个工具只写自己的发布点、版本和临时目录；入口目录由协调器统一重建。 */
export function resolvePreinstalledToolPaths(input: {
  dataRoot: string;
  release: PreinstalledToolsRelease;
  toolId: string;
}) {
  const paths = resolvePreinstalledToolsPaths(input);
  const rootDir = join(paths.toolsDir, preinstalledToolIdSchema.parse(input.toolId));
  return {
    rootDir,
    binDir: paths.binDir,
    recordPath: join(rootDir, "installation.json"),
    versionsDir: join(rootDir, "versions"),
    stagingDir: join(rootDir, "staging"),
  };
}

export {
  PreinstalledToolRewriteError,
  rewritePreinstalledToolBytes,
} from "#src/preinstalled-tools/rewrite-bytes.js";
