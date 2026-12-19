import { describe, expect, it, vi } from "vitest";
import type { IPlatformService } from "@witcode/shared";
import { INITIAL_BROWSER_STATE } from "@/embeddedBrowserHelpers.js";
import {
  applyColdBrowserViewState,
  fetchColdBrowserViewState,
  runBrowserViewAction,
} from "@/browser-use/UnifiedBrowserView.js";

const WEB_CONTENTS_ID = 41;

function fakeWebview(methods: Record<string, unknown> = {}): ElectronWebviewTag {
  return {
    getWebContentsId: () => WEB_CONTENTS_ID,
    ...methods,
  } as unknown as ElectronWebviewTag;
}

function fakePlatform(overrides: Record<string, unknown> = {}): IPlatformService {
  return overrides as unknown as IPlatformService;
}

describe("runBrowserViewAction", () => {
  it("prefers the platform method and passes the guest webContentsId", async () => {
    const goBack = vi.fn(async () => {});
    const runNative = vi.fn();
    const outcome = runBrowserViewAction({
      platform: fakePlatform({ browserViewGoBack: goBack }),
      platformAction: "browserViewGoBack",
      nativeAction: "goBack",
      webview: fakeWebview(),
      webContentsId: WEB_CONTENTS_ID,
      runNative,
      onPlatformError: vi.fn(),
    });
    expect(outcome).toBe("platform");
    expect(goBack).toHaveBeenCalledWith({ webContentsId: WEB_CONTENTS_ID });
    expect(runNative).not.toHaveBeenCalled();
    await Promise.resolve();
  });

  it("falls back to the native webview method when the platform method is missing", () => {
    const goBack = vi.fn();
    const webview = fakeWebview({ goBack });
    const outcome = runBrowserViewAction({
      platform: fakePlatform(),
      platformAction: "browserViewGoBack",
      nativeAction: "goBack",
      webview,
      webContentsId: WEB_CONTENTS_ID,
      runNative: () => goBack(),
      onPlatformError: vi.fn(),
    });
    expect(outcome).toBe("native");
    expect(goBack).toHaveBeenCalledTimes(1);
  });

  it("reports platform failures instead of silently succeeding", async () => {
    const failure = new Error("guest not found");
    const onPlatformError = vi.fn();
    const outcome = runBrowserViewAction({
      platform: fakePlatform({
        browserViewReload: vi.fn(async () => Promise.reject(failure)),
      }),
      platformAction: "browserViewReload",
      nativeAction: "reload",
      webview: fakeWebview({ reload: vi.fn() }),
      webContentsId: WEB_CONTENTS_ID,
      runNative: vi.fn(),
      onPlatformError,
    });
    expect(outcome).toBe("platform");
    await vi.waitFor(() => expect(onPlatformError).toHaveBeenCalledWith(failure));
  });

  it("does not call either path when the guest id is unavailable and native has no method", () => {
    const runNative = vi.fn();
    const outcome = runBrowserViewAction({
      platform: fakePlatform({ browserViewStop: vi.fn(async () => {}) }),
      platformAction: "browserViewStop",
      nativeAction: "stop",
      webview: fakeWebview(),
      webContentsId: 0,
      runNative,
      onPlatformError: vi.fn(),
    });
    expect(outcome).toBe("none");
    expect(runNative).not.toHaveBeenCalled();
  });
});

describe("fetchColdBrowserViewState", () => {
  it("reads the authoritative payload for an attached guest", async () => {
    const payload = {
      workspaceKey: "ws-1",
      sessionId: "task-1",
      tabId: "human-tab-1",
      browserId: "browser-1",
      browserGeneration: 1,
      url: "https://cold.example.test/page",
      title: "Cold page",
      loading: false,
      canGoBack: true,
      canGoForward: false,
    };
    const getViewState = vi.fn(async () => payload);
    const request = fetchColdBrowserViewState(
      fakePlatform({ browserViewGetViewState: getViewState }),
      WEB_CONTENTS_ID,
      undefined,
    );
    expect(request).not.toBeNull();
    await expect(request!).resolves.toEqual(payload);
    expect(getViewState).toHaveBeenCalledWith({ webContentsId: WEB_CONTENTS_ID });
  });

  it("skips the read when a realtime event already won or the guest is not ready", () => {
    const getViewState = vi.fn(async () => ({}));
    const platform = fakePlatform({ browserViewGetViewState: getViewState });
    expect(
      fetchColdBrowserViewState(platform, WEB_CONTENTS_ID, {
        url: "https://example.test/",
        loading: false,
        canGoBack: false,
        canGoForward: false,
      }),
    ).toBeNull();
    expect(fetchColdBrowserViewState(platform, 0, undefined)).toBeNull();
    expect(fetchColdBrowserViewState(fakePlatform(), WEB_CONTENTS_ID, undefined)).toBeNull();
    expect(getViewState).not.toHaveBeenCalled();
  });
});

describe("applyColdBrowserViewState", () => {
  it("merges URL, title and history flags as already navigated", () => {
    const update = applyColdBrowserViewState(INITIAL_BROWSER_STATE, {
      url: "https://cold.example.test/page",
      title: "Cold page",
      loading: false,
      canGoBack: true,
      canGoForward: false,
    });
    expect(update.addressValue).toBe("https://cold.example.test/page");
    expect(update.hasNavigated).toBe(true);
    expect(update.browserState).toMatchObject({
      currentUrl: "https://cold.example.test/page",
      title: "Cold page",
      isLoading: false,
      isReady: true,
      canGoBack: true,
      canGoForward: false,
    });
  });
});