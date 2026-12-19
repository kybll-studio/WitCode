// Composer 模型选择偏好：跨重启恢复「上次显式选择的模型」。
//
// 为什么独立于草稿 / Recent：
// - 空白草稿按设计不落盘（composerDraftStore：只有正文非空才保存配置与模型）；
// - Recent 只在真实提交被接纳后写入，仅选择模型、未发送时没有任何持久化；
// 两者都会导致重启后新任务草稿回落到 View 默认值或「选择模型」占位。
// 这里只保存模型选择本身（不含 mode/权限），按工作区隔离，不参与审批或执行身份。
import { isHighspeedProviderId } from "@witcode/shared";
import { modelSelectionSchema, type ModelSelection } from "@witcode/shared/model-selection";
import { logger } from "@/logger.js";
import { isSameModelSelection } from "@/lib/composerRecent.js";

const COMPOSER_MODEL_PREFERENCE_KEY_PREFIX = "witcode-v4-composer-model-preference:v1";

export interface ComposerModelPreferenceStorage {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
}

function preferenceKey(workspacePath: string, workspaceIdentity?: string): string {
  const workspaceKey = workspaceIdentity?.trim() || workspacePath;
  return `${COMPOSER_MODEL_PREFERENCE_KEY_PREFIX}:${encodeURIComponent(workspaceKey)}`;
}

function canonicalSelection(candidate: unknown): ModelSelection | null {
  const parsed = modelSelectionSchema.safeParse(candidate);
  if (!parsed.success || isHighspeedProviderId(parsed.data.providerId)) return null;
  const reasoningLevel = parsed.data.options?.reasoningLevel;
  return {
    providerId: parsed.data.providerId,
    modelId: parsed.data.modelId,
    ...(reasoningLevel ? { options: { reasoningLevel } } : {}),
  };
}

export function readComposerModelPreference(
  workspacePath: string,
  workspaceIdentity?: string,
  storage: ComposerModelPreferenceStorage | null = browserModelPreferenceStorage(),
): ModelSelection | null {
  if (!storage) return null;
  try {
    const raw = storage.getItem(preferenceKey(workspacePath, workspaceIdentity));
    if (!raw) return null;
    const record: unknown = JSON.parse(raw);
    const candidate =
      record && typeof record === "object" && !Array.isArray(record) && "modelSelection" in record
        ? (record as { modelSelection?: unknown }).modelSelection
        : record;
    return canonicalSelection(candidate);
  } catch {
    return null;
  }
}

/** 选择变化即保存；只写合法、非加速 Provider 的选择，写入失败不影响本次交互。 */
export function persistComposerModelPreference(
  workspacePath: string,
  workspaceIdentity: string | undefined,
  selection: ModelSelection | undefined,
  storage: ComposerModelPreferenceStorage | null = browserModelPreferenceStorage(),
): boolean {
  if (!storage || !selection) return false;
  const normalized = canonicalSelection(selection);
  if (!normalized) return false;
  try {
    storage.setItem(
      preferenceKey(workspacePath, workspaceIdentity),
      JSON.stringify({ modelSelection: normalized }),
    );
    return true;
  } catch (error) {
    logger.lifecycle.warn("[ComposerModelPreference] 保存最近模型选择失败", { error });
    return false;
  }
}

/** 与上一次选择不同才写盘，避免重复点击或相同值重复刷新存储。 */
export function rememberComposerModelSelection(
  workspacePath: string,
  workspaceIdentity: string | undefined,
  next: ModelSelection | undefined,
  previous?: ModelSelection,
  storage: ComposerModelPreferenceStorage | null = browserModelPreferenceStorage(),
): boolean {
  if (!next || isSameModelSelection(previous, next)) return false;
  return persistComposerModelPreference(workspacePath, workspaceIdentity, next, storage);
}

function browserModelPreferenceStorage(): ComposerModelPreferenceStorage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}
