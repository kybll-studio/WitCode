import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type {
  NetworkCaptureSnapshot,
  ResourceUsageSnapshot,
  StorageCleanRequest,
  StorageUsageSnapshot,
} from "@witcode/shared";

type WindowListener = () => void;

interface RenderedRoot {
  container: unknown;
  element: unknown;
}

const harness = vi.hoisted(() => ({
  rendered: [] as RenderedRoot[],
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
  invoke: async () => undefined,
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: async () => () => {},
}));

vi.mock("react-dom/client", () => ({
  createRoot: (container: unknown) => ({
    render: (element: unknown) => {
      harness.rendered.push({ container, element });
    },
    unmount: () => {},
  }),
}));

vi.mock("@witcode/ui", () => ({
  AppErrorBoundary: function AppErrorBoundary() {
    return null;
  },
  ResourceManagerApp: function ResourceManagerApp() {
    return null;
  },
  WitCodeIntlProvider: function WitCodeIntlProvider() {
    return null;
  },
}));

vi.mock("./tauriPlatform.js", () => ({
  createTauriPlatform: vi.fn(() => {
    throw new Error("createTauriPlatform must not be called when a platform is injected");
  }),
  getTauriPlatformControl: () => null,
}));

import {
  bootstrapResourceManagerWindow,
  createResourceManagerBridges,
  type ResourceManagerPlatform,
} from "./resourceManagerWindow.js";

const usageSnapshot: ResourceUsageSnapshot = {
  sampledAt: 1,
  logicalCpuCount: 8,
  system: { cpuPercent: 1, memoryTotalBytes: 16, memoryUsedBytes: 8 },
  app: { cpuPercent: 2, memoryBytes: 4 },
  processes: [],
};
const storageSnapshot: StorageUsageSnapshot = {
  jobId: "job-1",
  status: "scanning",
  startedAt: 1,
  roots: [],
  errors: [],
};
const networkSnapshot: NetworkCaptureSnapshot = { captureId: "cap-1", records: [], dropped: 0 };

interface FakePlatform {
  platform: ResourceManagerPlatform;
  setSamplingActive: ReturnType<typeof vi.fn>;
  onStorageScanProgress: ReturnType<typeof vi.fn>;
  unsubscribe: ReturnType<typeof vi.fn>;
  listeners: Array<(snapshot: StorageUsageSnapshot) => void>;
}

function createFakePlatform(): FakePlatform {
  const listeners: Array<(snapshot: StorageUsageSnapshot) => void> = [];
  const unsubscribe = vi.fn();
  const setSamplingActive = vi.fn();
  const onStorageScanProgress = vi.fn((listener: (snapshot: StorageUsageSnapshot) => void) => {
    listeners.push(listener);
    return unsubscribe;
  });
  const platform = {
    getResourceUsageSnapshot: vi.fn(async () => usageSnapshot),
    setResourceUsageSamplingActive: setSamplingActive,
    getNetworkCaptureSnapshot: vi.fn(async () => networkSnapshot),
    clearNetworkCapture: vi.fn(async () => undefined),
    storageStartScan: vi.fn(async () => ({ jobId: "job-1" })),
    storageCancelScan: vi.fn(async () => undefined),
    storageGetSnapshot: vi.fn(async () => storageSnapshot),
    storageClean: vi.fn(async () => ({
      freedBytes: 10,
      deletedCount: 1,
      skippedCount: 0,
      failures: [],
    })),
    storageRevealPath: vi.fn(async () => undefined),
    onStorageScanProgress,
  } as unknown as ResourceManagerPlatform;
  return { platform, setSamplingActive, onStorageScanProgress, unsubscribe, listeners };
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
  harness.rootElement = {
    textContent: "",
    style: {},
    attributes: new Map<string, string>(),
    setAttribute(name: string, value: string) {
      this.attributes.set(name, value);
    },
  };
  vi.stubGlobal("document", {
    getElementById: (id: string) => (id === "root" ? harness.rootElement : null),
  });
  vi.stubGlobal("window", {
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
}

beforeEach(() => {
  harness.rendered.length = 0;
  harness.windowListeners.clear();
  installDomStubs();
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("resource manager window bridges", () => {
  it("forwards resource usage, storage, network and progress subscriptions", async () => {
    const fake = createFakePlatform();
    const bridges = createResourceManagerBridges(fake.platform);

    await expect(bridges.getSnapshot()).resolves.toBe(usageSnapshot);
    expect(fake.platform.getResourceUsageSnapshot).toHaveBeenCalledTimes(1);

    bridges.setSamplingActive(true);
    bridges.setSamplingActive(false);
    expect(fake.setSamplingActive.mock.calls).toEqual([[true], [false]]);

    await expect(bridges.storage.startScan()).resolves.toEqual({ jobId: "job-1" });
    await bridges.storage.cancelScan("job-1");
    expect(fake.platform.storageCancelScan).toHaveBeenCalledWith("job-1");
    await expect(bridges.storage.getSnapshot()).resolves.toBe(storageSnapshot);
    const cleanRequest: StorageCleanRequest = { rootId: "home", categoryId: "logs" };
    await bridges.storage.clean(cleanRequest);
    expect(fake.platform.storageClean).toHaveBeenCalledWith(cleanRequest);
    await bridges.storage.revealPath("C:/Users/test/.witcode/logs");
    expect(fake.platform.storageRevealPath).toHaveBeenCalledWith(
      "C:/Users/test/.witcode/logs",
    );

    const received: StorageUsageSnapshot[] = [];
    const unsubscribe = bridges.storage.subscribeScanProgress((snapshot) =>
      received.push(snapshot),
    );
    expect(fake.onStorageScanProgress).toHaveBeenCalledTimes(1);
    fake.listeners[0]!(storageSnapshot);
    expect(received).toEqual([storageSnapshot]);
    unsubscribe();
    expect(fake.unsubscribe).toHaveBeenCalledTimes(1);

    await expect(bridges.network.getSnapshot()).resolves.toBe(networkSnapshot);
    await bridges.network.clear();
    expect(fake.platform.getNetworkCaptureSnapshot).toHaveBeenCalledTimes(1);
    expect(fake.platform.clearNetworkCapture).toHaveBeenCalledTimes(1);
  });

  it("returns a no-op subscription when the progress event is unavailable", () => {
    const fake = createFakePlatform();
    delete (fake.platform as { onStorageScanProgress?: unknown }).onStorageScanProgress;
    const bridges = createResourceManagerBridges(fake.platform);
    const unsubscribe = bridges.storage.subscribeScanProgress(() => {});
    expect(() => unsubscribe()).not.toThrow();
  });
});

describe("bootstrapResourceManagerWindow", () => {
  it("mounts ResourceManagerApp with the platform bridges", async () => {
    const fake = createFakePlatform();
    await bootstrapResourceManagerWindow({ platform: fake.platform });

    expect(harness.rendered).toHaveLength(1);
    const appProps = findElementPropsWithKey(harness.rendered[0]!.element, "getSnapshot");
    expect(appProps).not.toBeNull();
    expect(appProps!.storage).toBeDefined();
    expect(appProps!.network).toBeDefined();

    await (appProps!.getSnapshot as () => Promise<ResourceUsageSnapshot>)();
    expect(fake.platform.getResourceUsageSnapshot).toHaveBeenCalledTimes(1);
    (appProps!.setSamplingActive as (active: boolean) => void)(true);
    expect(fake.setSamplingActive).toHaveBeenCalledWith(true);

    // The mounted app must receive the exact bridges that forward to platform methods.
    const storage = appProps!.storage as {
      startScan(): Promise<unknown>;
      cancelScan(jobId: string): Promise<void>;
      clean(request: StorageCleanRequest): Promise<unknown>;
      revealPath(path: string): Promise<void>;
      subscribeScanProgress(listener: (snapshot: StorageUsageSnapshot) => void): () => void;
    };
    await storage.startScan();
    await storage.cancelScan("job-1");
    await storage.clean({ rootId: "home", categoryId: "logs" });
    await storage.revealPath("C:/Users/test/.witcode/logs");
    expect(fake.platform.storageCancelScan).toHaveBeenCalledWith("job-1");
    expect(fake.platform.storageClean).toHaveBeenCalledWith({
      rootId: "home",
      categoryId: "logs",
    });
    expect(fake.platform.storageRevealPath).toHaveBeenCalledWith(
      "C:/Users/test/.witcode/logs",
    );
    const unsubscribe = storage.subscribeScanProgress(() => {});
    expect(fake.onStorageScanProgress).toHaveBeenCalledTimes(1);
    unsubscribe();
    expect(fake.unsubscribe).toHaveBeenCalledTimes(1);

    const network = appProps!.network as {
      getSnapshot(): Promise<unknown>;
      clear(): Promise<void>;
    };
    await expect(network.getSnapshot()).resolves.toBe(networkSnapshot);
    await network.clear();
    expect(fake.platform.getNetworkCaptureSnapshot).toHaveBeenCalledTimes(1);
    expect(fake.platform.clearNetworkCapture).toHaveBeenCalledTimes(1);
  });

  it("stops sampling exactly once when the window unloads", async () => {
    const fake = createFakePlatform();
    await bootstrapResourceManagerWindow({ platform: fake.platform });

    const beforeUnload = harness.windowListeners.get("beforeunload") ?? [];
    const pageHide = harness.windowListeners.get("pagehide") ?? [];
    expect(beforeUnload).toHaveLength(1);
    expect(pageHide).toHaveLength(1);

    beforeUnload[0]!();
    pageHide[0]!();
    expect(fake.setSamplingActive.mock.calls).toEqual([[false]]);
  });

  it("renders a visible fatal error and stops sampling when mounting fails", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const fake = createFakePlatform();
      await bootstrapResourceManagerWindow({
        platform: fake.platform,
        createRootFn: () => {
          throw new Error("render failed");
        },
      });

      expect(harness.rootElement.textContent).toBe("WitCode 启动失败：render failed");
      expect(harness.rootElement.attributes.get("role")).toBe("alert");
      expect(fake.setSamplingActive.mock.calls).toEqual([[false]]);
    } finally {
      errorSpy.mockRestore();
    }
  });
});