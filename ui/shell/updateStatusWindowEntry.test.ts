import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

type WindowListener = (event?: unknown) => void;

const harness = vi.hoisted(() => ({
  updateBootstrapCalls: 0,
  mainRendered: 0,
  invokeCommands: [] as string[],
  windowListeners: new Map<string, WindowListener[]>(),
  rootElement: {
    textContent: "",
    style: {} as Record<string, string>,
    attributes: new Map<string, string>(),
    setAttribute(name: string, value: string) {
      this.attributes.set(name, value);
    },
  },
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: async (command: string) => {
    harness.invokeCommands.push(command);
    return undefined;
  },
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: async () => () => {},
}));

vi.mock("react-dom/client", () => ({
  createRoot: () => ({
    render: () => {
      harness.mainRendered += 1;
    },
    unmount: () => {},
  }),
}));

vi.mock("@witcode/ui", () => ({
  AppErrorBoundary: () => null,
  Root: () => null,
  WitCodeIntlProvider: () => null,
  registerBaseWorkspaceServices: () => {},
  setReactErrorArmsReporter: () => {},
  setStreamClientId: () => {},
}));

vi.mock("@witcode/ui/styles.css", () => ({}));

vi.mock("@witcode/client", () => ({
  RemoteServiceAccess: class RemoteServiceAccess {
    settingService = {};
    broadcastService = {};
  },
}));

vi.mock("@witcode/shared", () => ({
  DesktopCommandIds: { RestartAfterCrash: "restartAfterCrash" },
}));

vi.mock("./updateStatusWindow.js", () => ({
  bootstrapUpdateStatusWindow: async () => {
    harness.updateBootstrapCalls += 1;
  },
}));

async function waitFor(condition: () => boolean, timeoutMs = 1000): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (!condition()) {
    if (Date.now() > deadline) throw new Error("timed out waiting for condition");
    await new Promise<void>((resolve) => setTimeout(resolve, 5));
  }
}

beforeEach(() => {
  harness.updateBootstrapCalls = 0;
  harness.mainRendered = 0;
  harness.invokeCommands.length = 0;
  harness.windowListeners.clear();
  const classList = { add: vi.fn(), remove: vi.fn(), toggle: vi.fn(), contains: () => false };
  vi.stubGlobal("document", {
    documentElement: { classList },
    getElementById: (id: string) => (id === "root" ? harness.rootElement : null),
  });
  vi.stubGlobal("window", {
    location: { search: "?window=update-status" },
    matchMedia: () => ({ matches: true }),
    addEventListener: (event: string, listener: WindowListener) => {
      const list = harness.windowListeners.get(event) ?? [];
      list.push(listener);
      harness.windowListeners.set(event, list);
    },
    removeEventListener: () => {},
  });
  vi.stubGlobal("navigator", { userAgent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64)" });
  vi.stubGlobal("localStorage", {
    getItem: () => null,
    setItem: () => {},
  });
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("ui/shell/main entrypoint window routing", () => {
  it("routes ?window=update-status to the standalone update window without starting the main app", async () => {
    vi.resetModules();
    await import("./main.tsx");
    await waitFor(() => harness.updateBootstrapCalls > 0);
    await new Promise<void>((resolve) => setTimeout(resolve, 10));

    expect(harness.updateBootstrapCalls).toBe(1);
    expect(harness.mainRendered).toBe(0);
    expect(harness.invokeCommands).toHaveLength(0);
  });
});
