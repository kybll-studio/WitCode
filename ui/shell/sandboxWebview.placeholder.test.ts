import { describe, expect, it, vi } from "vitest";
import {
  BROWSER_PLACEHOLDER_MAX_RETRIES,
  BROWSER_PLACEHOLDER_METHOD_NAMES,
  BROWSER_PLACEHOLDER_RETRY_MS,
  BrowserPlaceholderReporter,
} from "./sandboxWebview.js";

describe("sandboxWebview browser placeholder capability list", () => {
  it("only lists methods the placeholder can answer truthfully", () => {
    expect([...BROWSER_PLACEHOLDER_METHOD_NAMES]).toEqual([
      "getWebContentsId",
      "getURL",
      "getTitle",
      "canGoBack",
      "canGoForward",
      "executeJavaScript",
    ]);
    expect(new Set(BROWSER_PLACEHOLDER_METHOD_NAMES).size).toBe(
      BROWSER_PLACEHOLDER_METHOD_NAMES.length,
    );
  });

  it("omits fake-success navigation, reload, devtools, zoom and print placeholders", () => {
    for (const unavailable of [
      "goBack",
      "goForward",
      "reload",
      "openDevTools",
      "stop",
      "setZoomFactor",
      "printToPDF",
    ]) {
      expect(BROWSER_PLACEHOLDER_METHOD_NAMES).not.toContain(unavailable);
    }
  });

  it("isolates throwing then getters from updateViewport and enters bounded retry", () => {
    const throwingThenable = Object.defineProperty({}, "then", {
      get() {
        throw new Error("then getter boom");
      },
    });
    const updateViewport = vi.fn(() => throwingThenable);
    const timers: Array<{ handler: () => void; ms: number }> = [];
    let now = 0;
    const reporter = new BrowserPlaceholderReporter({
      tabId: "tab-1",
      bridge: { updateViewport },
      measure: () => ({ x: 0, y: 0, width: 100, height: 100, visible: true }),
      now: () => now,
      setTimer: (handler, ms) => {
        timers.push({ handler, ms });
        return timers.length;
      },
      clearTimer: () => {},
    });

    expect(() => reporter.report()).not.toThrow();
    expect(updateViewport).toHaveBeenCalledTimes(1);
    expect(timers).toHaveLength(1);
    expect(timers[0]?.ms).toBe(BROWSER_PLACEHOLDER_RETRY_MS);

    for (let retry = 0; retry < BROWSER_PLACEHOLDER_MAX_RETRIES; retry += 1) {
      const timer = timers[retry];
      expect(timer).toBeTruthy();
      now += BROWSER_PLACEHOLDER_RETRY_MS;
      expect(() => timer?.handler()).not.toThrow();
    }
    expect(updateViewport).toHaveBeenCalledTimes(1 + BROWSER_PLACEHOLDER_MAX_RETRIES);
    expect(timers).toHaveLength(BROWSER_PLACEHOLDER_MAX_RETRIES);
  });
});
