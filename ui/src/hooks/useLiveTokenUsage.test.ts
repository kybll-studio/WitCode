import { beforeEach, describe, expect, it, vi } from "vitest";
import type { ConversationSnapshot } from "@witcode/shared/witcode-protocol-v4";
import type {
  UseLiveTokenUsageParams,
  UseLiveTokenUsageResult,
} from "@/hooks/useLiveTokenUsage.js";
import type {
  UsageStatusBarDetails,
  UsageStatusBarTaskUsageResultLike,
  UsageStatusBarTodayInput,
} from "@/v4/usage/usageStatusBarModel.js";

const h = vi.hoisted(() => {
  type EffectSlot = {
    kind: "effect";
    deps: unknown[] | undefined;
    cleanup: (() => void) | null;
  };
  type HookSlot =
    | { kind: "state"; value: unknown }
    | { kind: "ref"; value: { current: unknown } }
    | { kind: "memo"; value: unknown; deps: unknown[] | undefined }
    | EffectSlot;

  const depsEqual = (left: unknown[] | undefined, right: unknown[] | undefined): boolean => {
    if (!left || !right) return left === right;
    return left.length === right.length && left.every((value, index) => Object.is(value, right[index]));
  };

  const hook = {
    slots: [] as HookSlot[],
    cursor: 0,
    pending: [] as Array<{ slot: EffectSlot; fn: () => unknown; deps: unknown[] | undefined }>,
    dirty: false,
    reset() {
      this.slots = [];
      this.cursor = 0;
      this.pending = [];
      this.dirty = false;
    },
    begin() {
      this.cursor = 0;
      this.pending = [];
    },
    useState(initial: unknown) {
      const index = this.cursor++;
      if (!(index in this.slots)) {
        this.slots[index] = {
          kind: "state",
          value: typeof initial === "function" ? (initial as () => unknown)() : initial,
        };
      }
      const slot = this.slots[index] as Extract<HookSlot, { kind: "state" }>;
      const setState = (next: unknown) => {
        const value =
          typeof next === "function" ? (next as (prev: unknown) => unknown)(slot.value) : next;
        if (!Object.is(value, slot.value)) {
          slot.value = value;
          this.dirty = true;
        }
      };
      return [slot.value, setState] as const;
    },
    useRef(initial: unknown) {
      const index = this.cursor++;
      if (!(index in this.slots)) {
        this.slots[index] = { kind: "ref", value: { current: initial } };
      }
      return (this.slots[index] as Extract<HookSlot, { kind: "ref" }>).value;
    },
    useMemo(factory: () => unknown, deps: unknown[] | undefined) {
      const index = this.cursor++;
      const existing = this.slots[index];
      if (!existing || existing.kind !== "memo" || !depsEqual(existing.deps, deps)) {
        const slot: Extract<HookSlot, { kind: "memo" }> = {
          kind: "memo",
          value: factory(),
          deps,
        };
        this.slots[index] = slot;
        return slot.value;
      }
      return existing.value;
    },
    useCallback(fn: unknown, deps: unknown[] | undefined) {
      return this.useMemo(() => fn, deps);
    },
    useEffect(fn: () => unknown, deps: unknown[] | undefined) {
      const index = this.cursor++;
      let slot = this.slots[index];
      if (!slot) {
        slot = { kind: "effect", deps: undefined, cleanup: null };
        this.slots[index] = slot;
      }
      if (slot.kind !== "effect") throw new Error("hook slot type mismatch");
      if (!depsEqual(slot.deps, deps)) this.pending.push({ slot, fn, deps });
    },
    unmount() {
      for (const slot of this.slots) {
        if (slot.kind === "effect" && slot.cleanup) {
          slot.cleanup();
          slot.cleanup = null;
        }
      }
    },
  };

  return {
    hook,
    services: null as null | { witcodeTaskService: { getTaskTokenUsage: ReturnType<typeof vi.fn> } },
    sessionState: { taskRuntimeByTaskId: {} } as Record<string, any>,
    logger: { warn: vi.fn(), error: vi.fn(), info: vi.fn() },
  };
});

vi.mock("react", () => ({
  useState: (initial: unknown) => h.hook.useState(initial),
  useRef: (initial: unknown) => h.hook.useRef(initial),
  useMemo: (factory: () => unknown, deps?: unknown[]) => h.hook.useMemo(factory, deps),
  useCallback: (fn: unknown, deps?: unknown[]) => h.hook.useCallback(fn, deps),
  useEffect: (fn: () => unknown, deps?: unknown[]) => h.hook.useEffect(fn, deps),
}));

vi.mock("@/hooks/useServices.js", () => ({
  useOptionalServices: () => h.services,
}));
vi.mock("@/store/witcodeSessionStore.js", () => ({
  useWitCodeSessionStore: (selector: (state: unknown) => unknown) => selector(h.sessionState),
}));
vi.mock("@/store/witcodeSessionStoreSelectors.js", () => ({
  getWorkspaceState: (state: unknown) => state,
}));
vi.mock("@/logger.js", () => ({ logger: h.logger }));

import { useLiveTokenUsage } from "@/hooks/useLiveTokenUsage.js";

const SESSION_A = "session-a";
const SESSION_B = "session-b";
const WORKSPACE = "C:/work/project";

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function details(overrides: Partial<UsageStatusBarDetails> = {}): UsageStatusBarDetails {
  return {
    completedRequestCount: 4,
    turnCount: 3,
    toolCallCount: 5,
    retryCount: 1,
    lastRequestInput: 100_000,
    lastCompletedAt: 1_500,
    contextExceededAt: null,
    contextExceeded: false,
    latestModel: { providerId: "p1", modelId: "glm-4.6" },
    errors: { turns: 1, tools: 2, retries: 3, total: 6 },
    tools: [{ name: "bash", count: 4, errors: 2 }],
    last: {
      tpsGen: 132.5,
      tpsLast: 118,
      tpsE2e: 42,
      genMs: 1_700,
      genOutputTokens: 225,
      genRequests: 3,
      outputCoverage: 0.88,
      turnOutputTokens: 256,
      turnDurationMs: 5_600,
      ttftMs: 4_200,
      ttftPartial: false,
      clientMs: 300,
      apiTtftMs: 3_900,
      inputTokens: 100_000,
      outputTokens: 256,
      reasoningTokens: 120,
      cacheReadTokens: 99_700,
      cacheWriteTokens: 300,
      cacheFreshTokens: 300,
      modelId: "glm-4.6",
      providerId: "p1",
      at: 1_500,
    },
    lastTurn: {
      turnId: "turn-1",
      status: "completed",
      requests: 4,
      retries: 1,
      toolCalls: 5,
      toolErrors: 2,
      inputTokens: 100_000,
      outputTokens: 256,
      cacheReadTokens: 99_700,
      totalTokens: 100_376,
      durationMs: 6_000,
      ttftMs: 4_200,
    },
    codeAdditions: 12,
    codeDeletions: 3,
    codeFiles: 2,
    ...overrides,
  };
}

function usageResult(
  overrides: Partial<UsageStatusBarTaskUsageResultLike> = {},
): UsageStatusBarTaskUsageResultLike {
  return {
    totalTokens: 1_200_000,
    inputTokens: 1_000_000,
    outputTokens: 200_000,
    reasoningTokens: 12_000,
    cacheCreationTokens: 4_000,
    cacheReadTokens: 990_000,
    modelRequestCount: 4,
    modelErrorCount: 1,
    contextWindow: 128_000,
    details: details(),
    ...overrides,
  };
}

function snapshot(
  options: {
    turnId?: string;
    state?: string;
    outputTokens?: number;
    endedAt?: number;
    cumulative?: { inputTokens?: number; outputTokens?: number };
    maxTokens?: number;
    usedTokens?: number;
    lastError?: string;
  } = {},
): ConversationSnapshot {
  const {
    turnId = "turn-1",
    state = "completedSuccess",
    outputTokens = 500,
    endedAt = 1_600,
    cumulative,
    maxTokens,
    usedTokens,
    lastError,
  } = options;
  const rows = turnId
    ? [
        {
          kind: "turnHeader",
          rowId: 1,
          turnId,
          createdAt: 900,
          endedAt,
          state,
          outputTokens,
        },
      ]
    : [];
  return {
    rows: { window: rows },
    usage: {
      cumulative: cumulative ?? { inputTokens: 1_000, outputTokens: 200 },
      contextWindow:
        maxTokens !== undefined || usedTokens !== undefined
          ? { usedTokens, maxTokens }
          : undefined,
    },
    control: lastError ? { lastError: { message: lastError } } : {},
  } as unknown as ConversationSnapshot;
}

function makeProps(overrides: Partial<UseLiveTokenUsageParams> = {}): UseLiveTokenUsageParams {
  return {
    snapshot: snapshot(),
    sessionId: SESSION_A,
    workspacePath: WORKSPACE,
    ...overrides,
  };
}

let latest: UseLiveTokenUsageResult;
let currentProps: UseLiveTokenUsageParams;
let getTaskTokenUsage: ReturnType<typeof vi.fn>;

function runPendingEffects() {
  const pending = h.hook.pending.splice(0);
  for (const effect of pending) {
    if (effect.slot.cleanup) effect.slot.cleanup();
    const cleanup = effect.fn();
    effect.slot.cleanup = typeof cleanup === "function" ? (cleanup as () => void) : null;
    effect.slot.deps = effect.deps;
  }
}

function commit(props: UseLiveTokenUsageParams): UseLiveTokenUsageResult {
  currentProps = props;
  h.hook.begin();
  latest = useLiveTokenUsage(props);
  runPendingEffects();
  return latest;
}

async function flush(): Promise<UseLiveTokenUsageResult> {
  for (let pass = 0; pass < 12; pass += 1) {
    await Promise.resolve();
    await new Promise((resolve) => setTimeout(resolve, 0));
    if (h.hook.dirty) {
      h.hook.dirty = false;
      latest = commit(currentProps);
      continue;
    }
    return latest;
  }
  return latest;
}

beforeEach(() => {
  h.hook.unmount();
  h.hook.reset();
  h.logger.warn.mockClear();
  h.logger.error.mockClear();
  h.sessionState = { taskRuntimeByTaskId: {} };
  getTaskTokenUsage = vi.fn();
  h.services = { witcodeTaskService: { getTaskTokenUsage } };
  latest = undefined as unknown as UseLiveTokenUsageResult;
  currentProps = makeProps();
});

describe("useLiveTokenUsage", () => {
  it("fetches once on mount and merges details, context window and today data into the model", async () => {
    const request = deferred<UsageStatusBarTaskUsageResultLike>();
    getTaskTokenUsage.mockReturnValueOnce(request.promise);
    const today: UsageStatusBarTodayInput = {
      summary: {
        totalTokens: 4_500_000,
        inputTokens: 3_000_000,
        outputTokens: 1_500_000,
        cacheReadTokens: 2_800_000,
        requestCount: 42,
        retryCount: 3,
      },
    };

    let result = commit(makeProps({ today }));
    expect(getTaskTokenUsage).toHaveBeenCalledTimes(1);
    expect(getTaskTokenUsage).toHaveBeenCalledWith({
      taskId: SESSION_A,
      workspacePath: WORKSPACE,
      workspaceIdentity: undefined,
    });
    // 在途时模型只有快照兜底，不会等待请求才渲染。
    expect(result.taskTokenUsage).toBeNull();
    expect(result.model.first.tokensPerSecond).toBeNull();
    expect(result.model.today.totalTokens).toBe(4_500_000);
    expect(result.model.today.requests).toBe(42);
    expect(result.completionKey).not.toBe("");

    request.resolve(usageResult());
    result = await flush();

    expect(result.taskTokenUsage?.totalTokens).toBe(1_200_000);
    expect(result.model.first.tokensPerSecond).toBe(132.5);
    expect(result.model.first.speedBasis).toBe("generation");
    expect(result.model.first.ttftMs).toBe(4_200);
    expect(result.model.first.cacheHitRate).toBeCloseTo(0.997, 10);
    expect(result.model.context.window).toBe(128_000);
    expect(result.model.context.windowSource).toBe("catalog");
    expect(result.model.session.tokens).toBe(1_200_000);
    expect(result.model.session.turns).toBe(3);
    expect(result.model.session.toolCalls).toBe(5);
    expect(result.model.errors.total).toBe(6);
    expect(result.sessionTotals).toEqual({
      totalTokens: 1_200_000,
      modelErrorCount: 1,
      inputTokens: 1_000_000,
      outputTokens: 200_000,
      cacheReadTokens: 990_000,
    });
  });

  it("does not refetch for the same snapshot signal but refetches when usage or turn state changes", async () => {
    getTaskTokenUsage
      .mockResolvedValueOnce(usageResult())
      .mockResolvedValueOnce(
        usageResult({
          details: details({ last: { ...details().last, tpsGen: 88.8 } }),
        }),
      );
    commit(makeProps());
    await flush();
    expect(getTaskTokenUsage).toHaveBeenCalledTimes(1);

    // 同一份快照重渲染：不重复请求。
    commit(currentProps);
    await flush();
    expect(getTaskTokenUsage).toHaveBeenCalledTimes(1);

    // 累计输出变化（新模型请求完成）触发刷新。
    commit(makeProps({ snapshot: snapshot({ cumulative: { inputTokens: 1_000, outputTokens: 700 } }) }));
    expect(getTaskTokenUsage).toHaveBeenCalledTimes(2);
    let result = await flush();
    expect(result.model.first.tokensPerSecond).toBe(88.8);
    expect(result.completionKey).not.toBe("");

    // 轮次状态变化也触发刷新。
    getTaskTokenUsage.mockResolvedValueOnce(usageResult());
    commit(makeProps({ snapshot: snapshot({ state: "running", endedAt: undefined }) }));
    expect(getTaskTokenUsage).toHaveBeenCalledTimes(3);
    result = await flush();
    expect(result.model.active).toBe(true);
    expect(result.model.first.tokensPerSecond).toBe(132.5);
  });

  it("keeps the previous session's result out of view after switching and drops late responses", async () => {
    getTaskTokenUsage.mockResolvedValueOnce(
      usageResult({ totalTokens: 111_000, details: details({ last: { ...details().last, tpsGen: 111 } }) }),
    );
    let result = commit(makeProps());
    result = await flush();
    expect(result.model.session.tokens).toBe(111_000);
    expect(result.model.first.tokensPerSecond).toBe(111);

    const requestB = deferred<UsageStatusBarTaskUsageResultLike>();
    getTaskTokenUsage.mockReturnValueOnce(requestB.promise);
    commit(
      makeProps({
        sessionId: SESSION_B,
        snapshot: snapshot({ cumulative: { inputTokens: 10, outputTokens: 20 } }),
      }),
    );
    expect(getTaskTokenUsage).toHaveBeenCalledTimes(2);
    expect(getTaskTokenUsage).toHaveBeenLastCalledWith({
      taskId: SESSION_B,
      workspacePath: WORKSPACE,
      workspaceIdentity: undefined,
    });
    // 新会话结果未返回前，不显示上一个会话的明细。
    const pendingB = await flush();
    expect(pendingB.taskTokenUsage).toBeNull();
    expect(pendingB.model.first.tokensPerSecond).toBeNull();
    expect(pendingB.model.session.tokens).toBe(30);

    requestB.resolve(
      usageResult({ totalTokens: 222_000, details: details({ last: { ...details().last, tpsGen: 222 } }) }),
    );
    result = await flush();
    expect(result.model.session.tokens).toBe(222_000);
    expect(result.model.first.tokensPerSecond).toBe(222);

    // 同一会话内两次信号：后发先至时丢弃较早响应。
    const stale = deferred<UsageStatusBarTaskUsageResultLike>();
    const fresh = deferred<UsageStatusBarTaskUsageResultLike>();
    getTaskTokenUsage.mockReturnValueOnce(stale.promise).mockReturnValueOnce(fresh.promise);
    commit(makeProps({ sessionId: SESSION_B, snapshot: snapshot({ outputTokens: 600 }) }));
    commit(makeProps({ sessionId: SESSION_B, snapshot: snapshot({ outputTokens: 700 }) }));
    expect(getTaskTokenUsage).toHaveBeenCalledTimes(4);

    fresh.resolve(
      usageResult({ totalTokens: 333_000, details: details({ last: { ...details().last, tpsGen: 333 } }) }),
    );
    result = await flush();
    expect(result.model.session.tokens).toBe(333_000);
    expect(result.model.first.tokensPerSecond).toBe(333);

    stale.resolve(
      usageResult({ totalTokens: 444_000, details: details({ last: { ...details().last, tpsGen: 444 } }) }),
    );
    result = await flush();
    expect(result.model.session.tokens).toBe(333_000);
    expect(result.model.first.tokensPerSecond).toBe(333);
  });

  it("logs a warning on failure and keeps the last successful result for the same session", async () => {
    getTaskTokenUsage.mockResolvedValueOnce(usageResult());
    commit(makeProps());
    let result = await flush();
    expect(result.model.first.tokensPerSecond).toBe(132.5);

    getTaskTokenUsage.mockRejectedValueOnce(new Error("service unavailable"));
    commit(makeProps({ snapshot: snapshot({ outputTokens: 600 }) }));
    result = await flush();
    expect(h.logger.warn).toHaveBeenCalledTimes(1);
    expect(String(h.logger.warn.mock.calls[0]?.[0])).toContain("UsageStatusBar");
    expect(result.taskTokenUsage?.totalTokens).toBe(1_200_000);
    expect(result.model.first.tokensPerSecond).toBe(132.5);

    // 下一次信号变化仍会重试并更新。
    getTaskTokenUsage.mockResolvedValueOnce(
      usageResult({ details: details({ last: { ...details().last, tpsGen: 150 } }) }),
    );
    commit(makeProps({ snapshot: snapshot({ outputTokens: 800 }) }));
    result = await flush();
    expect(getTaskTokenUsage).toHaveBeenCalledTimes(3);
    expect(result.model.first.tokensPerSecond).toBe(150);
  });

  it("keeps rendering snapshot fallbacks when the first fetch fails or services are unavailable", async () => {
    getTaskTokenUsage.mockRejectedValueOnce(new Error("offline"));
    commit(
      makeProps({
        snapshot: snapshot({
          maxTokens: 200_000,
          usedTokens: 50_000,
          lastError: "boom",
        }),
      }),
    );
    let result = await flush();
    expect(h.logger.warn).toHaveBeenCalledTimes(1);
    expect(result.taskTokenUsage).toBeNull();
    expect(result.model.context.used).toBe(50_000);
    expect(result.model.context.window).toBe(200_000);
    expect(result.model.context.percent).toBe(25);
    expect(result.model.errors.total).toBe(1);

    h.hook.unmount();
    h.hook.reset();
    h.services = null;
    result = commit(makeProps());
    expect(getTaskTokenUsage).toHaveBeenCalledTimes(1);
    expect(result.taskTokenUsage).toBeNull();
    expect(result.model.hasAnyData).toBe(true);
  });

  it("skips requests when the session identity is incomplete", () => {
    commit(makeProps({ sessionId: undefined }));
    commit(makeProps({ workspacePath: "" }));
    expect(getTaskTokenUsage).toHaveBeenCalledTimes(0);
  });

  it("applies the manual context window override and store task usage fallback", async () => {
    getTaskTokenUsage.mockResolvedValueOnce(
      usageResult({
        contextWindow: null,
        details: null,
        totalTokens: 0,
        inputTokens: 0,
        outputTokens: 0,
      }),
    );
    h.sessionState = {
      taskRuntimeByTaskId: {
        [SESSION_A]: { usage: { used: 7_000, size: 100_000 } },
      },
    };
    let result = commit(makeProps({ contextWindowOverride: 65_536 }));
    result = await flush();
    expect(result.model.context.used).toBe(7_000);
    expect(result.model.context.window).toBe(65_536);
    expect(result.model.context.windowSource).toBe("override");
    expect(result.model.context.percent).toBeCloseTo((7_000 / 65_536) * 100, 6);

    result = commit(makeProps({ contextWindowOverride: null }));
    result = await flush();
    expect(result.model.context.window).toBe(100_000);
    expect(result.model.context.windowSource).toBe("native");
    expect(result.model.context.percent).toBeCloseTo(7, 6);
    // 窗口覆盖值变化只重建模型，不重新请求会话用量。
    expect(getTaskTokenUsage).toHaveBeenCalledTimes(1);
  });

  it("refetches when a new lastError appears in the snapshot control", async () => {
    getTaskTokenUsage
      .mockResolvedValueOnce(usageResult({ details: details({ errors: { turns: 0, tools: 0, retries: 0, total: 0 }, tools: [] }) }))
      .mockResolvedValueOnce(
        usageResult({
          details: details({ errors: { turns: 1, tools: 0, retries: 0, total: 1 }, tools: [] }),
        }),
      );
    commit(makeProps());
    let result = await flush();
    expect(result.model.errors.total).toBe(0);

    commit(makeProps({ snapshot: snapshot({ lastError: "provider returned 500" }) }));
    expect(getTaskTokenUsage).toHaveBeenCalledTimes(2);
    result = await flush();
    expect(result.model.errors.total).toBe(1);
    expect(result.model.errors.lastErrorLabel).toBe("provider returned 500");
  });
});
