import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ChromeExtensionBridgeStatus } from "@witcode/shared";

const h = vi.hoisted(() => {
  type EffectSlot = {
    kind: "effect";
    deps: unknown[] | undefined;
    cleanup: (() => void) | null;
  };
  type HookSlot =
    | { kind: "state"; value: unknown }
    | { kind: "memo"; value: unknown; deps: unknown[] | undefined }
    | { kind: "ref"; value: { current: unknown } }
    | EffectSlot;

  const depsEqual = (left: unknown[] | undefined, right: unknown[] | undefined): boolean => {
    if (!left || !right) return left === right;
    return left.length === right.length && left.every((v, i) => Object.is(v, right[i]));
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
        const slot: Extract<HookSlot, { kind: "memo" }> = { kind: "memo", value: factory(), deps };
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

  const platform: Record<string, unknown> = {};
  const toast = vi.fn();
  const logger = { warn: vi.fn(), info: vi.fn(), error: vi.fn(), debug: vi.fn() };
  const ui = {
    Button: (props: Record<string, unknown>) => ({ type: "button", props }),
    SettingsRow: (props: Record<string, unknown>) => ({ type: "settings-row", props }),
    Select: (props: Record<string, unknown>) => ({ type: "select", props }),
    SelectTrigger: (props: Record<string, unknown>) => ({ type: "select-trigger", props }),
    SelectValue: (props: Record<string, unknown>) => ({ type: "select-value", props }),
    SelectContent: (props: Record<string, unknown>) => ({ type: "select-content", props }),
    SelectItem: (props: Record<string, unknown>) => ({ type: "select-item", props }),
    CheckIcon: () => null,
    LoaderCircle: () => null,
  };
  return { hook, formatMessage, intl: { formatMessage }, platform, toast, logger, ui, browser: "chrome" as "chrome" | "edge" };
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
vi.mock("lucide-react", () => ({ CheckIcon: h.ui.CheckIcon, LoaderCircle: h.ui.LoaderCircle }));
vi.mock("@/components/ui/button.js", () => ({ Button: h.ui.Button }));
vi.mock("@/components/ui/select.js", () => ({
  Select: h.ui.Select,
  SelectTrigger: h.ui.SelectTrigger,
  SelectValue: h.ui.SelectValue,
  SelectContent: h.ui.SelectContent,
  SelectItem: h.ui.SelectItem,
}));
vi.mock("@/components/ui/toast.js", () => ({ toast: h.toast }));
vi.mock("@/hooks/usePlatform.js", () => ({ usePlatform: () => h.platform }));
vi.mock("@/hooks/useSettingService.js", () => ({
  useSettings: () => ({ settings: { browserUseDefaultBrowser: "chrome" }, update: vi.fn() }),
}));
vi.mock("@/hooks/useWorkspaceServices.js", () => ({
  useBaseWorkspaceServices: () => ({}),
}));
vi.mock("@/i18n/IntlProvider.js", () => ({ useWitCodeIntl: () => ({ intl: h.intl, locale: "zh-CN" }) }));
vi.mock("@/logger.js", () => ({ logger: h.logger }));
vi.mock("@/settings/SettingsPageParts.js", () => ({ SettingsRow: h.ui.SettingsRow }));

import { ExtensionBrowserConnectionRow } from "@/settings/ChromeExtensionBridgeSetting.js";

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
    collectElements(propValue, out);
  }
  collectElements(element.props.children, out);
  return out;
}

const NON_TEXT_PROPS = new Set([
  "className",
  "size",
  "variant",
  "type",
  "role",
  "id",
  "key",
  "data-testid",
  "data-state",
  "aria-hidden",
  "disabled",
  "open",
  "onClick",
  "onCheckedChange",
  "onValueChange",
]);

function textOf(node: unknown): string {
  if (typeof node === "string" || typeof node === "number") return String(node);
  if (Array.isArray(node)) return node.map(textOf).join("");
  if (!isElement(node)) return "";
  const parts: string[] = [];
  for (const [key, value] of Object.entries(node.props ?? {})) {
    if (NON_TEXT_PROPS.has(key)) continue;
    if (key === "children") continue;
    if (typeof value === "string") parts.push(value);
    else if (isElement(value) || Array.isArray(value)) parts.push(textOf(value));
  }
  parts.push(textOf(node.props?.children));
  return parts.join(" ");
}

function allText(tree: unknown): string {
  return collectElements(tree).map((element) => textOf(element.props.children)).join(" ");
}

function buttonByText(tree: unknown, text: string): TestElement | undefined {
  return collectElements(tree).find(
    (element) => element.type === "button" && textOf(element.props.children).includes(text),
  );
}

function renderOnce(): unknown {
  h.hook.begin();
  const tree = ExtensionBrowserConnectionRow({ browser: h.browser });
  const pending = h.hook.pending.splice(0);
  for (const effect of pending) {
    if (effect.slot.cleanup) effect.slot.cleanup();
    const cleanup = effect.fn();
    effect.slot.cleanup = typeof cleanup === "function" ? (cleanup as () => void) : null;
    effect.slot.deps = effect.deps;
  }
  return renderDeep(tree);
}

async function settle(): Promise<unknown> {
  let tree = renderOnce();
  for (let pass = 0; pass < 30; pass += 1) {
    await new Promise((resolve) => setTimeout(resolve, 0));
    if (!h.hook.dirty) {
      if (pass >= 1) break;
      continue;
    }
    h.hook.dirty = false;
    tree = renderOnce();
  }
  return tree;
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function makeStatus(overrides: Partial<ChromeExtensionBridgeStatus> = {}): ChromeExtensionBridgeStatus {
  return {
    listening: true,
    extensionDirectory: "C:\\Users\\demo\\AppData\\WitCode\\chrome-extension",
    browsers: [],
    ...overrides,
  };
}

beforeEach(() => {
  h.hook.reset();
  h.browser = "chrome";
  for (const key of Object.keys(h.platform)) delete h.platform[key];
  h.toast.mockReset();
  h.logger.warn.mockReset();
  h.formatMessage.mockClear();
});

afterEach(() => {
  h.hook.unmount();
});

describe("ExtensionBrowserConnectionRow S5 honesty and wiring", () => {
  it("still renders the row when optional bridge methods are unavailable", async () => {
    const tree = await settle();
    const row = collectElements(tree).find((element) => element.type === "settings-row");
    expect(row).toBeTruthy();
    expect(allText(tree)).toContain("settings.browser.otherBrowser.control.chrome");
    expect(allText(tree)).toContain("settings.browser.otherBrowser.bridgeUnavailable");
    expect(buttonByText(tree, "settings.browser.otherBrowser.openFolder")).toBeUndefined();
    expect(buttonByText(tree, "chrome://extensions")).toBeUndefined();
  });

  it("keeps install steps visible and explains a missing directory-open method", async () => {
    const openPage = vi.fn(async () => ({ result: "opened" as const, url: "chrome://extensions" }));
    h.platform.getChromeExtensionBridgeStatus = vi.fn(async () => makeStatus());
    h.platform.onChromeExtensionBridgeStatusChanged = vi.fn(() => () => {});
    h.platform.openBrowserExtensionsPage = openPage;

    const tree = await settle();
    expect(allText(tree)).toContain("settings.browser.otherBrowser.notInstalled");
    expect(allText(tree)).toContain("C:\\Users\\demo\\AppData\\WitCode\\chrome-extension");
    expect(allText(tree)).toContain("settings.browser.otherBrowser.openFolderUnavailable");
    expect(buttonByText(tree, "settings.browser.otherBrowser.openFolder")).toBeUndefined();

    const link = buttonByText(tree, "chrome://extensions");
    expect(link?.props["data-testid"]).toBe("settings-browser-extensions-page-link");
    link?.props.onClick();
    await settle();
    expect(openPage).toHaveBeenCalledTimes(1);
    expect(openPage).toHaveBeenCalledWith("chrome");
    expect(h.toast).toHaveBeenCalledWith("settings.browser.otherBrowser.extensionsPageOpened");
  });

  it("reports status read failures honestly instead of pretending no extension is installed", async () => {
    h.platform.getChromeExtensionBridgeStatus = vi.fn(async () => {
      throw new Error("bridge probe failed");
    });
    h.platform.onChromeExtensionBridgeStatusChanged = vi.fn(() => () => {});

    const tree = await settle();
    expect(allText(tree)).toContain("settings.browser.otherBrowser.statusReadFailed");
    expect(allText(tree)).not.toContain("settings.browser.otherBrowser.notInstalled");
    expect(h.logger.warn).toHaveBeenCalled();
  });

  it("shows the connected state without install steps or directory button", async () => {
    const getStatus = vi.fn(async () =>
      makeStatus({ browsers: [{ name: "Google Chrome", extensionVersion: "0.1.0" }] }),
    );
    h.platform.getChromeExtensionBridgeStatus = getStatus;
    h.platform.onChromeExtensionBridgeStatusChanged = vi.fn(() => () => {});

    const tree = await settle();
    const status = collectElements(tree).find(
      (element) => element.props["data-testid"] === "settings-browser-extension-status",
    );
    expect(status?.props["data-state"]).toBe("connected");
    expect(allText(tree)).toContain("settings.browser.otherBrowser.connected");
    expect(allText(tree)).not.toContain("settings.browser.otherBrowser.notInstalled");
    expect(buttonByText(tree, "settings.browser.otherBrowser.openFolder")).toBeUndefined();
    expect(getStatus).toHaveBeenCalledTimes(1);
  });

  it("shows unavailable when the bridge port is occupied", async () => {
    h.platform.getChromeExtensionBridgeStatus = vi.fn(async () => makeStatus({ listening: false }));
    h.platform.onChromeExtensionBridgeStatusChanged = vi.fn(() => () => {});
    h.platform.openChromeExtensionDirectory = vi.fn(async () => ({ success: true }));
    h.platform.openBrowserExtensionsPage = vi.fn();

    const tree = await settle();
    expect(allText(tree)).toContain("settings.browser.otherBrowser.unavailable");
    expect(buttonByText(tree, "settings.browser.otherBrowser.openFolder")).toBeUndefined();
    expect(buttonByText(tree, "chrome://extensions")).toBeUndefined();
  });

  it("wires open-folder success, configured failure and thrown failure to visible feedback", async () => {
    const openDirectory = vi
      .fn()
      .mockResolvedValueOnce({ success: true, directory: "C:\\ext" })
      .mockResolvedValueOnce({ success: false, error: "folder_missing" })
      .mockRejectedValueOnce(new Error("native open failed"));
    h.platform.getChromeExtensionBridgeStatus = vi.fn(async () => makeStatus());
    h.platform.onChromeExtensionBridgeStatusChanged = vi.fn(() => () => {});
    h.platform.openChromeExtensionDirectory = openDirectory;

    let tree = await settle();
    const button = buttonByText(tree, "settings.browser.otherBrowser.openFolder");
    expect(button).toBeTruthy();
    button?.props.onClick();
    await settle();
    expect(openDirectory).toHaveBeenCalledTimes(1);
    expect(h.toast).toHaveBeenLastCalledWith("settings.browser.otherBrowser.openFolderSuccess");

    tree = renderDeep(renderOnce());
    buttonByText(tree, "settings.browser.otherBrowser.openFolder")?.props.onClick();
    await settle();
    expect(openDirectory).toHaveBeenCalledTimes(2);
    expect(h.toast).toHaveBeenLastCalledWith("settings.browser.otherBrowser.openFailed");
    expect(h.logger.warn).toHaveBeenCalled();

    tree = renderDeep(renderOnce());
    buttonByText(tree, "settings.browser.otherBrowser.openFolder")?.props.onClick();
    await settle();
    expect(openDirectory).toHaveBeenCalledTimes(3);
    expect(h.toast).toHaveBeenLastCalledWith("settings.browser.otherBrowser.openFailed");
  });

  it("reports extension page opened, copied and failure outcomes", async () => {
    const openPage = vi
      .fn()
      .mockResolvedValueOnce({ result: "opened", url: "chrome://extensions" })
      .mockResolvedValueOnce({ result: "copied", url: "chrome://extensions" })
      .mockResolvedValueOnce({ result: "unexpected", url: "chrome://extensions" })
      .mockRejectedValueOnce(new Error("open failed"));
    h.platform.getChromeExtensionBridgeStatus = vi.fn(async () => makeStatus());
    h.platform.onChromeExtensionBridgeStatusChanged = vi.fn(() => () => {});
    h.platform.openBrowserExtensionsPage = openPage;

    let tree = await settle();
    buttonByText(tree, "chrome://extensions")?.props.onClick();
    await settle();
    expect(h.toast).toHaveBeenLastCalledWith("settings.browser.otherBrowser.extensionsPageOpened");

    tree = renderDeep(renderOnce());
    buttonByText(tree, "chrome://extensions")?.props.onClick();
    await settle();
    expect(h.toast).toHaveBeenLastCalledWith("settings.browser.otherBrowser.extensionsPageCopied");

    tree = renderDeep(renderOnce());
    buttonByText(tree, "chrome://extensions")?.props.onClick();
    await settle();
    expect(h.toast).toHaveBeenLastCalledWith(
      "settings.browser.otherBrowser.extensionsPageFailed(url=chrome://extensions)",
    );

    tree = renderDeep(renderOnce());
    buttonByText(tree, "chrome://extensions")?.props.onClick();
    await settle();
    expect(h.toast).toHaveBeenLastCalledWith(
      "settings.browser.otherBrowser.extensionsPageFailed(url=chrome://extensions)",
    );
    expect(h.logger.warn).toHaveBeenCalled();
  });

  it("updates from status subscription events and unsubscribes on unmount", async () => {
    let listener: ((next: ChromeExtensionBridgeStatus) => void) | undefined;
    const dispose = vi.fn();
    h.platform.getChromeExtensionBridgeStatus = vi.fn(async () => makeStatus());
    h.platform.onChromeExtensionBridgeStatusChanged = vi.fn((callback) => {
      listener = callback;
      return dispose;
    });

    let tree = await settle();
    expect(allText(tree)).toContain("settings.browser.otherBrowser.notInstalled");
    expect(listener).toBeTypeOf("function");

    listener?.(makeStatus({ browsers: [{ name: "Google Chrome", extensionVersion: "0.1.0" }] }));
    tree = await settle();
    expect(allText(tree)).toContain("settings.browser.otherBrowser.connected");
    expect(dispose).not.toHaveBeenCalled();

    h.hook.unmount();
    expect(dispose).toHaveBeenCalledTimes(1);
    listener?.(makeStatus());
    expect(allText(renderDeep(renderOnce()))).toContain("settings.browser.otherBrowser.connected");
  });

  it("ignores a late initial status resolution after a live subscription event", async () => {
    const pendingRead = deferred<ChromeExtensionBridgeStatus>();
    let listener: ((next: ChromeExtensionBridgeStatus) => void) | undefined;
    const getStatus = vi.fn(() => pendingRead.promise);
    h.platform.getChromeExtensionBridgeStatus = getStatus;
    h.platform.onChromeExtensionBridgeStatusChanged = vi.fn((callback) => {
      listener = callback;
      return () => {};
    });

    let tree = await settle();
    expect(getStatus).toHaveBeenCalledTimes(1);
    expect(allText(tree)).not.toContain("settings.browser.otherBrowser.connected");
    expect(allText(tree)).not.toContain("settings.browser.otherBrowser.notInstalled");

    listener?.(makeStatus({ browsers: [{ name: "Google Chrome", extensionVersion: "0.1.0" }] }));
    tree = await settle();
    expect(allText(tree)).toContain("settings.browser.otherBrowser.connected");

    pendingRead.resolve(makeStatus());
    tree = await settle();
    expect(allText(tree)).toContain("settings.browser.otherBrowser.connected");
    expect(allText(tree)).not.toContain("settings.browser.otherBrowser.notInstalled");
    expect(allText(tree)).not.toContain("settings.browser.otherBrowser.statusReadFailed");
  });

  it("ignores a late initial status rejection after a live subscription event", async () => {
    const pendingRead = deferred<ChromeExtensionBridgeStatus>();
    let listener: ((next: ChromeExtensionBridgeStatus) => void) | undefined;
    h.platform.getChromeExtensionBridgeStatus = vi.fn(() => pendingRead.promise);
    h.platform.onChromeExtensionBridgeStatusChanged = vi.fn((callback) => {
      listener = callback;
      return () => {};
    });

    let tree = await settle();
    listener?.(makeStatus());
    tree = await settle();
    expect(allText(tree)).toContain("settings.browser.otherBrowser.notInstalled");

    pendingRead.reject(new Error("late read failure"));
    tree = await settle();
    expect(allText(tree)).toContain("settings.browser.otherBrowser.notInstalled");
    expect(allText(tree)).not.toContain("settings.browser.otherBrowser.statusReadFailed");
    expect(h.logger.warn).not.toHaveBeenCalled();
  });

  it("retries status reading from the failure state and recovers", async () => {
    const getStatus = vi
      .fn()
      .mockRejectedValueOnce(new Error("bridge probe failed"))
      .mockResolvedValueOnce(
        makeStatus({ browsers: [{ name: "Google Chrome", extensionVersion: "0.1.0" }] }),
      );
    h.platform.getChromeExtensionBridgeStatus = getStatus;
    h.platform.onChromeExtensionBridgeStatusChanged = vi.fn(() => () => {});

    let tree = await settle();
    expect(allText(tree)).toContain("settings.browser.otherBrowser.statusReadFailed");
    const retryButton = buttonByText(tree, "common.retry");
    expect(retryButton).toBeTruthy();
    retryButton?.props.onClick();
    tree = await settle();
    expect(getStatus).toHaveBeenCalledTimes(2);
    expect(allText(tree)).toContain("settings.browser.otherBrowser.connected");
    expect(allText(tree)).not.toContain("settings.browser.otherBrowser.statusReadFailed");
  });
});
