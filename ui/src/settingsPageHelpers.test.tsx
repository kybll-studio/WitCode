import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { AppSettings } from "@witcode/shared";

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
      return [slot.value, setState];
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

  const formatMessage = vi.fn(
    (descriptor: { id: string }, values?: Record<string, string | number>) => {
      if (!values || Object.keys(values).length === 0) return descriptor.id;
      const parts = Object.entries(values)
        .map(([key, value]) => key + "=" + String(value))
        .join(",");
      return descriptor.id + "(" + parts + ")";
    },
  );

  const ui = {
    Select: (props: Record<string, unknown>) => ({ type: "select", props }),
    SelectContent: (props: Record<string, unknown>) => ({ type: "select-content", props }),
    SelectItem: (props: Record<string, unknown>) => ({ type: "select-item", props }),
    SelectTrigger: (props: Record<string, unknown>) => ({ type: "select-trigger", props }),
    SelectValue: (props: Record<string, unknown>) => ({ type: "select-value", props }),
    Switch: (props: Record<string, unknown>) => ({ type: "switch", props }),
    Input: (props: Record<string, unknown>) => ({ type: "input", props }),
    Button: (props: Record<string, unknown>) => ({ type: "button", props }),
    Checkbox: (props: Record<string, unknown>) => ({ type: "checkbox", props }),
    SettingsGroupCard: (props: Record<string, unknown>) => ({ type: "settings-group", props }),
    SettingsRow: (props: Record<string, unknown>) => ({ type: "settings-row", props }),
    nullComponent: () => null,
  };

  return {
    hook,
    formatMessage,
    intl: { formatMessage },
    ui,
    platform: {},
    toast: vi.fn(),
    logger: { warn: vi.fn(), error: vi.fn(), info: vi.fn() },
    Component: null as null | ((props: Record<string, unknown>) => unknown),
    props: {} as Record<string, any>,
  };
});

vi.mock("react", () => ({
  useState: (initial: unknown) => h.hook.useState(initial),
  useRef: (initial: unknown) => h.hook.useRef(initial),
  useMemo: (factory: () => unknown, deps?: unknown[]) => h.hook.useMemo(factory, deps),
  useCallback: (fn: unknown, deps?: unknown[]) => h.hook.useCallback(fn, deps),
  useEffect: (fn: () => unknown, deps?: unknown[]) => h.hook.useEffect(fn, deps),
}));

vi.mock("react/jsx-runtime", () => ({
  jsx: (type: unknown, props: Record<string, unknown> | null) => ({ type, props: props ?? {} }),
  jsxs: (type: unknown, props: Record<string, unknown> | null) => ({ type, props: props ?? {} }),
  Fragment: "Fragment",
}));

vi.mock("react/jsx-dev-runtime", () => ({
  jsxDEV: (type: unknown, props: Record<string, unknown> | null) => ({ type, props: props ?? {} }),
  Fragment: "Fragment",
}));

vi.mock("@/components/ui/select.js", () => ({
  Select: h.ui.Select,
  SelectContent: h.ui.SelectContent,
  SelectItem: h.ui.SelectItem,
  SelectTrigger: h.ui.SelectTrigger,
  SelectValue: h.ui.SelectValue,
}));
vi.mock("@/components/ui/switch.js", () => ({ Switch: h.ui.Switch }));
vi.mock("@/components/ui/input.js", () => ({ Input: h.ui.Input }));
vi.mock("@/components/ui/button.js", () => ({ Button: h.ui.Button }));
vi.mock("@/components/ui/checkbox.js", () => ({ Checkbox: h.ui.Checkbox }));
vi.mock("@/components/ui/toast.js", () => ({ toast: h.toast }));
vi.mock("@/settings/SettingsPageParts.js", () => ({
  SettingsGroupCard: h.ui.SettingsGroupCard,
  SettingsRow: h.ui.SettingsRow,
}));
vi.mock("@/settings/DataBaseDirControl.js", () => ({ DataBaseDirControl: h.ui.nullComponent }));
vi.mock("@/settings/ProactiveSuggestionsSetting.js", () => ({
  ProactiveSuggestionsSetting: h.ui.nullComponent,
}));
vi.mock("@/settings/PluginAutoRecommendationSetting.js", () => ({
  PluginAutoRecommendationSetting: h.ui.nullComponent,
}));
vi.mock("@/settings/DynamicWorkflowModeSetting.js", () => ({
  DynamicWorkflowModeSetting: h.ui.nullComponent,
}));
vi.mock("@/i18n/IntlProvider.js", () => ({
  useWitCodeIntl: () => ({ intl: h.intl, locale: "en-US" }),
}));
vi.mock("@/hooks/useServices.js", () => ({ useOptionalServices: () => null }));
vi.mock("@/hooks/usePlatform.js", () => ({ usePlatform: () => h.platform }));
vi.mock("@/logger.js", () => ({ logger: h.logger }));

import {
  AgentBehaviorSectionContent,
  confirmSettingsSectionLeave,
  GeneralSectionContent,
  guardSettingsSectionNavigation,
  resolveLocalHostGeneralSettingFields,
  UsageStatusBarSetting,
  type SettingsLeaveConfirmationOptions,
} from "./settingsPageHelpers.js";

type TestElement = { type: string; props: Record<string, any> };

function isElement(value: unknown): value is { type: unknown; props?: Record<string, unknown> } {
  return Boolean(value) && typeof value === "object" && "type" in (value as object);
}

function renderDeep(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(renderDeep);
  if (!isElement(value)) return value;
  if (typeof value.type === "function") {
    return renderDeep((value.type as (props: Record<string, unknown>) => unknown)(value.props ?? {}));
  }
  const props: Record<string, unknown> = {};
  for (const [key, propValue] of Object.entries(value.props ?? {})) {
    props[key] = renderDeep(propValue);
  }
  return { type: String(value.type), props };
}

function collectElements(node: unknown, out: TestElement[] = []): TestElement[] {
  if (Array.isArray(node)) {
    for (const item of node) collectElements(item, out);
    return out;
  }
  if (!isElement(node)) return out;
  const element: TestElement = { type: String(node.type), props: node.props ?? {} };
  out.push(element);
  for (const [key, propValue] of Object.entries(element.props)) {
    if (key === "children") continue;
    if (isElement(propValue) || Array.isArray(propValue)) collectElements(propValue, out);
  }
  collectElements(element.props.children, out);
  return out;
}

function textOf(node: unknown): string {
  if (typeof node === "string" || typeof node === "number") return String(node);
  if (Array.isArray(node)) return node.map(textOf).join("");
  if (!isElement(node)) return "";
  return textOf(node.props?.children);
}

function paragraphByText(tree: unknown, text: string): TestElement | undefined {
  return collectElements(tree).find(
    (element) => element.type === "p" && textOf(element.props.children) === text,
  );
}

function mount(component: (props: any) => unknown, props: Record<string, any>) {
  h.Component = component;
  h.props = props;
}

function renderOnce(): unknown {
  h.hook.begin();
  if (!h.Component) throw new Error("no component mounted");
  const tree = h.Component(h.props);
  const rendered = renderDeep(tree);
  const pending = h.hook.pending.splice(0);
  for (const effect of pending) {
    if (effect.slot.cleanup) effect.slot.cleanup();
    const cleanup = effect.fn();
    effect.slot.cleanup = typeof cleanup === "function" ? (cleanup as () => void) : null;
    effect.slot.deps = effect.deps;
  }
  return rendered;
}

async function settle(): Promise<unknown> {
  let tree = renderOnce();
  for (let pass = 0; pass < 40; pass += 1) {
    await new Promise((resolve) => setTimeout(resolve, 0));
    if (h.hook.dirty) {
      h.hook.dirty = false;
      tree = renderOnce();
      continue;
    }
    return tree;
  }
  return tree;
}

function byTestId(tree: unknown, testId: string): TestElement | undefined {
  return collectElements(tree).find((element) => element.props["data-testid"] === testId);
}

function rowBySearchId(tree: unknown, searchId: string): TestElement | undefined {
  return collectElements(tree).find(
    (element) => element.type === "settings-row" && element.props.searchId === searchId,
  );
}

function feedbackByRole(tree: unknown, role: "alert" | "status"): TestElement | undefined {
  return collectElements(tree).find(
    (element) => element.type === "p" && element.props.role === role,
  );
}

/** 通用设置页有多个 Select（语言、终端 shell 等），按触发器 testid 定位搜索聚合的代理模式。 */
function aggregateProxyModeSelect(tree: unknown): TestElement | undefined {
  return collectElements(tree).find(
    (element) =>
      element.type === "select" &&
      collectElements(element.props.children).some(
        (child) => child.props["data-testid"] === "settings-web-search-aggregate-proxy-mode",
      ),
  );
}

function makeGeneralProps(overrides: Record<string, any> = {}): Record<string, any> {
  return {
    localePreference: "system",
    setLocalePreference: () => {},
    notificationEnabled: false,
    notificationSoundEnabled: false,
    setNotificationEnabled: () => {},
    setNotificationSoundEnabled: () => {},
    closeToTrayOnWindows: false,
    keepAwakeWhileRunning: false,
    mobilePushEnabled: true,
    desktopChromiumHardwareAccelerationEnabled: true,
    receivePreviewUpdates: false,
    autoDownloadAndInstallUpdates: false,
    dataBaseDir: "",
    terminalInheritSystemProfile: true,
    terminalFontFamily: "",
    defaultHomeDir: "",
    isDesktop: true,
    isWindowsDesktop: true,
    desktopCloseToTray: { disabled: false, unavailable: false, gnomeLikeHint: false },
    onDataBaseDirChange: async () => {},
    onSelectDataBaseDir: async () => null,
    onCloseToTrayOnWindowsChange: async () => {},
    onAutoDownloadAndInstallUpdatesChange: async () => {},
    onOpenOnboardingDialog: () => {},
    onTerminalInheritSystemProfileChange: async () => {},
    onTerminalFontFamilyChange: async () => {},
    onDraftDirtyChange: vi.fn(),
    httpProxy: "",
    httpProxyNoProxy: "",
    httpProxyCaCertPath: "",
    webSearchEndpoint: "",
    webSearchAggregateEnabled: true,
    webSearchAggregateTimeoutMs: 15000,
    webSearchAggregateProxyMode: "auto",
    webSearchAggregateProxyUrl: "",
    webSearchAggregateEngines: ["baidu", "bing", "so", "sogou", "github"],
    onHttpProxyChange: async () => {},
    onHttpProxyNoProxyChange: async () => {},
    onHttpProxyCaCertPathChange: async () => {},
    onWebSearchEndpointChange: async () => {},
    onWebSearchAggregateEnabledChange: async () => {},
    onWebSearchAggregateTimeoutMsChange: async () => {},
    onWebSearchAggregateProxyModeChange: async () => {},
    onWebSearchAggregateProxyUrlChange: async () => {},
    onWebSearchAggregateEnginesChange: async () => {},
    ...overrides,
  };
}

function makeAgentProps(overrides: Record<string, any> = {}): Record<string, any> {
  return {
    toolSearchMode: "off",
    nativeSearchEnhancementsEnabled: true,
    totalTokensReminderEnabled: false,
    agentAlwaysBackgroundEnabled: true,
    messageStreamShowReasoning: true,
    messageStreamShowTodos: false,
    witcodeInteractionBehavior: "queue",
    askUserQuestionAutoResolutionEnabled: true,
    modelIoFullRetentionEnabled: false,
    onToolSearchModeChange: async () => {},
    onNativeSearchEnhancementsEnabledChange: async () => {},
    onTotalTokensReminderEnabledChange: async () => {},
    onAgentAlwaysBackgroundEnabledChange: async () => {},
    onMessageStreamShowReasoningChange: async () => {},
    onMessageStreamShowTodosChange: async () => {},
    onWitCodeInteractionBehaviorChange: async () => {},
    onAskUserQuestionAutoResolutionEnabledChange: async () => {},
    onModelIoFullRetentionEnabledChange: async () => {},
    replyLanguage: "",
    ...overrides,
  };
}

function mountGeneral(overrides: Record<string, any> = {}) {
  mount(GeneralSectionContent, makeGeneralProps(overrides));
}

function mountAgent(overrides: Record<string, any> = {}) {
  mount(AgentBehaviorSectionContent, makeAgentProps(overrides));
}

beforeEach(() => {
  h.hook.reset();
  h.Component = null;
  h.props = {};
  h.formatMessage.mockClear();
  h.toast.mockReset();
  h.logger.warn.mockReset();
  h.logger.error.mockReset();
  h.logger.info.mockReset();
});

afterEach(() => {
  h.hook.unmount();
});

describe("settings honesty: fake switches stay disabled with explicit reasons", () => {
  it("disables desktop/mobile fake switches and exposes no save handler", async () => {
    mountGeneral();
    const tree = await settle();

    const mobileRow = rowBySearchId(tree, "settings.mobilePush");
    expect(mobileRow?.props.description).toBe("settings.mobilePushUnavailable");
    const mobileSwitch = mobileRow?.props.control;
    expect(mobileSwitch?.type).toBe("switch");
    expect(mobileSwitch?.props.checked).toBe(true);
    expect(mobileSwitch?.props.disabled).toBe(true);
    expect(mobileSwitch?.props.onCheckedChange).toBeUndefined();

    const hardwareRow = rowBySearchId(tree, "settings.desktopChromiumHardwareAcceleration");
    expect(hardwareRow?.props.description).toBe(
      "settings.desktopChromiumHardwareAccelerationUnavailable",
    );
    const hardwareSwitch = hardwareRow?.props.control;
    expect(hardwareSwitch?.type).toBe("switch");
    expect(hardwareSwitch?.props.checked).toBe(true);
    expect(hardwareSwitch?.props.disabled).toBe(true);
    expect(hardwareSwitch?.props.onCheckedChange).toBeUndefined();

    const previewRow = rowBySearchId(tree, "settings.receivePreviewUpdates");
    expect(previewRow?.props.description).toBe("settings.receivePreviewUpdatesUnavailable");
    const previewSwitch = previewRow?.props.control;
    expect(previewSwitch?.type).toBe("switch");
    expect(previewSwitch?.props.checked).toBe(false);
    expect(previewSwitch?.props.disabled).toBe(true);
    expect(previewSwitch?.props.onCheckedChange).toBeUndefined();
  });

  });

describe("Agent Behavior settings are wired to the host", () => {
  it("wires tool search, native search, token reminder and background controls", async () => {
    const onToolSearchModeChange = vi.fn(async (_mode: string) => {});
    const onNativeSearchEnhancementsEnabledChange = vi.fn(async (_enabled: boolean) => {});
    const onTotalTokensReminderEnabledChange = vi.fn(async (_enabled: boolean) => {});
    const onAgentAlwaysBackgroundEnabledChange = vi.fn(async (_enabled: boolean) => {});

    mountAgent({
      toolSearchMode: "auto",
      onToolSearchModeChange,
      onNativeSearchEnhancementsEnabledChange,
      onTotalTokensReminderEnabledChange,
      onAgentAlwaysBackgroundEnabledChange,
    });
    const tree = await settle();

    const toolSearchRow = rowBySearchId(tree, "settings.toolSearch");
    expect(toolSearchRow?.props.description).toBe("settings.toolSearchDescription");
    const toolSearchSelect = toolSearchRow?.props.control;
    expect(toolSearchSelect?.type).toBe("select");
    expect(toolSearchSelect?.props.disabled).toBeUndefined();
    expect(toolSearchSelect?.props.value).toBe("auto");
    expect(toolSearchSelect?.props.onValueChange).toEqual(expect.any(Function));
    toolSearchSelect?.props.onValueChange("local");
    expect(onToolSearchModeChange).toHaveBeenCalledWith("local");

    const nativeRow = rowBySearchId(tree, "settings.nativeSearchEnhancements");
    expect(nativeRow?.props.description).toBe("settings.nativeSearchEnhancementsDescription");
    expect(nativeRow?.props.control?.type).toBe("switch");
    expect(nativeRow?.props.control?.props.checked).toBe(true);
    expect(nativeRow?.props.control?.props.disabled).toBeUndefined();
    expect(nativeRow?.props.control?.props.onCheckedChange).toEqual(expect.any(Function));
    nativeRow?.props.control?.props.onCheckedChange(false);
    expect(onNativeSearchEnhancementsEnabledChange).toHaveBeenCalledWith(false);

    const reminderRow = rowBySearchId(tree, "settings.totalTokensReminder");
    expect(reminderRow?.props.description).toBe("settings.totalTokensReminderDescription");
    expect(reminderRow?.props.control?.type).toBe("switch");
    expect(reminderRow?.props.control?.props.checked).toBe(false);
    expect(reminderRow?.props.control?.props.disabled).toBeUndefined();
    expect(reminderRow?.props.control?.props.onCheckedChange).toEqual(expect.any(Function));
    reminderRow?.props.control?.props.onCheckedChange(true);
    expect(onTotalTokensReminderEnabledChange).toHaveBeenCalledWith(true);

    const backgroundRow = rowBySearchId(tree, "settings.agentAlwaysBackground");
    expect(backgroundRow?.props.description).toBe("settings.agentAlwaysBackgroundDescription");
    expect(backgroundRow?.props.control?.type).toBe("switch");
    expect(backgroundRow?.props.control?.props.checked).toBe(true);
    expect(backgroundRow?.props.control?.props.disabled).toBeUndefined();
    expect(backgroundRow?.props.control?.props.onCheckedChange).toEqual(expect.any(Function));
    backgroundRow?.props.control?.props.onCheckedChange(false);
    expect(onAgentAlwaysBackgroundEnabledChange).toHaveBeenCalledWith(false);
  });

  it("shows the experimental notice for auto/local tool search only", async () => {
    mountAgent({ toolSearchMode: "auto" });
    let tree = await settle();
    expect(paragraphByText(tree, "settings.toolSearchExperimentalNotice")).toBeTruthy();

    mountAgent({ toolSearchMode: "local" });
    tree = await settle();
    expect(paragraphByText(tree, "settings.toolSearchExperimentalNotice")).toBeTruthy();

    mountAgent({ toolSearchMode: "off" });
    tree = await settle();
    expect(paragraphByText(tree, "settings.toolSearchExperimentalNotice")).toBeUndefined();
  });
});

describe("usage status bar setting", () => {
  const display = {
    speed: true,
    context: false,
    session: true,
    errors: false,
    today: true,
  };

  it("renders an appearance switch wired to the local preference", () => {
    const onEnabledChange = vi.fn();
    mount(UsageStatusBarSetting, { enabled: true, onEnabledChange });
    const tree = renderOnce();

    const row = rowBySearchId(tree, "settings.usageStatusBar");
    expect(row).toBeDefined();
    expect(row?.props.label).toBe("settings.usageStatusBar");
    expect(row?.props.description).toBe("settings.usageStatusBarDescription");

    const toggle = collectElements(tree).find((element) => element.type === "switch");
    expect(toggle?.props.checked).toBe(true);
    expect(toggle?.props["aria-label"]).toBe("settings.usageStatusBar");

    (toggle?.props.onCheckedChange as (checked: boolean) => void)(false);
    expect(onEnabledChange).toHaveBeenCalledWith(false);
  });

  it("renders five independent display checkboxes wired to onDisplayChange", () => {
    const onDisplayChange = vi.fn();
    mount(UsageStatusBarSetting, { enabled: true, onEnabledChange: vi.fn(), display, onDisplayChange });
    const tree = renderOnce();

    expect(
      collectElements(tree).some(
        (element) => textOf(element.props.children) === "settings.usageStatusBarItems",
      ),
    ).toBe(true);

    const boxes = collectElements(tree).filter((element) => element.type === "checkbox");
    expect(boxes).toHaveLength(5);
    const labels = [
      "settings.usageStatusBar.showSpeed",
      "settings.usageStatusBar.showContext",
      "settings.usageStatusBar.showSession",
      "settings.usageStatusBar.showErrors",
      "settings.usageStatusBar.showToday",
    ];
    expect(boxes.map((box) => box.props["aria-label"])).toEqual(labels);
    expect(boxes.map((box) => box.props.checked)).toEqual([true, false, true, false, true]);

    (boxes[1].props.onCheckedChange as (checked: boolean) => void)(true);
    expect(onDisplayChange).toHaveBeenLastCalledWith({
      speed: true,
      context: true,
      session: true,
      errors: false,
      today: true,
    });

    (boxes[0].props.onCheckedChange as (checked: boolean) => void)(false);
    expect(onDisplayChange).toHaveBeenLastCalledWith({
      speed: false,
      context: false,
      session: true,
      errors: false,
      today: true,
    });
  });

  it("commits valid, empty and rejected context window values", async () => {
    const onContextWindowChange = vi.fn();
    mount(UsageStatusBarSetting, {
      enabled: true,
      onEnabledChange: vi.fn(),
      contextWindow: null,
      onContextWindowChange,
    });
    let tree = renderOnce();
    let input = collectElements(tree).find((element) => element.type === "input");
    expect(input?.props["aria-label"]).toBe("settings.usageStatusBar.contextWindow");
    expect(input?.props.value).toBe("");
    expect(input?.props.placeholder).toBe("settings.usageStatusBar.contextWindowPlaceholder");

    // Empty stays auto and does not raise an error.
    (input?.props.onBlur as () => void)();
    expect(onContextWindowChange).toHaveBeenLastCalledWith(null);
    tree = renderOnce();
    expect(feedbackByRole(tree, "alert")).toBeUndefined();

    // Valid integer commits on blur.
    input = collectElements(tree).find((element) => element.type === "input");
    (input?.props.onChange as (event: unknown) => void)({ currentTarget: { value: "128000" } });
    tree = renderOnce();
    input = collectElements(tree).find((element) => element.type === "input");
    expect(input?.props.value).toBe("128000");
    (input?.props.onBlur as () => void)();
    expect(onContextWindowChange).toHaveBeenLastCalledWith(128_000);
    tree = renderOnce();
    expect(feedbackByRole(tree, "alert")).toBeUndefined();

    // Non-numeric input stays in the draft and shows an alert; nothing is saved.
    input = collectElements(tree).find((element) => element.type === "input");
    (input?.props.onChange as (event: unknown) => void)({ currentTarget: { value: "abc" } });
    tree = renderOnce();
    input = collectElements(tree).find((element) => element.type === "input");
    (input?.props.onBlur as () => void)();
    tree = renderOnce();
    expect(onContextWindowChange).toHaveBeenCalledTimes(2);
    expect(collectElements(tree).find((element) => element.type === "input")?.props.value).toBe("abc");
    expect(collectElements(tree).find((element) => element.type === "input")?.props["aria-invalid"]).toBe(true);
    expect(textOf(feedbackByRole(tree, "alert")?.props.children)).toBe(
      "settings.usageStatusBar.contextWindowInvalid",
    );

    // Typing clears the error; out-of-range values are rejected as well.
    input = collectElements(tree).find((element) => element.type === "input");
    (input?.props.onChange as (event: unknown) => void)({ currentTarget: { value: "500" } });
    tree = renderOnce();
    expect(feedbackByRole(tree, "alert")).toBeUndefined();
    input = collectElements(tree).find((element) => element.type === "input");
    (input?.props.onBlur as () => void)();
    tree = renderOnce();
    expect(onContextWindowChange).toHaveBeenCalledTimes(2);
    expect(feedbackByRole(tree, "alert")).toBeTruthy();

    // Escape restores the persisted value (auto = empty) and clears the alert.
    input = collectElements(tree).find((element) => element.type === "input");
    const preventDefault = vi.fn();
    (input?.props.onKeyDown as (event: unknown) => void)({
      key: "Escape",
      preventDefault,
      currentTarget: { blur: vi.fn() },
    });
    expect(preventDefault).toHaveBeenCalled();
    tree = renderOnce();
    expect(collectElements(tree).find((element) => element.type === "input")?.props.value).toBe("");
    expect(feedbackByRole(tree, "alert")).toBeUndefined();

    // Enter blurs (committing through onBlur) unless an IME is composing.
    input = collectElements(tree).find((element) => element.type === "input");
    const blur = vi.fn();
    (input?.props.onKeyDown as (event: unknown) => void)({
      key: "Enter",
      isComposing: true,
      currentTarget: { blur },
    });
    expect(blur).not.toHaveBeenCalled();
    (input?.props.onKeyDown as (event: unknown) => void)({
      key: "Enter",
      isComposing: false,
      currentTarget: { blur },
    });
    expect(blur).toHaveBeenCalledTimes(1);
  });

  it("shows a persisted context window and resets the draft through clearing", async () => {
    const onContextWindowChange = vi.fn();
    mount(UsageStatusBarSetting, {
      enabled: true,
      onEnabledChange: vi.fn(),
      contextWindow: 200_000,
      onContextWindowChange,
    });
    let tree = renderOnce();
    let input = collectElements(tree).find((element) => element.type === "input");
    expect(input?.props.value).toBe("200000");

    (input?.props.onChange as (event: unknown) => void)({ currentTarget: { value: "  " } });
    tree = renderOnce();
    input = collectElements(tree).find((element) => element.type === "input");
    (input?.props.onBlur as () => void)();
    expect(onContextWindowChange).toHaveBeenLastCalledWith(null);
    tree = renderOnce();
    expect(collectElements(tree).find((element) => element.type === "input")?.props.value).toBe("");
    expect(feedbackByRole(tree, "alert")).toBeUndefined();
  });

  it("renders the language selector and normalizes chosen values", () => {
    const onLanguageChange = vi.fn();
    mount(UsageStatusBarSetting, {
      enabled: true,
      onEnabledChange: vi.fn(),
      language: "auto",
      onLanguageChange,
    });
    const tree = renderOnce();
    const select = collectElements(tree).find((element) => element.type === "select");
    expect(select?.props.value).toBe("auto");
    const trigger = collectElements(tree).find((element) => element.type === "select-trigger");
    expect(trigger?.props["aria-label"]).toBe("settings.usageStatusBar.language");
    const items = collectElements(tree).filter((element) => element.type === "select-item");
    expect(items.map((item) => item.props.value)).toEqual(["auto", "zh", "en"]);

    (select?.props.onValueChange as (value: string) => void)("zh");
    expect(onLanguageChange).toHaveBeenLastCalledWith("zh");
    (select?.props.onValueChange as (value: string) => void)("en");
    expect(onLanguageChange).toHaveBeenLastCalledWith("en");
    (select?.props.onValueChange as (value: string) => void)("bogus");
    expect(onLanguageChange).toHaveBeenLastCalledWith("auto");
  });
});

describe("WebSearch endpoint card validation, save feedback and hot-update hint", () => {
  it("blocks invalid URLs without saving, then saves a valid URL with the immediate saved hint", async () => {
    const save = vi.fn(async (value: string) => {
      h.props.webSearchEndpoint = value;
    });
    const dirtyChange = vi.fn();
    mountGeneral({
      webSearchEndpoint: "",
      onWebSearchEndpointChange: save,
      onDraftDirtyChange: dirtyChange,
    });
    let tree = await settle();

    expect(byTestId(tree, "settings-web-search-endpoint-input")?.props.value).toBe("");
    expect(byTestId(tree, "settings-web-search-endpoint-save")?.props.disabled).toBe(true);

    byTestId(tree, "settings-web-search-endpoint-input")?.props.onChange({
      currentTarget: { value: "not a url" },
    });
    tree = await settle();
    expect(byTestId(tree, "settings-web-search-endpoint-save")?.props.disabled).toBe(false);
    expect(byTestId(tree, "settings-general-unsaved-indicator")).toBeTruthy();
    expect(dirtyChange).toHaveBeenLastCalledWith(true);

    byTestId(tree, "settings-web-search-endpoint-save")?.props.onClick();
    tree = await settle();
    expect(save).not.toHaveBeenCalled();
    expect(textOf(feedbackByRole(tree, "alert")?.props.children)).toBe(
      "settings.webSearchEndpointError.invalidUrl",
    );
    expect(feedbackByRole(tree, "status")).toBeUndefined();

    byTestId(tree, "settings-web-search-endpoint-input")?.props.onChange({
      currentTarget: { value: "  https://search.example.com/api?type=web  " },
    });
    tree = await settle();
    expect(feedbackByRole(tree, "alert")).toBeUndefined();

    byTestId(tree, "settings-web-search-endpoint-save")?.props.onClick();
    tree = await settle();
    expect(save).toHaveBeenCalledTimes(1);
    expect(save).toHaveBeenCalledWith("https://search.example.com/api?type=web");
    expect(byTestId(tree, "settings-web-search-endpoint-input")?.props.value).toBe(
      "https://search.example.com/api?type=web",
    );
    expect(textOf(feedbackByRole(tree, "status")?.props.children)).toBe(
      "settings.settingsSavedHint",
    );
    expect(textOf(feedbackByRole(tree, "status")?.props.children)).not.toBe(
      "settings.settingsSavedRestartHint",
    );
    expect(h.toast).not.toHaveBeenCalled();
    expect(byTestId(tree, "settings-general-unsaved-indicator")).toBeUndefined();
    expect(byTestId(tree, "settings-web-search-endpoint-save")?.props.disabled).toBe(true);

    // A subsequent settings-changed snapshot refresh with the saved value must neither
    // revert the field nor incorrectly mark the draft dirty.
    h.props = { ...h.props, webSearchEndpoint: "https://search.example.com/api?type=web" };
    tree = await settle();
    expect(byTestId(tree, "settings-web-search-endpoint-input")?.props.value).toBe(
      "https://search.example.com/api?type=web",
    );
    expect(textOf(feedbackByRole(tree, "status")?.props.children)).toBe(
      "settings.settingsSavedHint",
    );
    expect(byTestId(tree, "settings-general-unsaved-indicator")).toBeUndefined();
    expect(byTestId(tree, "settings-web-search-endpoint-save")?.props.disabled).toBe(true);
  });

  it("reports save failures via toast and never shows the saved hint", async () => {
    const save = vi.fn(async () => {
      throw new Error("disk full");
    });
    mountGeneral({ webSearchEndpoint: "", onWebSearchEndpointChange: save });
    let tree = await settle();

    byTestId(tree, "settings-web-search-endpoint-input")?.props.onChange({
      currentTarget: { value: "https://search.example.com/api" },
    });
    tree = await settle();
    byTestId(tree, "settings-web-search-endpoint-save")?.props.onClick();
    tree = await settle();

    expect(save).toHaveBeenCalledTimes(1);
    expect(save).toHaveBeenCalledWith("https://search.example.com/api");
    expect(h.toast).toHaveBeenCalledTimes(1);
    expect(h.toast).toHaveBeenCalledWith("settings.settingsSaveFailed(error=disk full)");
    expect(h.logger.warn).toHaveBeenCalledTimes(1);
    expect(feedbackByRole(tree, "status")).toBeUndefined();
    expect(byTestId(tree, "settings-web-search-endpoint-input")?.props.value).toBe(
      "https://search.example.com/api",
    );
    expect(byTestId(tree, "settings-web-search-endpoint-save")?.props.disabled).toBe(false);
  });
});

describe("native search aggregation settings", () => {
  it("renders saved defaults: enabled, 15000ms, auto proxy, five default engines", async () => {
    mountGeneral();
    const tree = await settle();

    expect(byTestId(tree, "settings-web-search-aggregate-enabled")?.props.checked).toBe(true);
    expect(byTestId(tree, "settings-web-search-aggregate-timeout-input")?.props.value).toBe(
      "15000",
    );
    expect(aggregateProxyModeSelect(tree)?.props.value).toBe("auto");
    // 手动代理行始终渲染，自动模式下输入与保存均禁用。
    expect(byTestId(tree, "settings-web-search-aggregate-proxy-url-input")?.props.disabled).toBe(
      true,
    );
    expect(byTestId(tree, "settings-web-search-aggregate-proxy-url-save")?.props.disabled).toBe(
      true,
    );

    for (const engine of ["baidu", "bing", "so", "sogou", "github"]) {
      expect(
        byTestId(tree, `settings-web-search-aggregate-engine-${engine}`)?.props.checked,
      ).toBe(true);
    }
    for (const engine of ["google", "yahoo", "ddg"]) {
      expect(
        byTestId(tree, `settings-web-search-aggregate-engine-${engine}`)?.props.checked,
      ).toBe(false);
    }
    expect(byTestId(tree, "settings-web-search-aggregate-timeout-save")?.props.disabled).toBe(
      true,
    );
    expect(byTestId(tree, "settings-web-search-aggregate-engines-save")?.props.disabled).toBe(
      true,
    );
  });

  it("rejects non-integer and out-of-range timeouts, then saves the numeric payload", async () => {
    const save = vi.fn(async (timeoutMs: number) => {
      h.props.webSearchAggregateTimeoutMs = timeoutMs;
    });
    mountGeneral({ onWebSearchAggregateTimeoutMsChange: save });
    let tree = await settle();

    const input = () => byTestId(tree, "settings-web-search-aggregate-timeout-input");
    const saveButton = () => byTestId(tree, "settings-web-search-aggregate-timeout-save");

    input()?.props.onChange({ currentTarget: { value: "abc" } });
    tree = await settle();
    saveButton()?.props.onClick();
    tree = await settle();
    expect(save).not.toHaveBeenCalled();
    expect(textOf(feedbackByRole(tree, "alert")?.props.children)).toBe(
      "settings.webSearchAggregateTimeoutError.integer",
    );

    input()?.props.onChange({ currentTarget: { value: "999" } });
    tree = await settle();
    saveButton()?.props.onClick();
    tree = await settle();
    expect(save).not.toHaveBeenCalled();
    expect(textOf(feedbackByRole(tree, "alert")?.props.children)).toBe(
      "settings.webSearchAggregateTimeoutError.range",
    );

    input()?.props.onChange({ currentTarget: { value: " 30000 " } });
    tree = await settle();
    expect(feedbackByRole(tree, "alert")).toBeUndefined();
    expect(byTestId(tree, "settings-general-unsaved-indicator")).toBeTruthy();
    saveButton()?.props.onClick();
    tree = await settle();
    expect(save).toHaveBeenCalledTimes(1);
    expect(save).toHaveBeenCalledWith(30000);
    expect(byTestId(tree, "settings-web-search-aggregate-timeout-input")?.props.value).toBe(
      "30000",
    );
    expect(textOf(feedbackByRole(tree, "status")?.props.children)).toBe(
      "settings.webSearchAggregateSaved",
    );
    expect(byTestId(tree, "settings-general-unsaved-indicator")).toBeUndefined();
  });

  it("saves the enabled switch immediately and only shows the proxy URL in manual mode", async () => {
    const onEnabledChange = vi.fn(async (enabled: boolean) => {
      h.props.webSearchAggregateEnabled = enabled;
    });
    const onProxyModeChange = vi.fn(async (mode: string) => {
      h.props.webSearchAggregateProxyMode = mode;
    });
    mountGeneral({ onWebSearchAggregateEnabledChange: onEnabledChange, onWebSearchAggregateProxyModeChange: onProxyModeChange });
    let tree = await settle();

    byTestId(tree, "settings-web-search-aggregate-enabled")?.props.onCheckedChange(false);
    tree = await settle();
    expect(onEnabledChange).toHaveBeenCalledWith(false);
    expect(byTestId(tree, "settings-web-search-aggregate-enabled")?.props.checked).toBe(false);
    expect(rowBySearchId(tree, "settings.webSearchAggregate")?.props.description).toBe(
      "settings.webSearchAggregateDisabledHint",
    );

    const proxyModeSelect = () => aggregateProxyModeSelect(tree);
    proxyModeSelect()?.props.onValueChange("manual");
    tree = await settle();
    expect(onProxyModeChange).toHaveBeenCalledWith("manual");
    expect(byTestId(tree, "settings-web-search-aggregate-proxy-url-input")?.props.disabled).toBe(
      false,
    );

    proxyModeSelect()?.props.onValueChange("system");
    tree = await settle();
    expect(onProxyModeChange).toHaveBeenCalledTimes(1);
  });

  it("validates the manual proxy URL and saves the trimmed value", async () => {
    const save = vi.fn(async (proxyUrl: string) => {
      h.props.webSearchAggregateProxyUrl = proxyUrl;
    });
    mountGeneral({
      webSearchAggregateProxyMode: "manual",
      webSearchAggregateProxyUrl: "http://old-proxy:7890",
      onWebSearchAggregateProxyUrlChange: save,
    });
    let tree = await settle();

    const input = () => byTestId(tree, "settings-web-search-aggregate-proxy-url-input");
    const saveButton = () =>
      byTestId(tree, "settings-web-search-aggregate-proxy-url-save");

    expect(input()?.props.value).toBe("http://old-proxy:7890");
    input()?.props.onChange({ currentTarget: { value: "file:///etc/passwd" } });
    tree = await settle();
    saveButton()?.props.onClick();
    tree = await settle();
    expect(save).not.toHaveBeenCalled();
    expect(textOf(feedbackByRole(tree, "alert")?.props.children)).toBe(
      "settings.webSearchAggregateProxyUrlError.invalidScheme",
    );

    input()?.props.onChange({
      currentTarget: { value: "https://user:secret@proxy.example.com:8080" },
    });
    tree = await settle();
    saveButton()?.props.onClick();
    tree = await settle();
    expect(save).not.toHaveBeenCalled();
    expect(textOf(feedbackByRole(tree, "alert")?.props.children)).toBe(
      "settings.webSearchAggregateProxyUrlError.credentials",
    );

    input()?.props.onChange({ currentTarget: { value: "  http://127.0.0.1:7890  " } });
    tree = await settle();
    saveButton()?.props.onClick();
    tree = await settle();
    expect(save).toHaveBeenCalledTimes(1);
    expect(save).toHaveBeenCalledWith("http://127.0.0.1:7890");
    expect(textOf(feedbackByRole(tree, "status")?.props.children)).toBe(
      "settings.webSearchAggregateSaved",
    );
  });

  it("shows the fallback hint when no engine is selected and saves the default five", async () => {
    const save = vi.fn(async (engines: string[]) => {
      h.props.webSearchAggregateEngines = engines;
    });
    mountGeneral({ onWebSearchAggregateEnginesChange: save });
    let tree = await settle();

    for (const engine of ["baidu", "bing", "so", "sogou", "github"]) {
      byTestId(tree, `settings-web-search-aggregate-engine-${engine}`)?.props.onCheckedChange(
        false,
      );
      tree = await settle();
    }

    expect(byTestId(tree, "settings-web-search-aggregate-engines-fallback")).toBeDefined();
    expect(
      collectElements(tree).filter(
        (element) =>
          element.type === "checkbox" &&
          String(element.props["data-testid"]).startsWith(
            "settings-web-search-aggregate-engine-",
          ) &&
          element.props.checked === true,
      ),
    ).toHaveLength(0);
    expect(byTestId(tree, "settings-web-search-aggregate-engines-save")?.props.disabled).toBe(
      false,
    );

    byTestId(tree, "settings-web-search-aggregate-engines-save")?.props.onClick();
    tree = await settle();
    expect(save).toHaveBeenCalledTimes(1);
    expect(save).toHaveBeenCalledWith(["baidu", "bing", "so", "sogou", "github"]);
    // 保存后 Host 会落成默认引擎，草稿同步回默认选择并显示“已保存”。
    expect(byTestId(tree, "settings-web-search-aggregate-engines-fallback")).toBeUndefined();
    for (const engine of ["baidu", "bing", "so", "sogou", "github"]) {
      expect(
        byTestId(tree, `settings-web-search-aggregate-engine-${engine}`)?.props.checked,
      ).toBe(true);
    }
    expect(textOf(feedbackByRole(tree, "status")?.props.children)).toBe(
      "settings.webSearchAggregateSaved",
    );
  });
});

describe("L-03: external saved-value refresh follows clean fields and preserves dirty drafts", () => {
  it("derives proxy and WebSearch saved fields from shared settings snapshots", () => {
    expect(resolveLocalHostGeneralSettingFields(null)).toEqual({
      httpProxy: "",
      httpProxyNoProxy: "",
      httpProxyCaCertPath: "",
      webSearchEndpoint: "",
      webSearchAggregateEnabled: true,
      webSearchAggregateTimeoutMs: 15000,
      webSearchAggregateProxyMode: "auto",
      webSearchAggregateProxyUrl: "",
      webSearchAggregateEngines: ["baidu", "bing", "so", "sogou", "github"],
    });
    const oldSettings = {
      httpProxy: "http://old-proxy:8080",
      httpProxyNoProxy: "old.internal",
      httpProxyCaCertPath: "C:\\old-ca.pem",
      webSearchEndpoint: "https://old-search.example.com/search",
    } as unknown as AppSettings;
    const oldFields = resolveLocalHostGeneralSettingFields(oldSettings);
    expect(oldFields).toEqual({
      httpProxy: "http://old-proxy:8080",
      httpProxyNoProxy: "old.internal",
      httpProxyCaCertPath: "C:\\old-ca.pem",
      webSearchEndpoint: "https://old-search.example.com/search",
      webSearchAggregateEnabled: true,
      webSearchAggregateTimeoutMs: 15000,
      webSearchAggregateProxyMode: "auto",
      webSearchAggregateProxyUrl: "",
      webSearchAggregateEngines: ["baidu", "bing", "so", "sogou", "github"],
    });

    const nextSettings = {
      httpProxy: "http://new-proxy:8080",
      httpProxyNoProxy: "new.internal",
      httpProxyCaCertPath: "C:\\new-ca.pem",
      webSearchEndpoint: "https://new-search.example.com/search",
    } as unknown as AppSettings;
    expect(resolveLocalHostGeneralSettingFields(nextSettings)).toEqual({
      httpProxy: "http://new-proxy:8080",
      httpProxyNoProxy: "new.internal",
      httpProxyCaCertPath: "C:\\new-ca.pem",
      webSearchEndpoint: "https://new-search.example.com/search",
      webSearchAggregateEnabled: true,
      webSearchAggregateTimeoutMs: 15000,
      webSearchAggregateProxyMode: "auto",
      webSearchAggregateProxyUrl: "",
      webSearchAggregateEngines: ["baidu", "bing", "so", "sogou", "github"],
    });
  });

  it("updates all four clean fields from external saved values and keeps dirty drafts untouched", async () => {
    const dirtyChange = vi.fn();
    mountGeneral({
      httpProxy: "http://old-proxy:8080",
      httpProxyNoProxy: "old.internal",
      httpProxyCaCertPath: "C:\\old-ca.pem",
      webSearchEndpoint: "https://old-search.example.com/search",
      onDraftDirtyChange: dirtyChange,
    });
    let tree = await settle();
    expect(byTestId(tree, "settings-http-proxy-input")?.props.value).toBe(
      "http://old-proxy:8080",
    );
    expect(byTestId(tree, "settings-http-proxy-no-proxy-input")?.props.value).toBe(
      "old.internal",
    );
    expect(byTestId(tree, "settings-http-proxy-ca-cert-path-input")?.props.value).toBe(
      "C:\\old-ca.pem",
    );
    expect(byTestId(tree, "settings-web-search-endpoint-input")?.props.value).toBe(
      "https://old-search.example.com/search",
    );

    h.props = {
      ...h.props,
      httpProxy: "http://new-proxy:8080",
      httpProxyNoProxy: "new.internal",
      httpProxyCaCertPath: "C:\\new-ca.pem",
      webSearchEndpoint: "https://new-search.example.com/search",
    };
    tree = await settle();
    expect(byTestId(tree, "settings-http-proxy-input")?.props.value).toBe(
      "http://new-proxy:8080",
    );
    expect(byTestId(tree, "settings-http-proxy-no-proxy-input")?.props.value).toBe(
      "new.internal",
    );
    expect(byTestId(tree, "settings-http-proxy-ca-cert-path-input")?.props.value).toBe(
      "C:\\new-ca.pem",
    );
    expect(byTestId(tree, "settings-web-search-endpoint-input")?.props.value).toBe(
      "https://new-search.example.com/search",
    );
    expect(byTestId(tree, "settings-general-unsaved-indicator")).toBeUndefined();
    expect(dirtyChange).toHaveBeenLastCalledWith(false);

    // User edits all four fields without saving.
    byTestId(tree, "settings-http-proxy-input")?.props.onChange({
      currentTarget: { value: "http://dirty-proxy:9090" },
    });
    byTestId(tree, "settings-http-proxy-no-proxy-input")?.props.onChange({
      currentTarget: { value: "dirty.internal" },
    });
    byTestId(tree, "settings-http-proxy-ca-cert-path-input")?.props.onChange({
      currentTarget: { value: "C:\\dirty-ca.pem" },
    });
    byTestId(tree, "settings-web-search-endpoint-input")?.props.onChange({
      currentTarget: { value: "https://dirty-search.example.com/api" },
    });
    tree = await settle();
    expect(byTestId(tree, "settings-general-unsaved-indicator")).toBeTruthy();
    expect(dirtyChange).toHaveBeenLastCalledWith(true);

    // External refresh arrives while drafts are dirty: dirty drafts must win.
    h.props = {
      ...h.props,
      httpProxy: "http://external-2:8080",
      httpProxyNoProxy: "external-2.internal",
      httpProxyCaCertPath: "C:\\external-2-ca.pem",
      webSearchEndpoint: "https://external-2-search.example.com/api",
    };
    tree = await settle();
    expect(byTestId(tree, "settings-http-proxy-input")?.props.value).toBe(
      "http://dirty-proxy:9090",
    );
    expect(byTestId(tree, "settings-http-proxy-no-proxy-input")?.props.value).toBe(
      "dirty.internal",
    );
    expect(byTestId(tree, "settings-http-proxy-ca-cert-path-input")?.props.value).toBe(
      "C:\\dirty-ca.pem",
    );
    expect(byTestId(tree, "settings-web-search-endpoint-input")?.props.value).toBe(
      "https://dirty-search.example.com/api",
    );
    expect(byTestId(tree, "settings-general-unsaved-indicator")).toBeTruthy();
  });
});

describe("settings leave confirmation guard", () => {
  const formatMessage = (id: string) => id;

  it("skips confirmation when the draft is clean or another section is active", async () => {
    const requestConfirmation = vi.fn(async (_options: SettingsLeaveConfirmationOptions) => false);
    await expect(
      confirmSettingsSectionLeave({
        activeSection: "general",
        generalDraftDirty: false,
        formatMessage,
        requestConfirmation,
      }),
    ).resolves.toBe(true);
    await expect(
      confirmSettingsSectionLeave({
        activeSection: "agentBehavior",
        generalDraftDirty: true,
        formatMessage,
        requestConfirmation,
      }),
    ).resolves.toBe(true);
    expect(requestConfirmation).not.toHaveBeenCalled();
  });

  it("prompts with the unsaved-leave copy and honors cancel vs confirm", async () => {
    const cancel = vi.fn(async (_options: SettingsLeaveConfirmationOptions) => false);
    await expect(
      confirmSettingsSectionLeave({
        activeSection: "general",
        generalDraftDirty: true,
        formatMessage,
        requestConfirmation: cancel,
      }),
    ).resolves.toBe(false);
    expect(cancel).toHaveBeenCalledTimes(1);
    expect(cancel).toHaveBeenCalledWith({
      title: "settings.unsavedLeave.title",
      description: "settings.unsavedLeave.description",
      confirmLabel: "settings.unsavedLeave.confirm",
      cancelLabel: "settings.unsavedLeave.cancel",
      confirmVariant: "destructive",
    });

    const confirm = vi.fn(async (_options: SettingsLeaveConfirmationOptions) => true);
    await expect(
      confirmSettingsSectionLeave({
        activeSection: "general",
        generalDraftDirty: true,
        formatMessage,
        requestConfirmation: confirm,
      }),
    ).resolves.toBe(true);
    expect(confirm).toHaveBeenCalledTimes(1);
  });

  it("runs the navigation action immediately when clean and only after confirm when dirty", async () => {
    const action = vi.fn();
    const requestConfirmation = vi.fn(async (_options: SettingsLeaveConfirmationOptions) => false);
    guardSettingsSectionNavigation({
      activeSection: "general",
      generalDraftDirty: false,
      formatMessage,
      requestConfirmation,
      action,
    });
    expect(action).toHaveBeenCalledTimes(1);
    expect(requestConfirmation).not.toHaveBeenCalled();

    action.mockClear();
    guardSettingsSectionNavigation({
      activeSection: "general",
      generalDraftDirty: true,
      formatMessage,
      requestConfirmation,
      action,
    });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(requestConfirmation).toHaveBeenCalledTimes(1);
    expect(action).not.toHaveBeenCalled();

    const confirm = vi.fn(async (_options: SettingsLeaveConfirmationOptions) => true);
    guardSettingsSectionNavigation({
      activeSection: "general",
      generalDraftDirty: true,
      formatMessage,
      requestConfirmation: confirm,
      action,
    });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(confirm).toHaveBeenCalledTimes(1);
    expect(action).toHaveBeenCalledTimes(1);
  });
});
