import { describe, expect, it, vi } from "vitest";
import type { IPlatformService } from "@witcode/shared";
import {
  createTauriPlatform,
  getTauriPlatformControl,
  IMPLEMENTED_PLATFORM_EVENTS,
  IMPLEMENTED_PLATFORM_METHODS,
  isPlatformEventImplemented,
  isPlatformMethodImplemented,
  normalizePrintPageToPdfResult,
  PLATFORM_METHOD_NOT_IMPLEMENTED_PREFIX,
  readBrowserViewNavigatedUrl,
  TAURI_PLATFORM_EVENT,
  WITCODE_PLATFORM_RESPOND_COMMAND,
  type PlatformFailure,
} from "./tauriPlatform.js";
import { registerBrowserPlaceholderGuest } from "./sandboxWebview.js";

type PlatformListener = (event: { payload: unknown }) => void;

const flush = () => new Promise<void>((resolve) => setTimeout(resolve, 0));

// IPlatformService event signatures are intentionally loose in the shared types;
// route through a typed helper so tests can deliver payloads of any shape.
function onSettings(platform: IPlatformService, handler: (payload: unknown) => void): () => void {
  return platform.onSettingsChanged!(handler as unknown as () => void);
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

function createBackend() {
  const calls: Array<{ command: string; args?: Record<string, unknown> }> = [];
  const listeners = new Set<PlatformListener>();
  let unlistenCount = 0;
  let listenCount = 0;
  let subscriptionSeq = 0;
  const nextSubscriptionId = () => {
    subscriptionSeq += 1;
    return `sub-${subscriptionSeq}`;
  };
  const state = {
    subscribeDelayMs: 0,
    failListen: 0,
    nextSubscriptionId,
    call: async (method: string, _args: unknown[]): Promise<unknown> => {
      throw `Platform method not implemented: ${method}`;
    },
    subscribe: async (_event: string, _args: unknown[]): Promise<unknown> => ({
      subscriptionId: nextSubscriptionId(),
    }),
    unsubscribe: async (_subscriptionId: string): Promise<unknown> => undefined,
    respond: async (
      _event: string,
      _requestId: string,
      _response: unknown,
    ): Promise<unknown> => null,
    calls,
    emit(subscriptionId: string, payload: unknown) {
      for (const listener of [...listeners]) {
        listener({ payload: { subscriptionId, payload } });
      }
    },
    emitRaw(payload: unknown) {
      for (const listener of [...listeners]) {
        listener({ payload });
      }
    },
    get unlistenCount() {
      return unlistenCount;
    },
    get listenCount() {
      return listenCount;
    },
    get listenerCount() {
      return listeners.size;
    },
  };
  const invoke = async (command: string, args?: Record<string, unknown>): Promise<unknown> => {
    calls.push({ command, args });
    if (command === "witcode_platform_call") {
      return state.call(
        String(args?.method),
        Array.isArray(args?.args) ? (args.args as unknown[]) : [],
      );
    }
    if (command === "witcode_platform_subscribe") {
      if (state.subscribeDelayMs > 0) {
        await new Promise((resolve) => setTimeout(resolve, state.subscribeDelayMs));
      }
      return state.subscribe(
        String(args?.event),
        Array.isArray(args?.args) ? (args.args as unknown[]) : [],
      );
    }
    if (command === "witcode_platform_unsubscribe") {
      return state.unsubscribe(String(args?.subscriptionId));
    }
    if (command === "witcode_platform_respond") {
      return state.respond(
        String(args?.event),
        String(args?.requestId),
        args?.response,
      );
    }
    if (command === "witcode_hub_peer_connect") {
      const role = String(args?.role);
      return {
        role,
        connected: true,
        ownerLabel: "main",
        generation: 1,
        pendingCount: 0,
        listenerCount: role === "plugin-ui" ? 1 : 0,
      };
    }
    if (command === "witcode_hub_peer_disconnect") {
      return {
        role: String(args?.role),
        connected: false,
        ownerLabel: null,
        generation: 1,
        pendingCount: 0,
        listenerCount: 0,
      };
    }
    throw new Error(`unexpected command: ${command}`);
  };
  const listen = async <T,>(
    event: string,
    handler: (event: { payload: T }) => void,
  ): Promise<() => void> => {
    if (!event.startsWith("witcode://")) {
      throw new Error(`unexpected event: ${event}`);
    }
    listenCount += 1;
    if (state.failListen > 0) {
      state.failListen -= 1;
      throw new Error("listen failed");
    }
    const listener = handler as PlatformListener;
    listeners.add(listener);
    return () => {
      unlistenCount += 1;
      listeners.delete(listener);
    };
  };
  return { state, invoke, listen };
}

function createStorage(initial?: Record<string, string>) {
  const data = new Map<string, string>(Object.entries(initial ?? {}));
  return {
    data,
    getItem: (key: string) => (data.has(key) ? data.get(key)! : null),
    setItem: (key: string, value: string) => {
      data.set(key, value);
    },
    removeItem: (key: string) => {
      data.delete(key);
    },
  };
}

describe("createTauriPlatform", () => {
  it("reports honest synchronous properties and unavailable capabilities", () => {
    const backend = createBackend();
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
      isLocalDevelopmentRuntime: false,
      deviceId: "device-1",
    });
    expect(platform.isLocalDevelopmentRuntime).toBe(false);
    expect(platform.canOpenLocalFiles).toBe(true);
    expect(platform.canSelectFilePath).toBe(true);
    expect(platform.pluginSandbox).toBeDefined();
    expect(typeof platform.pluginSandbox!.onPorts).toBe("function");
    expect(typeof platform.pluginSandbox!.getOwnerWebContentsId).toBe("function");
    expect(typeof platform.pluginSandbox!.disposeSandbox).toBe("function");
    expect(platform.microphone).toBeDefined();
    expect(typeof platform.microphone!.ensureAccess).toBe("function");
    expect(typeof platform.microphone!.resetAccess).toBe("function");
    expect(typeof platform.microphone!.openSettings).toBe("function");
    expect(
      (platform as unknown as { cuaPermissionOnboardingSupported?: unknown })
        .cuaPermissionOnboardingSupported,
    ).toBe(false);
    expect(platform.createLocalMediaPreviewUrl).toBeUndefined();
    expect(platform.getDeviceId()).toBe("device-1");
    expect(platform.getPathForFile?.({})).toBeNull();
    expect(platform.getWindowControlsOverlayMetrics?.()).toBeNull();
    // Thenable / inspect probes must not be turned into platform calls.
    expect((platform as unknown as { then?: unknown }).then).toBeUndefined();
    expect((platform as unknown as { toJSON?: unknown }).toJSON).toBeUndefined();
    // Creating the platform must not connect hub peers or call the bridge.
    expect(backend.state.listenCount).toBe(0);
    expect(backend.state.calls).toHaveLength(0);
  });

  it("exposes truthful capability probes for implemented and unimplemented bridge members", () => {
    expect(IMPLEMENTED_PLATFORM_METHODS).toHaveLength(129);
    expect(new Set(IMPLEMENTED_PLATFORM_METHODS).size).toBe(129);
    expect(IMPLEMENTED_PLATFORM_EVENTS).toHaveLength(47);
    expect(new Set(IMPLEMENTED_PLATFORM_EVENTS).size).toBe(47);
    expect(IMPLEMENTED_PLATFORM_METHODS).toContain("openUpdateStatusWindow");
    expect(IMPLEMENTED_PLATFORM_METHODS).toContain("printPageToPdf");
    expect(IMPLEMENTED_PLATFORM_METHODS).toContain("browserViewPromoteDraftTabs");
    expect(IMPLEMENTED_PLATFORM_METHODS).toContain("browserViewSuspendReady");
    expect(IMPLEMENTED_PLATFORM_METHODS).toContain("browserViewEnsureResident");
    for (const method of [
      "resolveEmbeddedBrowserPermissionPrompt",
      "getEmbeddedBrowserSitePermissions",
      "setEmbeddedBrowserSitePermission",
      "resetEmbeddedBrowserSitePermission",
      "clearEmbeddedBrowserSitePermissions",
      "resolveBrowserPreviewSource",
      "signBrowserPreviewUrl",
      "browserViewGoBack",
      "browserViewGoForward",
      "browserViewReload",
      "browserViewStop",
      "browserViewGetViewState",
    ]) {
      expect(IMPLEMENTED_PLATFORM_METHODS).toContain(method);
      expect(isPlatformMethodImplemented(method)).toBe(true);
    }
    for (const method of [
      "browserViewScreenshotSurfaceReady",
      "importChromeBrowserData",
      "clearEmbeddedBrowserData",
      "openChromeExtensionDirectory",
      "openBrowserExtensionsPage",
    ]) {
      expect(IMPLEMENTED_PLATFORM_METHODS).toContain(method);
      expect(isPlatformMethodImplemented(method)).toBe(true);
    }
    expect(IMPLEMENTED_PLATFORM_METHODS).not.toContain("createLocalMediaPreviewUrl");
    expect(isPlatformMethodImplemented("printPageToPdf")).toBe(true);
    expect(isPlatformMethodImplemented("openUpdateStatusWindow")).toBe(true);
    expect(isPlatformMethodImplemented("browserViewPromoteDraftTabs")).toBe(true);
    expect(isPlatformMethodImplemented("browserViewSuspendReady")).toBe(true);
    expect(isPlatformMethodImplemented("browserViewEnsureResident")).toBe(true);
    expect(isPlatformMethodImplemented("openChromeExtensionDirectory")).toBe(true);
    expect(isPlatformMethodImplemented("importChromeBrowserData")).toBe(true);
    expect(isPlatformMethodImplemented("clearEmbeddedBrowserData")).toBe(true);
    expect(isPlatformMethodImplemented("openBrowserExtensionsPage")).toBe(true);
    expect(isPlatformMethodImplemented("browserViewScreenshotSurfaceReady")).toBe(true);
    expect(isPlatformEventImplemented("onSettingsChanged")).toBe(true);
    expect(isPlatformEventImplemented("onBrowserViewCloseTab")).toBe(true);
    for (const event of [
      "onBrowserViewSuspend",
      "onBrowserViewRestore",
      "onBrowserViewReady",
      "onBrowserViewState",
      "onBrowserViewOperation",
      "onBrowserViewVisibility",
      "onBrowserViewDownloadStarted",
      "onEmbeddedBrowserPermissionPrompt",
      "onBrowserViewScreenshotSurfacePrepare",
      "onBrowserViewScreenshotSurfaceRelease",
    ]) {
      expect(isPlatformEventImplemented(event)).toBe(true);
    }
    expect(isPlatformEventImplemented("onAppControlNavigation")).toBe(false);

    const backend = createBackend();
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });

    // Implemented capabilities are callable functions.
    expect(typeof platform.printPageToPdf).toBe("function");
    expect(typeof platform.openUpdateStatusWindow).toBe("function");
    expect(typeof platform.saveFile).toBe("function");
    expect(typeof platform.browserViewAttachGuest).toBe("function");
    expect(typeof platform.browserViewPromoteDraftTabs).toBe("function");
    expect(typeof platform.browserViewSuspendReady).toBe("function");
    expect(typeof platform.browserViewEnsureResident).toBe("function");
    expect(typeof platform.browserViewScreenshotSurfaceReady).toBe("function");
    expect(typeof platform.importChromeBrowserData).toBe("function");
    expect(typeof platform.clearEmbeddedBrowserData).toBe("function");
    expect(typeof platform.openChromeExtensionDirectory).toBe("function");
    expect(typeof platform.openBrowserExtensionsPage).toBe("function");
    expect(typeof platform.openFeedback).toBe("function");
    expect(typeof platform.onSettingsChanged).toBe("function");
    expect(typeof platform.onBrowserViewViewportChanged).toBe("function");
    expect(typeof platform.onBrowserViewSuspend).toBe("function");
    expect(typeof platform.onBrowserViewRestore).toBe("function");
    expect(typeof platform.onBrowserViewReady).toBe("function");
    expect(typeof platform.onBrowserViewState).toBe("function");
    expect(typeof platform.onBrowserViewOperation).toBe("function");
    expect(typeof platform.onBrowserViewVisibility).toBe("function");
    expect(typeof platform.onBrowserViewDownloadStarted).toBe("function");
    expect(typeof platform.onEmbeddedBrowserPermissionPrompt).toBe("function");
    expect(typeof platform.onBrowserViewScreenshotSurfacePrepare).toBe("function");
    expect(typeof platform.onBrowserViewScreenshotSurfaceRelease).toBe("function");

    // Remaining unimplemented contract members must be undefined so `if (!platform.x)` /
    // `typeof platform.x === "function"` probes are accurate.
    expect(platform.createLocalMediaPreviewUrl).toBeUndefined();
    expect((platform as unknown as Record<string, unknown>).someUnknownFutureMethod).toBeUndefined();

    const unimplementedEvents = ["onAppControlNavigation"] as const;
    for (const event of unimplementedEvents) {
      expect(
        (platform as unknown as Record<string, unknown>)[event],
        `${event} must be undefined`,
      ).toBeUndefined();
    }

    // Pure capability probing must never invoke the bridge or register listeners.
    expect(backend.state.calls).toHaveLength(0);
    expect(backend.state.listenCount).toBe(0);
  });

  it("connects the plugin-ui and session-agent hub peers on demand", async () => {
    const backend = createBackend();
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    const control = getTauriPlatformControl(platform)!;
    await expect(control.startPluginUiPeer(null)).resolves.toMatchObject({
      role: "plugin-ui",
      connected: true,
    });
    await expect(control.startSessionPeer()).resolves.toMatchObject({
      role: "session-agent",
      connected: true,
    });
    expect(backend.state.listenCount).toBe(4);
    expect(
      backend.state.calls
        .filter((entry) => entry.command === "witcode_hub_peer_connect")
        .map((entry) => entry.args?.role),
    ).toEqual(["plugin-ui", "session-agent"]);
    expect(backend.state.listenerCount).toBe(4);
    await control.dispose();
    expect(backend.state.listenerCount).toBe(0);
    expect(
      backend.state.calls
        .filter((entry) => entry.command === "witcode_hub_peer_disconnect")
        .map((entry) => entry.args?.role),
    ).toEqual(["plugin-ui", "session-agent"]);
  });

  it("forwards async methods with positional args and returns Rust results", async () => {
    const backend = createBackend();
    backend.state.call = async (method, args) => ({
      method,
      args,
      ok: true,
      nullable: null,
    });
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    const custom = platform as unknown as {
      openInEditor: (...args: unknown[]) => Promise<unknown>;
    };
    const options = { nested: true };
    await expect(custom.openInEditor("vscode", "/tmp/ws", options, 3)).resolves.toEqual({
      method: "openInEditor",
      args: ["vscode", "/tmp/ws", options, 3],
      ok: true,
      nullable: null,
    });
    expect(backend.state.calls[0]).toEqual({
      command: "witcode_platform_call",
      args: { method: "openInEditor", args: ["vscode", "/tmp/ws", options, 3] },
    });

    backend.state.call = async (method) => {
      if (method === "getDesktopWindowChromeState") {
        return {
          isMaximized: false,
          isTransforming: false,
          macOSMajorVersion: null,
          supportsNativeRoundedCorners: true,
        };
      }
      if (method === "getSystemLanguageTag") return null;
      return "zh-CN";
    };
    await expect(platform.getDesktopWindowChromeState?.()).resolves.toEqual({
      isMaximized: false,
      isTransforming: false,
      macOSMajorVersion: null,
      supportsNativeRoundedCorners: true,
    });
    await expect(platform.getSystemLanguageTag?.()).resolves.toBeNull();
    await expect(platform.getSystemLocale?.()).resolves.toBe("zh-CN");
  });

  it("forwards getComputerUsername and normalizes invalid results", async () => {
    const backend = createBackend();
    backend.state.call = async (method) => (method === "getComputerUsername" ? "Admin" : null);
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    await expect(platform.getComputerUsername?.()).resolves.toBe("Admin");
    expect(backend.state.calls[0]).toEqual({
      command: "witcode_platform_call",
      args: { method: "getComputerUsername", args: [] },
    });

    const invalidBackend = createBackend();
    invalidBackend.state.call = async () => null;
    const invalidPlatform = createTauriPlatform({
      invoke: invalidBackend.invoke,
      listen: invalidBackend.listen,
    });
    await expect(invalidPlatform.getComputerUsername?.()).resolves.toBe("");
  });

  it("forwards the G8 B1 browser bridge methods to witcode_platform_call", async () => {
    const backend = createBackend();
    backend.state.call = async (method) => {
      if (method === "browserViewRestoreTabs") return [{ tabId: "tab-1" }];
      if (method === "browserViewAttachGuest") return { ok: true, guestGeneration: 1 };
      if (method === "browserViewDetachGuest") return true;
      if (method === "captureBrowserGuestPage") return { success: false, error: "guest_not_found" };
      return null;
    };
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    await expect(
      platform.browserViewRestoreTabs!({ workspaceKey: "ws", sessionId: "s" }),
    ).resolves.toEqual([{ tabId: "tab-1" }]);
    await expect(
      platform.browserViewReportResidency!({
        tabId: "tab-1",
        workspaceKey: "ws",
        sessionId: "s",
        selected: true,
        visible: true,
        currentTask: true,
        loading: false,
      }),
    ).resolves.toBeNull();
    await expect(
      platform.browserViewUpdateViewport!({ tabId: "tab-1", viewport: { width: 800, height: 600 } }),
    ).resolves.toBeNull();
    await expect(
      platform.browserViewUpdateViewport!({ tabId: "tab-1", viewport: null }),
    ).resolves.toBeNull();
    await expect(
      platform.browserViewAttachGuest!({ key: "tab-1", webContentsId: 41, active: true }),
    ).resolves.toEqual({ ok: true, guestGeneration: 1 });
    await expect(
      platform.browserViewDetachGuest!({ key: "tab-1", webContentsId: 41 }),
    ).resolves.toBe(true);
    await expect(
      platform.browserViewCloseTab!({ tabId: "tab-1", workspaceKey: "ws", sessionId: "s" }),
    ).resolves.toBeNull();
    await expect(
      platform.browserViewLoadUrl!({ webContentsId: 41, url: "https://example.test/" }),
    ).resolves.toBeUndefined();
    await expect(
      platform.captureBrowserGuestPage!({ webContentsId: 41 }),
    ).resolves.toEqual({ success: false, error: "guest_not_found" });

    expect(
      backend.state.calls.map((entry) => [entry.command, entry.args?.method, entry.args?.args]),
    ).toEqual([
      [
        "witcode_platform_call",
        "browserViewRestoreTabs",
        [{ workspaceKey: "ws", sessionId: "s" }],
      ],
      [
        "witcode_platform_call",
        "browserViewReportResidency",
        [
          {
            tabId: "tab-1",
            workspaceKey: "ws",
            sessionId: "s",
            selected: true,
            visible: true,
            currentTask: true,
            loading: false,
          },
        ],
      ],
      [
        "witcode_platform_call",
        "browserViewUpdateViewport",
        [{ tabId: "tab-1", viewport: { width: 800, height: 600 } }],
      ],
      ["witcode_platform_call", "browserViewUpdateViewport", [{ tabId: "tab-1", viewport: null }]],
      [
        "witcode_platform_call",
        "browserViewAttachGuest",
        [{ key: "tab-1", webContentsId: 41, active: true }],
      ],
      ["witcode_platform_call", "browserViewDetachGuest", [{ key: "tab-1", webContentsId: 41 }]],
      [
        "witcode_platform_call",
        "browserViewCloseTab",
        [{ tabId: "tab-1", workspaceKey: "ws", sessionId: "s" }],
      ],
      [
        "witcode_platform_call",
        "browserViewLoadUrl",
        [{ webContentsId: 41, url: "https://example.test/" }],
      ],
      ["witcode_platform_call", "captureBrowserGuestPage", [{ webContentsId: 41 }]],
    ]);
  });

  it("forwards browser guest history, reload, stop and cold view-state reads", async () => {
    const backend = createBackend();
    const viewState = {
      workspaceKey: "ws",
      sessionId: "s",
      tabId: "tab-1",
      browserId: "browser-1",
      browserGeneration: 1,
      url: "https://example.test/",
      title: "Example",
      loading: false,
      canGoBack: true,
      canGoForward: false,
    };
    backend.state.call = async (method) =>
      method === "browserViewGetViewState" ? viewState : null;
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    await expect(
      platform.browserViewGoBack!({ webContentsId: 41 }),
    ).resolves.toBeNull();
    await expect(
      platform.browserViewGoForward!({ webContentsId: 41 }),
    ).resolves.toBeNull();
    await expect(platform.browserViewReload!({ webContentsId: 41 })).resolves.toBeNull();
    await expect(platform.browserViewStop!({ webContentsId: 41 })).resolves.toBeNull();
    await expect(
      platform.browserViewGetViewState!({ webContentsId: 41 }),
    ).resolves.toEqual(viewState);
    expect(
      backend.state.calls.map((entry) => [entry.args?.method, entry.args?.args]),
    ).toEqual([
      ["browserViewGoBack", [{ webContentsId: 41 }]],
      ["browserViewGoForward", [{ webContentsId: 41 }]],
      ["browserViewReload", [{ webContentsId: 41 }]],
      ["browserViewStop", [{ webContentsId: 41 }]],
      ["browserViewGetViewState", [{ webContentsId: 41 }]],
    ]);
  });

  it("forwards G8 B2 residency methods and openUpdateStatusWindow", async () => {
    const backend = createBackend();
    backend.state.call = async (method) => {
      if (method === "browserViewPromoteDraftTabs") return ["tab-1"];
      return null;
    };
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    await expect(
      platform.browserViewPromoteDraftTabs!({
        tabIds: ["tab-1"],
        workspaceKey: "ws",
        sessionId: "s",
      }),
    ).resolves.toEqual(["tab-1"]);
    await expect(
      platform.browserViewSuspendReady!({ tabId: "tab-1", generation: 2 }),
    ).resolves.toBeNull();
    await expect(
      platform.browserViewEnsureResident!({
        tabId: "tab-1",
        workspaceKey: "ws",
        sessionId: "s",
      }),
    ).resolves.toBeNull();
    await expect(platform.openUpdateStatusWindow!()).resolves.toBeNull();

    expect(
      backend.state.calls.map((entry) => [entry.args?.method, entry.args?.args]),
    ).toEqual([
      [
        "browserViewPromoteDraftTabs",
        [{ tabIds: ["tab-1"], workspaceKey: "ws", sessionId: "s" }],
      ],
      ["browserViewSuspendReady", [{ tabId: "tab-1", generation: 2 }]],
      [
        "browserViewEnsureResident",
        [{ tabId: "tab-1", workspaceKey: "ws", sessionId: "s" }],
      ],
      ["openUpdateStatusWindow", []],
    ]);
  });

  it("forwards embedded-browser permission and preview resolution methods", async () => {
    const backend = createBackend();
    backend.state.call = async (method) => {
      if (method === "getEmbeddedBrowserSitePermissions") {
        return { "https://example.test": { notifications: "allow" } };
      }
      if (method === "resolveBrowserPreviewSource") return "file:///C:/tmp/preview.html";
      if (method === "signBrowserPreviewUrl") {
        return { success: true, url: "witcode-html://1.aaaa.bbbb/x/index.html" };
      }
      return null;
    };
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    const resolveRequest = {
      requestId: "req-1",
      resolution: { action: "allow-session" as const },
    };
    expect(platform.resolveEmbeddedBrowserPermissionPrompt?.(resolveRequest)).toBeUndefined();
    await expect(platform.getEmbeddedBrowserSitePermissions?.()).resolves.toEqual({
      "https://example.test": { notifications: "allow" },
    });
    await expect(
      platform.setEmbeddedBrowserSitePermission?.({
        origin: "https://example.test",
        permission: "notifications",
        state: "deny",
      }),
    ).resolves.toBeNull();
    await expect(
      platform.resetEmbeddedBrowserSitePermission?.({ origin: "https://example.test" }),
    ).resolves.toBeNull();
    await expect(platform.clearEmbeddedBrowserSitePermissions?.()).resolves.toBeNull();
    await expect(
      platform.resolveBrowserPreviewSource?.("witcode-html://preview/abc"),
    ).resolves.toBe("file:///C:/tmp/preview.html");
    await expect(
      platform.signBrowserPreviewUrl?.({
        workspaceRoot: "C:\\work\\demo",
        filePath: "file:///C:/work/demo/index.html",
      }),
    ).resolves.toEqual({ success: true, url: "witcode-html://1.aaaa.bbbb/x/index.html" });
    await flush();

    expect(
      backend.state.calls.map((entry) => [entry.args?.method, entry.args?.args]),
    ).toEqual([
      ["resolveEmbeddedBrowserPermissionPrompt", [resolveRequest]],
      ["getEmbeddedBrowserSitePermissions", []],
      [
        "setEmbeddedBrowserSitePermission",
        [{ origin: "https://example.test", permission: "notifications", state: "deny" }],
      ],
      ["resetEmbeddedBrowserSitePermission", [{ origin: "https://example.test" }]],
      ["clearEmbeddedBrowserSitePermissions", []],
      ["resolveBrowserPreviewSource", ["witcode-html://preview/abc"]],
      [
        "signBrowserPreviewUrl",
        [{ workspaceRoot: "C:\\work\\demo", filePath: "file:///C:/work/demo/index.html" }],
      ],
    ]);
  });

  it("forwards G8 S5 Chrome data, extension and screenshot-surface methods", async () => {
    const backend = createBackend();
    const importResult = {
      success: true,
      cookies: { imported: 2, skipped: 0, failed: 0 },
      localStorage: { originsImported: 1, entriesImported: 3, originsSkipped: 0, originsFailed: 0 },
    };
    backend.state.call = async (method) => {
      if (method === "importChromeBrowserData") return importResult;
      if (method === "clearEmbeddedBrowserData") return { success: true };
      if (method === "openChromeExtensionDirectory") {
        return { success: true, directory: "C:\\ext" };
      }
      if (method === "openBrowserExtensionsPage") {
        return { result: "opened", url: "chrome://extensions" };
      }
      return null;
    };
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    const surfacePayload = { tabId: "tab-1" };
    await expect(platform.importChromeBrowserData?.()).resolves.toEqual(importResult);
    await expect(
      platform.importChromeBrowserData?.({ allowElevatedChromeDecryption: true }),
    ).resolves.toEqual(importResult);
    await expect(platform.clearEmbeddedBrowserData?.("cache")).resolves.toEqual({ success: true });
    await expect(platform.openChromeExtensionDirectory?.()).resolves.toEqual({
      success: true,
      directory: "C:\\ext",
    });
    await expect(platform.openBrowserExtensionsPage?.("chrome")).resolves.toEqual({
      result: "opened",
      url: "chrome://extensions",
    });
    expect(platform.browserViewScreenshotSurfaceReady?.(surfacePayload as never)).toBeUndefined();
    await flush();

    expect(
      backend.state.calls.map((entry) => [entry.args?.method, entry.args?.args]),
    ).toEqual([
      ["importChromeBrowserData", []],
      ["importChromeBrowserData", [{ allowElevatedChromeDecryption: true }]],
      ["clearEmbeddedBrowserData", ["cache"]],
      ["openChromeExtensionDirectory", []],
      ["openBrowserExtensionsPage", ["chrome"]],
      ["browserViewScreenshotSurfaceReady", [surfacePayload]],
    ]);
  });

  it("subscribes to G8 S5 screenshot-surface prepare/release events", async () => {
    const backend = createBackend();
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    const received: Array<[string, unknown]> = [];
    const disposers = [
      platform.onBrowserViewScreenshotSurfacePrepare!((payload) =>
        received.push(["prepare", payload]),
      ),
      platform.onBrowserViewScreenshotSurfaceRelease!((payload) =>
        received.push(["release", payload]),
      ),
    ];
    await flush();
    expect(
      backend.state.calls
        .filter((entry) => entry.command === "witcode_platform_subscribe")
        .map((entry) => entry.args?.event),
    ).toEqual(["onBrowserViewScreenshotSurfacePrepare", "onBrowserViewScreenshotSurfaceRelease"]);
    backend.state.emit("sub-1", { requestId: "prepare-1" });
    backend.state.emit("sub-2", { requestId: "release-1" });
    expect(received).toEqual([
      ["prepare", { requestId: "prepare-1" }],
      ["release", { requestId: "release-1" }],
    ]);
    for (const dispose of disposers) dispose();
    await flush();
    expect(
      backend.state.calls.filter((entry) => entry.command === "witcode_platform_unsubscribe"),
    ).toHaveLength(2);
  });

  it("uses a resolved browserViewLoadUrl URL for placeholder state when provided", async () => {
    expect(readBrowserViewNavigatedUrl("witcode-html://abc/root/index.html", "file:///ws/index.html")).toBe(
      "witcode-html://abc/root/index.html",
    );
    expect(readBrowserViewNavigatedUrl({ url: "https://example.test/final" }, "https://example.test/")).toBe(
      "https://example.test/final",
    );
    expect(readBrowserViewNavigatedUrl({ url: "not-a-url" }, "https://example.test/")).toBe(
      "https://example.test/",
    );
    expect(readBrowserViewNavigatedUrl(null, "file:///ws/index.html")).toBe("file:///ws/index.html");

    const backend = createBackend();
    let loadResult: unknown = "witcode-html://signed/root/index.html";
    backend.state.call = async (method) => (method === "browserViewLoadUrl" ? loadResult : null);
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    const urls: string[] = [];
    const unregister = registerBrowserPlaceholderGuest({
      webContentsId: 51,
      onNavigate: (url) => urls.push(url),
    });
    try {
      await platform.browserViewLoadUrl!({
        webContentsId: 51,
        url: "file:///C:/ws/index.html",
      });
      expect(urls).toEqual(["witcode-html://signed/root/index.html"]);

      loadResult = { url: "https://example.test/final" };
      await platform.browserViewLoadUrl!({
        webContentsId: 51,
        url: "https://example.test/start",
      });
      expect(urls).toEqual([
        "witcode-html://signed/root/index.html",
        "https://example.test/final",
      ]);

      loadResult = null;
      await platform.browserViewLoadUrl!({
        webContentsId: 51,
        url: "https://example.test/plain",
      });
      expect(urls).toEqual([
        "witcode-html://signed/root/index.html",
        "https://example.test/final",
        "https://example.test/plain",
      ]);
    } finally {
      unregister();
    }
  });

  it("subscribes to G8 B2 browser residency and download events", async () => {
    const backend = createBackend();
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    const received: Array<[string, unknown]> = [];
    const disposers = [
      platform.onBrowserViewSuspend!((payload) => received.push(["suspend", payload])),
      platform.onBrowserViewRestore!((payload) => received.push(["restore", payload])),
      platform.onBrowserViewReady!((payload) => received.push(["ready", payload])),
      platform.onBrowserViewState!((payload) => received.push(["state", payload])),
      platform.onBrowserViewOperation!((payload) => received.push(["operation", payload])),
      platform.onBrowserViewVisibility!((payload) => received.push(["visibility", payload])),
      platform.onBrowserViewDownloadStarted!((payload) => received.push(["download", payload])),
      platform.onEmbeddedBrowserPermissionPrompt!((payload) =>
        received.push(["permissionPrompt", payload]),
      ),
    ];
    await flush();
    const eventNames = [
      "onBrowserViewSuspend",
      "onBrowserViewRestore",
      "onBrowserViewReady",
      "onBrowserViewState",
      "onBrowserViewOperation",
      "onBrowserViewVisibility",
      "onBrowserViewDownloadStarted",
      "onEmbeddedBrowserPermissionPrompt",
    ];
    expect(
      backend.state.calls
        .filter((entry) => entry.command === "witcode_platform_subscribe")
        .map((entry) => entry.args?.event),
    ).toEqual(eventNames);
    const markers = [
      "suspend",
      "restore",
      "ready",
      "state",
      "operation",
      "visibility",
      "download",
      "permissionPrompt",
    ];
    markers.forEach((marker, index) => backend.state.emit(`sub-${index + 1}`, { marker }));
    expect(received).toEqual(markers.map((marker) => [marker, { marker }]));
    for (const dispose of disposers) dispose();
    await flush();
    expect(
      backend.state.calls.filter((entry) => entry.command === "witcode_platform_unsubscribe"),
    ).toHaveLength(8);
  });

  it("notifies the browser placeholder after browserViewLoadUrl and decodes capture base64", async () => {
    const backend = createBackend();
    backend.state.call = async (method) => {
      if (method === "captureBrowserGuestPage") {
        return {
          success: true,
          dataBase64: "YWJj",
          mimeType: "image/png",
          size: 3,
        };
      }
      return null;
    };
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    const urls: string[] = [];
    const unregister = registerBrowserPlaceholderGuest({
      webContentsId: 41,
      onNavigate: (url) => urls.push(url),
    });
    try {
      await expect(
        platform.browserViewLoadUrl!({ webContentsId: 41, url: "https://example.test/page" }),
      ).resolves.toBeUndefined();
      expect(urls).toEqual(["https://example.test/page"]);
      await platform.browserViewLoadUrl!({ webContentsId: 99, url: "https://example.test/other" });
      expect(urls).toEqual(["https://example.test/page"]);
    } finally {
      unregister();
    }
    await platform.browserViewLoadUrl!({ webContentsId: 41, url: "https://example.test/after" });
    expect(urls).toEqual(["https://example.test/page"]);

    const shot = await platform.captureBrowserGuestPage!({ webContentsId: 41 });
    expect(shot.success).toBe(true);
    expect(shot.data).toBeInstanceOf(ArrayBuffer);
    expect(Array.from(new Uint8Array(shot.data!))).toEqual([97, 98, 99]);

    backend.state.call = async () => ({ success: true, dataBase64: "%%%not-base64%%%" });
    await expect(platform.captureBrowserGuestPage!({ webContentsId: 41 })).resolves.toEqual({
      success: false,
      error: "capture_failed",
    });

    backend.state.call = async () => ({ success: false, error: "capture_timeout" });
    await expect(platform.captureBrowserGuestPage!({ webContentsId: 41 })).resolves.toEqual({
      success: false,
      error: "capture_timeout",
    });

    backend.state.call = async () => "not-an-object";
    await expect(platform.captureBrowserGuestPage!({ webContentsId: 41 })).resolves.toEqual({
      success: false,
      error: "capture_failed",
    });

    const existing = new ArrayBuffer(2);
    backend.state.call = async () => ({ success: true, data: existing });
    const passthrough = await platform.captureBrowserGuestPage!({ webContentsId: 41 });
    expect(passthrough.success).toBe(true);
    expect(passthrough.data).toBe(existing);
  });

  it("subscribes to G8 B1 browser events through the platform event bridge", async () => {
    const backend = createBackend();
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    const closes: unknown[] = [];
    const viewports: unknown[] = [];
    const disposeClose = platform.onBrowserViewCloseTab!((payload) => closes.push(payload));
    const disposeViewport = platform.onBrowserViewViewportChanged!((payload) =>
      viewports.push(payload),
    );
    await flush();
    expect(
      backend.state.calls
        .filter((entry) => entry.command === "witcode_platform_subscribe")
        .map((entry) => entry.args),
    ).toEqual([
      { event: "onBrowserViewCloseTab", args: [] },
      { event: "onBrowserViewViewportChanged", args: [] },
    ]);
    backend.state.emit("sub-1", {
      tabId: "tab-1",
      workspaceKey: "ws",
      sessionId: "s",
      reason: "recovery-orphan",
    });
    backend.state.emit("sub-2", {
      workspaceKey: "ws",
      sessionId: "s",
      tabId: "tab-1",
      browserId: "unclaimed-iab",
      browserGeneration: 1,
      viewport: { width: 800, height: 600 },
    });
    expect(closes).toEqual([
      { tabId: "tab-1", workspaceKey: "ws", sessionId: "s", reason: "recovery-orphan" },
    ]);
    expect(viewports).toEqual([
      {
        workspaceKey: "ws",
        sessionId: "s",
        tabId: "tab-1",
        browserId: "unclaimed-iab",
        browserGeneration: 1,
        viewport: { width: 800, height: 600 },
      },
    ]);
    disposeClose();
    disposeViewport();
    await flush();
    expect(
      backend.state.calls.filter((entry) => entry.command === "witcode_platform_unsubscribe"),
    ).toHaveLength(2);
  });

  it("forwards unimplemented async methods with the canonical error", async () => {
    const backend = createBackend();
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    await expect(platform.selectDirectory()).rejects.toThrow(
      "Platform method not implemented: selectDirectory",
    );
    expect(backend.state.calls[0]).toEqual({
      command: "witcode_platform_call",
      args: { method: "selectDirectory", args: [] },
    });
    await expect(platform.listWSLDistros()).rejects.toThrow(
      "Platform method not implemented: listWSLDistros",
    );
  });

  it("preserves canonical and Rust error messages while normalizing bridge failures", async () => {
    const cases: Array<{
      thrown: unknown;
      method: string;
      args?: unknown[];
      expected: string;
    }> = [
      {
        thrown: "Platform method not implemented: selectDirectory",
        method: "selectDirectory",
        expected: "Platform method not implemented: selectDirectory",
      },
      {
        thrown: new Error("Platform method not implemented: someEvent"),
        method: "selectFile",
        expected: "Platform method not implemented: someEvent",
      },
      {
        thrown: { message: "invalid arguments for openExternal: missing url" },
        method: "openInFileManager",
        expected: "invalid arguments for openExternal: missing url",
      },
      {
        thrown: "invalid arguments for openInFileManager: path must be a string",
        method: "openInFileManager",
        expected: "invalid arguments for openInFileManager: path must be a string",
      },
      {
        thrown: new Error("custom failure"),
        method: "listWSLDistros",
        expected: "custom failure",
      },
      {
        thrown: "",
        method: "selectDirectory",
        expected: "Platform method not implemented: selectDirectory",
      },
      {
        thrown: null,
        method: "selectFile",
        expected: "Platform method not implemented: selectFile",
      },
      {
        thrown: undefined,
        method: "getSystemLocale",
        expected: "Platform method not implemented: getSystemLocale",
      },
      {
        thrown: "Command witcode_platform_call not found",
        method: "getInstalledEditors",
        expected: "Platform method not implemented: getInstalledEditors",
      },
      {
        thrown: "unknown command: witcode_platform_call",
        method: "getDesktopZoomLevel",
        expected: "Platform method not implemented: getDesktopZoomLevel",
      },
      {
        thrown: "TypeError: window.__TAURI_INTERNALS__ is undefined",
        method: "getDesktopWindowChromeState",
        expected: "Platform method not implemented: getDesktopWindowChromeState",
      },
      {
        thrown: "TypeError: Cannot read properties of undefined (reading 'invoke')",
        method: "getCloseToTrayCapability",
        expected: "Platform method not implemented: getCloseToTrayCapability",
      },
    ];
    for (const testCase of cases) {
      const backend = createBackend();
      backend.state.call = async () => {
        throw testCase.thrown;
      };
      const platform = createTauriPlatform({
        invoke: backend.invoke,
        listen: backend.listen,
      });
      const fn = (platform as unknown as Record<string, (...args: unknown[]) => Promise<unknown>>)[
        testCase.method
      ]!;
      await expect(fn(...(testCase.args ?? []))).rejects.toMatchObject({
        message: testCase.expected,
      });
      await expect(fn()).rejects.toBeInstanceOf(Error);
    }
    expect(PLATFORM_METHOD_NOT_IMPLEMENTED_PREFIX).toBe("Platform method not implemented: ");
  });

  it("normalizes a missing bridge command to the canonical not-implemented error", async () => {
    const platform = createTauriPlatform({
      invoke: async () => {
        throw "Command witcode_platform_call not found";
      },
      listen: async () => () => {},
    });
    await expect(platform.listWSLDistros()).rejects.toThrow(
      "Platform method not implemented: listWSLDistros",
    );
  });

  it("treats all sync-void methods as fire-and-forget and logs failures", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const backend = createBackend();
      const platform = createTauriPlatform({
        invoke: backend.invoke,
        listen: backend.listen,
      });
      expect(platform.openExternal("https://example.test")).toBeUndefined();
      expect(platform.notifyRendererReady()).toBeUndefined();
      expect(platform.syncWindowUnreadCount(3)).toBeUndefined();
      expect(
        platform.showTaskNotification({
          taskId: "task-1",
          status: "completed",
          title: "Done",
          body: "Finished",
        }),
      ).toBeUndefined();
      expect(platform.syncAppSettings?.({ foo: 1 } as never)).toBeUndefined();
      expect(platform.browserViewScreenshotSurfaceReady?.({} as never)).toBeUndefined();
      await flush();
      expect(errorSpy).toHaveBeenCalled();
      expect(backend.state.calls.find((entry) => entry.args?.method === "openExternal")?.args).toEqual(
        { method: "openExternal", args: ["https://example.test"] },
      );
      expect(backend.state.calls.find((entry) => entry.args?.method === "syncWindowUnreadCount")?.args).toEqual(
        { method: "syncWindowUnreadCount", args: [3] },
      );
      expect(backend.state.calls.find((entry) => entry.args?.method === "notifyRendererReady")?.args).toEqual(
        { method: "notifyRendererReady", args: [] },
      );

      backend.state.call = async () => null;
      errorSpy.mockClear();
      expect(platform.openExternal("https://example.test/ok")).toBeUndefined();
      await flush();
      expect(errorSpy).not.toHaveBeenCalled();
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("reports sync-void failures through console, diagnostics and onPlatformError", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const failureCallback = vi.fn<(failure: PlatformFailure) => void>();
    try {
      const backend = createBackend();
      backend.state.call = async (method) => {
        if (method === "openExternal") {
          throw "invalid external URL: unsupported external URL scheme";
        }
        return null;
      };
      const platform = createTauriPlatform({
        invoke: backend.invoke,
        listen: backend.listen,
        onPlatformError: failureCallback,
      });
      const control = getTauriPlatformControl(platform)!;

      expect(platform.openExternal("javascript:alert(1)")).toBeUndefined();
      await flush();

      expect(errorSpy).toHaveBeenCalledWith(
        "[witcode-shell] platform method openExternal failed",
        expect.objectContaining({
          message: "invalid external URL: unsupported external URL scheme",
        }),
      );
      expect(failureCallback).toHaveBeenCalledTimes(1);
      expect(failureCallback.mock.calls[0]?.[0]).toMatchObject({
        source: "sync-void",
        name: "openExternal",
        message: "invalid external URL: unsupported external URL scheme",
      });
      const diagnostics = control.getDiagnostics();
      expect(diagnostics.failures).toHaveLength(1);
      expect(diagnostics.failures[0]).toMatchObject({
        source: "sync-void",
        name: "openExternal",
        message: "invalid external URL: unsupported external URL scheme",
      });
      expect(typeof diagnostics.failures[0]?.timestamp).toBe("number");

      // S5 browserViewScreenshotSurfaceReady is a real sync-void member; probing it adds no failure.
      expect(typeof platform.browserViewScreenshotSurfaceReady).toBe("function");
      expect(typeof platform.resolveEmbeddedBrowserPermissionPrompt).toBe("function");
      expect(control.getDiagnostics().failures).toHaveLength(1);

      // A throwing callback must not break fire-and-forget handling.
      const throwingPlatform = createTauriPlatform({
        invoke: backend.invoke,
        listen: backend.listen,
        onPlatformError: () => {
          throw new Error("callback exploded");
        },
      });
      expect(throwingPlatform.openExternal("https://example.test")).toBeUndefined();
      await flush();
      expect(errorSpy).toHaveBeenCalledWith(
        "[witcode-shell] onPlatformError callback failed",
        expect.any(Error),
      );
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("bounds diagnostics, sanitizes messages and returns defensive snapshots", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const backend = createBackend();
      backend.state.call = async (method) => {
        if (method === "openExternal") {
          throw new Error(`bad\u0000\nmessage ${"x".repeat(600)}`);
        }
        if (method === "syncWindowUnreadCount") throw new Error("count failed");
        return null;
      };
      const platform = createTauriPlatform({
        invoke: backend.invoke,
        listen: backend.listen,
      });
      const control = getTauriPlatformControl(platform)!;
      for (let index = 0; index < 34; index += 1) {
        platform.syncWindowUnreadCount(index);
      }
      await flush();
      expect(control.getDiagnostics().failures).toHaveLength(32);
      expect(control.getDiagnostics().failures[0]?.message).toBe("count failed");
      expect(control.getDiagnostics().failures[31]?.message).toBe("count failed");

      platform.openExternal("https://example.test");
      await flush();
      const failure = control.getDiagnostics().failures.at(-1)!;
      expect(failure.message).not.toContain("\u0000");
      expect(failure.message).not.toContain("\n");
      expect(failure.message.length).toBeLessThanOrEqual(501);
      expect(failure.message.endsWith("…")).toBe(true);

      const snapshot = control.getDiagnostics();
      snapshot.failures[0]!.message = "mutated";
      snapshot.peers["plugin-ui"].lastFailure = {
        source: "sync-void",
        name: "x",
        message: "y",
        timestamp: 0,
      };
      const fresh = control.getDiagnostics();
      expect(fresh.failures[0]?.message).toBe("count failed");
      expect(fresh.peers["plugin-ui"].lastFailure).toBeNull();
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("records real event bridge listen errors and post-dispose subscriptions in diagnostics", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const failures: PlatformFailure[] = [];
    try {
      const backend = createBackend();
      backend.state.failListen = 1;
      const platform = createTauriPlatform({
        invoke: backend.invoke,
        listen: backend.listen,
        onPlatformError: (failure) => failures.push(failure),
      });
      const control = getTauriPlatformControl(platform)!;
      const dispose = platform.onSettingsChanged!(() => {});
      await flush();
      expect(control.getDiagnostics().failures).toEqual([
        expect.objectContaining({
          source: "subscription",
          name: "onSettingsChanged",
          message: expect.stringContaining("listen failed"),
        }),
      ]);
      expect(failures).toHaveLength(1);
      dispose();

      const retry = platform.onDesktopZoomLevelChanged!(() => {});
      await flush();
      expect(control.getDiagnostics().failures).toHaveLength(1);
      retry();
      await flush();

      await control.dispose();
      const disposeAfter = platform.onSettingsChanged!(() => {});
      disposeAfter();
      await flush();
      expect(control.getDiagnostics().failures.at(-1)).toMatchObject({
        source: "subscription",
        name: "onSettingsChanged",
        message: expect.stringContaining("platform subscription unavailable after dispose"),
      });
      expect(failures).toHaveLength(2);
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("records subscription failures in diagnostics and onPlatformError", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const failureCallback = vi.fn<(failure: PlatformFailure) => void>();
    try {
      const backend = createBackend();
      backend.state.subscribe = async (event) => {
        throw `Platform method not implemented: ${event}`;
      };
      const platform = createTauriPlatform({
        invoke: backend.invoke,
        listen: backend.listen,
        onPlatformError: failureCallback,
      });
      const control = getTauriPlatformControl(platform)!;
      const dispose = platform.onSettingsChanged!(() => {});
      await flush();
      dispose();
      expect(failureCallback).toHaveBeenCalledWith(
        expect.objectContaining({
          source: "subscription",
          name: "onSettingsChanged",
          message: "Platform method not implemented: onSettingsChanged",
        }),
      );
      expect(control.getDiagnostics().failures).toEqual([
        expect.objectContaining({
          source: "subscription",
          name: "onSettingsChanged",
          message: "Platform method not implemented: onSettingsChanged",
        }),
      ]);

      // Unimplemented events never issue a subscribe call nor record a failure.
      const callsBefore = backend.state.calls.length;
      expect(
        (platform as unknown as Record<string, unknown>).onAppControlNavigation,
      ).toBeUndefined();
      expect(backend.state.calls.length).toBe(callsBefore);
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("records hub peer startup failures in diagnostics and clears them after a successful retry", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const failureCallback = vi.fn<(failure: PlatformFailure) => void>();
    try {
      const backend = createBackend();
      let failConnect = true;
      const invoke: typeof backend.invoke = async (command, args) => {
        if (command === "witcode_hub_peer_connect" && failConnect) {
          throw new Error("host rejected connect");
        }
        return backend.invoke(command, args);
      };
      const platform = createTauriPlatform({
        invoke,
        listen: backend.listen,
        onPlatformError: failureCallback,
      });
      const control = getTauriPlatformControl(platform)!;

      await expect(control.startPluginUiPeer(null)).resolves.toBeNull();
      await expect(control.startSessionPeer()).resolves.toBeNull();
      expect(errorSpy).toHaveBeenCalledWith(
        "[witcode-shell] failed to connect the plugin-ui hub peer",
        expect.any(Error),
      );
      expect(errorSpy).toHaveBeenCalledWith(
        "[witcode-shell] failed to connect the session-agent hub peer",
        expect.any(Error),
      );
      const failed = control.getDiagnostics();
      expect(failed.peers["plugin-ui"].status).toBeNull();
      expect(failed.peers["plugin-ui"].lastFailure).toMatchObject({
        source: "peer-start",
        name: "plugin-ui",
        message: "failed to connect the plugin-ui hub peer: host rejected connect",
      });
      expect(failed.peers["session-agent"].lastFailure).toMatchObject({
        source: "peer-start",
        name: "session-agent",
        message: "failed to connect the session-agent hub peer: host rejected connect",
      });
      expect(failureCallback.mock.calls.map(([failure]) => [failure.source, failure.name])).toEqual([
        ["peer-start", "plugin-ui"],
        ["peer-start", "session-agent"],
      ]);

      failConnect = false;
      await expect(control.startPluginUiPeer(null)).resolves.toMatchObject({
        role: "plugin-ui",
        connected: true,
      });
      const recovered = control.getDiagnostics();
      expect(recovered.peers["plugin-ui"].lastFailure).toBeNull();
      expect(recovered.peers["plugin-ui"].status).toMatchObject({ role: "plugin-ui", connected: true });
      await control.dispose();
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("resolves device ids from explicit options, localStorage and in-memory fallback", () => {
    const backend = createBackend();
    const explicit = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
      deviceId: "  explicit-device  ",
    });
    expect(explicit.getDeviceId()).toBe("explicit-device");
    expect(explicit.getDeviceId()).toBe("explicit-device");

    const storage = createStorage();
    vi.stubGlobal("localStorage", storage);
    try {
      const first = createTauriPlatform({
        invoke: backend.invoke,
        listen: backend.listen,
      });
      const generated = first.getDeviceId();
      expect(generated.length).toBeGreaterThan(0);
      expect(storage.data.get("witcode.deviceId")).toBe(generated);
      expect(first.getDeviceId()).toBe(generated);

      const second = createTauriPlatform({
        invoke: backend.invoke,
        listen: backend.listen,
      });
      expect(second.getDeviceId()).toBe(generated);

      const preexisting = createStorage({ "witcode.deviceId": "stored-device" });
      vi.stubGlobal("localStorage", preexisting);
      const third = createTauriPlatform({
        invoke: backend.invoke,
        listen: backend.listen,
      });
      expect(third.getDeviceId()).toBe("stored-device");
    } finally {
      vi.unstubAllGlobals();
    }

    const throwingStorage = {
      getItem() {
        throw new Error("storage disabled");
      },
      setItem() {
        throw new Error("storage disabled");
      },
    };
    vi.stubGlobal("localStorage", throwingStorage);
    try {
      const fallback = createTauriPlatform({
        invoke: backend.invoke,
        listen: backend.listen,
      });
      const id = fallback.getDeviceId();
      expect(id.length).toBeGreaterThan(0);
      expect(fallback.getDeviceId()).toBe(id);
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it("primes the synchronous device id from Rust getDeviceId with a local fallback", async () => {
    const backend = createBackend();
    const storage = createStorage();
    vi.stubGlobal("localStorage", storage);
    try {
      backend.state.call = async (method, args) => {
        expect(method).toBe("getDeviceId");
        expect(args).toEqual([]);
        return "rust-device-42";
      };
      const platform = createTauriPlatform({
        invoke: backend.invoke,
        listen: backend.listen,
      });
      const control = getTauriPlatformControl(platform);
      expect(control).not.toBeNull();
      // Before priming the synchronous fallback still works.
      expect(platform.getDeviceId().length).toBeGreaterThan(0);
      await expect(control!.primeDeviceId()).resolves.toBe("rust-device-42");
      expect(platform.getDeviceId()).toBe("rust-device-42");
      expect(storage.data.get("witcode.deviceId")).toBe("rust-device-42");
      expect(backend.state.calls[0]).toEqual({
        command: "witcode_platform_call",
        args: { method: "getDeviceId", args: [] },
      });

      const explicitBackend = createBackend();
      const explicit = createTauriPlatform({
        invoke: explicitBackend.invoke,
        listen: explicitBackend.listen,
        deviceId: "explicit-device",
      });
      await expect(getTauriPlatformControl(explicit)!.primeDeviceId()).resolves.toBe(
        "explicit-device",
      );
      expect(explicitBackend.state.calls).toHaveLength(0);
      expect(explicit.getDeviceId()).toBe("explicit-device");
    } finally {
      vi.unstubAllGlobals();
    }

    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      const failingBackend = createBackend();
      failingBackend.state.call = async () => {
        throw "Platform method not implemented: getDeviceId";
      };
      const failing = createTauriPlatform({
        invoke: failingBackend.invoke,
        listen: failingBackend.listen,
      });
      await expect(getTauriPlatformControl(failing)!.primeDeviceId()).resolves.toBeNull();
      expect(warnSpy).toHaveBeenCalled();
      expect(failing.getDeviceId().length).toBeGreaterThan(0);

      const invalidBackend = createBackend();
      invalidBackend.state.call = async () => ({ not: "a string" });
      const invalid = createTauriPlatform({
        invoke: invalidBackend.invoke,
        listen: invalidBackend.listen,
      });
      await expect(getTauriPlatformControl(invalid)!.primeDeviceId()).resolves.toBeNull();
      expect(warnSpy).toHaveBeenCalledTimes(2);
    } finally {
      warnSpy.mockRestore();
    }

    expect(getTauriPlatformControl(null as unknown as IPlatformService)).toBeNull();
  });

  it("maps on* methods to subscribe/unsubscribe and replays early events", async () => {
    const backend = createBackend();
    backend.state.subscribeDelayMs = 5;
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    const received: unknown[] = [];
    const dispose = onSettings(platform, (payload) => {
      received.push(payload);
    });
    await flush();
    expect(backend.state.calls[0]).toEqual({
      command: "witcode_platform_subscribe",
      args: { event: "onSettingsChanged", args: [] },
    });
    // Event arriving before subscribe resolves is buffered and replayed.
    backend.state.emit("sub-1", { nested: { value: 1 } });
    await new Promise((resolve) => setTimeout(resolve, 15));
    expect(received).toEqual([{ nested: { value: 1 } }]);
    backend.state.emit("sub-1", null);
    backend.state.emit("sub-1", "text");
    expect(received).toEqual([{ nested: { value: 1 } }, null, "text"]);

    dispose();
    await flush();
    const unsubscribeCalls = backend.state.calls.filter(
      (entry) => entry.command === "witcode_platform_unsubscribe",
    );
    expect(unsubscribeCalls).toHaveLength(1);
    expect(unsubscribeCalls[0]?.args).toEqual({ subscriptionId: "sub-1" });
    backend.state.emit("sub-1", "after-dispose");
    expect(received).toEqual([{ nested: { value: 1 } }, null, "text"]);
    dispose();
    await flush();
    expect(
      backend.state.calls.filter((entry) => entry.command === "witcode_platform_unsubscribe"),
    ).toHaveLength(1);
  });

  it("replays events emitted synchronously during subscribe and stops when disposed mid-replay", async () => {
    const backend = createBackend();
    backend.state.subscribe = async () => {
      const subscriptionId = backend.state.nextSubscriptionId();
      backend.state.emit(subscriptionId, "early-1");
      backend.state.emit(subscriptionId, "early-2");
      return { subscriptionId };
    };
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    const received: string[] = [];
    const dispose = onSettings(platform, (payload) => {
      received.push(String(payload));
    });
    await flush();
    expect(received).toEqual(["early-1", "early-2"]);
    dispose();

    const stopped: string[] = [];
    let disposeSecond: (() => void) | null = null;
    backend.state.subscribe = async () => {
      const subscriptionId = backend.state.nextSubscriptionId();
      backend.state.emit(subscriptionId, "one");
      backend.state.emit(subscriptionId, "two");
      return { subscriptionId };
    };
    disposeSecond = platform.onApplicationLocaleChanged!((payload) => {
      stopped.push(String(payload));
      disposeSecond?.();
    });
    await flush();
    expect(stopped).toEqual(["one"]);
    expect(backend.state.calls.filter((entry) => entry.command === "witcode_platform_unsubscribe")).toHaveLength(
      2,
    );
  });

  it("keeps the newest early events per subscription up to the buffer limit", async () => {
    const backend = createBackend();
    backend.state.subscribe = async () => {
      const subscriptionId = backend.state.nextSubscriptionId();
      for (let index = 0; index < 70; index += 1) {
        backend.state.emit(subscriptionId, index);
      }
      return { subscriptionId };
    };
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    const received: number[] = [];
    onSettings(platform, (payload) => {
      received.push(payload as number);
    });
    await flush();
    expect(received).toHaveLength(64);
    expect(received[0]).toBe(6);
    expect(received[63]).toBe(69);
  });

  it("isolates multiple subscriptions, forwards extra args and rejects missing handlers", async () => {
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const backend = createBackend();
      const platform = createTauriPlatform({
        invoke: backend.invoke,
        listen: backend.listen,
      });
      const first: unknown[] = [];
      const second: unknown[] = [];
      const disposeFirst = onSettings(platform, (payload) => first.push(payload));
      const disposeSecond = platform.onDesktopZoomLevelChanged!((payload) => {
        second.push(payload);
      });
      await flush();
      expect(backend.state.listenCount).toBe(1);
      backend.state.emit("sub-1", "a");
      backend.state.emit("sub-2", { zoomLevel: 2 });
      expect(first).toEqual(["a"]);
      expect(second).toEqual([{ zoomLevel: 2 }]);
      disposeFirst();
      backend.state.emit("sub-1", "ignored");
      backend.state.emit("sub-2", { zoomLevel: 3 });
      expect(first).toEqual(["a"]);
      expect(second).toEqual([{ zoomLevel: 2 }, { zoomLevel: 3 }]);
      disposeSecond();

      const forwarded: unknown[] = [];
      const disposeExtra = (
        platform.onSettingsChanged as unknown as (
          ...args: unknown[]
        ) => () => void
      )(
        "extra-arg",
        (payload: unknown) => forwarded.push(payload),
        42,
      );
      await flush();
      const subscribeCall = backend.state.calls
        .filter((entry) => entry.command === "witcode_platform_subscribe")
        .at(-1);
      expect(subscribeCall?.args).toEqual({
        event: "onSettingsChanged",
        args: ["extra-arg", 42],
      });
      expect(warnSpy).toHaveBeenCalled();
      const subId = backend.state.calls.at(-1)?.args?.subscriptionId;
      void subId;
      backend.state.emit("sub-3", "with-args");
      expect(forwarded).toEqual(["with-args"]);
      disposeExtra();

      const callsBeforeMissing = backend.state.calls.length;
      const noop = (platform.onSettingsChanged as unknown as (...args: unknown[]) => () => void)();
      expect(typeof noop).toBe("function");
      noop();
      expect(backend.state.calls.length).toBe(callsBeforeMissing);
      expect(errorSpy).toHaveBeenCalledWith(
        expect.stringContaining("called without a handler function"),
      );
    } finally {
      warnSpy.mockRestore();
      errorSpy.mockRestore();
    }
  });

  it("logs subscribe/unsubscribe/handler failures without leaking unhandled rejections", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const backend = createBackend();
      backend.state.subscribe = async () => {
        throw "Platform method not implemented: onSettingsChanged";
      };
      const platform = createTauriPlatform({
        invoke: backend.invoke,
        listen: backend.listen,
      });
      const dispose = platform.onSettingsChanged!(() => {});
      await flush();
      expect(errorSpy).toHaveBeenCalledWith(
        "[witcode-shell] witcode_platform_subscribe failed for onSettingsChanged",
        expect.objectContaining({
          message: "Platform method not implemented: onSettingsChanged",
        }),
      );
      dispose();

      backend.state.subscribe = async () => ({});
      const disposeInvalid = platform.onDesktopZoomLevelChanged!(() => {});
      await flush();
      expect(errorSpy).toHaveBeenCalledWith(
        expect.stringContaining("invalid subscriptionId"),
      );
      disposeInvalid();

      let handlerSubscriptionId = "";
      backend.state.subscribe = async () => {
        handlerSubscriptionId = backend.state.nextSubscriptionId();
        return { subscriptionId: handlerSubscriptionId };
      };
      const disposeUnsub = platform.onDesktopWindowChromeStateChanged!(() => {});
      await flush();
      backend.state.unsubscribe = async () => {
        throw "Command witcode_platform_unsubscribe not found";
      };
      disposeUnsub();
      await flush();
      expect(errorSpy).toHaveBeenCalledWith(
        "[witcode-shell] witcode_platform_unsubscribe failed for onDesktopWindowChromeStateChanged",
        expect.objectContaining({
          message: "Platform method not implemented: onDesktopWindowChromeStateChanged",
        }),
      );

      const seenPayloads: unknown[] = [];
      const throwingThenable = Object.defineProperty({}, "then", {
        get() {
          throw new Error("then getter boom");
        },
      });
      const throwingHandler = (payload: unknown): unknown => {
        seenPayloads.push(payload);
        if (payload === "throw") throw new Error("handler boom");
        if (payload === "reject") return Promise.reject(new Error("async boom"));
        if (payload === "throwing-then") return throwingThenable;
        return undefined;
      };
      const disposeThrowing = platform.onWindowFullscreenChanged!(
        throwingHandler as unknown as (isFullscreen: boolean) => void,
      );
      await flush();
      const subId = backend.state.calls
        .filter((entry) => entry.command === "witcode_platform_subscribe")
        .at(-1)?.args?.event;
      expect(subId).toBe("onWindowFullscreenChanged");
      backend.state.emit(handlerSubscriptionId, "throw");
      backend.state.emit(handlerSubscriptionId, "reject");
      backend.state.emit(handlerSubscriptionId, "ok");
      expect(() => backend.state.emit(handlerSubscriptionId, "throwing-then")).not.toThrow();
      backend.state.emit(handlerSubscriptionId, "after-throwing-then");
      await flush();
      expect(errorSpy).toHaveBeenCalledWith(
        "[witcode-shell] platform event handler threw for onWindowFullscreenChanged",
        expect.any(Error),
      );
      expect(errorSpy).toHaveBeenCalledWith(
        "[witcode-shell] platform event handler threw for onWindowFullscreenChanged",
        expect.objectContaining({ message: "then getter boom" }),
      );
      expect(errorSpy).toHaveBeenCalledWith(
        "[witcode-shell] platform event handler rejected for onWindowFullscreenChanged",
        expect.any(Error),
      );
      expect(seenPayloads).toEqual([
        "throw",
        "reject",
        "ok",
        "throwing-then",
        "after-throwing-then",
      ]);
      disposeThrowing();
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("unsubscribes late-resolving subscriptions and disposes before subscribe resolves", async () => {
    const backend = createBackend();
    const gate = deferred<unknown>();
    backend.state.subscribe = () => gate.promise;
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    const dispose = platform.onSettingsChanged!(() => {});
    await flush();
    dispose();
    gate.resolve({ subscriptionId: "late-sub" });
    await flush();
    expect(
      backend.state.calls.find((entry) => entry.command === "witcode_platform_unsubscribe")?.args,
    ).toEqual({ subscriptionId: "late-sub" });
  });

  it("ignores malformed event payloads and retries listen after a failure", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const backend = createBackend();
      backend.state.failListen = 1;
      const platform = createTauriPlatform({
        invoke: backend.invoke,
        listen: backend.listen,
      });
      const received: unknown[] = [];
      const disposeFirst = onSettings(platform, (payload) => received.push(payload));
      await flush();
      expect(backend.state.listenCount).toBe(1);
      expect(
        backend.state.calls.some((entry) => entry.command === "witcode_platform_subscribe"),
      ).toBe(false);
      expect(errorSpy).toHaveBeenCalledWith(
        "[witcode-shell] failed to listen for witcode://platform-event",
        expect.any(Error),
      );
      disposeFirst();

      const disposeSecond = onSettings(platform, (payload) => received.push(payload));
      await flush();
      expect(backend.state.listenCount).toBe(2);
      expect(backend.state.listenerCount).toBe(1);
      backend.state.emitRaw(null);
      backend.state.emitRaw({ subscriptionId: 5, payload: "bad" });
      backend.state.emitRaw({ subscriptionId: "", payload: "bad" });
      backend.state.emit("sub-1", "ok");
      expect(received).toEqual(["ok"]);
      disposeSecond();
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("disposes the event bridge and all active subscriptions via the platform control", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const backend = createBackend();
      const platform = createTauriPlatform({
        invoke: backend.invoke,
        listen: backend.listen,
      });
      platform.onSettingsChanged!(() => {});
      platform.onDesktopZoomLevelChanged!(() => {});
      await flush();
      expect(backend.state.listenerCount).toBe(1);
      expect(backend.state.unlistenCount).toBe(0);

      const control = getTauriPlatformControl(platform)!;
      await control.dispose();
      expect(backend.state.listenerCount).toBe(0);
      expect(backend.state.unlistenCount).toBe(1);
      const unsubscribed = backend.state.calls
        .filter((entry) => entry.command === "witcode_platform_unsubscribe")
        .map((entry) => entry.args?.subscriptionId);
      expect(unsubscribed).toEqual(["sub-1", "sub-2"]);

      await control.dispose();
      expect(backend.state.unlistenCount).toBe(1);
      expect(
        backend.state.calls.filter((entry) => entry.command === "witcode_platform_unsubscribe"),
      ).toHaveLength(2);

      const disposeAfter = platform.onSettingsChanged!(() => {});
      expect(typeof disposeAfter).toBe("function");
      disposeAfter();
      await flush();
      expect(errorSpy).toHaveBeenCalledWith(
        expect.stringContaining("platform subscription unavailable after dispose"),
      );
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("forwards microphone permission methods and preserves honest results", async () => {
    const backend = createBackend();
    backend.state.call = async (method, args) => {
      if (method === "microphoneEnsureAccess") return "granted";
      if (method === "microphoneResetAccess") return "failed";
      if (method === "microphoneOpenSettings") return args[0] === "privacy";
      return null;
    };
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    await expect(platform.microphone!.ensureAccess()).resolves.toBe("granted");
    await expect(platform.microphone!.resetAccess()).resolves.toBe("failed");
    await expect(platform.microphone!.openSettings("privacy")).resolves.toBe(true);
    await expect(platform.microphone!.openSettings("sound")).resolves.toBe(false);
    expect(
      backend.state.calls.map((entry) => [entry.args?.method, entry.args?.args]),
    ).toEqual([
      ["microphoneEnsureAccess", []],
      ["microphoneResetAccess", []],
      ["microphoneOpenSettings", ["privacy"]],
      ["microphoneOpenSettings", ["sound"]],
    ]);
  });

  it("decodes printPageToPdf base64 payloads and maps failures", async () => {
    const backend = createBackend();
    // "JVBERi0=" is base64 for "%PDF-".
    backend.state.call = async () => ({
      success: true,
      dataBase64: "JVBERi0=",
      mimeType: "application/pdf",
      size: 5,
    });
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    const printed = await platform.printPageToPdf!();
    expect(printed.success).toBe(true);
    expect(printed.data).toBeInstanceOf(ArrayBuffer);
    expect(Array.from(new Uint8Array(printed.data!))).toEqual([37, 80, 68, 70, 45]);

    const existing = new Uint8Array([
      0x25, 0x50, 0x44, 0x46, 0x2d, 0x31, 0x2e, 0x37,
    ]).buffer;
    backend.state.call = async () => ({ success: true, data: existing });
    const passthrough = await platform.printPageToPdf!();
    expect(passthrough.success).toBe(true);
    expect(passthrough.data).toBe(existing);

    const shortBuffer = new ArrayBuffer(3);
    backend.state.call = async () => ({ success: true, data: shortBuffer });
    await expect(platform.printPageToPdf!()).resolves.toEqual({
      success: false,
      error: "print_failed",
    });

    backend.state.call = async () => ({ success: true, data: new ArrayBuffer(0) });
    await expect(platform.printPageToPdf!()).resolves.toEqual({
      success: false,
      error: "print_failed",
    });

    const nonPdf = new TextEncoder().encode("not a pdf").buffer;
    backend.state.call = async () => ({ success: true, data: nonPdf });
    await expect(platform.printPageToPdf!()).resolves.toEqual({
      success: false,
      error: "print_failed",
    });

    backend.state.call = async () => ({ success: false, error: "print_in_progress" });
    await expect(platform.printPageToPdf!()).resolves.toEqual({
      success: false,
      error: "print_in_progress",
    });

    backend.state.call = async () => ({ success: false, error: "print_unsupported" });
    await expect(platform.printPageToPdf!()).resolves.toEqual({
      success: false,
      error: "print_unsupported",
    });

    backend.state.call = async () => ({ success: false });
    await expect(platform.printPageToPdf!()).resolves.toEqual({
      success: false,
      error: "print_failed",
    });

    backend.state.call = async () => ({ success: true, dataBase64: "" });
    await expect(platform.printPageToPdf!()).resolves.toEqual({
      success: false,
      error: "print_failed",
    });

    backend.state.call = async () => ({ success: true, dataBase64: "YWJj" });
    await expect(platform.printPageToPdf!()).resolves.toEqual({
      success: false,
      error: "print_failed",
    });

    backend.state.call = async () => ({ success: true, dataBase64: "%%%not-base64%%%" });
    await expect(platform.printPageToPdf!()).resolves.toEqual({
      success: false,
      error: "print_failed",
    });

    backend.state.call = async () => "not-an-object";
    await expect(platform.printPageToPdf!()).resolves.toEqual({
      success: false,
      error: "print_failed",
    });

    expect(normalizePrintPageToPdfResult({ success: false, error: "print_failed" })).toEqual({
      success: false,
      error: "print_failed",
    });
    expect(backend.state.calls[0]?.args).toEqual({ method: "printPageToPdf", args: [] });
  });

  it("unwraps structured bindRemoteWorkspaceSessionContext IPC results", async () => {
    const backend = createBackend();
    const request = {
      remoteSessionId: "s-1",
      workspacePath: "/tmp/ws",
      workspaceIdentity: "id-1",
    };
    backend.state.call = async () => ({
      success: true,
      result: {
        remoteSessionId: "s-1",
        workspacePath: "/tmp/ws",
        workspaceIdentity: "id-1",
      },
    });
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    await expect(platform.bindRemoteWorkspaceSessionContext!(request)).resolves.toEqual({
      remoteSessionId: "s-1",
      workspacePath: "/tmp/ws",
      workspaceIdentity: "id-1",
    });

    backend.state.call = async () => ({
      success: false,
      error: "workspace is already bound",
      reasonCode: "remote-workspace-already-bound",
      retryable: false,
    });
    const rejection = (await platform.bindRemoteWorkspaceSessionContext!(request).catch(
      (error: unknown) => error,
    )) as Error & { code?: string; retryable?: boolean };
    expect(rejection).toBeInstanceOf(Error);
    expect(rejection.message).toBe("workspace is already bound");
    expect(rejection.code).toBe("remote-workspace-already-bound");
    expect(rejection.retryable).toBe(false);

    backend.state.call = async () => "not-an-object";
    await expect(platform.bindRemoteWorkspaceSessionContext!(request)).rejects.toThrow(
      "invalid remote workspace bind result",
    );
    expect(backend.state.calls[0]?.args).toEqual({
      method: "bindRemoteWorkspaceSessionContext",
      args: [request],
    });
  });

  it("rejects malformed bindRemoteWorkspaceSessionContext success results", async () => {
    const backend = createBackend();
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    const request = {
      remoteSessionId: "s-1",
      workspacePath: "/tmp/ws",
      workspaceIdentity: "id-1",
    };
    const invalidPayloads: unknown[] = [
      { success: true },
      { success: true, result: null },
      { success: true, result: {} },
      { success: true, result: [] },
      {
        success: true,
        result: { remoteSessionId: "", workspacePath: "/tmp/ws", workspaceIdentity: "id-1" },
      },
      {
        success: true,
        result: { remoteSessionId: "s-1", workspacePath: "   ", workspaceIdentity: "id-1" },
      },
      {
        success: true,
        result: { remoteSessionId: "s-1", workspacePath: "/tmp/ws" },
      },
      {
        success: true,
        result: {
          remoteSessionId: "s-1",
          workspacePath: "/tmp/ws",
          workspaceIdentity: "id-1",
          workspacePurpose: "unsupported",
        },
      },
      {
        success: true,
        result: {
          remoteSessionId: "s-1",
          workspacePath: "/tmp/ws",
          workspaceIdentity: "id-1",
          sourceServerId: 7,
        },
      },
    ];
    for (const payload of invalidPayloads) {
      backend.state.call = async () => payload;
      await expect(platform.bindRemoteWorkspaceSessionContext!(request)).rejects.toThrow(
        "invalid remote workspace bind result",
      );
    }

    // Complete success shapes (including optional fields) still unwrap.
    backend.state.call = async () => ({
      success: true,
      result: {
        sourceServerId: "srv-1",
        remoteSessionId: "s-1",
        workspacePath: "/tmp/ws",
        workspaceIdentity: "id-1",
        workspacePurpose: "conversation",
        previousWorkspaceIdentity: "id-0",
      },
    });
    await expect(platform.bindRemoteWorkspaceSessionContext!(request)).resolves.toEqual({
      sourceServerId: "srv-1",
      remoteSessionId: "s-1",
      workspacePath: "/tmp/ws",
      workspaceIdentity: "id-1",
      workspacePurpose: "conversation",
      previousWorkspaceIdentity: "id-0",
    });
  });

  it("exposes isLocalDevelopmentRuntime as an overridable UI-only hint", () => {
    const backend = createBackend();
    const forcedTrue = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
      isLocalDevelopmentRuntime: true,
    });
    const forcedFalse = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
      isLocalDevelopmentRuntime: false,
    });
    const defaulted = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    expect(forcedTrue.isLocalDevelopmentRuntime).toBe(true);
    expect(forcedFalse.isLocalDevelopmentRuntime).toBe(false);
    expect(defaulted.isLocalDevelopmentRuntime).toBe(import.meta.env.DEV === true);
    // Synchronous hint: reading it never calls the bridge.
    expect(backend.state.calls).toHaveLength(0);
  });

  it("forwards G8 R2 remote session and R0 web remote control methods", async () => {
    const backend = createBackend();
    backend.state.call = async (method, args) => {
      if (method === "connectRemote") return { success: true, sessionId: "s-1" };
      if (method === "requestSourceSettingsAttachment") return { attachmentId: "att-1" };
      if (method === "getWebRemoteControlStatus") return { status: "idle" };
      if (method === "startWebRemoteControl") {
        throw "Web remote control transport is unavailable: the local loopback HTTP/WebSocket server (R1) is not available in this build";
      }
      if (method === "stopWebRemoteControl") return null;
      void args;
      return null;
    };
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    const target = { kind: "ssh" as const, host: "example.test", username: "dev" };
    await expect(
      platform.connectRemote(target, "req-1", { workspacePath: "/tmp/ws" }),
    ).resolves.toEqual({ success: true, sessionId: "s-1" });
    await expect(platform.cancelPendingRemoteConnection?.("req-1")).resolves.toBeNull();
    await expect(platform.disposeRemoteSession("s-1")).resolves.toBeNull();
    await expect(platform.requestSourceSettingsAttachment?.("srv-1")).resolves.toEqual({
      attachmentId: "att-1",
    });
    await expect(platform.getWebRemoteControlStatus()).resolves.toEqual({ status: "idle" });
    await expect(
      platform.startWebRemoteControl({ workspacePath: "/tmp/ws" }),
    ).rejects.toThrow("local loopback HTTP/WebSocket server (R1) is not available");
    await expect(platform.stopWebRemoteControl()).resolves.toBeNull();

    expect(platform.notifyWebRemoteControlAuthStateChanged?.({ state: "signed-in" })).toBeUndefined();
    expect(platform.syncWebRemoteControlWorkspaces?.([
      { workspacePath: "/tmp/ws", label: "ws", kind: "local" },
    ])).toBeUndefined();
    await flush();

    const forwarded = backend.state.calls
      .filter((entry) => entry.command === "witcode_platform_call")
      .map((entry) => [entry.args?.method, entry.args?.args]);
    expect(forwarded).toEqual([
      ["connectRemote", [target, "req-1", { workspacePath: "/tmp/ws" }]],
      ["cancelPendingRemoteConnection", ["req-1"]],
      ["disposeRemoteSession", ["s-1"]],
      ["requestSourceSettingsAttachment", ["srv-1"]],
      ["getWebRemoteControlStatus", []],
      ["startWebRemoteControl", [{ workspacePath: "/tmp/ws" }]],
      ["stopWebRemoteControl", []],
      ["notifyWebRemoteControlAuthStateChanged", [{ state: "signed-in" }]],
      [
        "syncWebRemoteControlWorkspaces",
        [[{ workspacePath: "/tmp/ws", label: "ws", kind: "local" }]],
      ],
    ]);
  });

  it("forwards G9 preinstalled tools and CUA methods with honest failures", async () => {
    const backend = createBackend();
    const preinstalledUnavailableState = {
      autoInstallEnabled: false,
      tools: [],
      runtimeAvailable: false,
      unavailableReason: "installer-runtime-unavailable",
    };
    backend.state.call = async (method, args) => {
      if (method === "getPreinstalledToolsState") {
        return preinstalledUnavailableState;
      }
      if (method === "executePreinstalledToolsCommand") {
        throw `Preinstalled tools runtime is unavailable (预装工具安装器当前不可用): cannot execute '${(args[0] as { type: string }).type}' without the preinstalled-tools installer`;
      }
      if (method === "openCuaPermissionOnboarding") {
        return {
          success: false,
          error: "CUA permission onboarding is not implemented in this desktop build",
        };
      }
      if (method === "prepareCuaHelperPermissionDrag") {
        return {
          success: false,
          error: "CUA helper permission drag is not implemented in this desktop build",
        };
      }
      return null;
    };
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    await expect(platform.getPreinstalledToolsState?.()).resolves.toEqual(
      preinstalledUnavailableState,
    );
    await expect(
      platform.executePreinstalledToolsCommand?.({ type: "prepare", toolId: "ripgrep" }),
    ).rejects.toThrow("预装工具安装器当前不可用");
    await expect(
      platform.openCuaPermissionOnboarding?.({ operationId: "op-1" }),
    ).resolves.toEqual({
      success: false,
      error: "CUA permission onboarding is not implemented in this desktop build",
    });
    expect(platform.cancelCuaPermissionOnboarding?.("op-1")).toBeUndefined();
    await expect(platform.prepareCuaHelperPermissionDrag?.()).resolves.toEqual({
      success: false,
      error: "CUA helper permission drag is not implemented in this desktop build",
    });
    expect(platform.startCuaHelperPermissionDrag?.()).toBeUndefined();
    await flush();

    expect(
      backend.state.calls
        .filter((entry) => entry.command === "witcode_platform_call")
        .map((entry) => [entry.args?.method, entry.args?.args]),
    ).toEqual([
      ["getPreinstalledToolsState", []],
      ["executePreinstalledToolsCommand", [{ type: "prepare", toolId: "ripgrep" }]],
      ["openCuaPermissionOnboarding", [{ operationId: "op-1" }]],
      ["cancelCuaPermissionOnboarding", ["op-1"]],
      ["prepareCuaHelperPermissionDrag", []],
      ["startCuaHelperPermissionDrag", []],
    ]);
  });

  it("subscribes to G9 remote, web remote and preinstalled events", async () => {
    const backend = createBackend();
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    const received = new Map<string, unknown[]>();
    const record =
      (event: string) =>
      (payload: unknown): void => {
        const list = received.get(event) ?? [];
        list.push(payload);
        received.set(event, list);
      };
    const disposers = [
      platform.onRemoteConnectionLog(record("log")),
      platform.onRemoteSessionClosed(record("closed")),
      platform.onRemoteSessionReconnected!(record("reconnected")),
      platform.onPreinstalledToolsState!(record("preinstalled")),
      platform.onWebRemoteControlStatusChanged!(record("status")),
      platform.onWebRemoteControlReconnectWorkspace!(async (request) => {
        record("reconnect")(request);
        return {
          requestId: request.requestId,
          workspaceKey: request.workspaceKey,
          success: true,
        };
      }),
      platform.onWebRemoteControlRendererAction!(async (request) => {
        record("action")(request);
        return { requestId: request.requestId, success: true };
      }),
    ];
    await flush();
    expect(
      backend.state.calls
        .filter((entry) => entry.command === "witcode_platform_subscribe")
        .map((entry) => entry.args?.event),
    ).toEqual([
      "onRemoteConnectionLog",
      "onRemoteSessionClosed",
      "onRemoteSessionReconnected",
      "onPreinstalledToolsState",
      "onWebRemoteControlStatusChanged",
      "onWebRemoteControlReconnectWorkspace",
      "onWebRemoteControlRendererAction",
    ]);
    const payloads: Array<[string, unknown]> = [
      ["sub-1", { label: "conn", level: "info", source: "s", message: "m", timestamp: "t" }],
      ["sub-2", { sessionId: "s-1", reason: "host-exit", exitCode: 1, signal: null }],
      [
        "sub-3",
        {
          previousSessionId: "s-1",
          sessionId: "s-2",
          workspacePath: "/w",
          workspaceIdentity: "id",
        },
      ],
      [
        "sub-4",
        {
          autoInstallEnabled: false,
          tools: [],
          runtimeAvailable: false,
          unavailableReason: "installer-runtime-unavailable",
        },
      ],
      ["sub-5", { status: "idle" }],
      ["sub-6", { requestId: "r", workspaceKey: "k" }],
      ["sub-7", { requestId: "r", action: "pin" }],
    ];
    for (const [subscriptionId, payload] of payloads) {
      backend.state.emit(subscriptionId, payload);
    }
    await flush();
    expect(received.get("log")).toHaveLength(1);
    expect(received.get("closed")).toEqual([
      { sessionId: "s-1", reason: "host-exit", exitCode: 1, signal: null },
    ]);
    expect(received.get("reconnected")).toHaveLength(1);
    expect(received.get("preinstalled")).toEqual([
      {
        autoInstallEnabled: false,
        tools: [],
        runtimeAvailable: false,
        unavailableReason: "installer-runtime-unavailable",
      },
    ]);
    expect(received.get("status")).toEqual([{ status: "idle" }]);
    expect(received.get("reconnect")).toEqual([{ requestId: "r", workspaceKey: "k" }]);
    expect(received.get("action")).toEqual([{ requestId: "r", action: "pin" }]);
    for (const dispose of disposers) dispose();
    await flush();
    expect(
      backend.state.calls.filter((entry) => entry.command === "witcode_platform_unsubscribe"),
    ).toHaveLength(payloads.length);
  });

  it("returns renderer handler results and promises through witcode_platform_respond", async () => {
    const backend = createBackend();
    const platform = createTauriPlatform({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    const disposeReconnect = platform.onWebRemoteControlReconnectWorkspace!(async (request) => ({
      requestId: request.requestId,
      workspaceKey: request.workspaceKey,
      success: true,
    }));
    const disposeAction = platform.onWebRemoteControlRendererAction!(async (request) => ({
      requestId: request.requestId,
      success: true,
      workspacePath: `C:\\work\\${request.requestId}`,
    }));
    await flush();

    backend.state.emit("sub-1", { requestId: "rc-1", workspaceKey: "ws-1" });
    backend.state.emit("sub-2", { requestId: "act-1", kind: "workspace-create", name: "demo" });
    await flush();

    expect(
      backend.state.calls
        .filter((entry) => entry.command === WITCODE_PLATFORM_RESPOND_COMMAND)
        .map((entry) => entry.args),
    ).toEqual([
      {
        event: "onWebRemoteControlReconnectWorkspace",
        requestId: "rc-1",
        response: { requestId: "rc-1", workspaceKey: "ws-1", success: true },
      },
      {
        event: "onWebRemoteControlRendererAction",
        requestId: "act-1",
        response: { requestId: "act-1", success: true, workspacePath: "C:\\work\\act-1" },
      },
    ]);
    disposeReconnect();
    disposeAction();
  });

  it("maps renderer handler rejections and synchronous throws to structured failures", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const backend = createBackend();
      const platform = createTauriPlatform({
        invoke: backend.invoke,
        listen: backend.listen,
      });
      const disposeReconnect = platform.onWebRemoteControlReconnectWorkspace!(async () => {
        throw new Error("reconnect boom");
      });
      const disposeAction = platform.onWebRemoteControlRendererAction!(() => {
        throw new Error("action threw");
      });
      await flush();

      backend.state.emit("sub-1", { requestId: "rc-rej", workspaceKey: "ws-1" });
      backend.state.emit("sub-2", { requestId: "act-throw", kind: "task-pin" });
      await flush();

      expect(
        backend.state.calls
          .filter((entry) => entry.command === WITCODE_PLATFORM_RESPOND_COMMAND)
          .map((entry) => entry.args),
      ).toEqual([
        {
          event: "onWebRemoteControlRendererAction",
          requestId: "act-throw",
          response: { requestId: "act-throw", success: false, error: "action threw" },
        },
        {
          event: "onWebRemoteControlReconnectWorkspace",
          requestId: "rc-rej",
          response: { requestId: "rc-rej", success: false, error: "reconnect boom" },
        },
      ]);
      expect(errorSpy).toHaveBeenCalledWith(
        "[witcode-shell] platform event handler rejected for onWebRemoteControlReconnectWorkspace",
        expect.any(Error),
      );
      expect(errorSpy).toHaveBeenCalledWith(
        "[witcode-shell] platform event handler threw for onWebRemoteControlRendererAction",
        expect.any(Error),
      );
      disposeReconnect();
      disposeAction();
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("does not respond without a valid requestId and keeps other events one-way", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const backend = createBackend();
      const platform = createTauriPlatform({
        invoke: backend.invoke,
        listen: backend.listen,
      });
      const reconnectCalls: unknown[] = [];
      const disposeReconnect = platform.onWebRemoteControlReconnectWorkspace!(async (request) => {
        reconnectCalls.push(request);
        return { requestId: request.requestId, workspaceKey: "ws", success: true };
      });
      const settingsReceived: unknown[] = [];
      const settingsHandler = ((payload: unknown) => {
        settingsReceived.push(payload);
        return { shouldNotBeSent: true };
      }) as unknown as () => void;
      const disposeSettings = platform.onSettingsChanged!(settingsHandler);
      await flush();

      for (const payload of [
        {},
        { requestId: "" },
        { requestId: "   " },
        { requestId: 5 },
        null,
      ]) {
        backend.state.emit("sub-1", payload);
      }
      backend.state.emit("sub-2", { requestId: "settings-1", nested: { ok: true } });
      await flush();

      expect(reconnectCalls).toHaveLength(5);
      expect(settingsReceived).toEqual([{ requestId: "settings-1", nested: { ok: true } }]);
      expect(
        backend.state.calls.filter((entry) => entry.command === WITCODE_PLATFORM_RESPOND_COMMAND),
      ).toHaveLength(0);
      expect(errorSpy).toHaveBeenCalledWith(
        expect.stringContaining("no valid requestId"),
      );
      disposeReconnect();
      disposeSettings();
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("records witcode_platform_respond failures in console and diagnostics", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const failureCallback = vi.fn<(failure: PlatformFailure) => void>();
    try {
      const backend = createBackend();
      backend.state.respond = async () => {
        throw new Error("respond failed");
      };
      const platform = createTauriPlatform({
        invoke: backend.invoke,
        listen: backend.listen,
        onPlatformError: failureCallback,
      });
      const control = getTauriPlatformControl(platform)!;
      const disposeReconnect = platform.onWebRemoteControlReconnectWorkspace!(async () => ({
        requestId: "rc-fail",
        workspaceKey: "ws",
        success: true,
      }));
      const disposeAction = platform.onWebRemoteControlRendererAction!(async () => {
        throw new Error("handler failed");
      });
      await flush();

      backend.state.emit("sub-1", { requestId: "rc-fail", workspaceKey: "ws" });
      backend.state.emit("sub-2", { requestId: "act-fail", kind: "task-archive" });
      await flush();

      expect(errorSpy).toHaveBeenCalledWith(
        "[witcode-shell] witcode_platform_respond failed for onWebRemoteControlReconnectWorkspace",
        expect.any(Error),
      );
      expect(errorSpy).toHaveBeenCalledWith(
        "[witcode-shell] witcode_platform_respond failed for onWebRemoteControlRendererAction",
        expect.any(Error),
      );
      const respondCalls = backend.state.calls.filter(
        (entry) => entry.command === WITCODE_PLATFORM_RESPOND_COMMAND,
      );
      expect(respondCalls.map((entry) => entry.args)).toEqual([
        {
          event: "onWebRemoteControlReconnectWorkspace",
          requestId: "rc-fail",
          response: { requestId: "rc-fail", workspaceKey: "ws", success: true },
        },
        {
          event: "onWebRemoteControlRendererAction",
          requestId: "act-fail",
          response: { requestId: "act-fail", success: false, error: "handler failed" },
        },
      ]);
      expect(failureCallback).toHaveBeenCalledTimes(2);
      expect(control.getDiagnostics().failures).toEqual([
        expect.objectContaining({
          source: "subscription",
          name: "onWebRemoteControlReconnectWorkspace",
          message: "respond failed",
        }),
        expect.objectContaining({
          source: "subscription",
          name: "onWebRemoteControlRendererAction",
          message: "respond failed",
        }),
      ]);
      disposeReconnect();
      disposeAction();
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("redacts local paths, URL credentials and token patterns in diagnostics", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const backend = createBackend();
      backend.state.call = async (method) => {
        if (method === "openExternal") {
          throw new Error(
            "open failed for C:\\Users\\alice\\secret.txt and /home/alice/project " +
              "url https://user:pass@example.test/path?token=abc123&ok=1 " +
              "Authorization: Bearer eyJabc.def api_key=super-secret " +
              "sk-abcdefghijklmnop and Bearer zzzzzzzz",
          );
        }
        return null;
      };
      const failures: PlatformFailure[] = [];
      const platform = createTauriPlatform({
        invoke: backend.invoke,
        listen: backend.listen,
        onPlatformError: (failure) => failures.push(failure),
      });
      platform.openExternal("https://example.test");
      await flush();
      const message = failures[0]?.message ?? "";
      expect(message).toContain("open failed for");
      expect(message).toContain("<path>");
      expect(message).not.toContain("alice");
      expect(message).not.toContain("secret.txt");
      expect(message).toContain("https://<redacted>@example.test");
      expect(message).not.toContain("user:pass");
      expect(message).toContain("token=<redacted>");
      expect(message).toContain("ok=1");
      expect(message).not.toContain("abc123");
      expect(message).toContain("Authorization: <redacted>");
      expect(message).not.toContain("eyJabc.def");
      expect(message).toContain("api_key=<redacted>");
      expect(message).not.toContain("super-secret");
      expect(message).not.toContain("sk-abcdefghijklmnop");
      expect(message).toContain("Bearer <redacted>");
      expect(message).not.toContain("zzzzzzzz");
      expect(failures).toHaveLength(1);
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("keeps event bridge failure details when a concurrent retry succeeds", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const backend = createBackend();
      let listenAttempts = 0;
      const listen: typeof backend.listen = async (event, handler) => {
        listenAttempts += 1;
        if (listenAttempts === 1) {
          throw new Error("listen failed: C:\\Users\\alice\\token=abc");
        }
        return backend.listen(event, handler);
      };
      const platform = createTauriPlatform({
        invoke: backend.invoke,
        listen,
      });
      const control = getTauriPlatformControl(platform)!;
      let retryDispose: (() => void) | null = null;
      const received: unknown[] = [];
      let scheduledRetry = false;
      errorSpy.mockImplementation((...args: unknown[]) => {
        if (
          !scheduledRetry &&
          typeof args[0] === "string" &&
          args[0].includes("failed to listen for witcode://platform-event")
        ) {
          scheduledRetry = true;
          // Simulate a second subscription retrying before the first await resumes.
          queueMicrotask(() => {
            retryDispose = platform.onDesktopZoomLevelChanged!(
              ((payload: unknown) => received.push(payload)) as unknown as () => void,
            );
          });
        }
      });
      const disposeFirst = onSettings(platform, (payload) => received.push(payload));
      // Wait for both the failed attempt and the concurrent retry to settle.
      await flush();
      await flush();
      expect(scheduledRetry).toBe(true);
      expect(listenAttempts).toBe(2);
      expect(retryDispose).not.toBeNull();
      const failures = control.getDiagnostics().failures;
      expect(failures).toHaveLength(1);
      expect(failures[0]).toMatchObject({
        source: "subscription",
        name: "onSettingsChanged",
      });
      expect(failures[0]?.message).toContain("listen failed:");
      expect(failures[0]?.message).toContain("<path>");
      expect(failures[0]?.message).not.toContain("alice");
      expect(failures[0]?.message).not.toContain("\n");

      backend.state.emit("sub-1", "ok");
      expect(received).toEqual(["ok"]);
      disposeFirst();
      retryDispose!();
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("records dispose diagnostics when hub peer disconnect fails", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const backend = createBackend();
      const invoke: typeof backend.invoke = async (command, args) => {
        if (command === "witcode_hub_peer_disconnect") {
          throw new Error("disconnect failed");
        }
        return backend.invoke(command, args);
      };
      const failures: PlatformFailure[] = [];
      const platform = createTauriPlatform({
        invoke,
        listen: backend.listen,
        onPlatformError: (failure) => failures.push(failure),
      });
      const control = getTauriPlatformControl(platform)!;
      await expect(control.startPluginUiPeer(null)).resolves.toMatchObject({ connected: true });
      await expect(control.startSessionPeer()).resolves.toMatchObject({ connected: true });

      await control.dispose();
      const disposeFailures = control.getDiagnostics().failures.filter(
        (failure) => failure.source === "dispose",
      );
      expect(disposeFailures.map((failure) => failure.name)).toEqual([
        "plugin-ui",
        "session-agent",
      ]);
      expect(disposeFailures.every((failure) => failure.message.includes("disconnect failed"))).toBe(
        true,
      );
      expect(failures.filter((failure) => failure.source === "dispose")).toHaveLength(2);
      expect(backend.state.listenerCount).toBe(0);
    } finally {
      errorSpy.mockRestore();
    }
  });
});
