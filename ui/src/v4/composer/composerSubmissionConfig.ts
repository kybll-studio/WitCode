import { resolveExecutionState, type ModelSelection } from "@witcode/shared";
import {
  submissionModeSchema,
  type SessionConfigState,
  type SubmissionMode,
} from "@witcode/shared/witcode-protocol-v4";
import type { ModelSelectionView } from "@witcode/services";
import { validateModelSelectionOptions } from "@witcode/provider";
import type { ModelSelectionState } from "@/hooks/useModelSelectionView.js";
import type { WitCodeUiError } from "@/lib/witcodeUiError.js";

export interface ComposerSubmissionConfig {
  modelSelection: ModelSelection;
  mode: SubmissionMode;
  planEnabled: boolean;
}

/**
 * 从会话快照 config 还原模型原意图：优先协议权威的 modelSelection；旧投影只有
 * provider/model/thought 时用它们兜底，避免快照缺字段时重启后直接回退「选择模型」。
 */
export function resolveSessionConfigModelSelection(
  config: Partial<SessionConfigState> | null | undefined,
): ModelSelection | undefined {
  if (!config) return undefined;
  if (config.modelSelection) return config.modelSelection;
  const providerId = config.provider?.trim();
  const modelId = config.model?.trim();
  if (!providerId || !modelId) return undefined;
  const reasoningLevel = config.thought?.trim();
  return {
    providerId,
    modelId,
    ...(reasoningLevel ? { options: { reasoningLevel } } : {}),
  };
}

/** 在点击提交的瞬间，把 Composer 意图冻结成本次 Submission 的执行配置。 */
export function createComposerSubmissionConfig(
  composer:
    | { mode?: string; planEnabled?: boolean; modelSelection?: ModelSelection }
    | null
    | undefined,
  view: ModelSelectionView | null,
): ComposerSubmissionConfig | null {
  // 只读子会话和未挂载 Composer 的 SessionPane 不提供草稿；这类场景没有可提交配置，
  // 不能因为渲染提交门禁而读取 undefined 并让整个会话区域崩溃。
  if (!composer) {
    return null;
  }
  const selection = composer.modelSelection;
  const mode = submissionModeSchema.safeParse(composer.mode);
  const model =
    selection &&
    view?.providers
      .find((provider) => provider.providerId === selection.providerId)
      ?.models.find((candidate) => candidate.modelId === selection.modelId);
  if (!mode.success || !selection || !model) return null;
  // View 来自协议 JSON：模型未配置档位时 reasoningLevel.values 可能是 null，
  // 非数组表示该模型没有任何可选档位，不能交给 validateModelSelectionOptions 触发运行时异常。
  const reasoningValues = model.config.optionSpecs?.reasoningLevel?.values;
  if (!Array.isArray(reasoningValues)) return null;
  if (!validateModelSelectionOptions(model, selection).ok) return null;
  // 不读取 Session 或显示别名；复制所有选择叶子，防止 await 后用户切模改变本次请求。
  return Object.freeze({
    mode: mode.data === "plan" ? "build" : mode.data,
    planEnabled: resolveExecutionState(composer).planEnabled,
    modelSelection: Object.freeze({
      providerId: selection.providerId,
      modelId: selection.modelId,
      options: Object.freeze({ reasoningLevel: selection.options!.reasoningLevel! }),
    }),
  });
}

/** 与 CLI 旧协议拒绝、restoreWarning 共用的稳定 code；ChatErrorBanner 按它本地化。 */
export const SESSION_MODEL_UNAVAILABLE_ERROR_CODE = "WITCODE_RUNTIME_MODEL_UNAVAILABLE";

/** 会话原选择在当前 Registry 视图里解析不出可执行模型的三种原因；档位问题不属于「模型不可用」。 */
const SESSION_MODEL_UNAVAILABLE_ISSUES = new Set<ModelSelectionView["selectionIssue"]>([
  "provider-not-found",
  "model-not-found",
  "account-connection-unavailable",
]);

export interface SessionModelUnavailable {
  /**
   * 关闭指纹 = 失效原因 + 会话原选择身份。用户关闭横幅后，同一选择、同一原因不再重复弹出
   * （目录 revision 等无关变化不影响）；换了选择或原因变化后重新评估。
   * Bug 根因：指纹曾只含原因，关掉模型 A 的横幅后改选 B、B 再因同一原因失效时横幅被旧记录吞掉，
   * 发送再次被禁用却没有解释，重现了本来要解决的静默阻塞。
   */
  key: string;
  error: WitCodeUiError;
}

/**
 * 会话 / 草稿的常驻模型是否已不在当前 Registry 视图。
 *
 * Bug 根因：体验套餐到期、活动结束或切换账号后，账号 Provider 从 Registry 下架，会话仍绑定旧选择；
 * 草稿恢复的模型预设（显式偏好 / Recent）也可能因 Provider/模型被删除而失效。
 * Model Selection View 对原选择只解析出 `selectionIssue`、`effectiveSelection` 为 null，于是
 * Composer 的 draftConfig 没有模型、提交门禁静默返回 null：发送按钮和回车失效，工具栏退回
 * 「选择模型」占位，却没有任何解释，用户以为「卡住」或「发不出去」。
 * 这里直接复用 View 已经算好的 selectionIssue（唯一来源，与 draftConfig 的清空同源），不再
 * 另做一次目录比对，也不新增协议状态。会话与草稿都判定：没有选择的草稿由 useDraftModelReadinessGate
 * 负责；视图未就绪时不能把「还没加载」误报成「已失效」。
 */
export function resolveSessionModelUnavailable(params: {
  sessionId: string | null;
  /** 会话/草稿原选择（View 的解析输入）；effectiveSelection 失效时为 null 的是解析结果，不是它。 */
  modelSelection: ModelSelection | undefined;
  modelSelectionState: ModelSelectionState;
}): SessionModelUnavailable | null {
  const { sessionId, modelSelection, modelSelectionState } = params;
  if (!modelSelection || modelSelectionState.status !== "ready") return null;
  const issue = modelSelectionState.view.selectionIssue;
  if (!issue || !SESSION_MODEL_UNAVAILABLE_ISSUES.has(issue)) return null;
  const scopeLabel = sessionId ? "session" : "composer";
  return {
    key: `${issue}:${modelSelection.providerId}/${modelSelection.modelId}`,
    error: {
      code: SESSION_MODEL_UNAVAILABLE_ERROR_CODE,
      message: `The ${scopeLabel} model selection is unavailable in the current model registry (${issue}).`,
    },
  };
}
