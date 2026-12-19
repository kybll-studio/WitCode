import { z } from "zod";
import type { CommandAgentSource } from "./command-types.js";
import type { WitCodeProvider } from "./witcode-task-types-core.js";

export const WITCODE_AGENT_PROVIDER = "glm" satisfies WitCodeProvider;
export const WITCODE_AGENT_PROVIDER_LABEL = "WitCode Agent";
export const WITCODE_COMMAND_AGENT_SOURCE = "witcodeAgent" satisfies CommandAgentSource;

/**
 * 解析持久化/relay 数据时的 provider 归一 schema：
 * 已移除的第三方 provider 历史值仅作为归一化输入保留，统一收敛为 glm；
 * 其它非法值保持拒绝，与收窄前的校验边界一致。
 */
export const legacyWitCodeProviderSchema = z
  .enum(["claude", "opencode", "gemini", "codex", "glm"])
  .transform((): typeof WITCODE_AGENT_PROVIDER => WITCODE_AGENT_PROVIDER);

export const WITCODE_ENABLED_AGENT_PROVIDERS = [
  WITCODE_AGENT_PROVIDER,
] as const satisfies readonly WitCodeProvider[];

export const WITCODE_COMMAND_AGENT_SOURCES = [
  WITCODE_COMMAND_AGENT_SOURCE,
] as const satisfies readonly CommandAgentSource[];

export function normalizeAgentProviderToWitCodeAgent(
  _provider?: WitCodeProvider | null,
): WitCodeProvider {
  return WITCODE_AGENT_PROVIDER;
}

export function normalizeAgentProvidersToWitCodeAgent(
  _providers?: ReadonlyArray<WitCodeProvider> | null,
): WitCodeProvider[] {
  return [...WITCODE_ENABLED_AGENT_PROVIDERS];
}

export function normalizeCommandAgentSourceToWitCodeAgent(
  _agentSource?: CommandAgentSource | null,
): CommandAgentSource {
  return WITCODE_COMMAND_AGENT_SOURCE;
}

export function isWitCodeAgentProvider(
  provider: WitCodeProvider | null | undefined,
): provider is typeof WITCODE_AGENT_PROVIDER {
  return provider === WITCODE_AGENT_PROVIDER;
}
