import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

type WindowListener = () => void;

const harness = vi.hoisted(() => ({
  invokeCalls: [] as Array<{ command: string; args?: Record<string, unknown> }>,
  listenCalls: [] as string[],
  createRootCalls: 0,
  rendered: [] as unknown[],
  windowListeners: new Map<string, WindowListener[]>(),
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
  localeValue: "ja-JP",
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (command: string, args?: Record<string, unknown>) => {
    harness.invokeCalls.push({ command, args });
    return harness.invokeImpl(command, args);
  },
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: async (event: string) => {
    harness.listenCalls.push(event);
    return () => {};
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
  AppErrorBoundary: function AppErrorBoundary() {
    return null;
  },
  UpdateStatusWindowRoot: function UpdateStatusWindowRoot() {
    return null;
  },
}));

import {
  bootstrapUpdateStatusWindow,
  closeUpdateStatusWindow,
  LOCALE_PREFERENCE_STORAGE_KEY,
  resolveInitialUpdateStatusLocale,
  resolveUpdateStatusInitialLocale,
  UPDATE_STATUS_WINDOW_CLOSE_COMMAND,
} from "./updateStatusWindow.js";

const flush = () => new Promise<void>((resolve) => setTimeout(resolve, 0));

function storage(): Map<string, string> {
  return (globalThis as unknown as { __testStorage: Map<string, string> }).__testStorage;
}

function installDomStubs(options: { language?: string } = {}): void {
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
    location: { search: "?window=update-status" },
    matchMedia: () => ({ matches: false }),
    addEventListener: (event: string, listener: WindowListener) => {
      const list = harness.windowListeners.get(event) ?? [];
      list.push(listener);
      harness.windowListeners.set(event, list);
    },
    removeEventListener: () => {},
  });
  vi.stubGlobal("navigator", {
    userAgent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64)",
    language: options.language ?? "en-US",
  });
  const store = new Map<string, string>();
  (globalThis as unknown as { __testStorage: Map<string, string> }).__testStorage = store;
  vi.stubGlobal("localStorage", {
    getItem: (key: string) => store.get(key) ?? null,
    setItem: (key: string, value: string) => {
      store.set(key, value);
    },
  });
}

beforeEach(() => {
  harness.invokeCalls.length = 0;
  harness.listenCalls.length = 0;
  harness.createRootCalls = 0;
  harness.rendered.length = 0;
  harness.windowListeners.clear();
  harness.localeValue = "ja-JP";
  harness.invokeImpl = async (command, args) => {
    if (command === "witcode_platform_call" && args?.method === "getSystemLocale") {
      return harness.localeValue;
    }
    if (command === "plugin:window|close") return undefined;
    if (command === "witcode_platform_unsubscribe") return undefined;
    return null;
  };
  installDomStubs();
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("update status window locale resolution", () => {
  it("prefers an explicit stored preference, then Rust system locale, then navigator language", () => {
    expect(
      resolveUpdateStatusInitialLocale({
        storedPreference: "ko-KR",
        systemLocale: "ja-JP",
        navigatorLanguage: "fr-FR",
      }),
    ).toBe("ko-KR");
    expect(
      resolveUpdateStatusInitialLocale({
        storedPreference: "system",
        systemLocale: "ja-JP",
        navigatorLanguage: "fr-FR",
      }),
    ).toBe("ja-JP");
    expect(
      resolveUpdateStatusInitialLocale({
        storedPreference: null,
        systemLocale: "zh-TW",
        navigatorLanguage: "en-US",
      }),
    ).toBe("zh-CN");
    expect(
      resolveUpdateStatusInitialLocale({
        storedPreference: null,
        systemLocale: null,
        navigatorLanguage: "pt-PT",
      }),
    ).toBe("en-US");
    expect(
      resolveUpdateStatusInitialLocale({
        storedPreference: null,
        systemLocale: "",
        navigatorLanguage: "ja_JP",
      }),
    ).toBe("ja-JP");
    expect(resolveUpdateStatusInitialLocale({})).toBe("en-US");
  });

  it("uses the async platform getSystemLocale only when no explicit preference is stored", async () => {
    const calls: string[] = [];
    const platform = {
      getSystemLocale: async () => {
        calls.push("getSystemLocale");
        return "ru-RU";
      },
    } as unknown as Parameters<typeof resolveInitialUpdateStatusLocale>[0];

    expect(
      await resolveInitialUpdateStatusLocale(platform, {
        readStoredPreference: () => null,
        navigatorLanguage: "en-US",
      }),
    ).toBe("ru-RU");
    expect(calls).toEqual(["getSystemLocale"]);

    calls.length = 0;
    expect(
      await resolveInitialUpdateStatusLocale(platform, {
        readStoredPreference: () => "tr-TR",
        navigatorLanguage: "en-US",
      }),
    ).toBe("tr-TR");
    expect(calls).toEqual([]);
  });

  it("falls back to navigator language when the bridge fails", async () => {
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    const platform = {
      getSystemLocale: async () => {
        throw new Error("bridge down");
      },
    } as unknown as Parameters<typeof resolveInitialUpdateStatusLocale>[0];
    await expect(
      resolveInitialUpdateStatusLocale(platform, {
        readStoredPreference: () => null,
        navigatorLanguage: "zh-TW",
      }),
    ).resolves.toBe("zh-CN");
    expect(warnSpy).toHaveBeenCalled();
  });
});

describe("update status window close", () => {
  it("closes the fixed update-status label through the window plugin", async () => {
    const invokeFn = vi.fn(async () => undefined);
    await expect(closeUpdateStatusWindow(invokeFn)).resolves.toBe(true);
    expect(invokeFn).toHaveBeenCalledWith(UPDATE_STATUS_WINDOW_CLOSE_COMMAND, {
      label: "update-status",
    });
  });

  it("logs and returns false when the close command fails", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const invokeFn = vi.fn(async () => {
      throw new Error("permission denied");
    });
    await expect(closeUpdateStatusWindow(invokeFn)).resolves.toBe(false);
    expect(errorSpy).toHaveBeenCalledWith(
      "[witcode-shell] failed to close update status window",
      expect.objectContaining({ message: "permission denied" }),
    );
  });
});

describe("update status window bootstrap", () => {
  it("mounts UpdateStatusWindowRoot with only the platform bridge and disposes before close", async () => {
    await bootstrapUpdateStatusWindow();

    // Only the platform bridge was used: no main-window RPC or hub peer bootstrap.
    expect(
      harness.invokeCalls.filter((call) => call.command === "witcode_rpc_open"),
    ).toHaveLength(0);
    expect(
      harness.invokeCalls.filter((call) => call.command === "witcode_hub_peer_connect"),
    ).toHaveLength(0);
    expect(harness.listenCalls).toHaveLength(0);
    expect(harness.invokeCalls).toEqual([
      { command: "witcode_platform_call", args: { method: "getSystemLocale", args: [] } },
    ]);

    expect(harness.createRootCalls).toBe(1);
    expect(harness.rendered).toHaveLength(1);
    expect(harness.windowListeners.get("beforeunload")).toHaveLength(1);
    expect(harness.windowListeners.get("pagehide")).toHaveLength(1);

    const boundary = harness.rendered[0] as {
      props: {
        isDesktop: boolean;
        isMacDesktop: boolean;
        isWindowsDesktop: boolean;
        children: {
          props: {
            initialLocale: string;
            platform: Record<string, unknown>;
            onRequestClose: () => void;
          };
        };
      };
    };
    expect(boundary.props.isDesktop).toBe(true);
    expect(boundary.props.isWindowsDesktop).toBe(true);
    const child = boundary.props.children;
    expect(child.props.initialLocale).toBe("ja-JP");
    expect(typeof child.props.platform.getUpdateState).toBe("function");
    expect(typeof child.props.platform.onUpdateStateChanged).toBe("function");
    expect(typeof child.props.platform.onApplicationLocaleChanged).toBe("function");

    child.props.onRequestClose();
    await flush();
    await flush();
    await flush();
    const closeCall = harness.invokeCalls.find(
      (call) => call.command === UPDATE_STATUS_WINDOW_CLOSE_COMMAND,
    );
    expect(closeCall?.args).toEqual({ label: "update-status" });

    // The unload listener is idempotent and does not throw.
    const beforeUnload = harness.windowListeners.get("beforeunload")![0]!;
    beforeUnload();
    await flush();
  });

  it("uses a stored explicit locale without touching the platform bridge", async () => {
    storage().set(LOCALE_PREFERENCE_STORAGE_KEY, "ko-KR");
    await bootstrapUpdateStatusWindow();
    expect(harness.invokeCalls).toHaveLength(0);
    const boundary = harness.rendered[0] as {
      props: { children: { props: { initialLocale: string } } };
    };
    expect(boundary.props.children.props.initialLocale).toBe("ko-KR");
  });

  it("still mounts with navigator language when getSystemLocale rejects", async () => {
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    harness.invokeImpl = async (command) => {
      if (command === "witcode_platform_call") throw new Error("bridge unavailable");
      return null;
    };
    installDomStubs({ language: "zh-TW" });
    await bootstrapUpdateStatusWindow();
    expect(warnSpy).toHaveBeenCalled();
    const boundary = harness.rendered[0] as {
      props: { children: { props: { initialLocale: string } } };
    };
    expect(boundary.props.children.props.initialLocale).toBe("zh-CN");
  });
});
