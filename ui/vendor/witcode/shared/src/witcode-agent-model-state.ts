// ── 旧协议兼容面（过渡期）──────────────────────────────
// 剩余 5 个导出：旧 configOptions 投影函数（formatModelPickerValue/normalizeAvailableWitCodeMode/
// getWitCodeAgentModeSelectOptions/getWitCodeAgentAvailableModes/
// witcodeSessionSettingsToWitCodeConfigOptions；B 类，死期=波次3）。
// 消费者：services witcodeConfigOptions/botsService、UI witcodeSessionProjection 等旧栈。
// 2026-09 Guarded 收尾后，WITCODE_AGENT_MODE_OPTIONS 成为 Desktop/手机 Composer、Automation/OffPeak
// 表单共用的唯一模式目录（UI witcodeSessionProjection / automationAgentConfigOptions 直接消费
// getWitCodeAgentAvailableModes / getWitCodeAgentModeSelectOptions / normalizeAvailableWitCodeMode）。
// 波次3 删除这些导出前必须先把模式目录迁到非 legacy 位置，不能连带删掉目录本身。
import { formatModelPickerValue } from "./model-selection.js";
import type { WitCodeSessionMode, WitCodeSessionSettingsState } from "./witcode-protocol/index.js";
import type { WitCodeConfigOption, WitCodeTaskModeInfo } from "./witcode-task-types-core.js";
const MODEL_CONFIG_ID = "model";
const MODEL_CONFIG_CATEGORY = "model";
const MODE_CONFIG_ID = "mode";
const MODE_CONFIG_CATEGORY = "mode";
const THOUGHT_LEVEL_CONFIG_ID = "thought_level";
const THOUGHT_LEVEL_CONFIG_CATEGORY = "thought_level";
/**
 * Central visibility switch for the Autonomous (`guarded`) mode entry.
 * The backend mode parsing and permission policy stay intact so the entry can
 * be re-enabled without reviving removed logic.
 */
export const WITCODE_AUTONOMOUS_MODE_ENABLED: boolean = false;

const WITCODE_AGENT_MODE_OPTIONS = [
  {
    id: "build",
    name: "Ask before changes",
    description: "Ask before each file changes.",
  },
  {
    id: "guarded",
    name: "Autonomous mode",
    description: "Ask when there’s risk",
  },
  {
    id: "plan",
    name: "Plan mode",
    description: "Inspect the code and present a plan before editing.",
  },
  {
    id: "yolo",
    name: "Full access",
    description: "Edit and run commands with fewer confirmations.",
  },
] as const satisfies readonly WitCodeTaskModeInfo[];
// 菜单隐藏 Edit/自主模式不等于删除历史值；恢复/投影不能因候选变化把旧值降为 build。
const WITCODE_AGENT_MODE_ID_SET = new Set<string>([
  ...WITCODE_AGENT_MODE_OPTIONS.map((mode) => mode.id),
  "edit",
]);

function getVisibleAgentModeOptions(): readonly (typeof WITCODE_AGENT_MODE_OPTIONS)[number][] {
  return WITCODE_AUTONOMOUS_MODE_ENABLED
    ? WITCODE_AGENT_MODE_OPTIONS
    : WITCODE_AGENT_MODE_OPTIONS.filter((mode) => mode.id !== "guarded");
}

function normalizeModeAlias(mode: string): string {
  const normalized = mode.trim().toLowerCase();
  switch (normalized) {
    case "plan":
    case "read-only":
    case "read_only":
      return "plan";
    case "yolo":
    case "full-access":
    case "full_access":
    case "fullaccess":
    case "agent-full-access":
    case "agent_full_access":
    case "agentfullaccess":
    case "bypasspermissions":
    case "bypass_permissions":
    case "bypass-permissions":
    case "dontask":
    case "dont_ask":
    case "dont-ask":
    case "full-auto":
    case "full_auto":
    case "fullauto":
      return "yolo";
    case "guarded":
      return "guarded";
    case "edit":
      return "edit";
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
      return mode;
  }
}

// OpenRouter 会把 `:free` 作为模型 ID 的一部分。UI/configOptions 的展示态
// 不能再用冒号分隔 thought level，否则草稿选择会静默截断真实 modelId。
export function normalizeAvailableWitCodeMode(mode: WitCodeSessionMode | string): string {
  const normalized = normalizeModeAlias(mode);
  return WITCODE_AGENT_MODE_ID_SET.has(normalized) ? normalized : "build";
}

export function getWitCodeAgentModeSelectOptions(): NonNullable<WitCodeConfigOption["options"]> {
  return getVisibleAgentModeOptions().map((mode) => ({
    value: mode.id,
    name: mode.name,
    description: mode.description,
  }));
}

export function getWitCodeAgentAvailableModes(): WitCodeTaskModeInfo[] {
  return getVisibleAgentModeOptions().map((mode) => ({ ...mode }));
}

export function witcodeSessionSettingsToWitCodeConfigOptions(
  settings: WitCodeSessionSettingsState,
): WitCodeConfigOption[] {
  const configOptions: WitCodeConfigOption[] = [
    {
      id: MODEL_CONFIG_ID,
      name: "Model",
      category: MODEL_CONFIG_CATEGORY,
      type: "select",
      currentValue: formatModelPickerValue(settings.model.current),
      options: settings.model.available.map((model) => {
        const modelThoughtLevels = model.reasoning?.levels.map((level) => level.value);
        const modelDefaultThoughtLevel =
          model.reasoning?.defaultLevel &&
          modelThoughtLevels?.includes(model.reasoning.defaultLevel)
            ? model.reasoning.defaultLevel
            : undefined;
        return {
          value: formatModelPickerValue(model.ref),
          name: model.label,
          description: model.description,
          modelProviderId: model.ref.providerId,
          modelProviderName: model.providerLabel ?? model.ref.providerId,
          ...(modelThoughtLevels ? { modelThoughtLevels } : {}),
          ...(modelDefaultThoughtLevel ? { modelDefaultThoughtLevel } : {}),
        };
      }),
    },
    {
      id: MODE_CONFIG_ID,
      name: "Mode",
      category: MODE_CONFIG_CATEGORY,
      type: "select",
      currentValue: normalizeAvailableWitCodeMode(settings.mode.current),
      options: getWitCodeAgentModeSelectOptions(),
    },
  ];
  if (settings.thoughtLevel.enabled) {
    const thoughtLevelValues = new Set(settings.thoughtLevel.available.map((level) => level.value));
    const defaultThoughtLevel =
      settings.thoughtLevel.defaultLevel &&
      thoughtLevelValues.has(settings.thoughtLevel.defaultLevel)
        ? settings.thoughtLevel.defaultLevel
        : undefined;
    configOptions.push({
      id: THOUGHT_LEVEL_CONFIG_ID,
      name: "Thought Level",
      category: THOUGHT_LEVEL_CONFIG_CATEGORY,
      type: "select",
      currentValue:
        settings.thoughtLevel.current ??
        defaultThoughtLevel ??
        settings.thoughtLevel.available[0]?.value ??
        "",
      options: settings.thoughtLevel.available.map((level) => ({
        value: level.value,
        name: level.label,
        description: level.description,
      })),
    });
  }
  return configOptions;
}
