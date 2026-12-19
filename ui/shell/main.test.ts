import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

type WindowListener = (event?: unknown) => void;

const harness = vi.hoisted(() => ({
  order: [] as string[],
  invokeCalls: [] as Array<{ command: string; args?: Record<string, unknown> }>,
  listenCalls: [] as Array<{ event: string; handler: (event: { payload: unknown }) => void }>,
  eventListeners: new Map<string, Set<(event: { payload: unknown }) => void>>(),
  windowListeners: new Map<string, WindowListener[]>(),
  unlistenCount: 0,
  createRootCalls: 0,
  rendered: [] as unknown[],
  registerServicesCalls: [] as unknown[],
  streamClientIds: [] as string[],
  reporterCalls: [] as unknown[],
  closedConnections: [] as unknown[],
  surfaceListCalls: [] as unknown[],
  rootElement: {
    textContent: "",
    style: {} as Record<string, string>,
    attributes: new Map<string, string>(),
    setAttribute(name: string, value: string) {
      this.attributes.set(name, value);
    },
  },
  invokeImpl: async (
    _command: string,
    _args?: Record<string, unknown>,
  ): Promise<unknown> => undefined,
  listenImpl: async (
    _event: string,
    _handler: (event: { payload: unknown }) => void,
  ): Promise<() => void> => () => {},
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (command: string, args?: Record<string, unknown>) => {
    harness.order.push(`invoke:${command}`);
    harness.invokeCalls.push({ command, args });
    return harness.invokeImpl(command, args);
  },
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: (event: string, handler: (event: { payload: unknown }) => void) => {
    harness.order.push(`listen:${event}`);
    harness.listenCalls.push({ event, handler });
    return harness.listenImpl(event, handler);
  },
}));

vi.mock("react-dom/client", () => ({
  createRoot: () => {
    harness.createRootCalls += 1;
    return {
      render: (element: unknown) => {
        harness.rendered.push(element);
      },
      unmount: () => {},
    };
  },
}));

vi.mock("@witcode/ui", () => ({
  AppErrorBoundary: () => null,
  Root: () => null,
  WitCodeIntlProvider: () => null,
  registerBaseWorkspaceServices: (services: unknown) => {
    harness.registerServicesCalls.push(services);
  },
  setReactErrorArmsReporter: (reporter: unknown) => {
    harness.reporterCalls.push(reporter);
  },
  setStreamClientId: (deviceId: string) => {
    harness.streamClientIds.push(deviceId);
  },
}));

vi.mock("@witcode/ui/styles.css", () => ({}));

vi.mock("@witcode/client", () => ({
  RemoteServiceAccess: class RemoteServiceAccess {
    settingService = { id: "settingService" };
    broadcastService = { id: "broadcastService" };
    witcodeAgentService = {
      listPluginUiSurfaces: async (params: unknown) => {
        harness.surfaceListCalls.push(params);
        return { surfaces: [{ id: "surface-1" }] };
      },
    };
    constructor(
      public readonly channelClient: unknown,
      public readonly options: unknown,
    ) {}
  },
}));

vi.mock("@witcode/shared", () => ({
  DesktopCommandIds: { RestartAfterCrash: "restartAfterCrash" },
}));

const flush = () => new Promise<void>((resolve) => setTimeout(resolve, 0));

async function waitFor(condition: () => boolean, timeoutMs = 500): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (!condition()) {
    if (Date.now() > deadline) throw new Error("timed out waiting for condition");
    await new Promise<void>((resolve) => setTimeout(resolve, 5));
  }
}

function findElementPropsWithKey(value: unknown, key: string): Record<string, unknown> | null {
  if (Array.isArray(value)) {
    for (const item of value) {
      const found = findElementPropsWithKey(item, key);
      if (found) return found;
    }
    return null;
  }
  if (typeof value !== "object" || value === null || !("props" in value)) return null;
  const props = (value as { props?: unknown }).props;
  if (typeof props !== "object" || props === null) return null;
  const record = props as Record<string, unknown>;
  if (key in record) return record;
  if ("children" in record) return findElementPropsWithKey(record.children, key);
  return null;
}

function installDomStubs(): void {
  const classList = {
    add: vi.fn(),
    remove: vi.fn(),
    toggle: vi.fn(),
    contains: () => false,
  };
  harness.rootElement = {
    textContent: "",
    style: {},
    attributes: new Map<string, string>(),
    setAttribute(name: string, value: string) {
      this.attributes.set(name, value);
    },
  };
  vi.stubGlobal("document", {
    documentElement: { classList },
    getElementById: (id: string) => (id === "root" ? harness.rootElement : null),
  });
  vi.stubGlobal("window", {
    matchMedia: () => ({ matches: true }),
    addEventListener: (event: string, listener: WindowListener) => {
      const list = harness.windowListeners.get(event) ?? [];
      list.push(listener);
      harness.windowListeners.set(event, list);
    },
    removeEventListener: () => {},
  });
  vi.stubGlobal("navigator", { userAgent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64)" });
  const storage = new Map<string, string>();
  vi.stubGlobal("localStorage", {
    getItem: (key: string) => storage.get(key) ?? null,
    setItem: (key: string, value: string) => {
      storage.set(key, value);
    },
  });
}

beforeEach(() => {
  harness.order.length = 0;
  harness.invokeCalls.length = 0;
  harness.listenCalls.length = 0;
  harness.eventListeners.clear();
  harness.windowListeners.clear();
  harness.unlistenCount = 0;
  harness.createRootCalls = 0;
  harness.rendered.length = 0;
  harness.registerServicesCalls.length = 0;
  harness.streamClientIds.length = 0;
  harness.reporterCalls.length = 0;
  harness.closedConnections.length = 0;
  harness.surfaceListCalls.length = 0;
  installDomStubs();
  harness.listenImpl = async (event: string, handler: (event: { payload: unknown }) => void) => {
    if (!harness.eventListeners.has(event)) harness.eventListeners.set(event, new Set());
    harness.eventListeners.get(event)!.add(handler);
    return () => {
      harness.eventListeners.get(event)?.delete(handler);
      harness.unlistenCount += 1;
    };
  };
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("ui/shell/main bootstrap", () => {
  it("registers listeners before opening RPC, primes deviceId, mounts once, and cleans up on unload", async () => {
    harness.invokeImpl = async (command, args) => {
      if (command === "witcode_rpc_open") return { connectionId: "conn-main" };
      if (command === "witcode_rpc_send") return undefined;
      if (command === "witcode_rpc_close") {
        harness.closedConnections.push(args?.connectionId);
        return undefined;
      }
      if (command === "witcode_platform_call") {
        if (args?.method === "getDeviceId") return "rust-device-main";
        return null;
      }
      if (command === "witcode_platform_unsubscribe") return undefined;
      if (command === "witcode_hub_peer_connect") {
        return {
          role: args?.role,
          connected: true,
          ownerLabel: "main",
          generation: 1,
          pendingCount: 0,
          listenerCount: args?.role === "plugin-ui" ? 1 : 0,
        };
      }
      if (command === "witcode_hub_peer_disconnect") {
        return {
          role: args?.role,
          connected: false,
          ownerLabel: null,
          generation: 1,
          pendingCount: 0,
          listenerCount: 0,
        };
      }
      if (command === "witcode_hub_peer_respond") return true;
      throw new Error(`unexpected command: ${command}`);
    };

    vi.resetModules();
    await import("./main.tsx");
    await waitFor(() => harness.rendered.length > 0);
    await flush();

    const rpcListenIndex = harness.order.indexOf("listen:witcode://rpc-frame");
    const openIndex = harness.order.indexOf("invoke:witcode_rpc_open");
    const platformCallIndex = harness.order.indexOf("invoke:witcode_platform_call");
    expect(rpcListenIndex).toBeGreaterThanOrEqual(0);
    expect(openIndex).toBeGreaterThan(rpcListenIndex);
    expect(platformCallIndex).toBeGreaterThan(openIndex);
    const openCallIndex = harness.invokeCalls.findIndex((call) => call.command === "witcode_rpc_open");
    const primeCallIndex = harness.invokeCalls.findIndex(
      (call) => call.command === "witcode_platform_call" && call.args?.method === "getDeviceId",
    );
    expect(primeCallIndex).toBeGreaterThan(openCallIndex);
    expect(harness.invokeCalls.filter((call) => call.command === "witcode_rpc_open")).toHaveLength(1);
    expect(harness.createRootCalls).toBe(1);
    expect(harness.rendered).toHaveLength(1);
    expect(harness.streamClientIds).toEqual(["rust-device-main"]);
    expect(harness.registerServicesCalls).toHaveLength(1);
    expect(harness.reporterCalls).toHaveLength(1);
    expect(harness.windowListeners.get("beforeunload")).toHaveLength(1);
    expect(harness.windowListeners.get("pagehide")).toHaveLength(1);

    // 两个 hub peer 都在启动阶段连接，且事件监听先于 connect 命令注册。
    expect(
      harness.invokeCalls
        .filter((call) => call.command === "witcode_hub_peer_connect")
        .map((call) => call.args?.role),
    ).toEqual(["plugin-ui", "session-agent"]);
    const pluginUiConnectIndex = harness.order.indexOf("invoke:witcode_hub_peer_connect");
    const sessionConnectIndex = harness.order.lastIndexOf("invoke:witcode_hub_peer_connect");
    for (const event of [
      "witcode://plugin-ui-request",
      "witcode://plugin-ui-notification",
      "witcode://session-request",
      "witcode://session-notification",
    ]) {
      const listenIndex = harness.order.indexOf(`listen:${event}`);
      expect(listenIndex).toBeGreaterThanOrEqual(0);
      expect(listenIndex).toBeLessThan(
        event.startsWith("witcode://session") ? sessionConnectIndex : pluginUiConnectIndex,
      );
    }

    // plugin-ui listSurfaces 经 agent service 读取并回传 hub。
    const surfaceHandler = [...harness.eventListeners.get("witcode://plugin-ui-request")!][0]!;
    surfaceHandler({
      payload: {
        requestId: 7,
        method: "listSurfaces",
        params: { workspacePath: "C:/workspace" },
      },
    });
    await flush();
    expect(harness.surfaceListCalls).toEqual([{ workspacePath: "C:/workspace" }]);
    const surfaceResponse = harness.invokeCalls.find(
      (call) => call.command === "witcode_hub_peer_respond",
    );
    expect(surfaceResponse?.args).toMatchObject({
      role: "plugin-ui",
      requestId: 7,
      outcome: { kind: "result", result: [{ id: "surface-1" }] },
    });

    const beforeUnload = harness.windowListeners.get("beforeunload")![0]!;
    beforeUnload();
    await flush();
    await flush();
    expect(harness.closedConnections).toEqual(["conn-main"]);
    expect(harness.unlistenCount).toBeGreaterThanOrEqual(1);
    await waitFor(
      () =>
        harness.invokeCalls.filter(
          (call) => call.command === "witcode_hub_peer_disconnect",
        ).length === 2,
    );
    expect(
      harness.invokeCalls
        .filter((call) => call.command === "witcode_hub_peer_disconnect")
        .map((call) => call.args?.role),
    ).toEqual(["plugin-ui", "session-agent"]);

    // The pagehide listener is idempotent and must not close the same connection twice.
    const pageHide = harness.windowListeners.get("pagehide")![0]!;
    pageHide();
    await flush();
    expect(harness.closedConnections).toEqual(["conn-main"]);
  });

  it("wires onPlatformError into the feedback overlay and exposes diagnostics to it", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      harness.invokeImpl = async (command, args) => {
        if (command === "witcode_rpc_open") return { connectionId: "conn-main" };
        if (command === "witcode_rpc_send") return undefined;
        if (command === "witcode_rpc_close") return undefined;
        if (command === "witcode_platform_call") {
          if (args?.method === "getDeviceId") return "rust-device-main";
          if (args?.method === "openExternal") {
            throw new Error("invalid external URL: blocked by host");
          }
          return null;
        }
        if (command === "witcode_hub_peer_connect") {
          if (args?.role === "plugin-ui") throw new Error("host rejected connect");
          return {
            role: args?.role,
            connected: true,
            ownerLabel: "main",
            generation: 1,
            pendingCount: 0,
            listenerCount: 0,
          };
        }
        if (command === "witcode_hub_peer_disconnect") {
          return {
            role: args?.role,
            connected: false,
            ownerLabel: null,
            generation: 1,
            pendingCount: 0,
            listenerCount: 0,
          };
        }
        if (command === "witcode_hub_peer_respond") return true;
        return undefined;
      };

      vi.resetModules();
      await import("./main.tsx");
      await waitFor(() => harness.rendered.length > 0);

      const rootProps = findElementPropsWithKey(harness.rendered, "platform");
      const overlayProps = findElementPropsWithKey(harness.rendered, "store");
      expect(rootProps).not.toBeNull();
      expect(overlayProps).not.toBeNull();
      const platform = rootProps!.platform as {
        openExternal(url: string): void;
      };
      const store = overlayProps!.store as {
        getSnapshot(): {
          bannerVisible: boolean;
          failures: Array<{ source: string; name: string; message: string }>;
          diagnostics: {
            failures: Array<{ source: string; name: string; message: string }>;
          } | null;
        };
        openDiagnostics(): void;
      };

      // Startup hub peer degradation is visible before and after React mounts.
      expect(store.getSnapshot().bannerVisible).toBe(true);
      expect(store.getSnapshot().failures).toEqual([
        expect.objectContaining({
          source: "peer-start",
          name: "plugin-ui",
          message: "failed to connect the plugin-ui hub peer: host rejected connect",
        }),
      ]);

      // Sync-void failures flow through the same onPlatformError callback.
      platform.openExternal("https://example.test");
      await flush();
      expect(store.getSnapshot().failures[0]).toMatchObject({
        source: "sync-void",
        name: "openExternal",
        message: "invalid external URL: blocked by host",
      });
      expect(store.getSnapshot().failures).toHaveLength(2);

      // Diagnostics panel content is read from platformControl.getDiagnostics().
      store.openDiagnostics();
      expect(store.getSnapshot().diagnostics?.failures).toHaveLength(2);
      expect(store.getSnapshot().diagnostics?.failures[0]).toMatchObject({
        source: "peer-start",
        name: "plugin-ui",
      });
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("renders a visible fatal error and releases resources when opening the RPC connection fails", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    harness.invokeImpl = async (command) => {
      if (command === "witcode_rpc_open") {
        throw new Error("host unavailable");
      }
      if (command === "witcode_platform_call") return null;
      return undefined;
    };

    vi.resetModules();
    await import("./main.tsx");
    await waitFor(() => harness.rootElement.textContent.length > 0);

    expect(harness.rootElement.textContent).toBe("WitCode 启动失败：host unavailable");
    expect(harness.rootElement.attributes.get("role")).toBe("alert");
    expect(harness.createRootCalls).toBe(0);
    expect(harness.rendered).toHaveLength(0);
    expect(errorSpy).toHaveBeenCalledWith(
      "[witcode-shell] 桌面 UI 启动失败：",
      expect.objectContaining({ message: "host unavailable" }),
    );
  });

  it("displays string and object startup errors without rendering React", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    harness.invokeImpl = async (command) => {
      if (command === "witcode_rpc_open") throw { message: "structured startup failure" };
      return null;
    };
    vi.resetModules();
    await import("./main.tsx");
    await waitFor(() => harness.rootElement.textContent.length > 0);
    expect(harness.rootElement.textContent).toBe("WitCode 启动失败：structured startup failure");
    expect(harness.createRootCalls).toBe(0);

    harness.rootElement.textContent = "";
    harness.invokeImpl = async (command) => {
      if (command === "witcode_rpc_open") throw "plain string failure";
      return null;
    };
    vi.resetModules();
    await import("./main.tsx");
    await waitFor(() => harness.rootElement.textContent.length > 0);
    expect(harness.rootElement.textContent).toBe("WitCode 启动失败：plain string failure");
    expect(errorSpy).toHaveBeenCalled();
  });
});
