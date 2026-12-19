import { describe, expect, it } from "vitest";
import type { ModelSelection } from "@witcode/shared/model-selection";
import type { SessionConfigState } from "@witcode/shared/witcode-protocol-v4";
import type { ModelSelectionView } from "@witcode/services";
import type { ModelSelectionState } from "@/hooks/useModelSelectionView.js";
import {
  createComposerSubmissionConfig,
  resolveSessionConfigModelSelection,
  resolveSessionModelUnavailable,
  SESSION_MODEL_UNAVAILABLE_ERROR_CODE,
} from "@/v4/composer/composerSubmissionConfig.js";

function createView(
  input: {
    readonly providerId?: string;
    readonly modelId?: string;
    readonly reasoningLevels?: readonly string[] | null;
    readonly selectionIssue?: ModelSelectionView["selectionIssue"];
    readonly effectiveSelection?: ModelSelection | null;
  } = {},
): ModelSelectionView {
  const providerId = input.providerId ?? "p";
  const modelId = input.modelId ?? "m";
  return {
    revision: 1,
    providers: [
      {
        providerId,
        providerName: providerId,
        config: {},
        models: [
          {
            modelId,
            config: {
              optionSpecs: {
                reasoningLevel: {
                  values:
                    input.reasoningLevels === undefined ? ["low", "high"] : input.reasoningLevels,
                },
              },
            },
          },
        ],
      },
    ],
    ...(input.selectionIssue ? { selectionIssue: input.selectionIssue } : {}),
    ...(input.effectiveSelection !== undefined
      ? { effectiveSelection: input.effectiveSelection }
      : {}),
  } as unknown as ModelSelectionView;
}

function readyState(view: ModelSelectionView): ModelSelectionState {
  return { status: "ready", view };
}

const SELECTION: ModelSelection = {
  providerId: "p",
  modelId: "m",
  options: { reasoningLevel: "high" },
};

describe("resolveSessionConfigModelSelection", () => {
  it("优先使用协议权威的 modelSelection", () => {
    const authoritative: ModelSelection = {
      providerId: "p2",
      modelId: "m2",
      options: { reasoningLevel: "high" },
    };
    const config = {
      modelSelection: authoritative,
      provider: "p1",
      model: "m1",
      thought: "low",
    } as Partial<SessionConfigState>;
    expect(resolveSessionConfigModelSelection(config)).toBe(authoritative);
  });

  it("旧投影缺 modelSelection 时用 provider/model/thought 还原", () => {
    const config = {
      provider: " p ",
      model: " m ",
      thought: " high ",
    } as Partial<SessionConfigState>;
    expect(resolveSessionConfigModelSelection(config)).toEqual({
      providerId: "p",
      modelId: "m",
      options: { reasoningLevel: "high" },
    });
  });

  it("thought 为空时不补档位；缺 provider/model 时返回 undefined", () => {
    expect(
      resolveSessionConfigModelSelection({
        provider: "p",
        model: "m",
        thought: "",
      } as Partial<SessionConfigState>),
    ).toEqual({ providerId: "p", modelId: "m" });
    expect(
      resolveSessionConfigModelSelection({ provider: "p", model: "" } as Partial<SessionConfigState>),
    ).toBeUndefined();
    expect(resolveSessionConfigModelSelection(null)).toBeUndefined();
    expect(resolveSessionConfigModelSelection(undefined)).toBeUndefined();
  });
});

describe("resolveSessionModelUnavailable", () => {
  const unavailableIssues = [
    "provider-not-found",
    "model-not-found",
    "account-connection-unavailable",
  ] as const;

  it("新任务草稿的模型失效时也返回明确错误（不依赖 sessionId）", () => {
    for (const issue of unavailableIssues) {
      const result = resolveSessionModelUnavailable({
        sessionId: null,
        modelSelection: SELECTION,
        modelSelectionState: readyState(createView({ selectionIssue: issue })),
      });
      expect(result).not.toBeNull();
      expect(result?.key).toBe(`${issue}:p/m`);
      expect(result?.error.code).toBe(SESSION_MODEL_UNAVAILABLE_ERROR_CODE);
      expect(result?.error.message).toContain("composer");
    }
  });

  it("已有会话继续保持原行为：标识会话范围", () => {
    const result = resolveSessionModelUnavailable({
      sessionId: "sess-1",
      modelSelection: SELECTION,
      modelSelectionState: readyState(createView({ selectionIssue: "model-not-found" })),
    });
    expect(result?.key).toBe("model-not-found:p/m");
    expect(result?.error.message).toContain("session");
  });

  it("空选择、档位问题与未就绪视图都不报告「模型不可用」", () => {
    expect(
      resolveSessionModelUnavailable({
        sessionId: null,
        modelSelection: undefined,
        modelSelectionState: readyState(createView({ selectionIssue: "selection-missing" })),
      }),
    ).toBeNull();
    expect(
      resolveSessionModelUnavailable({
        sessionId: null,
        modelSelection: SELECTION,
        modelSelectionState: readyState(createView({ selectionIssue: "reasoning-level-missing" })),
      }),
    ).toBeNull();
    expect(
      resolveSessionModelUnavailable({
        sessionId: "sess-1",
        modelSelection: SELECTION,
        modelSelectionState: readyState(
          createView({ selectionIssue: "reasoning-level-not-supported" }),
        ),
      }),
    ).toBeNull();
    expect(
      resolveSessionModelUnavailable({
        sessionId: null,
        modelSelection: SELECTION,
        modelSelectionState: { status: "loading" },
      }),
    ).toBeNull();
    expect(
      resolveSessionModelUnavailable({
        sessionId: null,
        modelSelection: SELECTION,
        modelSelectionState: { status: "unavailable", reason: "remote-waiting" },
      }),
    ).toBeNull();
    expect(
      resolveSessionModelUnavailable({
        sessionId: null,
        modelSelection: SELECTION,
        modelSelectionState: { status: "error", error: new Error("boom") },
      }),
    ).toBeNull();
  });
});

describe("createComposerSubmissionConfig", () => {
  it("完整选择解析为冻结的提交配置", () => {
    const view = createView({ effectiveSelection: SELECTION });
    const result = createComposerSubmissionConfig(
      { mode: "build", planEnabled: true, modelSelection: SELECTION },
      view,
    );
    expect(result).toEqual({
      mode: "build",
      planEnabled: true,
      modelSelection: { providerId: "p", modelId: "m", options: { reasoningLevel: "high" } },
    });
    expect(Object.isFrozen(result)).toBe(true);
    expect(Object.isFrozen(result?.modelSelection)).toBe(true);
  });

  it("plan 模式在提交配置里折算为 build", () => {
    const view = createView({ effectiveSelection: SELECTION });
    const result = createComposerSubmissionConfig(
      { mode: "plan", planEnabled: false, modelSelection: SELECTION },
      view,
    );
    expect(result?.mode).toBe("build");
  });

  it("模型 reasoningLevel.values 为 null 时返回 null 而不是抛异常", () => {
    const view = createView({ reasoningLevels: null });
    expect(() =>
      createComposerSubmissionConfig(
        { mode: "build", planEnabled: false, modelSelection: SELECTION },
        view,
      ),
    ).not.toThrow();
    expect(
      createComposerSubmissionConfig(
        { mode: "build", planEnabled: false, modelSelection: SELECTION },
        view,
      ),
    ).toBeNull();
  });

  it("缺少 Composer、选择、模型或档位/模式非法时不生成提交配置", () => {
    const view = createView();
    expect(createComposerSubmissionConfig(null, view)).toBeNull();
    expect(createComposerSubmissionConfig({ mode: "build", planEnabled: false }, view)).toBeNull();
    expect(
      createComposerSubmissionConfig(
        {
          mode: "build",
          planEnabled: false,
          modelSelection: { providerId: "p", modelId: "missing" },
        },
        view,
      ),
    ).toBeNull();
    expect(
      createComposerSubmissionConfig(
        { mode: "invalid", planEnabled: false, modelSelection: SELECTION },
        view,
      ),
    ).toBeNull();
    expect(
      createComposerSubmissionConfig(
        {
          mode: "build",
          planEnabled: false,
          modelSelection: { providerId: "p", modelId: "m" },
        },
        view,
      ),
    ).toBeNull();
    expect(
      createComposerSubmissionConfig(
        {
          mode: "build",
          planEnabled: false,
          modelSelection: {
            providerId: "p",
            modelId: "m",
            options: { reasoningLevel: "unsupported" },
          },
        },
        view,
      ),
    ).toBeNull();
    expect(
      createComposerSubmissionConfig(
        { mode: "build", planEnabled: false, modelSelection: SELECTION },
        null,
      ),
    ).toBeNull();
  });
});
