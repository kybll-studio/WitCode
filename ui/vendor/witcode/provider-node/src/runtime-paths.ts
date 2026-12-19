export const WITCODE_BUILTIN_PROVIDER_CONFIG_FILE_ENV = "WITCODE_BUILTIN_PROVIDER_CONFIG_FILE";
export const WITCODE_BUILTIN_PROVIDER_BUNDLED_CONFIG_FILE_ENV =
  "WITCODE_BUILTIN_PROVIDER_BUNDLED_CONFIG_FILE";
export const WITCODE_PERSONAL_PROVIDER_CONFIG_FILE_ENV = "WITCODE_PERSONAL_PROVIDER_CONFIG_FILE";
export const PERSONAL_PROVIDER_CONFIG_FILE_NAME = "provider_config.json";

export interface NodeProviderRuntimePaths {
  readonly witcodeBuiltinFilePath: string;
  readonly personalFilePath: string;
}

export function createNodeProviderRuntimePathEnv(
  paths: NodeProviderRuntimePaths,
): Record<string, string> {
  return {
    [WITCODE_BUILTIN_PROVIDER_CONFIG_FILE_ENV]: paths.witcodeBuiltinFilePath,
    [WITCODE_PERSONAL_PROVIDER_CONFIG_FILE_ENV]: paths.personalFilePath,
  };
}

export function resolveNodeProviderRuntimePaths(
  env: Readonly<Record<string, string | undefined>>,
): NodeProviderRuntimePaths | null {
  const witcodeBuiltinFilePath = env[WITCODE_BUILTIN_PROVIDER_CONFIG_FILE_ENV]?.trim();
  const personalFilePath = env[WITCODE_PERSONAL_PROVIDER_CONFIG_FILE_ENV]?.trim();
  if (!witcodeBuiltinFilePath && !personalFilePath) return null;
  if (!witcodeBuiltinFilePath || !personalFilePath) {
    throw new Error("WitCode Built-in 与 Personal Provider Config 路径必须同时提供");
  }
  return Object.freeze({ witcodeBuiltinFilePath, personalFilePath });
}
