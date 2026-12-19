import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ChromeBrowserDataImportResult } from "@witcode/shared";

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
        const value = typeof next === "function" ? (next as (prev: unknown) => unknown)(slot.value) : next;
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
  const pluginState = {
    plugins: [] as unknown[],
    loading: false,
    error: null as string | null,
    togglingPluginId: null as string | null,
    initialize: vi.fn(async () => {}),
    setEnabled: vi.fn(async () => {}),
  };
  const skillState = {
    refresh: vi.fn(async () => {}),
    workspacePath: null as string | null,
    workspaceIdentity: null as string | null,
  };
  const usePluginManagementStore = (selector: (state: typeof pluginState) => unknown) =>
    selector(pluginState);
  usePluginManagementStore.getState = () => pluginState;
  const useSkillStore = (selector: (state: typeof skillState) => unknown) => selector(skillState);
  useSkillStore.getState = () => skillState;

  const ui = {
    Button: (props: Record<string, unknown>) => ({ type: "button", props }),
    AlertDialog: (props: { open?: boolean; children?: unknown }) => ({
      type: "alert-dialog",
      props: { ...props, children: props.open ? props.children : null },
    }),
    AlertDialogAction: (props: Record<string, unknown>) => ({
      type: "alert-dialog-action",
      props,
    }),
    AlertDialogCancel: (props: Record<string, unknown>) => ({
      type: "alert-dialog-cancel",
      props,
    }),
    AlertDialogContent: (props: Record<string, unknown>) => ({
      type: "alert-dialog-content",
      props,
    }),
    AlertDialogDescription: (props: Record<string, unknown>) => ({
      type: "alert-dialog-description",
      props,
    }),
    AlertDialogFooter: (props: Record<string, unknown>) => ({ type: "alert-dialog-footer", props }),
    AlertDialogHeader: (props: Record<string, unknown>) => ({ type: "alert-dialog-header", props }),
    AlertDialogTitle: (props: Record<string, unknown>) => ({ type: "alert-dialog-title", props }),
    Switch: (props: Record<string, unknown>) => ({ type: "switch", props }),
    Checkbox: (props: Record<string, unknown>) => ({ type: "checkbox", props }),
    SettingsGroupCard: (props: Record<string, unknown>) => ({ type: "settings-group", props }),
    SettingsRow: (props: Record<string, unknown>) => ({ type: "settings-row", props }),
    nullComponent: () => null,
  };

  return {
    hook,
    formatMessage,
    intl: { formatMessage },
    platform,
    pluginState,
    skillState,
    usePluginManagementStore,
    useSkillStore,
    ui,
    services: { pluginManagementService: {}, skillsService: {} },
    toast: vi.fn(),
    logger: { error: vi.fn(), warn: vi.fn(), info: vi.fn(), debug: vi.fn() },
    startUserAction: vi.fn(() => ({ complete: vi.fn(), fail: vi.fn() })),
    invalidateDraft: vi.fn(async () => {}),
    clearRecent: vi.fn(async () => {}),
    props: {} as Record<string, unknown>,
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

vi.mock("lucide-react", () => ({ LoaderCircle: () => null }));

vi.mock("@/components/ui/button.js", () => ({ Button: h.ui.Button }));
vi.mock("@/components/ui/alert-dialog.js", () => ({
  AlertDialog: h.ui.AlertDialog,
  AlertDialogAction: h.ui.AlertDialogAction,
  AlertDialogCancel: h.ui.AlertDialogCancel,
  AlertDialogContent: h.ui.AlertDialogContent,
  AlertDialogDescription: h.ui.AlertDialogDescription,
  AlertDialogFooter: h.ui.AlertDialogFooter,
  AlertDialogHeader: h.ui.AlertDialogHeader,
  AlertDialogTitle: h.ui.AlertDialogTitle,
}));
vi.mock("@/components/ui/switch.js", () => ({ Switch: h.ui.Switch }));
vi.mock("@/components/ui/checkbox.js", () => ({ Checkbox: h.ui.Checkbox }));
vi.mock("@/components/ui/toast.js", () => ({ toast: h.toast }));
vi.mock("@/hooks/usePlatform.js", () => ({ usePlatform: () => h.platform }));
vi.mock("@/hooks/useServices.js", () => ({ useServices: () => h.services }));
vi.mock("@/i18n/IntlProvider.js", () => ({
  useWitCodeIntl: () => ({ intl: h.intl, locale: "zh-CN" }),
}));
vi.mock("@/logger.js", () => ({ logger: h.logger }));
vi.mock("@/lib/userActionTelemetry.js", () => ({ startUserAction: h.startUserAction }));
vi.mock("@/lib/witcodeDraftSkillInvalidation.js", () => ({
  invalidateDeferredDraftSessionForSkillChange: h.invalidateDraft,
}));
vi.mock("@/settings/SettingsPageParts.js", () => ({
  SettingsGroupCard: h.ui.SettingsGroupCard,
  SettingsRow: h.ui.SettingsRow,
}));
vi.mock("@/settings/FileTreeHtmlOpenSetting.js", () => ({
  FileTreeHtmlOpenSetting: h.ui.nullComponent,
}));
vi.mock("@/settings/ChromeExtensionBridgeSetting.js", () => ({
  DefaultBrowserSettings: h.ui.nullComponent,
}));
vi.mock("@/store/pluginManagementStore.js", () => ({
  usePluginManagementStore: h.usePluginManagementStore,
}));
vi.mock("@/store/skillStore.js", () => ({
  useSkillStore: h.useSkillStore,
}));
vi.mock("@/store/browserRecentVisitsStore.js", () => ({
  clearBrowserRecentVisits: h.clearRecent,
}));

import { BrowserSettingsSection, requiresElevatedChromeImport } from "@/settings/BrowserSettingsSection.js";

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
  "searchId",
  "data-testid",
  "data-state",
  "aria-hidden",
  "disabled",
  "open",
  "onClick",
  "onOpenChange",
  "onCheckedChange",
]);

function textOf(node: unknown): string {
  if (typeof node === "string" || typeof node === "number") return String(node);
  if (Array.isArray(node)) return node.map(textOf).join(" ");
  if (!isElement(node)) return "";
  const parts: string[] = [];
  for (const [key, value] of Object.entries(node.props ?? {})) {
    if (NON_TEXT_PROPS.has(key)) continue;
    if (typeof value === "string" || typeof value === "number") parts.push(String(value));
    else if (isElement(value) || Array.isArray(value)) parts.push(textOf(value));
  }
  return parts.join(" ");
}

function allText(tree: unknown): string {
  return textOf(tree);
}

function buttonByText(tree: unknown, text: string): TestElement | undefined {
  return collectElements(tree).find(
    (element) => element.type === "button" && textOf(element.props.children).includes(text),
  );
}

function switchByAria(tree: unknown, ariaLabel: string): TestElement | undefined {
  return collectElements(tree).find(
    (element) => element.type === "switch" && element.props["aria-label"] === ariaLabel,
  );
}

function openDialog(tree: unknown, text: string): TestElement | undefined {
  return collectElements(tree).find(
    (element) =>
      element.type === "alert-dialog" &&
      element.props.open === true &&
      textOf(element).includes(text),
  );
}

function renderOnce(): unknown {
  h.hook.begin();
  const tree = BrowserSettingsSection(h.props as never);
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

function elevationResult(): ChromeBrowserDataImportResult {
  return {
    success: false,
    cookies: { imported: 0, skipped: 0, failed: 0 },
    localStorage: { originsImported: 0, entriesImported: 0, originsSkipped: 0, originsFailed: 0 },
    error: "chrome_cookie_elevation_required",
  };
}

function successResult(): ChromeBrowserDataImportResult {
  return {
    success: true,
    cookies: { imported: 1, skipped: 0, failed: 0 },
    localStorage: { originsImported: 1, entriesImported: 2, originsSkipped: 0, originsFailed: 0 },
  };
}

function emptyLocalStorage() {
  return { originsImported: 0, entriesImported: 0, originsSkipped: 0, originsFailed: 0 };
}

function failureResult(
  error: ChromeBrowserDataImportResult["error"],
  overrides: Partial<Omit<ChromeBrowserDataImportResult, "success" | "error">> = {},
): ChromeBrowserDataImportResult {
  return {
    success: false,
    error,
    cookies: { imported: 0, skipped: 0, failed: 0 },
    localStorage: emptyLocalStorage(),
    ...overrides,
  };
}

function confirmDialogAction(tree: unknown, label: string): TestElement | undefined {
  const dialog = openDialog(tree, "settings.browser.import.adminConfirmTitle");
  if (!dialog) return undefined;
  return collectElements(dialog).find(
    (element) => element.type === "alert-dialog-action" && textOf(element).includes(label),
  );
}

function consentToElevation(tree: unknown): unknown {
  const dialog = openDialog(tree, "settings.browser.import.adminConfirmTitle");
  expect(dialog).toBeTruthy();
  const checkbox = collectElements(dialog).find((element) => element.type === "checkbox");
  expect(checkbox).toBeTruthy();
  checkbox?.props.onCheckedChange(true);
  return settle();
}

beforeEach(() => {
  h.hook.reset();
  h.props = {
    isDesktop: true,
    isWindowsDesktop: true,
    embeddedBrowserAllowInsecureCertificates: false,
    onEmbeddedBrowserAllowInsecureCertificatesChange: vi.fn(async () => {}),
  };
  for (const key of Object.keys(h.platform)) delete h.platform[key];
  h.platform.importChromeBrowserData = vi.fn(async () => successResult());
  h.platform.clearEmbeddedBrowserData = vi.fn(async () => ({ success: true }));
  h.toast.mockReset();
  h.logger.error.mockReset();
  h.logger.warn.mockReset();
  h.startUserAction.mockClear();
  h.clearRecent.mockReset();
  h.clearRecent.mockResolvedValue(undefined);
  h.formatMessage.mockClear();
});

afterEach(() => {
  h.hook.unmount();
});

describe("BrowserSettingsSection S5 honesty and wiring", () => {
  it("keeps the Windows import entry visible and explains desktop capability gaps honestly", async () => {
    delete h.platform.importChromeBrowserData;
    delete h.platform.clearEmbeddedBrowserData;
    let tree = await settle();
    expect(allText(tree)).toContain("settings.browser.data.unavailable");
    expect(allText(tree)).not.toContain("settings.browser.desktopOnly");
    expect(buttonByText(tree, "settings.browser.import.action")?.props.disabled).toBe(true);
    expect(buttonByText(tree, "settings.browser.clearCache.action")?.props.disabled).toBe(true);

    h.props.isDesktop = false;
    h.props.isWindowsDesktop = false;
    tree = await settle();
    expect(allText(tree)).toContain("settings.browser.desktopOnly");
    expect(allText(tree)).not.toContain("settings.browser.data.unavailable");
    expect(allText(tree)).not.toContain("settings.embeddedBrowserAllowInsecureCertificates");
  });

  it("shows the import row on Windows and requires explicit admin consent for App-Bound cookies", async () => {
    const importMock = vi.fn();
    importMock.mockResolvedValueOnce(elevationResult()).mockResolvedValueOnce(successResult());
    h.platform.importChromeBrowserData = importMock;

    let tree = await settle();
    const importButton = buttonByText(tree, "settings.browser.import.action");
    expect(importButton).toBeTruthy();
    expect(importButton?.props.disabled).toBe(false);
    importButton?.props.onClick();
    tree = await settle();

    expect(importMock).toHaveBeenCalledTimes(1);
    expect(importMock.mock.calls[0]).toEqual([]);
    expect(h.toast).toHaveBeenCalledWith("settings.browser.import.elevationRequired", {
      durationMs: 5000,
    });
    const dialog = openDialog(tree, "settings.browser.import.adminConfirmTitle");
    expect(dialog).toBeTruthy();
    expect(allText(dialog)).toContain("settings.browser.import.adminConfirmDescription");
    expect(allText(dialog)).toContain("settings.browser.import.adminConsent");
    const confirmWithoutConsent = collectElements(dialog).find(
      (element) =>
        element.type === "alert-dialog-action" &&
        textOf(element).includes("settings.browser.import.adminConfirmAction"),
    );
    expect(confirmWithoutConsent?.props.disabled).toBe(true);

    const checkbox = collectElements(dialog).find((element) => element.type === "checkbox");
    expect(checkbox).toBeTruthy();
    checkbox?.props.onCheckedChange(true);
    tree = await settle();
    const dialogWithConsent = openDialog(tree, "settings.browser.import.adminConfirmTitle");
    const confirmWithConsent = collectElements(dialogWithConsent).find(
      (element) =>
        element.type === "alert-dialog-action" &&
        textOf(element).includes("settings.browser.import.adminConfirmAction"),
    );
    expect(confirmWithConsent?.props.disabled).toBe(false);
    confirmWithConsent?.props.onClick({ preventDefault: vi.fn() });
    tree = await settle();

    expect(importMock).toHaveBeenCalledTimes(2);
    expect(importMock.mock.calls[1]).toEqual([{ allowElevatedChromeDecryption: true }]);
    expect(h.toast).toHaveBeenLastCalledWith(
      expect.stringContaining("settings.browser.import.success"),
      { durationMs: 5000 },
    );
    expect(openDialog(tree, "settings.browser.import.adminConfirmTitle")).toBeUndefined();
    expect(allText(tree)).toContain("settings.browser.import.success");
  });

  it("treats a cancelled UAC prompt after admin consent as terminal and keeps import retryable", async () => {
    const cancelledResult: ChromeBrowserDataImportResult = {
      success: false,
      error: "chrome_cookie_elevation_required",
      cookies: { imported: 0, skipped: 0, failed: 2 },
      localStorage: emptyLocalStorage(),
      issues: ["chrome_cookie_app_bound_decryption_failed", "chrome_cookie_elevation_required"],
    };
    const importMock = vi
      .fn()
      .mockResolvedValueOnce(elevationResult())
      .mockResolvedValueOnce(cancelledResult)
      .mockResolvedValueOnce(successResult());
    h.platform.importChromeBrowserData = importMock;

    let tree = await settle();
    buttonByText(tree, "settings.browser.import.action")?.props.onClick();
    tree = await settle();
    tree = await consentToElevation(tree);
    confirmDialogAction(tree, "settings.browser.import.adminConfirmAction")?.props.onClick({
      preventDefault: vi.fn(),
    });
    tree = await settle();

    expect(importMock).toHaveBeenCalledTimes(2);
    expect(importMock.mock.calls[0]).toEqual([]);
    expect(importMock.mock.calls[1]).toEqual([{ allowElevatedChromeDecryption: true }]);
    expect(h.toast).toHaveBeenLastCalledWith("settings.browser.import.elevationCancelled", {
      durationMs: 5000,
    });
    expect(openDialog(tree, "settings.browser.import.adminConfirmTitle")).toBeUndefined();
    expect(allText(tree)).toContain("settings.browser.import.elevationCancelled");
    expect(allText(tree)).not.toContain("settings.browser.import.elevationRequired");
    expect(buttonByText(tree, "settings.browser.import.adminRetryAction")).toBeUndefined();

    const retryButton = buttonByText(tree, "settings.browser.import.action");
    expect(retryButton?.props.disabled).toBe(false);
    retryButton?.props.onClick();
    tree = await settle();
    expect(importMock).toHaveBeenCalledTimes(3);
    expect(importMock.mock.calls[2]).toEqual([]);
    expect(h.toast).toHaveBeenLastCalledWith(
      expect.stringContaining("settings.browser.import.success"),
      { durationMs: 5000 },
    );
  });

  it("explains the no-active-guest error with skipped counts and allows retry", async () => {
    const noGuest = failureResult("chrome_browser_data_import_unavailable", {
      cookies: { imported: 0, skipped: 4, failed: 0 },
      localStorage: { ...emptyLocalStorage(), originsSkipped: 2 },
    });
    const importMock = vi.fn().mockResolvedValueOnce(noGuest).mockResolvedValueOnce(successResult());
    h.platform.importChromeBrowserData = importMock;

    let tree = await settle();
    buttonByText(tree, "settings.browser.import.action")?.props.onClick();
    tree = await settle();

    const toastText = String(h.toast.mock.calls.at(-1)?.[0] ?? "");
    expect(toastText).toContain("settings.browser.import.browserPageRequired");
    expect(toastText).toContain("notImportedCounts(");
    expect(toastText).toContain("skipped=4");
    expect(toastText).toContain("originsSkipped=2");
    expect(toastText).not.toContain("settings.browser.import.failed");
    expect(allText(tree)).toContain("settings.browser.import.browserPageRequired");
    expect(allText(tree)).not.toContain("settings.browser.import.cookiesSkipped");

    const retryButton = buttonByText(tree, "settings.browser.import.action");
    expect(retryButton?.props.disabled).toBe(false);
    retryButton?.props.onClick();
    tree = await settle();
    expect(importMock).toHaveBeenCalledTimes(2);
    expect(importMock.mock.calls[1]).toEqual([]);
    expect(allText(tree)).toContain("settings.browser.import.success");
  });

  it("maps profile discovery failures to localized messages and supports repeated retries", async () => {
    const importMock = vi
      .fn()
      .mockResolvedValueOnce(failureResult("chrome_profile_not_found"))
      .mockResolvedValueOnce(failureResult("chrome_profile_ambiguous"))
      .mockResolvedValueOnce(failureResult("chrome_profile_locked"))
      .mockResolvedValueOnce(successResult());
    h.platform.importChromeBrowserData = importMock;

    let tree = await settle();
    buttonByText(tree, "settings.browser.import.action")?.props.onClick();
    tree = await settle();
    expect(h.toast).toHaveBeenLastCalledWith("settings.browser.import.notFound", {
      durationMs: 5000,
    });
    expect(buttonByText(tree, "settings.browser.import.action")?.props.disabled).toBe(false);

    buttonByText(tree, "settings.browser.import.action")?.props.onClick();
    tree = await settle();
    expect(h.toast).toHaveBeenLastCalledWith("settings.browser.import.ambiguous", {
      durationMs: 5000,
    });
    expect(allText(tree)).toContain("settings.browser.import.ambiguous");

    buttonByText(tree, "settings.browser.import.action")?.props.onClick();
    tree = await settle();
    expect(h.toast).toHaveBeenLastCalledWith("settings.browser.import.profileLocked", {
      durationMs: 5000,
    });

    buttonByText(tree, "settings.browser.import.action")?.props.onClick();
    tree = await settle();
    expect(importMock).toHaveBeenCalledTimes(4);
    expect(allText(tree)).toContain("settings.browser.import.success");
  });

  it("reports partial failure honestly when LocalStorage fails after cookies were imported", async () => {
    const partialFailure = failureResult("chrome_local_storage_import_failed", {
      cookies: { imported: 3, skipped: 0, failed: 0 },
      localStorage: { ...emptyLocalStorage(), originsFailed: 1 },
    });
    h.platform.importChromeBrowserData = vi.fn(async () => partialFailure);

    let tree = await settle();
    buttonByText(tree, "settings.browser.import.action")?.props.onClick();
    tree = await settle();

    const toastText = String(h.toast.mock.calls.at(-1)?.[0] ?? "");
    expect(toastText).toContain("settings.browser.import.partialFailure(");
    expect(toastText).toContain("cookies=3");
    expect(toastText).toContain("reason=settings.browser.import.localStorageFailed");
    expect(toastText).toContain("settings.browser.import.originsFailedNote(");
    expect(toastText).toContain("originsFailed=1");
    expect(toastText).not.toContain("settings.browser.import.success");
    expect(allText(tree)).toContain("settings.browser.import.partialFailure(");
  });

  it("offers an explicit admin retry for partial success that skipped App-Bound cookies", async () => {
    const partial = {
      success: true,
      cookies: { imported: 1, skipped: 0, failed: 2 },
      localStorage: { originsImported: 1, entriesImported: 2, originsSkipped: 0, originsFailed: 0 },
      issues: ["chrome_cookie_elevation_required"],
    } satisfies ChromeBrowserDataImportResult;
    const importMock = vi.fn().mockResolvedValueOnce(partial).mockResolvedValueOnce(successResult());
    h.platform.importChromeBrowserData = importMock;

    let tree = await settle();
    buttonByText(tree, "settings.browser.import.action")?.props.onClick();
    tree = await settle();
    const toastText = String(h.toast.mock.calls.at(-1)?.[0] ?? "");
    expect(toastText).toContain("settings.browser.import.partialAppBound(");
    expect(toastText).toContain("failed=2");

    const adminRetry = buttonByText(tree, "settings.browser.import.adminRetryAction");
    expect(adminRetry?.props.disabled).toBe(false);
    adminRetry?.props.onClick();
    tree = await settle();
    expect(importMock).toHaveBeenCalledTimes(1);
    tree = await consentToElevation(tree);
    confirmDialogAction(tree, "settings.browser.import.adminConfirmAction")?.props.onClick({
      preventDefault: vi.fn(),
    });
    tree = await settle();

    expect(importMock).toHaveBeenCalledTimes(2);
    expect(importMock.mock.calls[1]).toEqual([{ allowElevatedChromeDecryption: true }]);
    expect(openDialog(tree, "settings.browser.import.adminConfirmTitle")).toBeUndefined();
    expect(allText(tree)).toContain("settings.browser.import.success");
  });

  it("shows real success counts and skip/failure reasons without rendering raw payload values", async () => {
    const richResult = {
      success: true,
      cookies: { imported: 2, skipped: 1, failed: 1 },
      localStorage: { originsImported: 1, entriesImported: 3, originsSkipped: 0, originsFailed: 0 },
      issues: ["chrome_cookie_protection_unsupported"],
      cookieValues: ["sid=super-secret-cookie-value"],
      profilePath: "C:\\Users\\alice\\Chrome\\Default",
    } as unknown as ChromeBrowserDataImportResult;
    h.platform.importChromeBrowserData = vi.fn(async () => richResult);

    let tree = await settle();
    buttonByText(tree, "settings.browser.import.action")?.props.onClick();
    tree = await settle();

    const toastText = String(h.toast.mock.calls.at(-1)?.[0] ?? "");
    expect(toastText).toContain("settings.browser.import.success(");
    expect(toastText).toContain("cookies=2");
    expect(toastText).toContain("entries=3");
    expect(toastText).toContain("settings.browser.import.cookieProtected");
    expect(toastText).toContain("settings.browser.import.cookiesSkipped(");
    expect(toastText).toContain("settings.browser.import.cookiesFailed(");
    expect(toastText).toContain("skipped=1");
    expect(toastText).toContain("failed=1");
    const rendered = JSON.stringify({ toast: h.toast.mock.calls, text: allText(tree) });
    expect(rendered).not.toContain("super-secret-cookie-value");
    expect(rendered).not.toContain("C:\\\\Users\\\\alice");
  });

  it("redacts thrown platform errors to fixed localized copy and keeps retry available", async () => {
    const rawError = new Error("secret=C:\\Users\\alice\\Cookies cookie=super-secret-value");
    const importMock = vi
      .fn()
      .mockRejectedValueOnce(rawError)
      .mockResolvedValueOnce(successResult());
    h.platform.importChromeBrowserData = importMock;

    let tree = await settle();
    buttonByText(tree, "settings.browser.import.action")?.props.onClick();
    tree = await settle();

    expect(h.toast).toHaveBeenLastCalledWith("settings.browser.import.failed");
    expect(allText(tree)).toContain("settings.browser.import.failed");
    const rendered = JSON.stringify({ toast: h.toast.mock.calls, text: allText(tree) });
    expect(rendered).not.toContain("super-secret-value");
    expect(rendered).not.toContain("alice");
    expect(h.logger.error).toHaveBeenCalled();

    const retryButton = buttonByText(tree, "settings.browser.import.action");
    expect(retryButton?.props.disabled).toBe(false);
    retryButton?.props.onClick();
    tree = await settle();
    expect(importMock).toHaveBeenCalledTimes(2);
    expect(allText(tree)).toContain("settings.browser.import.success");
  });

  it("reports a fixed localized clear failure while logging the raw reason only", async () => {
    const rawReason = "clear_denied\u0000\nC:\\Users\\secret\\profile " + "x".repeat(200);
    const clearMock = vi
      .fn()
      .mockResolvedValueOnce({ success: false, error: rawReason })
      .mockResolvedValueOnce({ success: true });
    h.platform.clearEmbeddedBrowserData = clearMock;

    let tree = await settle();
    buttonByText(tree, "settings.browser.clearCache.action")?.props.onClick();
    tree = await settle();
    expect(h.toast).toHaveBeenCalledWith("settings.browser.clear.failed");
    expect(JSON.stringify(h.toast.mock.calls)).not.toContain("clear_denied");
    expect(h.logger.warn).toHaveBeenCalledWith(
      expect.stringContaining("清理内置浏览器数据失败"),
      expect.objectContaining({ error: rawReason, mode: "cache" }),
    );

    buttonByText(tree, "settings.browser.clearCache.action")?.props.onClick();
    await settle();
    expect(h.toast).toHaveBeenLastCalledWith("settings.browser.clearCache.success");
  });

  it("requires confirmation before enabling insecure certificates and shows a persistent warning", async () => {
    const save = vi.fn(async () => {});
    h.props.onEmbeddedBrowserAllowInsecureCertificatesChange = save;

    let tree = await settle();
    const certSwitch = switchByAria(tree, "settings.embeddedBrowserAllowInsecureCertificates");
    expect(certSwitch?.props.checked).toBe(false);
    certSwitch?.props.onCheckedChange(true);
    tree = await settle();
    expect(save).not.toHaveBeenCalled();
    const dialog = openDialog(tree, "settings.browser.insecureCertificates.confirmTitle");
    expect(dialog).toBeTruthy();
    expect(allText(dialog)).toContain("settings.browser.insecureCertificates.confirmDescription");

    const confirm = collectElements(dialog).find(
      (element) =>
        element.type === "alert-dialog-action" &&
        textOf(element).includes("settings.browser.insecureCertificates.confirmAction"),
    );
    confirm?.props.onClick({ preventDefault: vi.fn() });
    tree = await settle();
    expect(save).toHaveBeenCalledTimes(1);
    expect(save).toHaveBeenCalledWith(true);
    expect(openDialog(tree, "settings.browser.insecureCertificates.confirmTitle")).toBeUndefined();

    h.props.embeddedBrowserAllowInsecureCertificates = true;
    tree = await settle();
    expect(allText(tree)).toContain("settings.browser.insecureCertificates.enabledWarning");
    const enabledSwitch = switchByAria(tree, "settings.embeddedBrowserAllowInsecureCertificates");
    enabledSwitch?.props.onCheckedChange(false);
    await settle();
    expect(save).toHaveBeenCalledTimes(2);
    expect(save).toHaveBeenLastCalledWith(false);
  });

  it("keeps the confirmation dialog open and reports failure when certificate saving fails", async () => {
    const save = vi.fn(async () => {
      throw new Error("save failed");
    });
    h.props.onEmbeddedBrowserAllowInsecureCertificatesChange = save;

    let tree = await settle();
    switchByAria(tree, "settings.embeddedBrowserAllowInsecureCertificates")?.props.onCheckedChange(true);
    tree = await settle();
    const dialog = openDialog(tree, "settings.browser.insecureCertificates.confirmTitle");
    const confirm = collectElements(dialog).find(
      (element) =>
        element.type === "alert-dialog-action" &&
        textOf(element).includes("settings.browser.insecureCertificates.confirmAction"),
    );
    confirm?.props.onClick({ preventDefault: vi.fn() });
    tree = await settle();
    expect(save).toHaveBeenCalledWith(true);
    expect(h.toast).toHaveBeenCalledWith("settings.browser.insecureCertificates.failed");
    expect(openDialog(tree, "settings.browser.insecureCertificates.confirmTitle")).toBeTruthy();
  });

  it("fails closed when the certificate change callback is missing", async () => {
    delete h.props.onEmbeddedBrowserAllowInsecureCertificatesChange;

    let tree = await settle();
    const certSwitch = switchByAria(tree, "settings.embeddedBrowserAllowInsecureCertificates");
    expect(certSwitch?.props.disabled).toBe(true);
    expect(allText(tree)).toContain("settings.browser.insecureCertificates.unavailable");

    // Even if invoked directly, no confirmation dialog or enabled state may appear.
    certSwitch?.props.onCheckedChange(true);
    tree = await settle();
    expect(openDialog(tree, "settings.browser.insecureCertificates.confirmTitle")).toBeUndefined();
    expect(allText(tree)).not.toContain("settings.browser.insecureCertificates.enabledWarning");

    h.props.embeddedBrowserAllowInsecureCertificates = true;
    tree = await settle();
    expect(allText(tree)).toContain("settings.browser.insecureCertificates.unavailable");
    expect(allText(tree)).toContain("settings.browser.insecureCertificates.enabledWarning");
  });

  it("detects only the elevation-required result for the admin consent flow", () => {
    expect(requiresElevatedChromeImport(elevationResult())).toBe(true);
    expect(requiresElevatedChromeImport(successResult())).toBe(false);
    expect(
      requiresElevatedChromeImport({
        ...elevationResult(),
        error: "chrome_cookie_elevation_cancelled",
      }),
    ).toBe(false);
  });
});
