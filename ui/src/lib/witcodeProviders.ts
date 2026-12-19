import {
  WITCODE_AGENT_PROVIDER,
  WITCODE_AGENT_PROVIDER_LABEL,
  type WitCodeProvider,
} from "@witcode/shared";

export const WITCODE_AGENT_PROVIDERS: WitCodeProvider[] = [WITCODE_AGENT_PROVIDER];

export const WITCODE_AGENT_PROVIDER_LABELS: Record<WitCodeProvider, string> = {
  glm: WITCODE_AGENT_PROVIDER_LABEL,
};

export function supportsWitCodeSessionFork(provider: WitCodeProvider): boolean {
  void provider;
  // 功能开关：fork 入口恢复对所有 WitCode provider 开放；实际可操作性仍由 task 状态、
  // assistant 目标和运行中保护 guard 控制，避免把 active/failed 分支暴露为可 fork。
  return true;
}

export function shouldHideWitCodeSessionForkAction(provider: WitCodeProvider): boolean {
  return !supportsWitCodeSessionFork(provider);
}
