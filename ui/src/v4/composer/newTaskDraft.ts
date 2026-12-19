import type { ComposerInitialConfig } from "@/store/witcodeSessionStoreTypes.js";
import type { ModelSelection } from "@witcode/shared/model-selection";
import type { ModelSelectionView } from "@witcode/services";
import {
  isSelectionInView,
  readComposerRecent,
  resolveDraftInitialModelSelection,
} from "@/lib/composerRecent.js";
import {
  readComposerModelPreference,
  type ComposerModelPreferenceStorage,
} from "@/v4/composer/composerModelPreference.js";
import { logger } from "@/logger.js";
import {
  readV4ComposerDraft,
  V4_DRAFT_SCOPE_ROOT,
  type V4ComposerDraft,
  type ComposerScope,
  resolveComposerScope,
  readComposerWorkspaceScope,
} from "@/v4/composer/composerDraftStore.js";

/**
 * 普通新任务与首次分享导入共用初始化；恢复优先级：
 * 显式模型偏好（选择变化即持久化）> Recent（真实提交被接纳后的偏好）> View 默认推荐。
 * 恢复的是「原意图」，由公共 View 解析有效选择：模型仍在就补同模型最高档，模型或 Provider
 * 已不在 View 时原样保留，由界面显示明确的模型不可用状态而不是静默换成其他模型。
 * recentModelSelection 只在模型取自 Recent 时返回，供草稿模型迁移识别来源；它始终是存储的
 * 原 Recent（补档前的值），迁移按存储值比对改写 Recent。
 * modelPreferenceSelection 只在模型取自显式偏好时返回，迁移后由 updateDraftConfig 统一写回偏好。
 */
export function initializeNewTaskDraft(
  draft: V4ComposerDraft,
  workspacePath: string,
  workspaceIdentity: string | undefined,
  view: ModelSelectionView,
  scope?: ComposerScope,
  storage?: ComposerModelPreferenceStorage | null,
): {
  draft: V4ComposerDraft;
  recentModelSelection?: ModelSelection;
  modelPreferenceSelection?: ModelSelection;
} {
  const recent = readComposerRecent(workspacePath, workspaceIdentity, undefined, scope);
  const recentSelection = recent?.modelSelection;
  const preference = readComposerModelPreference(workspacePath, workspaceIdentity, storage);
  const restoredPreference = preference
    ? completeRestoredModelSelection(view, preference)
    : undefined;
  const restoredRecent =
    !restoredPreference && recentSelection
      ? completeRestoredModelSelection(view, recentSelection)
      : undefined;
  return {
    draft: {
      ...draft,
      mode: recent?.mode === "plan" ? "build" : (recent?.mode ?? "build"),
      planEnabled: false,
      modelSelection: restoredPreference
        ? restoredPreference
        : restoredRecent
          ? restoredRecent
          : (resolveDraftInitialModelSelection(view, null).selection ?? undefined),
    },
    ...(restoredPreference
      ? { modelPreferenceSelection: restoredPreference }
      : recentSelection
        ? { recentModelSelection: recentSelection }
        : {}),
  };
}

/**
 * 已有 mode 但缺少模型原意图的新任务草稿（旧草稿 / 导航初始化 / 导入）补齐：
 * 先恢复显式模型偏好，没有偏好才使用 View 默认推荐。
 */
export function resolvePreferredNewTaskModelSelection(
  view: ModelSelectionView,
  workspacePath: string,
  workspaceIdentity: string | undefined,
  storage?: ComposerModelPreferenceStorage | null,
): ModelSelection | undefined {
  const preference = readComposerModelPreference(workspacePath, workspaceIdentity, storage);
  if (preference) return completeRestoredModelSelection(view, preference);
  return resolveDraftInitialModelSelection(view, null).selection ?? undefined;
}

/**
 * 恢复的选择档位失效时（例如自定义模型的 reasoningLevel.values 被修改），模型仍在就补同模型最高档；
 * 模型或 Provider 已不在 View 时原样保留，由界面留空/提示不可用，不换成其他模型。
 * 新建任务与旧草稿补模型的规则一致；只改本次草稿，不改写存储。
 * 这里不依赖 View 的 reasoningLevel.values 结构完整（缺失时可能是 null），避免渲染期抛错。
 */
export function completeRestoredModelSelection(
  view: ModelSelectionView,
  selection: ModelSelection,
): ModelSelection {
  if (isSelectionInView(view, selection)) return selection;
  const completed = completeModelSelectionInView(view, selection);
  if (!completed) return selection;
  logger.debug("[new-task-draft] 恢复的档位失效，补同模型最高档", {
    providerId: selection.providerId,
    modelId: selection.modelId,
    from: selection.options?.reasoningLevel ?? null,
    to: completed.options?.reasoningLevel ?? null,
  });
  return completed;
}

/**
 * 按 View 中目标模型的档位列表补最高档；模型不存在或没有可选档位（含 values 为 null）返回 undefined。
 * 供主动选模复用，避免直接调用 Vendor 补档逻辑时在 values 非数组上抛异常。
 */
export function completeModelSelectionInView(
  view: Pick<ModelSelectionView, "providers">,
  selection: ModelSelection,
): ModelSelection | undefined {
  const model = view.providers
    .find((provider) => provider.providerId === selection.providerId)
    ?.models.find((candidate) => candidate.modelId === selection.modelId);
  const reasoningValues = model?.config.optionSpecs?.reasoningLevel?.values;
  const reasoningLevel = Array.isArray(reasoningValues)
    ? reasoningValues.at(-1)?.trim()
    : undefined;
  if (!reasoningLevel) return undefined;
  return {
    providerId: selection.providerId,
    modelId: selection.modelId,
    options: { reasoningLevel },
  };
}

/** 首次导入由导航动作显式传参；复用历史或已有文字草稿不覆盖。 */
export function resolveImportedComposerConfig(
  result: {
    workspacePath: string;
    workspaceIdentity?: string;
    sessionId: string;
    reused: boolean;
  },
  clientNamespace = "desktop",
): ComposerInitialConfig | undefined {
  const { workspacePath, workspaceIdentity, sessionId, reused } = result;
  if (reused || readV4ComposerDraft(workspacePath, workspaceIdentity, sessionId)) return undefined;
  const scope =
    readComposerWorkspaceScope(workspacePath, workspaceIdentity, clientNamespace) ??
    resolveComposerScope(null, workspaceIdentity, clientNamespace);
  const root = readV4ComposerDraft(workspacePath, workspaceIdentity, V4_DRAFT_SCOPE_ROOT, scope);
  return root?.mode
    ? {
        mode: root.mode,
        planEnabled: root.planEnabled ?? false,
        modelSelection: root.modelSelection,
      }
    : {};
}
