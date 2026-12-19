import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ModelSelection } from "@witcode/shared/model-selection";
import {
  persistComposerModelPreference,
  readComposerModelPreference,
  rememberComposerModelSelection,
} from "@/v4/composer/composerModelPreference.js";

const WORKSPACE_PATH = "D:/work/project";
const WORKSPACE_IDENTITY = "workspace:local";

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

describe("composerModelPreference", () => {
  let storage: Storage;

  beforeEach(() => {
    storage = createMemoryStorage();
    vi.stubGlobal("window", { localStorage: storage });
    vi.stubGlobal("__WITCODE_RENDERER_DISABLE_LOGGING__", true);
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("持久化后在新一次启动（新读取）恢复同一模型与档位", () => {
    const selection: ModelSelection = {
      providerId: "new-provider",
      modelId: "group/hy4flash",
      options: { reasoningLevel: "enabled" },
    };
    expect(
      persistComposerModelPreference(WORKSPACE_PATH, WORKSPACE_IDENTITY, selection, storage),
    ).toBe(true);
    // 模拟重启：不再传上次的内存对象，只从存储读取。
    expect(readComposerModelPreference(WORKSPACE_PATH, WORKSPACE_IDENTITY, storage)).toEqual(
      selection,
    );
  });

  it("按工作区隔离：不同 workspaceIdentity 与仅有路径的偏好互不覆盖", () => {
    const other: ModelSelection = {
      providerId: "other-provider",
      modelId: "mock-model",
      options: { reasoningLevel: "off" },
    };
    persistComposerModelPreference(WORKSPACE_PATH, "workspace:a", other, storage);
    expect(readComposerModelPreference(WORKSPACE_PATH, "workspace:b", storage)).toBeNull();
    expect(readComposerModelPreference(WORKSPACE_PATH, "workspace:a", storage)).toEqual(other);
    // 没有 identity 时按路径隔离，不读取带 identity 的记录。
    expect(readComposerModelPreference(WORKSPACE_PATH, undefined, storage)).toBeNull();
    const pathSelection: ModelSelection = { providerId: "p", modelId: "m" };
    persistComposerModelPreference(WORKSPACE_PATH, undefined, pathSelection, storage);
    expect(readComposerModelPreference(WORKSPACE_PATH, undefined, storage)).toEqual(pathSelection);
    expect(readComposerModelPreference(WORKSPACE_PATH, "workspace:a", storage)).toEqual(other);
  });

  it("规范化选择：丢弃空 options，拒绝非法选择与加速 Provider", () => {
    expect(
      persistComposerModelPreference(
        WORKSPACE_PATH,
        WORKSPACE_IDENTITY,
        { providerId: " p ", modelId: "m", options: {} } as unknown as ModelSelection,
        storage,
      ),
    ).toBe(true);
    // schema trim 后应保存规范化身份，且空 options 不落盘。
    expect(readComposerModelPreference(WORKSPACE_PATH, WORKSPACE_IDENTITY, storage)).toEqual({
      providerId: "p",
      modelId: "m",
    });

    expect(
      persistComposerModelPreference(
        WORKSPACE_PATH,
        WORKSPACE_IDENTITY,
        { providerId: "", modelId: "m" } as unknown as ModelSelection,
        storage,
      ),
    ).toBe(false);

    const highspeed: ModelSelection = {
      providerId: "account:zai-highspeed-card",
      modelId: "m",
      options: { reasoningLevel: "enabled" },
    };
    expect(
      persistComposerModelPreference(WORKSPACE_PATH, WORKSPACE_IDENTITY, highspeed, storage),
    ).toBe(false);
    // 正常写入的选择不被加速 Provider 覆盖。
    expect(readComposerModelPreference(WORKSPACE_PATH, WORKSPACE_IDENTITY, storage)).toEqual({
      providerId: "p",
      modelId: "m",
    });
  });

  it("读取时容错：损坏 JSON、非法字段、加速 Provider 一律当作无偏好", () => {
    const key = `witcode-v4-composer-model-preference:v1:${encodeURIComponent(WORKSPACE_IDENTITY)}`;
    storage.setItem(key, "{not json");
    expect(readComposerModelPreference(WORKSPACE_PATH, WORKSPACE_IDENTITY, storage)).toBeNull();
    storage.setItem(key, JSON.stringify({ modelSelection: { providerId: "p" } }));
    expect(readComposerModelPreference(WORKSPACE_PATH, WORKSPACE_IDENTITY, storage)).toBeNull();
    storage.setItem(
      key,
      JSON.stringify({
        modelSelection: { providerId: "account:bigmodel-highspeed-card", modelId: "m" },
      }),
    );
    expect(readComposerModelPreference(WORKSPACE_PATH, WORKSPACE_IDENTITY, storage)).toBeNull();
    // 兼容直接保存 modelSelection 的裸记录。
    storage.setItem(key, JSON.stringify({ providerId: "p", modelId: "m" }));
    expect(readComposerModelPreference(WORKSPACE_PATH, WORKSPACE_IDENTITY, storage)).toEqual({
      providerId: "p",
      modelId: "m",
    });
  });

  it("没有 localStorage 可用时不抛错并返回空/失败", () => {
    expect(readComposerModelPreference(WORKSPACE_PATH, WORKSPACE_IDENTITY, null)).toBeNull();
    expect(
      persistComposerModelPreference(
        WORKSPACE_PATH,
        WORKSPACE_IDENTITY,
        { providerId: "p", modelId: "m" },
        null,
      ),
    ).toBe(false);
  });

  it("写入失败不影响调用方", () => {
    const failingStorage = {
      getItem: () => null,
      setItem: () => {
        throw new Error("quota exceeded");
      },
    };
    expect(
      persistComposerModelPreference(
        WORKSPACE_PATH,
        WORKSPACE_IDENTITY,
        { providerId: "p", modelId: "m" },
        failingStorage,
      ),
    ).toBe(false);
  });

  it("rememberComposerModelSelection 仅在选择身份变化时写入", () => {
    const first: ModelSelection = {
      providerId: "new-provider",
      modelId: "hy4flash",
      options: { reasoningLevel: "enabled" },
    };
    expect(
      rememberComposerModelSelection(
        WORKSPACE_PATH,
        WORKSPACE_IDENTITY,
        first,
        { providerId: "new-provider", modelId: "hy4flash", options: { reasoningLevel: "off" } },
        storage,
      ),
    ).toBe(true);
    // 相同身份（键顺序不同）不重复写。
    expect(
      rememberComposerModelSelection(
        WORKSPACE_PATH,
        WORKSPACE_IDENTITY,
        { options: { reasoningLevel: "enabled" }, modelId: "hy4flash", providerId: "new-provider" },
        first,
        storage,
      ),
    ).toBe(false);
    // 档位变化需要写入。
    expect(
      rememberComposerModelSelection(
        WORKSPACE_PATH,
        WORKSPACE_IDENTITY,
        { providerId: "new-provider", modelId: "hy4flash", options: { reasoningLevel: "off" } },
        first,
        storage,
      ),
    ).toBe(true);
    // 没有选择（例如草稿清空/未选模型）不覆盖已有偏好。
    expect(
      rememberComposerModelSelection(WORKSPACE_PATH, WORKSPACE_IDENTITY, undefined, first, storage),
    ).toBe(false);
    expect(readComposerModelPreference(WORKSPACE_PATH, WORKSPACE_IDENTITY, storage)).toEqual({
      providerId: "new-provider",
      modelId: "hy4flash",
      options: { reasoningLevel: "off" },
    });
  });
});
