import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

type WindowListener = () => void;

const harness = vi.hoisted(() => ({
  invokeCalls: [] as Array<{ command: string; args?: Record<string, unknown> }>,
  rendered: [] as unknown[],
  windowListeners: new Map<string, WindowListener[]>(),
  createTauriPlatformOptions: null as Record<string, unknown> | null,
  disposeCalls: 0,
  platformStub: {
    getSystemLocale: async () => "en-US",
  },
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: async (command: string, args?: Record<string, unknown>) => {
    harness.invokeCalls.push({ command, args });
    return undefined;
  },
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: async () => () => {},
}));

vi.mock("react-dom/client", () => ({
  createRoot: () => ({
    render: (element: unknown) => {
      harness.rendered.push(element);
    },
    unmount: () => {},
  }),
}));

vi.mock("@witcode/ui", () => ({
  AppErrorBoundary: function AppErrorBoundary() {
    return null;
  },
  UpdateStatusWindowRoot: function UpdateStatusWindowRoot() {
    return null;
  },
}));

vi.mock("./tauriPlatform.js", () => ({
  createTauriPlatform: (options: Record<string, unknown>) => {
    harness.createTauriPlatformOptions = options;
    return harness.platformStub;
  },
  getTauriPlatformControl: () => ({
    dispose: async () => {
      harness.disposeCalls += 1;
    },
  }),
}));

import { PlatformFeedbackOverlay } from "./PlatformFeedbackOverlay.js";
import { bootstrapUpdateStatusWindow } from "./updateStatusWindow.js";

function installDomStubs(): void {
  const classList = { add: vi.fn(), remove: vi.fn(), toggle: vi.fn(), contains: () => false };
  vi.stubGlobal("document", {
    documentElement: { classList },
    getElementById: (id: string) =>
      id === "root"
        ? { textContent: "", style: {}, setAttribute: () => {} }
        : null,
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
    language: "en-US",
  });
  const store = new Map<string, string>();
  vi.stubGlobal("localStorage", {
    getItem: (key: string) => store.get(key) ?? null,
    setItem: (key: string, value: string) => {
      store.set(key, value);
    },
  });
}

beforeEach(() => {
  harness.invokeCalls.length = 0;
  harness.rendered.length = 0;
  harness.windowListeners.clear();
  harness.createTauriPlatformOptions = null;
  harness.disposeCalls = 0;
  installDomStubs();
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("standalone update window platform failure feedback", () => {
  it("passes onPlatformError and renders the feedback overlay wired to the same store", async () => {
    await bootstrapUpdateStatusWindow();

    expect(harness.createTauriPlatformOptions).not.toBeNull();
    const onPlatformError = harness.createTauriPlatformOptions?.onPlatformError;
    expect(typeof onPlatformError).toBe("function");

    expect(harness.rendered).toHaveLength(1);
    const boundary = harness.rendered[0] as {
      props: {
        children: {
          props: {
            platform: unknown;
            overlay: { type: unknown; props: { store: { getSnapshot: () => Record<string, unknown> } } };
          };
        };
      };
    };
    const rootElement = boundary.props.children;
    expect(rootElement.props.platform).toBe(harness.platformStub);
    expect(rootElement.props.overlay.type).toBe(PlatformFeedbackOverlay);

    const store = rootElement.props.overlay.props.store;
    expect(store.getSnapshot().bannerVisible).toBe(false);

    (onPlatformError as (failure: Record<string, unknown>) => void)({
      source: "sync-void",
      name: "openExternal",
      message: "unsupported external URL scheme",
      timestamp: Date.UTC(2026, 11, 17, 12, 0, 0),
    });

    const snapshot = store.getSnapshot();
    expect(snapshot.bannerVisible).toBe(true);
    expect(snapshot.failures).toHaveLength(1);
    expect((snapshot.failures as Array<{ name: string }>)[0]?.name).toBe("openExternal");
  });
});
