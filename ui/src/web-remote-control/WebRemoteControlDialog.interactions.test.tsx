import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { WebRemoteControlStatus } from "@witcode/shared";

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
    if (!left || !right) {
      return left === right;
    }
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
      if (slot.kind !== "effect") {
        throw new Error("hook slot type mismatch");
      }
      if (!depsEqual(slot.deps, deps)) {
        this.pending.push({ slot, fn, deps });
      }
    },
    memo<T>(fn: T): T {
      return fn;
    },
    jsx(type: unknown, props: Record<string, unknown> | null) {
      return { type, props: props ?? {} };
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

  const platform = {
    getWebRemoteControlStatus: vi.fn(),
    startWebRemoteControl: vi.fn(),
    stopWebRemoteControl: vi.fn(),
  };
  const clipboard = { writeText: vi.fn() };
  const toast = vi.fn();
  const logger = { info: vi.fn(), error: vi.fn() };
  const store = { user: { id: "user-1" } as { id: string } | null, requestLoginEntry: vi.fn() };
  const oauth = { activeProvider: "telegram" as const, loadingProviders: false, refreshProviders: vi.fn() };
  const disposeSubscription = vi.fn();
  const statusEvents: { handler?: (status: WebRemoteControlStatus) => void } = {};
  const formatMessage = vi.fn(
    (descriptor: { id: string }, values?: Record<string, string | number>) => {
      if (!values) {
        return descriptor.id;
      }
      const parts = Object.entries(values)
        .map(([key, value]) => `${key}=${String(value)}`)
        .join(",");
      return `${descriptor.id}(${parts})`;
    },
  );
  const intl = { formatMessage };
  const qrCode = { toDataURL: vi.fn() };
  const windowMock = { setInterval: vi.fn(() => 7), clearInterval: vi.fn() };

  return {
    hook,
    platform,
    clipboard,
    toast,
    logger,
    store,
    oauth,
    disposeSubscription,
    statusEvents,
    formatMessage,
    intl,
    qrCode,
    windowMock,
  };
});

vi.mock("react", () => ({
  memo: (fn: unknown) => h.hook.memo(fn),
  useState: (initial: unknown) => h.hook.useState(initial),
  useRef: (initial: unknown) => h.hook.useRef(initial),
  useMemo: (factory: () => unknown, deps?: unknown[]) => h.hook.useMemo(factory, deps),
  useCallback: (fn: unknown, deps?: unknown[]) => h.hook.useCallback(fn, deps),
  useEffect: (fn: () => unknown, deps?: unknown[]) => h.hook.useEffect(fn, deps),
}));

vi.mock("react/jsx-runtime", () => ({
  jsx: (type: unknown, props: Record<string, unknown> | null) => h.hook.jsx(type, props),
  jsxs: (type: unknown, props: Record<string, unknown> | null) => h.hook.jsx(type, props),
  Fragment: "Fragment",
}));

vi.mock("react/jsx-dev-runtime", () => ({
  jsxDEV: (type: unknown, props: Record<string, unknown> | null) => h.hook.jsx(type, props),
  Fragment: "Fragment",
}));

vi.mock("@/hooks/usePlatform.js", () => ({
  usePlatform: () => h.platform,
}));

vi.mock("@/hooks/useOAuth.js", () => ({
  useOAuth: () => h.oauth,
}));

vi.mock("@/hooks/useWebRemoteControlStatus.js", () => ({
  subscribeWebRemoteControlStatusChanged: vi.fn(
    (_platform: unknown, handler: (status: WebRemoteControlStatus) => void) => {
      h.statusEvents.handler = handler;
      return h.disposeSubscription;
    },
  ),
}));

vi.mock("@/store/StoreProvider.js", () => ({
  useWitCodeStore: (selector: (state: typeof h.store) => unknown) => selector(h.store),
}));

vi.mock("@/i18n/IntlProvider.js", () => ({
  useWitCodeIntl: () => ({ intl: h.intl, locale: "en-US" }),
}));

vi.mock("@/components/ui/toast.js", () => ({
  toast: h.toast,
}));

vi.mock("@/logger.js", () => ({
  logger: h.logger,
}));

vi.mock("@/components/ui/dialog.js", () => ({
  Dialog: () => null,
  DialogContent: () => null,
  DialogHeader: () => null,
  DialogTitle: () => null,
  DialogDescription: () => null,
}));

vi.mock("@/components/ui/button.js", () => ({
  Button: () => null,
}));

vi.mock("@/BotsDialog.js", () => ({
  BotsDialog: () => null,
}));

vi.mock("@/BotsDialog/shared.js", () => ({
  ProviderIcon: () => null,
}));

vi.mock("@/botsUi.js", () => ({
  getBotProviderRegionTagLabelId: () => null,
}));

vi.mock("qrcode", () => ({
  default: h.qrCode,
}));

vi.mock("lucide-react", () => {
  const Icon = () => null;
  return {
    Bot: Icon,
    CopyIcon: Icon,
    FileDown: Icon,
    LoaderCircle: Icon,
    MonitorSmartphone: Icon,
    RefreshCw: Icon,
    Smartphone: Icon,
    TriangleAlertIcon: Icon,
    Unplug: Icon,
    XIcon: Icon,
  };
});

import { WebRemoteControlDialog } from "@/web-remote-control/WebRemoteControlDialog.js";

type TestElement = { type: unknown; props: Record<string, any> };

const PAIR_CODE = "abcDEF0123456789_-AB";
const WORKSPACE_PATH = "C:\\work\\project";
const LOOPBACK_URL = `http://127.0.0.1:45123/remote#pair=${PAIR_CODE}`;

function runningStatus(overrides: Partial<WebRemoteControlStatus> = {}): WebRemoteControlStatus {
  return {
    status: "running",
    sessionId: "session-1",
    windowControlSessionId: "session-1",
    deviceToken: "device-token",
    tokenKind: "window-pairing",
    expiresAt: 1_800_000_000,
    mobileConnected: false,
    qrUrl: LOOPBACK_URL,
    connectUrl: LOOPBACK_URL,
    workspacePath: WORKSPACE_PATH,
    ...overrides,
  };
}

function collectElements(node: unknown, out: TestElement[] = []): TestElement[] {
  if (node === null || node === undefined || typeof node === "boolean") {
    return out;
  }
  if (Array.isArray(node)) {
    for (const item of node) {
      collectElements(item, out);
    }
    return out;
  }
  if (typeof node !== "object") {
    return out;
  }
  const candidate = node as { type?: unknown; props?: Record<string, unknown> };
  if ("type" in candidate && candidate.props && typeof candidate.props === "object") {
    out.push(candidate as TestElement);
    if ("children" in candidate.props) {
      collectElements(candidate.props.children, out);
    }
  }
  return out;
}

function textOf(element: TestElement | undefined): string {
  if (!element) {
    return "";
  }
  const children = element.props.children;
  if (typeof children === "string" || typeof children === "number") {
    return String(children);
  }
  if (Array.isArray(children)) {
    return children.map((child) => (typeof child === "string" ? child : "")).join("");
  }
  return "";
}

function byTestId(tree: unknown, testId: string): TestElement | undefined {
  return collectElements(tree).find((element) => element.props["data-testid"] === testId);
}

function byTypeName(tree: unknown, name: string): TestElement | undefined {
  return collectElements(tree).find(
    (element) => typeof element.type === "function" && (element.type as { name?: string }).name === name,
  );
}

function containsText(tree: unknown, text: string): boolean {
  return collectElements(tree).some((element) => textOf(element).includes(text));
}

function renderOnce(open = true): { tree: unknown; onOpenChange: ReturnType<typeof vi.fn> } {
  const onOpenChange = vi.fn();
  h.hook.begin();
  const tree = WebRemoteControlDialog({
    open,
    onOpenChange,
    workspacePath: WORKSPACE_PATH,
    remoteSessionId: "remote-session-1",
  });
  for (const effect of h.hook.pending) {
    if (effect.slot.cleanup) {
      effect.slot.cleanup();
    }
    const cleanup = effect.fn();
    effect.slot.cleanup = typeof cleanup === "function" ? (cleanup as () => void) : null;
    effect.slot.deps = effect.deps;
  }
  h.hook.pending = [];
  return { tree, onOpenChange };
}

async function flush(
  open = true,
): Promise<{ tree: unknown; onOpenChange: ReturnType<typeof vi.fn> }> {
  let last = renderOnce(open);
  for (let pass = 0; pass < 25; pass++) {
    await new Promise((resolve) => setTimeout(resolve, 0));
    if (h.hook.dirty) {
      h.hook.dirty = false;
      last = renderOnce(open);
      continue;
    }
    if (pass >= 2) {
      break;
    }
  }
  return last;
}

beforeEach(() => {
  h.hook.reset();
  h.platform.getWebRemoteControlStatus.mockReset();
  h.platform.startWebRemoteControl.mockReset();
  h.platform.stopWebRemoteControl.mockReset();
  h.clipboard.writeText.mockReset();
  h.clipboard.writeText.mockResolvedValue(undefined);
  h.toast.mockReset();
  h.logger.info.mockReset();
  h.logger.error.mockReset();
  h.store.user = { id: "user-1" };
  h.store.requestLoginEntry.mockReset();
  h.oauth.activeProvider = "telegram";
  h.oauth.loadingProviders = false;
  h.oauth.refreshProviders.mockReset();
  h.disposeSubscription.mockReset();
  h.statusEvents.handler = undefined;
  h.formatMessage.mockClear();
  h.qrCode.toDataURL.mockReset();
  h.qrCode.toDataURL.mockResolvedValue("data:image/png;base64,QR");
  h.windowMock.setInterval.mockReset();
  h.windowMock.setInterval.mockReturnValue(7);
  h.windowMock.clearInterval.mockReset();
  vi.stubGlobal("window", h.windowMock);
  vi.stubGlobal("navigator", { clipboard: h.clipboard });
});

afterEach(() => {
  h.hook.unmount();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("WebRemoteControlDialog interactions", () => {
  it("syncs idle on open and renders disabled controls", async () => {
    h.platform.getWebRemoteControlStatus.mockResolvedValue({ status: "idle" });
    h.platform.startWebRemoteControl.mockResolvedValue({ status: "idle" });

    const { tree } = await flush();

    expect(h.platform.startWebRemoteControl).toHaveBeenCalledTimes(1);
    expect(h.platform.startWebRemoteControl).toHaveBeenCalledWith({
      workspacePath: WORKSPACE_PATH,
      workspaceIdentity: undefined,
      remoteSessionId: "remote-session-1",
      initialTaskId: undefined,
    });
    expect(byTestId(tree, "web-remote-control-dialog-scroll")).toBeTruthy();
    expect(byTestId(tree, "web-remote-control-copy-link")?.props.disabled).toBe(true);
    expect(byTestId(tree, "web-remote-control-refresh-qr")?.props.disabled).toBe(true);
    expect(byTestId(tree, "web-remote-control-stop")?.props.disabled).toBe(true);
    expect(byTestId(tree, "web-remote-control-refresh-hint")?.props.children).toBe(
      "webRemoteControl.refreshQr.disabled.unavailable",
    );
    expect(byTestId(tree, "web-remote-control-copy-link-row")).toBeTruthy();
    expect(textOf(byTestId(tree, "web-remote-control-link-pending"))).toBe("");
    expect(containsText(tree, "webRemoteControl.linkPending")).toBe(true);
  });

  it("starts running, renders pairing code/qr/link, and copies link and pairing code", async () => {
    h.platform.getWebRemoteControlStatus.mockResolvedValue({ status: "idle" });
    h.platform.startWebRemoteControl.mockResolvedValue(runningStatus());

    const { tree } = await flush();

    expect(h.platform.startWebRemoteControl).toHaveBeenCalledTimes(1);
    expect(byTestId(tree, "web-remote-control-pair-code")?.props.children).toBe(PAIR_CODE);
    expect(containsText(tree, LOOPBACK_URL)).toBe(true);
    expect(containsText(tree, "webRemoteControl.loopbackNotice")).toBe(true);
    expect(containsText(tree, "webRemoteControl.pairingCode.hint")).toBe(true);
    expect(byTestId(tree, "web-remote-control-refresh-qr")?.props.disabled).toBe(false);
    expect(byTestId(tree, "web-remote-control-stop")?.props.disabled).toBe(false);
    const qrImage = collectElements(tree).find((element) => element.type === "img");
    expect(qrImage?.props.src).toBe("data:image/png;base64,QR");
    expect(h.qrCode.toDataURL).toHaveBeenCalledWith(LOOPBACK_URL, { margin: 1, width: 320 });
    expect(h.windowMock.setInterval).toHaveBeenCalledWith(expect.any(Function), 1000);

    byTestId(tree, "web-remote-control-copy-link")?.props.onClick();
    let result = await flush();
    expect(h.clipboard.writeText).toHaveBeenLastCalledWith(LOOPBACK_URL);
    expect(h.toast).toHaveBeenLastCalledWith("webRemoteControl.copyLink.copied");

    byTestId(result.tree, "web-remote-control-copy-pair-code")?.props.onClick();
    result = await flush();
    expect(h.clipboard.writeText).toHaveBeenLastCalledWith(PAIR_CODE);
    expect(h.toast).toHaveBeenLastCalledWith("webRemoteControl.pairingCode.copied");
  });

  it("reports copy failures for link and pairing code", async () => {
    h.platform.getWebRemoteControlStatus.mockResolvedValue({ status: "idle" });
    h.platform.startWebRemoteControl.mockResolvedValue(runningStatus());
    h.clipboard.writeText.mockRejectedValueOnce(new Error("denied")).mockRejectedValueOnce(new Error("denied"));

    const first = await flush();
    byTestId(first.tree, "web-remote-control-copy-link")?.props.onClick();
    const second = await flush();
    expect(h.toast).toHaveBeenLastCalledWith("webRemoteControl.copyLinkFailed(error=denied)");
    expect(h.logger.error).toHaveBeenCalled();

    byTestId(second.tree, "web-remote-control-copy-pair-code")?.props.onClick();
    await flush();
    expect(h.toast).toHaveBeenLastCalledWith("webRemoteControl.pairingCode.copyFailed(error=denied)");
  });

  it("refreshes by calling stop then start and replaces the pairing code", async () => {
    const calls: string[] = [];
    h.platform.getWebRemoteControlStatus.mockResolvedValue({ status: "idle" });
    h.platform.stopWebRemoteControl.mockImplementation(async () => {
      calls.push("stop");
    });
    h.platform.startWebRemoteControl
      .mockImplementationOnce(async () => {
        calls.push("start-1");
        return runningStatus();
      })
      .mockImplementationOnce(async () => {
        calls.push("start-2");
        return runningStatus({
          sessionId: "session-2",
          windowControlSessionId: "session-2",
          qrUrl: "http://127.0.0.1:45123/remote#pair=newPairCode1234567890",
          connectUrl: "http://127.0.0.1:45123/remote#pair=newPairCode1234567890",
        });
      });

    const { tree } = await flush();
    expect(byTestId(tree, "web-remote-control-refresh-qr")?.props.disabled).toBe(false);

    byTestId(tree, "web-remote-control-refresh-qr")?.props.onClick();
    const next = await flush();

    expect(calls).toEqual(["start-1", "stop", "start-2"]);
    expect(h.toast).toHaveBeenLastCalledWith("webRemoteControl.refreshQr.success");
    expect(byTestId(next.tree, "web-remote-control-pair-code")?.props.children).toBe(
      "newPairCode1234567890",
    );
    expect(containsText(next.tree, "webRemoteControl.refreshQr")).toBe(true);
  });

  it("stops remote control, closes the dialog, and resets to idle", async () => {
    h.platform.getWebRemoteControlStatus.mockResolvedValue({ status: "idle" });
    h.platform.startWebRemoteControl.mockResolvedValue(runningStatus());
    h.platform.stopWebRemoteControl.mockResolvedValue(undefined);

    const { tree, onOpenChange } = await flush();
    byTestId(tree, "web-remote-control-stop")?.props.onClick();
    const next = await flush();

    expect(h.platform.stopWebRemoteControl).toHaveBeenCalledTimes(1);
    expect(onOpenChange).toHaveBeenCalledWith(false);
    expect(h.toast).toHaveBeenLastCalledWith("webRemoteControl.stopSuccess");
    expect(byTestId(next.tree, "web-remote-control-stop")?.props.disabled).toBe(true);
    expect(byTestId(next.tree, "web-remote-control-copy-link")?.props.disabled).toBe(true);
  });

  it("keeps the running session when refresh stop fails", async () => {
    h.platform.getWebRemoteControlStatus.mockResolvedValue({ status: "idle" });
    h.platform.startWebRemoteControl.mockResolvedValue(runningStatus());
    h.platform.stopWebRemoteControl.mockRejectedValue(new Error("stop failed"));

    const { tree } = await flush();
    byTestId(tree, "web-remote-control-refresh-qr")?.props.onClick();
    const next = await flush();

    expect(h.platform.startWebRemoteControl).toHaveBeenCalledTimes(1);
    expect(h.toast).toHaveBeenLastCalledWith("webRemoteControl.stopFailed(error=stop failed)");
    expect(byTestId(next.tree, "web-remote-control-pair-code")?.props.children).toBe(PAIR_CODE);
    expect(byTestId(next.tree, "web-remote-control-refresh-qr")?.props.disabled).toBe(false);
  });

  it("moves to error state when refresh start fails", async () => {
    h.platform.getWebRemoteControlStatus
      .mockResolvedValueOnce({ status: "idle" })
      .mockResolvedValueOnce({ status: "idle" });
    h.platform.startWebRemoteControl
      .mockResolvedValueOnce(runningStatus())
      .mockRejectedValueOnce(new Error("bind failed"));
    h.platform.stopWebRemoteControl.mockResolvedValue(undefined);

    const { tree } = await flush();
    byTestId(tree, "web-remote-control-refresh-qr")?.props.onClick();
    const next = await flush();

    expect(h.toast).toHaveBeenLastCalledWith("webRemoteControl.refreshQr.failed(error=bind failed)");
    expect(byTestId(next.tree, "web-remote-control-qr-unavailable")).toBeTruthy();
    expect(containsText(next.tree, "bind failed")).toBe(true);
  });

  it("handles auth-required without starting and offers a local-only close path", async () => {
    h.platform.getWebRemoteControlStatus.mockResolvedValue({ status: "auth-required" });

    const { tree, onOpenChange } = await flush();

    expect(h.platform.startWebRemoteControl).not.toHaveBeenCalled();
    expect(byTestId(tree, "web-remote-control-auth-required")).toBeTruthy();
    expect(byTestId(tree, "web-remote-control-connection-card")).toBeUndefined();
    // 隐藏账号登录期间不再渲染登录按钮，避免点击后静默无反应。
    expect(byTypeName(tree, "WebRemoteControlLoginButton")).toBeUndefined();
    expect(byTestId(tree, "web-remote-control-login")).toBeUndefined();
    expect(containsText(tree, "webRemoteControl.authRequired.localOnlyNotice")).toBe(true);
    const closeButton = byTestId(tree, "web-remote-control-auth-required-close");
    expect(closeButton).toBeTruthy();
    expect(containsText(closeButton, "common.close")).toBe(true);

    closeButton?.props.onClick();
    expect(onOpenChange).toHaveBeenCalledWith(false);
    expect(h.store.requestLoginEntry).not.toHaveBeenCalled();
  });

  it("enters error state on start failure and keeps it across idle status events", async () => {
    h.platform.getWebRemoteControlStatus.mockResolvedValue({ status: "idle" });
    h.platform.startWebRemoteControl.mockRejectedValue(new Error("bind failed"));

    const { tree } = await flush();

    expect(h.toast).toHaveBeenLastCalledWith("webRemoteControl.startFailed(error=bind failed)");
    expect(byTestId(tree, "web-remote-control-qr-unavailable")).toBeTruthy();
    expect(containsText(tree, "bind failed")).toBe(true);
    expect(h.statusEvents.handler).toBeTypeOf("function");

    h.statusEvents.handler?.({ status: "idle" });
    const afterIdleEvent = await flush();
    expect(containsText(afterIdleEvent.tree, "bind failed")).toBe(true);
    expect(byTestId(afterIdleEvent.tree, "web-remote-control-qr-unavailable")).toBeTruthy();

    h.statusEvents.handler?.({ status: "auth-required" });
    const afterAuthEvent = await flush();
    expect(byTestId(afterAuthEvent.tree, "web-remote-control-auth-required")).toBeTruthy();
    expect(containsText(afterAuthEvent.tree, "bind failed")).toBe(false);
  });

  it("disables refresh while the phone is connected and shows pull-logs unavailability", async () => {
    h.platform.getWebRemoteControlStatus.mockResolvedValue({
      status: "active",
      sessionId: "session-1",
      windowControlSessionId: "session-1",
      mobileConnected: true,
      mobileDeviceInfo: {
        platform: "android",
        version: "4.2.0",
        name: "Pixel 9",
        browserPlatform: "Android",
        updatedAt: 1_800_000_000,
      },
      qrUrl: LOOPBACK_URL,
      connectUrl: LOOPBACK_URL,
      workspacePath: WORKSPACE_PATH,
    });

    const { tree } = await flush();

    expect(h.platform.startWebRemoteControl).not.toHaveBeenCalled();
    const refresh = byTestId(tree, "web-remote-control-refresh-qr");
    expect(refresh?.props.disabled).toBe(true);
    expect(refresh?.props.title).toBe("webRemoteControl.refreshQr.disabled.connected");
    expect(byTestId(tree, "web-remote-control-refresh-hint")?.props.children).toBe(
      "webRemoteControl.refreshQr.disabled.connected",
    );
    expect(byTestId(tree, "web-remote-control-pull-mobile-logs")?.props.disabled).toBe(true);
    expect(byTestId(tree, "web-remote-control-pull-mobile-logs-unavailable")?.props.children).toBe(
      "webRemoteControl.pullMobileLogsUnavailable",
    );

    refresh?.props.onClick();
    await flush();
    expect(h.platform.stopWebRemoteControl).not.toHaveBeenCalled();
  });

  it("resets to idle and cleans up polling when closed", async () => {
    h.platform.getWebRemoteControlStatus.mockResolvedValue({ status: "idle" });
    h.platform.startWebRemoteControl.mockResolvedValue(runningStatus());

    await flush(true);
    const closed = renderOnce(false);
    h.hook.dirty = false;
    const settled = await flush(false);

    expect(closed.tree).toBeTruthy();
    expect(h.windowMock.clearInterval).toHaveBeenCalledWith(7);
    expect(h.disposeSubscription).toHaveBeenCalledTimes(1);
    expect(byTestId(settled.tree, "web-remote-control-stop")?.props.disabled).toBe(true);
  });
});
