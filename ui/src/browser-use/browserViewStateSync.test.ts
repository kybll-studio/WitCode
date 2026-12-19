import { describe, expect, it } from "vitest";
import {
  DEFAULT_BROWSER_URL,
  INITIAL_BROWSER_STATE,
  type BrowserState,
} from "@/embeddedBrowserHelpers.js";
import {
  applyRemoteBrowserViewState,
  browserStatesEqual,
  normalizeRemoteViewStateUrl,
} from "@/browser-use/browserViewStateSync.js";
import type { BrowserUseViewState } from "@/lib/workspaceSidePane.js";

function viewState(overrides: Partial<BrowserUseViewState> = {}): BrowserUseViewState {
  return {
    url: "https://example.com/page",
    title: "Example Page",
    loading: false,
    canGoBack: true,
    canGoForward: false,
    ...overrides,
  };
}

describe("M-7 browserViewStateSync", () => {
  it("normalizes missing/blank URLs to undefined", () => {
    expect(normalizeRemoteViewStateUrl(null)).toBeUndefined();
    expect(normalizeRemoteViewStateUrl(undefined)).toBeUndefined();
    expect(normalizeRemoteViewStateUrl(viewState({ url: undefined }))).toBeUndefined();
    expect(normalizeRemoteViewStateUrl(viewState({ url: "   " }))).toBeUndefined();
    expect(normalizeRemoteViewStateUrl(viewState({ url: " https://example.com/x " }))).toBe(
      "https://example.com/x",
    );
  });

  it("drives address bar, title, loading, history flags and dismisses the empty state for a real URL", () => {
    const update = applyRemoteBrowserViewState(
      INITIAL_BROWSER_STATE,
      viewState({
        url: "https://example.com/a",
        title: "Page A",
        loading: true,
        canGoBack: true,
        canGoForward: false,
      }),
      { hasNavigated: false },
    );
    expect(update.addressValue).toBe("https://example.com/a");
    expect(update.hasNavigated).toBe(true);
    expect(update.browserState).toMatchObject({
      currentUrl: "https://example.com/a",
      title: "Page A",
      isLoading: true,
      canGoBack: true,
      canGoForward: false,
      isReady: true,
    });

    const done = applyRemoteBrowserViewState(
      update.browserState,
      viewState({
        url: "https://example.com/a",
        title: "Page A Done",
        loading: false,
        canGoBack: true,
        canGoForward: true,
      }),
      { hasNavigated: update.hasNavigated },
    );
    // URL unchanged: do not overwrite a draft address bar value.
    expect(done.addressValue).toBeNull();
    expect(done.browserState).toMatchObject({
      currentUrl: "https://example.com/a",
      title: "Page A Done",
      isLoading: false,
      canGoBack: true,
      canGoForward: true,
    });
    expect(browserStatesEqual(update.browserState, done.browserState)).toBe(false);
  });

  it("updates addressValue when navigating to a new URL and clears it for about:blank", () => {
    const prev: BrowserState = {
      ...INITIAL_BROWSER_STATE,
      currentUrl: "https://example.com/a",
      isReady: true,
      title: "Page A",
    };
    const next = applyRemoteBrowserViewState(
      prev,
      viewState({
        url: "https://example.com/b",
        title: "Page B",
        loading: true,
        canGoBack: true,
        canGoForward: false,
      }),
      { hasNavigated: true },
    );
    expect(next.addressValue).toBe("https://example.com/b");
    expect(next.hasNavigated).toBe(true);

    const blank = applyRemoteBrowserViewState(
      next.browserState,
      viewState({
        url: DEFAULT_BROWSER_URL,
        title: undefined,
        loading: false,
        canGoBack: false,
        canGoForward: false,
      }),
      { hasNavigated: next.hasNavigated },
    );
    expect(blank.addressValue).toBe("");
    expect(blank.browserState.currentUrl).toBe(DEFAULT_BROWSER_URL);
    expect(blank.browserState.title).toBe("");
    // An explicit navigation to about:blank keeps the webview mounted (not empty state again).
    expect(blank.hasNavigated).toBe(true);
  });

  it("keeps the restored empty state visible when the authoritative URL is missing or about:blank", () => {
    const missing = applyRemoteBrowserViewState(
      INITIAL_BROWSER_STATE,
      viewState({
        url: undefined,
        title: undefined,
        loading: false,
        canGoBack: false,
        canGoForward: false,
      }),
      { hasNavigated: false },
    );
    expect(missing.hasNavigated).toBe(false);
    expect(missing.addressValue).toBeNull();
    expect(missing.browserState.currentUrl).toBe(DEFAULT_BROWSER_URL);

    const blank = applyRemoteBrowserViewState(
      INITIAL_BROWSER_STATE,
      viewState({
        url: DEFAULT_BROWSER_URL,
        title: undefined,
        loading: false,
        canGoBack: false,
        canGoForward: false,
      }),
      { hasNavigated: false },
    );
    expect(blank.hasNavigated).toBe(false);
    expect(blank.addressValue).toBeNull();
    expect(blank.browserState.currentUrl).toBe(DEFAULT_BROWSER_URL);
  });

  it("preserves currentUrl when a metadata refresh omits the URL, while still updating other fields", () => {
    const prev: BrowserState = {
      ...INITIAL_BROWSER_STATE,
      currentUrl: "https://example.com/keep",
      title: "Old",
      isReady: true,
    };
    const update = applyRemoteBrowserViewState(
      prev,
      viewState({
        url: undefined,
        title: "Fresh Title",
        loading: false,
        canGoBack: false,
        canGoForward: true,
      }),
      { hasNavigated: true },
    );
    expect(update.addressValue).toBeNull();
    expect(update.hasNavigated).toBe(true);
    expect(update.browserState).toMatchObject({
      currentUrl: "https://example.com/keep",
      title: "Fresh Title",
      canGoBack: false,
      canGoForward: true,
      isLoading: false,
      isReady: true,
    });
    // Empty title clears stale title text.
    const cleared = applyRemoteBrowserViewState(
      update.browserState,
      viewState({ url: undefined, title: undefined, loading: false, canGoBack: false, canGoForward: true }),
      { hasNavigated: true },
    );
    expect(cleared.browserState.title).toBe("");
  });

  it("detects idempotent browser state equality", () => {
    const base = { ...INITIAL_BROWSER_STATE };
    expect(browserStatesEqual(base, { ...base })).toBe(true);
    expect(browserStatesEqual(base, { ...base, isLoading: true })).toBe(false);
    expect(browserStatesEqual(base, { ...base, canGoBack: true })).toBe(false);
    expect(browserStatesEqual(base, { ...base, title: "x" })).toBe(false);
  });
});
