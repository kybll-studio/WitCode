import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ModelSelection } from "@witcode/shared/model-selection";
import type { ModelSelectionView } from "@witcode/services";
import {
  acceptComposerRecentReceipt,
  isSelectionInView,
  prepareComposerRecentReceipt,
  readComposerRecent,
} from "@/lib/composerRecent.js";
import {
  persistComposerModelPreference,
  readComposerModelPreference,
} from "@/v4/composer/composerModelPreference.js";
import type { ComposerScope } from "@/v4/composer/composerDraftStore.js";
import {
  completeModelSelectionInView,
  completeRestoredModelSelection,
  initializeNewTaskDraft,
  resolvePreferredNewTaskModelSelection,
} from "@/v4/composer/newTaskDraft.js";

const WORKSPACE_PATH = "D:/work/project";
const WORKSPACE_IDENTITY = "workspace:local";
const SCOPE: ComposerScope = { clientNamespace: "desktop", hostId: "host-1", projectId: null };

interface ViewModelSpec {
  readonly modelId: string;
  /** 省略 = 默认 ["low", "high"]；null 模拟协议 JSON 未配置档位时序列化出的 null。 */
  readonly reasoningLevels?: readonly string[] | null;
}

interface ViewProviderSpec {
  readonly providerId: string;
  readonly models: readonly ViewModelSpec[];
}

function createView(input: {
  readonly providers: readonly ViewProviderSpec[];
  readonly preferredSelection?: ModelSelection;
  readonly effectiveSelection?: ModelSelection | null;
  readonly selectionIssue?: ModelSelectionView["selectionIssue"];
}): ModelSelectionView {
  return {
    revision: 1,
    providers: input.providers.map((provider) => ({
      providerId: provider.providerId,
      providerName: provider.providerId,
      config: {},
      models: provider.models.map((model) => ({
        modelId: model.modelId,
        config: {
          optionSpecs: {
            reasoningLevel: {
              values:
                model.reasoningLevels === undefined ? ["low", "high"] : model.reasoningLevels,
            },
          },
        },
      })),
    })),
    ...(input.preferredSelection ? { preferredSelection: input.preferredSelection } : {}),
    ...(input.effectiveSelection !== undefined
      ? { effectiveSelection: input.effectiveSelection }
      : {}),
    ...(input.selectionIssue ? { selectionIssue: input.selectionIssue } : {}),
  } as unknown as ModelSelectionView;
}

function createMemoryStorage(): Storage {
  const data = new Map<string, string>();
  return {
    get length() {
      return data.size;
    },
    clear: () => {
      data.clear();
    },
    getItem: (key) => data.get(key) ?? null,
    key: (index) => [...data.keys()][index] ?? null,
    removeItem: (key) => {
      data.delete(key);
    },
    setItem: (key, value) => {
      data.set(key, value);
    },
  };
}

function emptyDraft() {
  return { text: "", updatedAt: 0 };
}

describe("newTaskDraft 恢复上次模型选择", () => {
  let storage: Storage;

  beforeEach(() => {
    storage = createMemoryStorage();
    vi.stubGlobal("window", { localStorage: storage });
    vi.stubGlobal("__WITCODE_RENDERER_DISABLE_LOGGING__", true);
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("重启后恢复显式模型偏好（无 Recent、无默认推荐）", () => {
    const view = createView({
      providers: [
        {
          providerId: "new-provider",
          models: [{ modelId: "group/hy4flash", reasoningLevels: ["off", "enabled"] }],
        },
      ],
    });
    const preference: ModelSelection = {
      providerId: "new-provider",
      modelId: "group/hy4flash",
      options: { reasoningLevel: "enabled" },
    };
    expect(
      persistComposerModelPreference(WORKSPACE_PATH, WORKSPACE_IDENTITY, preference, storage),
    ).toBe(true);

    const result = initializeNewTaskDraft(
      emptyDraft(),
      WORKSPACE_PATH,
      WORKSPACE_IDENTITY,
      view,
      SCOPE,
    );
    expect(result.draft.modelSelection).toEqual(preference);
    expect(result.draft.mode).toBe("build");
    expect(result.modelPreferenceSelection).toEqual(preference);
    expect(result.recentModelSelection).toBeUndefined();
  });

  it("偏好优先于 Recent：模型取偏好、权限仍取 Recent，且不改写 Recent", () => {
    const view = createView({
      providers: [
        { providerId: "p", models: [{ modelId: "m1" }, { modelId: "m2" }] },
        { providerId: "other", models: [{ modelId: "m3" }] },
      ],
      preferredSelection: { providerId: "other", modelId: "m3", options: { reasoningLevel: "low" } },
    });
    const preference: ModelSelection = {
      providerId: "p",
      modelId: "m1",
      options: { reasoningLevel: "low" },
    };
    const recentSelection: ModelSelection = {
      providerId: "p",
      modelId: "m2",
      options: { reasoningLevel: "high" },
    };
    persistComposerModelPreference(WORKSPACE_PATH, WORKSPACE_IDENTITY, preference, storage);
    acceptComposerRecentReceipt(
      prepareComposerRecentReceipt(SCOPE, { modelSelection: recentSelection, mode: "yolo" }),
      storage,
    );

    const result = initializeNewTaskDraft(
      emptyDraft(),
      WORKSPACE_PATH,
      WORKSPACE_IDENTITY,
      view,
      SCOPE,
    );
    expect(result.draft.modelSelection).toEqual(preference);
    expect(result.draft.mode).toBe("yolo");
    expect(result.modelPreferenceSelection).toEqual(preference);
    expect(result.recentModelSelection).toBeUndefined();
    expect(readComposerRecent(WORKSPACE_PATH, WORKSPACE_IDENTITY, storage, SCOPE)).toEqual({
      modelSelection: recentSelection,
      mode: "yolo",
    });
  });

  it("无偏好时回落到 Recent，并返回存储的 Recent 供模型迁移识别来源", () => {
    const view = createView({
      providers: [
        {
          providerId: "p",
          models: [{ modelId: "m2", reasoningLevels: ["low", "high"] }],
        },
      ],
      preferredSelection: { providerId: "p", modelId: "m2", options: { reasoningLevel: "low" } },
    });
    const recentSelection: ModelSelection = {
      providerId: "p",
      modelId: "m2",
      options: { reasoningLevel: "high" },
    };
    acceptComposerRecentReceipt(
      prepareComposerRecentReceipt(SCOPE, { modelSelection: recentSelection, mode: "plan" }),
      storage,
    );

    const result = initializeNewTaskDraft(
      emptyDraft(),
      WORKSPACE_PATH,
      WORKSPACE_IDENTITY,
      view,
      SCOPE,
    );
    expect(result.draft.modelSelection).toEqual(recentSelection);
    // plan 不进入新任务草稿 mode。
    expect(result.draft.mode).toBe("build");
    expect(result.recentModelSelection).toEqual(recentSelection);
    expect(result.modelPreferenceSelection).toBeUndefined();
  });

  it("无偏好也无 Recent 时回落到 View 默认推荐；默认推荐不在 View 时留空", () => {
    const preferred: ModelSelection = {
      providerId: "p",
      modelId: "m1",
      options: { reasoningLevel: "low" },
    };
    const view = createView({
      providers: [{ providerId: "p", models: [{ modelId: "m1" }] }],
      preferredSelection: preferred,
    });
    const restored = initializeNewTaskDraft(
      emptyDraft(),
      WORKSPACE_PATH,
      WORKSPACE_IDENTITY,
      view,
      SCOPE,
    );
    expect(restored.draft.modelSelection).toEqual(preferred);
    expect(restored.modelPreferenceSelection).toBeUndefined();
    expect(restored.recentModelSelection).toBeUndefined();

    const staleView = createView({
      providers: [{ providerId: "p", models: [{ modelId: "m1" }] }],
      preferredSelection: {
        providerId: "p",
        modelId: "missing-model",
        options: { reasoningLevel: "low" },
      },
    });
    const empty = initializeNewTaskDraft(
      emptyDraft(),
      WORKSPACE_PATH,
      WORKSPACE_IDENTITY,
      staleView,
      SCOPE,
    );
    expect(empty.draft.modelSelection).toBeUndefined();
  });

  it("偏好模型已不在 View 时原样保留并标记来源，不静默换成其他模型", () => {
    const view = createView({
      providers: [{ providerId: "p", models: [{ modelId: "m1" }] }],
      preferredSelection: { providerId: "p", modelId: "m1", options: { reasoningLevel: "low" } },
    });
    const preference: ModelSelection = {
      providerId: "deleted-provider",
      modelId: "deleted-model",
      options: { reasoningLevel: "high" },
    };
    persistComposerModelPreference(WORKSPACE_PATH, WORKSPACE_IDENTITY, preference, storage);

    const result = initializeNewTaskDraft(
      emptyDraft(),
      WORKSPACE_PATH,
      WORKSPACE_IDENTITY,
      view,
      SCOPE,
    );
    expect(result.draft.modelSelection).toEqual(preference);
    expect(result.modelPreferenceSelection).toEqual(preference);
  });

  it("偏好档位失效但模型仍在时补同模型最高档，不改写存储的原偏好", () => {
    const view = createView({
      providers: [
        { providerId: "p", models: [{ modelId: "m", reasoningLevels: ["low", "medium", "high"] }] },
      ],
    });
    const preference: ModelSelection = {
      providerId: "p",
      modelId: "m",
      options: { reasoningLevel: "removed-level" },
    };
    persistComposerModelPreference(WORKSPACE_PATH, WORKSPACE_IDENTITY, preference, storage);

    const result = initializeNewTaskDraft(
      emptyDraft(),
      WORKSPACE_PATH,
      WORKSPACE_IDENTITY,
      view,
      SCOPE,
    );
    const expected: ModelSelection = {
      providerId: "p",
      modelId: "m",
      options: { reasoningLevel: "high" },
    };
    expect(result.draft.modelSelection).toEqual(expected);
    expect(result.modelPreferenceSelection).toEqual(expected);
    expect(readComposerModelPreference(WORKSPACE_PATH, WORKSPACE_IDENTITY, storage)).toEqual(
      preference,
    );
  });

  it("View 的 reasoningLevel.values 为 null 时不抛错，保留原选择等待用户处理", () => {
    const view = createView({
      providers: [{ providerId: "p", models: [{ modelId: "m", reasoningLevels: null }] }],
      preferredSelection: { providerId: "p", modelId: "m", options: { reasoningLevel: "high" } },
    });
    expect(() =>
      initializeNewTaskDraft(emptyDraft(), WORKSPACE_PATH, WORKSPACE_IDENTITY, view, SCOPE),
    ).not.toThrow();
    const withoutPreference = initializeNewTaskDraft(
      emptyDraft(),
      WORKSPACE_PATH,
      WORKSPACE_IDENTITY,
      view,
      SCOPE,
    );
    expect(withoutPreference.draft.modelSelection).toBeUndefined();

    const preference: ModelSelection = {
      providerId: "p",
      modelId: "m",
      options: { reasoningLevel: "high" },
    };
    persistComposerModelPreference(WORKSPACE_PATH, WORKSPACE_IDENTITY, preference, storage);
    const restored = initializeNewTaskDraft(
      emptyDraft(),
      WORKSPACE_PATH,
      WORKSPACE_IDENTITY,
      view,
      SCOPE,
    );
    expect(restored.draft.modelSelection).toEqual(preference);
    expect(isSelectionInView(view, preference)).toBe(false);
  });

  it("resolvePreferredNewTaskModelSelection 优先显式偏好，没有偏好时回落默认推荐", () => {
    const preferred: ModelSelection = {
      providerId: "p",
      modelId: "m1",
      options: { reasoningLevel: "low" },
    };
    const view = createView({
      providers: [{ providerId: "p", models: [{ modelId: "m1" }, { modelId: "m2" }] }],
      preferredSelection: preferred,
    });
    expect(
      resolvePreferredNewTaskModelSelection(view, WORKSPACE_PATH, WORKSPACE_IDENTITY),
    ).toEqual(preferred);

    const preference: ModelSelection = {
      providerId: "p",
      modelId: "m2",
      options: { reasoningLevel: "high" },
    };
    persistComposerModelPreference(WORKSPACE_PATH, WORKSPACE_IDENTITY, preference, storage);
    expect(
      resolvePreferredNewTaskModelSelection(view, WORKSPACE_PATH, WORKSPACE_IDENTITY),
    ).toEqual(preference);

    // 偏好模型已失效时仍返回偏好原选择（保留失效状态），不落到默认推荐。
    persistComposerModelPreference(
      WORKSPACE_PATH,
      WORKSPACE_IDENTITY,
      { providerId: "gone", modelId: "m9" },
      storage,
    );
    expect(
      resolvePreferredNewTaskModelSelection(view, WORKSPACE_PATH, WORKSPACE_IDENTITY),
    ).toEqual({ providerId: "gone", modelId: "m9" });
  });

  it("completeModelSelectionInView 按档位列表补最高档并防御空/非数组档位", () => {
    const view = createView({
      providers: [
        { providerId: "p", models: [{ modelId: "m", reasoningLevels: ["low", "high"] }] },
        { providerId: "p", models: [{ modelId: "no-levels", reasoningLevels: null }] },
        { providerId: "p", models: [{ modelId: "empty-levels", reasoningLevels: [] }] },
      ],
    });
    expect(completeModelSelectionInView(view, { providerId: "p", modelId: "m" })).toEqual({
      providerId: "p",
      modelId: "m",
      options: { reasoningLevel: "high" },
    });
    expect(completeModelSelectionInView(view, { providerId: "p", modelId: "no-levels" })).toBeUndefined();
    expect(
      completeModelSelectionInView(view, { providerId: "p", modelId: "empty-levels" }),
    ).toBeUndefined();
    expect(completeModelSelectionInView(view, { providerId: "p", modelId: "missing" })).toBeUndefined();
  });

  it("completeRestoredModelSelection 保留有效档位，失效档位补最高档，缺失模型原样返回", () => {
    const view = createView({
      providers: [{ providerId: "p", models: [{ modelId: "m", reasoningLevels: ["low", "high"] }] }],
    });
    const valid: ModelSelection = {
      providerId: "p",
      modelId: "m",
      options: { reasoningLevel: "low" },
    };
    expect(completeRestoredModelSelection(view, valid)).toBe(valid);
    expect(
      completeRestoredModelSelection(view, {
        providerId: "p",
        modelId: "m",
        options: { reasoningLevel: "stale" },
      }),
    ).toEqual({ providerId: "p", modelId: "m", options: { reasoningLevel: "high" } });
    const missing: ModelSelection = { providerId: "p", modelId: "missing" };
    expect(completeRestoredModelSelection(view, missing)).toBe(missing);
  });
});
