import type {
  WitCodeConfigOption,
  WitCodeProvider,
  WitCodeSessionMode,
  WitCodeTaskMode,
} from "@witcode/shared";

function readTrimmedString(value: unknown): string | undefined {
  if (typeof value !== "string") {
    return undefined;
  }

  const normalized = value.trim();
  return normalized.length > 0 ? normalized : undefined;
}

function getModeConfigOption(options: readonly WitCodeConfigOption[]): WitCodeConfigOption | undefined {
  return options.find((option) => option.category === "mode" && option.type === "select");
}

function normalizePersistedSessionMode(
  modeId: string | null | undefined,
  _provider?: WitCodeProvider,
): WitCodeTaskMode | undefined {
  const trimmedModeId = readTrimmedString(modeId);
  if (!trimmedModeId) {
    return undefined;
  }

  // Bugfix: provider 原生 modeId / 旧版本持久化值不是同一套枚举。
  // 下发前把语义等价别名归一到本地 canonical mode；尤其是 full-access 系
  // 必须落到 `yolo`，不能再映射成 `bypassPermissions` 导致与 `yolo` 候选匹配失败。
  switch (trimmedModeId.toLowerCase()) {
    case "plan":
    case "read-only":
    case "read_only":
      return "plan";
    case "build":
    case "default":
      return "build";
    case "edit":
      return "edit";
    case "guarded":
      return "guarded";
    case "auto":
      return "auto";
    case "yolo":
    case "bypasspermissions":
    case "bypass_permissions":
    case "bypass-permissions":
    case "dontask":
    case "dont_ask":
    case "dont-ask":
    case "full-auto":
    case "full_auto":
    case "fullauto":
    case "agent-full-access":
    case "agent_full_access":
    case "agentfullaccess":
    case "full-access":
    case "full_access":
    case "fullaccess":
      return "yolo";
    case "auto_edit":
    case "auto-edit":
    case "autoedit":
    case "accept_edits":
    case "accept-edits":
    case "acceptedits":
      return "acceptEdits";
    case "agent":
      // 该 modeId 专属于已下线的第三方 provider；不再映射到任何本地 mode。
      return undefined;
    default:
      return undefined;
  }
}

/**
 * Canonical session-mode conversion shared by task adapters: full-access
 * aliases map to `yolo` (never `build`), while legacy `default` / entry aliases
 * map to `build` and unknown values return `undefined` (callers may default).
 */
export function normalizeWitCodeSessionMode(
  mode: string | null | undefined,
): WitCodeSessionMode | undefined {
  const trimmedMode = readTrimmedString(mode);
  if (!trimmedMode) {
    return undefined;
  }
  switch (trimmedMode.toLowerCase()) {
    case "plan":
    case "read-only":
    case "read_only":
      return "plan";
    case "edit":
      return "edit";
    case "guarded":
      return "guarded";
    case "yolo":
    case "bypasspermissions":
    case "bypass_permissions":
    case "bypass-permissions":
    case "dontask":
    case "dont_ask":
    case "dont-ask":
    case "full-auto":
    case "full_auto":
    case "fullauto":
    case "agent-full-access":
    case "agent_full_access":
    case "agentfullaccess":
    case "full-access":
    case "full_access":
    case "fullaccess":
      return "yolo";
    case "auto":
      return "auto";
    case "build":
    case "default":
    case "acceptedits":
    case "accept_edits":
    case "accept-edits":
    case "autoedit":
    case "auto_edit":
    case "auto-edit":
      return "build";
    default:
      return undefined;
  }
}

export function resolveProviderModeIdFromConfigOptions(params: {
  configOptions: readonly WitCodeConfigOption[];
  modeId: string | null | undefined;
  provider?: WitCodeProvider;
}): string | undefined {
  const requestedMode = readTrimmedString(params.modeId);
  if (!requestedMode) {
    return undefined;
  }

  const modeOption = getModeConfigOption(params.configOptions);
  const candidates = modeOption?.options ?? [];
  const exactMatch = candidates.find((candidate) => candidate.value === requestedMode);
  if (exactMatch) {
    return exactMatch.value;
  }

  const requestedPersistedMode = normalizePersistedSessionMode(requestedMode, params.provider);
  if (!requestedPersistedMode) {
    return undefined;
  }

  const semanticMatch = candidates.find(
    (candidate) =>
      normalizePersistedSessionMode(candidate.value, params.provider) === requestedPersistedMode,
  );

  return semanticMatch?.value;
}
