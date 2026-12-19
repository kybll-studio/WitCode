import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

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

  const logger = {
    info: vi.fn(),
    debug: vi.fn(),
    warn: vi.fn(),
    error: vi.fn(),
    lifecycle: { info: vi.fn() },
  };

  return { hook, logger };
});

vi.mock("react", () => ({
  useState: (initial: unknown) => h.hook.useState(initial),
  useRef: (initial: unknown) => h.hook.useRef(initial),
  useMemo: (factory: () => unknown, deps?: unknown[]) => h.hook.useMemo(factory, deps),
  useCallback: (fn: unknown, deps?: unknown[]) => h.hook.useCallback(fn, deps),
  useEffect: (fn: () => unknown, deps?: unknown[]) => h.hook.useEffect(fn, deps),
  useLayoutEffect: (fn: () => unknown, deps?: unknown[]) => h.hook.useEffect(fn, deps),
}));

vi.mock("@/store/witcodeSessionStore.js", () => ({
  useWitCodeSessionStore: { getState: () => ({ removeTaskState: vi.fn() }) },
}));
vi.mock("@/v4/workspaceConnectionRegistry.js", () => ({ forgetWorkspaceConversation: vi.fn() }));
vi.mock("@/store/TabStoreProvider.js", () => ({ useOptionalTabStore: () => undefined }));
vi.mock("@/terminal/sidePaneTerminalSessionRegistry.js", () => ({
  sidePaneTerminalSessionRegistry: { release: vi.fn() },
}));
vi.mock("@/plugin-ui/index.js", () => ({
  buildPluginUiSidePaneTabId: vi.fn(() => "plugin-tab"),
  openPluginUiSidePane: vi.fn((current: unknown) => current),
  usePluginUiPaneTarget: (shell: unknown) => shell,
}));
vi.mock("@/extension-slots/index.js", () => ({
  buildFileViewerTab: vi.fn(() => ({})),
  useFileViewerRouter: () => () => null,
}));
vi.mock("@/plugin-ui/officeViewerOpen.js", () => ({
  matchOfficeViewerSurfaceRoute: () => null,
  queueOfficeViewerPendingOpen: vi.fn(),
  resolveOfficeViewerDocumentPath: () => null,
}));
vi.mock("@/hooks/usePlatform.js", () => ({ useOptionalPlatform: () => undefined }));
vi.mock("@/workspace-file-tree/model.js", () => ({
  areWorkspaceFilePathsEqual: (left: string, right: string) => left === right,
}));
vi.mock("@/browser-use/localHtmlPreview.js", () => ({ isLocalOnlyBrowserUrl: () => false }));
vi.mock("@/components/ui/toast.js", () => ({ toast: vi.fn() }));
vi.mock("@/logger.js", () => ({ logger: h.logger }));
vi.mock("@/lib/workflowArtifactOpen.js", () => ({
  shouldOpenWorkflowArtifactInBrowser: () => false,
}));
vi.mock("@/store/whiteboardStore.js", () => ({
  useWhiteboardStore: { getState: () => ({ createBoard: vi.fn(() => ({ id: "board" })) }) },
}));
vi.mock("@/hooks/useModelTrajectoryOpenBridge.js", () => ({
  useModelTrajectoryOpenBridge: vi.fn(),
}));
vi.mock("@/hooks/useServices.js", () => ({
  useServices: () => ({ witcodeAgentService: {}, witcodeSessionService: {} }),
}));
vi.mock("@/hooks/useInterfaceMode.js", () => ({ useIsOfficeMode: () => false }));
vi.mock("@/lib/selectionSideChatRuntime.js", () => ({ clearSelectionSideChat: vi.fn() }));
vi.mock("@/lib/conversationSelectionReference.js", () => ({
  clearConversationSelectionReferenceScope: vi.fn(),
}));
vi.mock("@/hooks/useWorkspaceServices.js", () => ({
  resolveWorkspaceServicesForTarget: vi.fn(() => ({ witcodeSessionService: undefined })),
  useBaseWorkspaceServices: () => ({
    windowControllerService: undefined,
    witcodeTaskService: undefined,
  }),
}));
vi.mock("@/store/remoteWorkspaceSessionStore.js", () => ({
  useRemoteWorkspaceSessionStore: {
    getState: () => ({ baseServices: undefined, sessionsById: {} }),
  },
}));

import { useAppPanels } from "@/hooks/useAppPanels.js";
import {
  clearTaskSidePaneMemoryStateForTest,
  getSidePaneCollapsedPreference,
  readTaskSidePaneMemoryState,
} from "@/lib/taskSidePaneMemory.js";
import { getVisibleSidePaneTabs } from "@/lib/workspaceSidePane.js";

type HookProps = Parameters<typeof useAppPanels>[0];
type HookResult = ReturnType<typeof useAppPanels>;

const WORKSPACE_A = "C:/workspace/A";
const WORKSPACE_B = "C:/workspace/B";
const TASK_A = "task-a";
const TASK_B = "task-b";

type NonNullablePlatform = NonNullable<HookProps["platform"]>;
type EventPayload<Method extends keyof NonNullablePlatform> =
  NonNullablePlatform[Method] extends
    | ((handler: (payload: infer Payload) => void) => unknown)
    | undefined
    ? Payload
    : never;
type ReadyPayload = EventPayload<"onBrowserViewReady">;
type StatePayload = EventPayload<"onBrowserViewState">;
type OperationPayload = EventPayload<"onBrowserViewOperation">;
type VisibilityPayload = EventPayload<"onBrowserViewVisibility">;
type ClosePayload = EventPayload<"onBrowserViewCloseTab">;

type PlatformHandlerMap = {
  ready: (payload: ReadyPayload) => void;
  state: (payload: StatePayload) => void;
  operation: (payload: OperationPayload) => void;
  visibility: (payload: VisibilityPayload) => void;
  closeTab: (payload: ClosePayload) => void;
};

function createPlatformFixture() {
  const handlers: { [Key in keyof PlatformHandlerMap]?: PlatformHandlerMap[Key] } = {};
  const register =
    <Key extends keyof PlatformHandlerMap>(key: Key) =>
    (handler: PlatformHandlerMap[Key]): (() => void) => {
      handlers[key] = handler;
      return () => {
        if (handlers[key] === handler) delete handlers[key];
      };
    };
  const platform = {
    onOpenBrowserUrl: vi.fn(() => () => {}),
    onBrowserViewReady: vi.fn(register("ready")),
    onBrowserViewState: vi.fn(register("state")),
    onBrowserViewOperation: vi.fn(register("operation")),
    onBrowserViewVisibility: vi.fn(register("visibility")),
    onBrowserViewCloseTab: vi.fn(register("closeTab")),
    onBrowserViewSuspend: vi.fn(() => () => {}),
    onBrowserViewRestore: vi.fn(() => () => {}),
    browserViewCloseTab: vi.fn(async () => ({ ok: true })),
    browserViewEnsureResident: vi.fn(async () => ({ ok: true })),
    browserViewPromoteDraftTabs: vi.fn(async () => true),
  };
  return { platform: platform as unknown as NonNullablePlatform, handlers };
}

let lastProps: HookProps | null = null;
let lastResult: HookResult | null = null;
const fixture = createPlatformFixture();

function renderHookOnce(props: HookProps): HookResult {
  h.hook.begin();
  lastProps = props;
  const result = useAppPanels(props);
  lastResult = result;
  const pending = h.hook.pending.splice(0);
  for (const effect of pending) {
    if (effect.slot.cleanup) effect.slot.cleanup();
    const cleanup = effect.fn();
    effect.slot.cleanup = typeof cleanup === "function" ? (cleanup as () => void) : null;
    effect.slot.deps = effect.deps;
  }
  return result;
}

function settleHook(): HookResult {
  for (let pass = 0; pass < 40; pass += 1) {
    if (!h.hook.dirty) break;
    h.hook.dirty = false;
    renderHookOnce(lastProps!);
  }
  if (!lastResult) throw new Error("hook not rendered");
  return lastResult;
}

function mountHook(workspace: "A" | "B", overrides: Partial<HookProps> = {}): HookResult {
  const workspaceAbsPath = workspace === "A" ? WORKSPACE_A : WORKSPACE_B;
  const taskId = workspace === "A" ? TASK_A : TASK_B;
  const props: HookProps = {
    workspaceAbsPath,
    activeTaskId: taskId,
    sidePaneOwnerId: taskId,
    isDesktop: true,
    supportsEmbeddedBrowser: true,
    isWorkspaceVisible: true,
    defaultWhiteboardNamePrefix: "Board",
    platform: fixture.platform,
    ...overrides,
  };
  h.hook.dirty = false;
  renderHookOnce(props);
  return settleHook();
}

function updateHookTo(workspace: "A" | "B", overrides: Partial<HookProps> = {}): HookResult {
  const workspaceAbsPath = workspace === "A" ? WORKSPACE_A : WORKSPACE_B;
  const taskId = workspace === "A" ? TASK_A : TASK_B;
  const props: HookProps = {
    ...(lastProps ?? {}),
    workspaceAbsPath,
    activeTaskId: taskId,
    sidePaneOwnerId: taskId,
    platform: fixture.platform,
    ...overrides,
  } as HookProps;
  h.hook.dirty = false;
  renderHookOnce(props);
  return settleHook();
}

function readyPayload(
  workspaceKey: string,
  sessionId: string,
  tabId = "tab-1",
): ReadyPayload {
  return {
    workspaceKey,
    sessionId,
    tabId,
    browserId: `iab:${sessionId}`,
    browserGeneration: 1,
  };
}

function statePayload(
  workspaceKey: string,
  sessionId: string,
  overrides: Partial<StatePayload> = {},
): StatePayload {
  return {
    workspaceKey,
    sessionId,
    tabId: "tab-1",
    browserId: `iab:${sessionId}`,
    browserGeneration: 1,
    activate: false,
    url: "https://example.com/a",
    title: "Page A",
    loading: false,
    canGoBack: true,
    canGoForward: false,
    ...overrides,
  };
}

function operationPayload(
  workspaceKey: string,
  sessionId: string,
  tabId = "tab-1",
): OperationPayload {
  return {
    workspaceKey,
    sessionId,
    tabId,
    browserId: `iab:${sessionId}`,
    browserGeneration: 1,
  };
}

function visibilityPayload(
  workspaceKey: string,
  sessionId: string,
  visible: boolean,
  tabId = "tab-1",
): VisibilityPayload {
  return {
    visible,
    workspaceKey,
    remoteSessionId: undefined,
    sessionId,
    tabId,
    browserId: `iab:${sessionId}`,
    browserGeneration: 1,
  };
}

function closePayload(workspaceKey: string, sessionId: string, tabId = "tab-1"): ClosePayload {
  return { tabId, workspaceKey, sessionId };
}

beforeEach(() => {
  h.hook.reset();
  h.hook.dirty = false;
  lastProps = null;
  lastResult = null;
  clearTaskSidePaneMemoryStateForTest();
  h.logger.info.mockReset();
  h.logger.debug.mockReset();
  h.logger.warn.mockReset();
  h.logger.error.mockReset();
  h.logger.lifecycle.info.mockReset();
});

afterEach(() => {
  h.hook.unmount();
});

describe("H-1 browser-use 事件按 workspaceKey 路由 side pane memory", () => {
  it("(a) 活跃 A 时收到 B 的 ready：只登记到 B memory，A 状态不变且不展开 A 侧栏", () => {
    // 初始 A 为收起且无 tab；B 的 ready 不应触发 reveal。
    const result = mountHook("A");
    expect(result.sidePaneState).toBeNull();
    expect(result.isSidePaneCollapsed).toBe(true);

    fixture.handlers.ready?.(readyPayload(WORKSPACE_B, TASK_B));
    const after = settleHook();

    const bMemory = readTaskSidePaneMemoryState(WORKSPACE_B);
    expect(bMemory.sidePaneState?.tabs).toHaveLength(1);
    expect(bMemory.sidePaneState?.tabs[0]).toMatchObject({
      id: "browser-use:tab-1",
      type: "browser-use",
      ownerTaskId: TASK_B,
      workspaceKey: WORKSPACE_B,
      sessionId: TASK_B,
      tabId: "tab-1",
      browserId: `iab:${TASK_B}`,
      browserGeneration: 1,
    });
    // 非活跃 workspace 只后台登记 shell，不激活目标 tab。
    expect(bMemory.sidePaneState?.activeTabId).toBe("");

    // A 的渲染状态、持久化记忆与折叠态均不受影响（未写入 B 的壳、未 reveal）。
    expect(after.sidePaneState).toBeNull();
    expect(after.isSidePaneCollapsed).toBe(true);
    const aMemory = readTaskSidePaneMemoryState(WORKSPACE_A);
    expect(aMemory.sidePaneState).toBeNull();
    expect(getSidePaneCollapsedPreference(aMemory, TASK_A)).toBeUndefined();
  });

  it("(b) B 的 operation/visibility 事件写入 B memory，不写入也不影响活跃 A", () => {
    const result = mountHook("A");
    fixture.handlers.ready?.(readyPayload(WORKSPACE_B, TASK_B));
    settleHook();

    // 先把 A 侧栏展开并保留自己的 browser tab，验证后续 B 事件不会触碰 A 的激活/折叠态。
    result.handleOpenBrowserTab();
    const afterOpenA = settleHook();
    const aStateBefore = afterOpenA.sidePaneState;
    const aMemoryBefore = readTaskSidePaneMemoryState(WORKSPACE_A).sidePaneState;
    expect(afterOpenA.isSidePaneCollapsed).toBe(false);
    expect(aStateBefore?.tabs).toHaveLength(1);
    expect(aStateBefore?.tabs[0]?.type).toBe("browser");

    fixture.handlers.operation?.(operationPayload(WORKSPACE_B, TASK_B));
    const afterOperation = settleHook();
    const bAfterOperation = readTaskSidePaneMemoryState(WORKSPACE_B).sidePaneState;
    const bOperationTab = bAfterOperation?.tabs[0];
    expect(bOperationTab).toMatchObject({
      type: "browser-use",
      tabId: "tab-1",
      workspaceKey: WORKSPACE_B,
      sessionId: TASK_B,
    });
    expect(bOperationTab?.type === "browser-use" ? bOperationTab.browserUseOperationUntil : undefined).toBeGreaterThan(
      Date.now(),
    );
    // A 的渲染状态/持久化记忆保持原样，不出现 B 的 browser-use 壳。
    expect(afterOperation.sidePaneState?.activeTabId).toBe(aStateBefore?.activeTabId);
    expect(afterOperation.sidePaneState?.tabs.some((tab) => tab.type === "browser-use")).toBe(false);
    expect(readTaskSidePaneMemoryState(WORKSPACE_A).sidePaneState).toEqual(aMemoryBefore);
    expect(afterOperation.isSidePaneCollapsed).toBe(false);

    // B 的 visibility 命中 B memory 现存 shell，但不得改变 A 的状态/焦点，也不得 debug 报无 shell。
    h.logger.debug.mockClear();
    fixture.handlers.visibility?.(visibilityPayload(WORKSPACE_B, TASK_B, true));
    const afterVisibility = settleHook();
    expect(h.logger.debug).not.toHaveBeenCalledWith(
      "[App] 忽略无现存 shell 的 browser-use visibility",
      expect.anything(),
    );
    expect(afterVisibility.sidePaneState?.activeTabId).toBe(aStateBefore?.activeTabId);
    expect(afterVisibility.sidePaneState?.tabs).toEqual(aStateBefore?.tabs);
    expect(readTaskSidePaneMemoryState(WORKSPACE_A).sidePaneState).toEqual(aMemoryBefore);
    expect(afterVisibility.isSidePaneCollapsed).toBe(false);
    // B 仍处于非活跃后台态：visibility 只记录 owner 选择，不激活非活跃 workspace 的 tab。
    const bAfterVisibility = readTaskSidePaneMemoryState(WORKSPACE_B).sidePaneState;
    expect(bAfterVisibility?.tabs).toHaveLength(1);
    expect(bAfterVisibility?.activeTabId).toBe("");
  });

  it("(c) 切到 B 后 tab 可见、可被激活，close 能从 B 移除且不残留", () => {
    mountHook("A");
    fixture.handlers.ready?.(readyPayload(WORKSPACE_B, TASK_B));
    fixture.handlers.operation?.(operationPayload(WORKSPACE_B, TASK_B));
    fixture.handlers.visibility?.(visibilityPayload(WORKSPACE_B, TASK_B, true));
    settleHook();

    // 用户在 A 时 A 的 memory 不应残留 B 的壳。
    expect(readTaskSidePaneMemoryState(WORKSPACE_A).sidePaneState).toBeNull();

    const switched = updateHookTo("B");
    expect(switched.sidePaneState?.tabs).toHaveLength(1);
    const visibleInB = getVisibleSidePaneTabs(switched.sidePaneState?.tabs ?? [], {
      workspaceKey: WORKSPACE_B,
      ownerTaskId: TASK_B,
    });
    expect(visibleInB).toHaveLength(1);
    expect(visibleInB[0]).toMatchObject({
      id: "browser-use:tab-1",
      workspaceKey: WORKSPACE_B,
      sessionId: TASK_B,
    });
    expect(switched.sidePaneState?.activeTabId).toBe("browser-use:tab-1");
    expect(switched.isSidePaneCollapsed).toBe(false);

    // close 通知到达（活跃 workspace = B）：从 B 移除并收敛为 null/收起。
    fixture.handlers.closeTab?.(closePayload(WORKSPACE_B, TASK_B));
    const afterClose = settleHook();
    expect(afterClose.sidePaneState).toBeNull();
    expect(afterClose.isSidePaneCollapsed).toBe(true);
    expect(readTaskSidePaneMemoryState(WORKSPACE_B).sidePaneState).toBeNull();
    expect(readTaskSidePaneMemoryState(WORKSPACE_A).sidePaneState).toBeNull();
  });

  it("(c2) 停留在 A 时收到 B 的 close：也能按 workspaceKey 从 B memory 清除（无幽灵 tab）", () => {
    const result = mountHook("A");
    fixture.handlers.ready?.(readyPayload(WORKSPACE_B, TASK_B));
    settleHook();
    expect(readTaskSidePaneMemoryState(WORKSPACE_B).sidePaneState?.tabs).toHaveLength(1);

    fixture.handlers.closeTab?.(closePayload(WORKSPACE_B, TASK_B));
    const after = settleHook();
    expect(readTaskSidePaneMemoryState(WORKSPACE_B).sidePaneState).toBeNull();
    expect(after.sidePaneState).toBe(result.sidePaneState);
    expect(readTaskSidePaneMemoryState(WORKSPACE_A).sidePaneState).toBeNull();

    // 切到 B 也不会出现幽灵 tab。
    const switched = updateHookTo("B");
    expect(switched.sidePaneState).toBeNull();
    expect(switched.isSidePaneCollapsed).toBe(true);
  });

  it("(d) 活跃 workspace 收到自己的 ready/visibility 时原有展开、激活、折叠行为不退化", () => {
    const result = mountHook("A");
    expect(result.isSidePaneCollapsed).toBe(true);

    fixture.handlers.ready?.(readyPayload(WORKSPACE_A, TASK_A, "tab-a"));
    const afterReady = settleHook();
    expect(afterReady.sidePaneState?.activeTabId).toBe("browser-use:tab-a");
    expect(
      getVisibleSidePaneTabs(afterReady.sidePaneState?.tabs ?? [], {
        workspaceKey: WORKSPACE_A,
        ownerTaskId: TASK_A,
      }),
    ).toHaveLength(1);
    expect(afterReady.isSidePaneCollapsed).toBe(false);
    expect(readTaskSidePaneMemoryState(WORKSPACE_A).sidePaneState?.activeTabId).toBe(
      "browser-use:tab-a",
    );
    expect(getSidePaneCollapsedPreference(readTaskSidePaneMemoryState(WORKSPACE_A), TASK_A)).toBe(
      false,
    );
    expect(readTaskSidePaneMemoryState(WORKSPACE_B).sidePaneState).toBeNull();

    // 同一活跃 owner 的 visibility=true 同样保持展示并激活目标 tab。
    fixture.handlers.visibility?.(visibilityPayload(WORKSPACE_A, TASK_A, true, "tab-a"));
    const afterVisibility = settleHook();
    expect(afterVisibility.sidePaneState?.activeTabId).toBe("browser-use:tab-a");
    expect(afterVisibility.isSidePaneCollapsed).toBe(false);

    // 原 hidden 语义保留：匹配当前活跃 tab 的 visibility=false 收起侧栏。
    fixture.handlers.visibility?.(visibilityPayload(WORKSPACE_A, TASK_A, false, "tab-a"));
    const afterHide = settleHook();
    expect(afterHide.isSidePaneCollapsed).toBe(true);
  });

  it("(d2) 活跃 workspace 内非当前 owner 的 ready/visibility 只后台挂载，不抢当前 owner 焦点", () => {
    const result = mountHook("A");
    fixture.handlers.ready?.(readyPayload(WORKSPACE_A, "task-other", "tab-other"));
    const afterReady = settleHook();
    expect(afterReady.isSidePaneCollapsed).toBe(true);
    expect(afterReady.sidePaneState?.activeTabId).toBe("");
    expect(readTaskSidePaneMemoryState(WORKSPACE_A).sidePaneState?.tabs).toHaveLength(1);

    fixture.handlers.visibility?.(visibilityPayload(WORKSPACE_A, "task-other", true, "tab-other"));
    const afterVisibility = settleHook();
    expect(afterVisibility.isSidePaneCollapsed).toBe(true);
    expect(afterVisibility.sidePaneState?.activeTabId).toBe("");
    expect(result.isSidePaneCollapsed).toBe(true);
  });
});

describe("M-7 onBrowserViewState 实时权威状态路由与不抢焦点", () => {
  it("(a) 非活跃 owner 收到 state（activate:false/true）只更新 viewState，不展开/不抢焦点、不写 restoreUrl", () => {
    mountHook("A");
    fixture.handlers.ready?.(readyPayload(WORKSPACE_A, "task-other", "tab-other"));
    const afterReady = settleHook();
    expect(afterReady.isSidePaneCollapsed).toBe(true);
    expect(afterReady.sidePaneState?.activeTabId).toBe("");

    h.logger.info.mockReset();
    fixture.handlers.state?.(
      statePayload(WORKSPACE_A, "task-other", {
        tabId: "tab-other",
        url: "https://example.com/agent-b",
        title: "Agent B",
        loading: true,
        canGoBack: true,
        canGoForward: false,
        activate: false,
      }),
    );
    const afterLoading = settleHook();
    expect(afterLoading.isSidePaneCollapsed).toBe(true);
    expect(afterLoading.sidePaneState?.activeTabId).toBe("");
    expect(h.logger.info).not.toHaveBeenCalled();
    const loadingTab = afterLoading.sidePaneState?.tabs.find((tab) => tab.id === "browser-use:tab-other");
    if (loadingTab?.type !== "browser-use") throw new Error("expected browser-use tab");
    expect(loadingTab.viewState).toEqual({
      url: "https://example.com/agent-b",
      title: "Agent B",
      loading: true,
      canGoBack: true,
      canGoForward: false,
    });
    expect(loadingTab.title).toBe("Agent B");
    expect(loadingTab.restoreUrl).toBeUndefined();

    fixture.handlers.state?.(
      statePayload(WORKSPACE_A, "task-other", {
        tabId: "tab-other",
        url: "https://example.com/agent-b",
        title: "Agent B Done",
        loading: false,
        canGoBack: true,
        canGoForward: true,
        activate: true,
      }),
    );
    const afterDone = settleHook();
    expect(afterDone.isSidePaneCollapsed).toBe(true);
    expect(afterDone.sidePaneState?.activeTabId).toBe("");
    const doneTab = afterDone.sidePaneState?.tabs.find((tab) => tab.id === "browser-use:tab-other");
    if (doneTab?.type !== "browser-use") throw new Error("expected browser-use tab");
    expect(doneTab.viewState).toEqual({
      url: "https://example.com/agent-b",
      title: "Agent B Done",
      loading: false,
      canGoBack: true,
      canGoForward: true,
    });
    expect(doneTab.restoreUrl).toBeUndefined();
  });

  it("(b) 活跃 workspace 的多个 session/tab 严格按 scope/session/tabId/browser identity 命中，不串写", () => {
    mountHook("A");
    fixture.handlers.ready?.(readyPayload(WORKSPACE_A, TASK_A, "tab-a"));
    fixture.handlers.ready?.(readyPayload(WORKSPACE_A, "task-other", "tab-other"));
    const before = settleHook();
    const activeBefore = before.sidePaneState?.activeTabId;
    expect(activeBefore).toBe("browser-use:tab-a");

    fixture.handlers.state?.(
      statePayload(WORKSPACE_A, "task-other", {
        tabId: "tab-other",
        url: "https://example.com/other",
        title: "Other",
        loading: false,
      }),
    );
    const afterOther = settleHook();
    expect(afterOther.sidePaneState?.activeTabId).toBe(activeBefore);
    const tabA = afterOther.sidePaneState?.tabs.find((tab) => tab.id === "browser-use:tab-a");
    const tabOther = afterOther.sidePaneState?.tabs.find((tab) => tab.id === "browser-use:tab-other");
    if (tabA?.type !== "browser-use" || tabOther?.type !== "browser-use") {
      throw new Error("expected browser-use tabs");
    }
    expect(tabA.viewState).toBeUndefined();
    expect(tabA.title).toBeUndefined();
    expect(tabOther.viewState).toEqual({
      url: "https://example.com/other",
      title: "Other",
      loading: false,
      canGoBack: true,
      canGoForward: false,
    });

    // session 不匹配的 state 不得写入 A 的 shell，也不得更新 tab-a。
    fixture.handlers.state?.(
      statePayload(WORKSPACE_A, "task-wrong", {
        tabId: "tab-a",
        url: "https://evil.example/wrong-session",
        title: "Wrong",
        loading: false,
      }),
    );
    // browserGeneration / browserId 不匹配的 state 同样忽略。
    fixture.handlers.state?.(
      statePayload(WORKSPACE_A, TASK_A, {
        tabId: "tab-a",
        browserGeneration: 2,
        url: "https://evil.example/wrong-generation",
        loading: false,
      }),
    );
    fixture.handlers.state?.(
      statePayload(WORKSPACE_A, TASK_A, {
        tabId: "tab-a",
        browserId: "iab:wrong",
        url: "https://evil.example/wrong-browser",
        loading: false,
      }),
    );
    const afterWrong = settleHook();
    const tabAAfter = afterWrong.sidePaneState?.tabs.find((tab) => tab.id === "browser-use:tab-a");
    if (tabAAfter?.type !== "browser-use") throw new Error("expected browser-use tab");
    expect(tabAAfter.viewState).toBeUndefined();
    expect(tabAAfter.title).toBeUndefined();
  });

  it("(c) 非活跃 workspace 的 state 只写目标 memory，不影响活跃 A；未知 tab 不重建 shell", () => {
    const result = mountHook("A");
    fixture.handlers.ready?.(readyPayload(WORKSPACE_B, TASK_B));
    settleHook();
    // 活跃 A 自己的 browser tab 与状态快照。
    result.handleOpenBrowserTab();
    const afterOpenA = settleHook();
    const aStateBefore = afterOpenA.sidePaneState;
    const aMemoryBefore = readTaskSidePaneMemoryState(WORKSPACE_A).sidePaneState;

    fixture.handlers.state?.(
      statePayload(WORKSPACE_B, TASK_B, {
        url: "https://example.com/b-agent",
        title: "B Agent",
        loading: false,
        canGoBack: false,
        canGoForward: true,
      }),
    );
    const afterState = settleHook();
    expect(afterState.sidePaneState?.activeTabId).toBe(aStateBefore?.activeTabId);
    expect(afterState.sidePaneState?.tabs).toEqual(aStateBefore?.tabs);
    expect(readTaskSidePaneMemoryState(WORKSPACE_A).sidePaneState).toEqual(aMemoryBefore);
    expect(afterState.isSidePaneCollapsed).toBe(false);
    const bTab = readTaskSidePaneMemoryState(WORKSPACE_B).sidePaneState?.tabs[0];
    if (bTab?.type !== "browser-use") throw new Error("expected browser-use tab in B");
    expect(bTab.viewState).toEqual({
      url: "https://example.com/b-agent",
      title: "B Agent",
      loading: false,
      canGoBack: false,
      canGoForward: true,
    });
    expect(bTab.restoreUrl).toBeUndefined();
    // 非活跃 workspace 的 state 仍不得激活 B 的 tab。
    expect(readTaskSidePaneMemoryState(WORKSPACE_B).sidePaneState?.activeTabId).toBe("");

    // 未知 tab 的 state 不得在活跃或非活跃 workspace 重建 shell。
    fixture.handlers.state?.(
      statePayload(WORKSPACE_A, TASK_A, {
        tabId: "tab-missing",
        url: "https://example.com/ghost",
      }),
    );
    fixture.handlers.state?.(
      statePayload(WORKSPACE_B, TASK_B, {
        tabId: "tab-ghost-b",
        url: "https://example.com/ghost-b",
      }),
    );
    const afterGhost = settleHook();
    expect(afterGhost.sidePaneState?.tabs).toEqual(aStateBefore?.tabs);
    expect(readTaskSidePaneMemoryState(WORKSPACE_B).sidePaneState?.tabs).toHaveLength(1);
    expect(readTaskSidePaneMemoryState(WORKSPACE_A).sidePaneState?.tabs).toEqual(
      aMemoryBefore?.tabs,
    );
  });

  it("(d) ready 初始 viewState 来自 ready 载荷，后续 state 只覆盖 viewState/title 而不改 restoreUrl", () => {
    mountHook("A");
    fixture.handlers.ready?.({
      ...readyPayload(WORKSPACE_A, TASK_A, "tab-a"),
      url: "https://example.com/start",
      title: "Start",
      loading: true,
    });
    const afterReady = settleHook();
    const readyTab = afterReady.sidePaneState?.tabs.find((tab) => tab.id === "browser-use:tab-a");
    if (readyTab?.type !== "browser-use") throw new Error("expected browser-use tab");
    expect(readyTab.restoreUrl).toBe("https://example.com/start");
    expect(readyTab.viewState).toEqual({
      url: "https://example.com/start",
      title: "Start",
      loading: true,
      canGoBack: false,
      canGoForward: false,
    });
    expect(afterReady.sidePaneState?.activeTabId).toBe("browser-use:tab-a");

    fixture.handlers.state?.(
      statePayload(WORKSPACE_A, TASK_A, {
        tabId: "tab-a",
        url: "https://example.com/next",
        title: "Next",
        loading: false,
        canGoBack: true,
        canGoForward: false,
      }),
    );
    const afterState = settleHook();
    const stateTab = afterState.sidePaneState?.tabs.find((tab) => tab.id === "browser-use:tab-a");
    if (stateTab?.type !== "browser-use") throw new Error("expected browser-use tab");
    expect(stateTab.restoreUrl).toBe("https://example.com/start");
    expect(stateTab.viewState).toEqual({
      url: "https://example.com/next",
      title: "Next",
      loading: false,
      canGoBack: true,
      canGoForward: false,
    });
    expect(stateTab.title).toBe("Next");
    expect(afterState.sidePaneState?.activeTabId).toBe("browser-use:tab-a");
  });
});
