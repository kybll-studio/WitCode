import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import { sanitizeDiagnosticMessage } from "./diagnosticSanitize.js";
import {
  applyDiagnosticsDialogKey,
  isFocusInsideDialogContainer,
  PlatformFeedbackOverlay,
  resolveDiagnosticsDialogKey,
} from "./PlatformFeedbackOverlay.js";
import {
  copyDiagnosticsToClipboard,
  createPlatformFeedbackStore,
  formatPlatformDiagnostics,
  formatPlatformFailure,
  MAX_FEEDBACK_MESSAGE_LENGTH,
  summarizePlatformFailureCounts,
  type PlatformFeedbackStore,
} from "./platformFeedback.js";
import type { PlatformFailure, TauriPlatformDiagnostics } from "./tauriPlatform.js";

function makeFailure(overrides: Partial<PlatformFailure> = {}): PlatformFailure {
  return {
    source: "sync-void",
    name: "openExternal",
    message: "unsupported external URL scheme",
    timestamp: Date.UTC(2026, 0, 2, 3, 4, 5),
    ...overrides,
  };
}

function makeDiagnostics(
  overrides: Partial<TauriPlatformDiagnostics> = {},
): TauriPlatformDiagnostics {
  return {
    failures: [makeFailure()],
    peers: {
      "plugin-ui": {
        status: {
          role: "plugin-ui",
          connected: false,
          ownerLabel: null,
          generation: 0,
          pendingCount: 0,
          listenerCount: 0,
        },
        lastFailure: makeFailure({
          source: "peer-start",
          name: "plugin-ui",
          message: "host rejected connect",
          timestamp: 0,
        }),
      },
      "session-agent": { status: null, lastFailure: null },
    },
    ...overrides,
  };
}

function renderOverlay(
  store: PlatformFeedbackStore,
  props: { closeOnEscape?: boolean } = {},
): string {
  return renderToStaticMarkup(createElement(PlatformFeedbackOverlay, { store, ...props }));
}

describe("platform feedback store", () => {
  it("keeps newest failures first, bounds the list and exposes a dismissible banner", () => {
    const store = createPlatformFeedbackStore({ maxFailures: 2 });
    expect(store.getSnapshot()).toMatchObject({
      failures: [],
      bannerVisible: false,
      diagnosticsOpen: false,
      hasDiagnostics: false,
    });

    store.report(makeFailure({ name: "first" }));
    store.report(makeFailure({ name: "second" }));
    store.report(makeFailure({ name: "third" }));
    const snapshot = store.getSnapshot();
    expect(snapshot.failures.map((failure) => failure.name)).toEqual(["third", "second"]);
    expect(snapshot.bannerVisible).toBe(true);
    expect(snapshot.hasDiagnostics).toBe(true);
    // Snapshot objects are defensive copies.
    snapshot.failures[0]!.message = "mutated";
    expect(store.getSnapshot().failures[0]?.message).toBe("unsupported external URL scheme");

    store.dismissBanner();
    expect(store.getSnapshot().bannerVisible).toBe(false);
    expect(store.getSnapshot().hasDiagnostics).toBe(true);
  });

  it("sanitizes and truncates failure messages", () => {
    const store = createPlatformFeedbackStore();
    store.report(
      makeFailure({
        message: `line\u0000one\n${"x".repeat(MAX_FEEDBACK_MESSAGE_LENGTH + 50)}`,
      }),
    );
    const message = store.getSnapshot().failures[0]!.message;
    expect(message).not.toContain("\u0000");
    expect(message).not.toContain("\n");
    expect(message.endsWith("…")).toBe(true);
    expect(message.length).toBeLessThanOrEqual(MAX_FEEDBACK_MESSAGE_LENGTH + 1);
  });

  it("redacts sensitive paths, URLs and tokens in reported and formatted messages", () => {
    const store = createPlatformFeedbackStore();
    store.report(
      makeFailure({
        message:
          "failed C:\\Users\\alice\\note.md https://bob:hunter2@host.test/a?access_token=sekret&x=1 token: abc password=xyz key=topsecret",
      }),
    );
    const message = store.getSnapshot().failures[0]!.message;
    expect(message).toContain("<path>");
    expect(message).not.toContain("alice");
    expect(message).not.toContain("note.md");
    expect(message).toContain("https://<redacted>@host.test/a");
    expect(message).not.toContain("bob");
    expect(message).not.toContain("hunter2");
    expect(message).toContain("access_token=<redacted>");
    expect(message).toContain("x=1");
    expect(message).not.toContain("sekret");
    expect(message).toContain("token: <redacted>");
    expect(message).toContain("password=<redacted>");
    expect(message).toContain("key=<redacted>");
    expect(message).not.toContain("topsecret");
    expect(message).not.toContain("abc");
    expect(message).not.toContain("xyz");
  });

  it("reads diagnostics from the provider when the panel opens and tracks copy state", () => {
    const diagnostics = makeDiagnostics();
    const provider = vi.fn(() => diagnostics);
    const store = createPlatformFeedbackStore({ diagnosticsProvider: provider });
    expect(store.getSnapshot().diagnostics).toBeNull();

    store.report(makeFailure());
    expect(provider).toHaveBeenCalledTimes(1);
    expect(store.getSnapshot().diagnostics).toEqual(diagnostics);

    store.openDiagnostics();
    expect(store.getSnapshot().diagnosticsOpen).toBe(true);
    expect(store.getSnapshot().copyState).toBe("idle");
    store.setCopyState("copied");
    expect(store.getSnapshot().copyState).toBe("copied");
    store.closeDiagnostics();
    expect(store.getSnapshot().diagnosticsOpen).toBe(false);
  });

  it("notifies subscribers and isolates throwing listeners", () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const store = createPlatformFeedbackStore();
      const received: number[] = [];
      store.subscribe(() => {
        throw new Error("listener boom");
      });
      const unsubscribe = store.subscribe(() => received.push(store.getSnapshot().failures.length));
      store.report(makeFailure());
      expect(received).toEqual([1]);
      expect(errorSpy).toHaveBeenCalledWith(
        "[witcode-shell] platform feedback listener failed",
        expect.any(Error),
      );
      unsubscribe();
      store.report(makeFailure());
      expect(received).toEqual([1]);
    } finally {
      errorSpy.mockRestore();
    }
  });
});

describe("platform diagnostics formatting and copy", () => {
  it("formats failures and peer status into copyable text", () => {
    const text = formatPlatformDiagnostics(makeDiagnostics());
    expect(text).toContain("WitCode 平台诊断");
    expect(text).toContain("sync-void/openExternal: unsupported external URL scheme");
    expect(text).toContain("- plugin-ui: status=disconnected");
    expect(text).toContain("owner=null generation=0 pending=0 listeners=0");
    expect(text).toContain("lastFailure: [1970-01-01T00:00:00.000Z] peer-start/plugin-ui");
    expect(text).toContain("- session-agent: status=none");
  });

  it("reports clipboard success, failure and unavailable clipboard states", async () => {
    const writeText = vi.fn(async () => {});
    await expect(copyDiagnosticsToClipboard("diag", { writeText })).resolves.toBe("copied");
    expect(writeText).toHaveBeenCalledWith("diag");
    await expect(
      copyDiagnosticsToClipboard("diag", {
        writeText: async () => {
          throw new Error("denied");
        },
      }),
    ).resolves.toBe("failed");
    await expect(copyDiagnosticsToClipboard("diag", null)).resolves.toBe("failed");
    await expect(copyDiagnosticsToClipboard("diag", {})).resolves.toBe("failed");
  });

  it("truncates by code point without splitting surrogate pairs", () => {
    const raw = `${"a".repeat(MAX_FEEDBACK_MESSAGE_LENGTH - 1)}😀tail`;
    const truncated = sanitizeDiagnosticMessage(raw);
    expect(truncated.endsWith("…")).toBe(true);
    expect(truncated).toContain("😀");
    expect(truncated).not.toMatch(/[\uD800-\uDBFF](?![\uDC00-\uDFFF])/);
    expect(truncated).not.toMatch(/(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/);
    expect(Array.from(truncated).length).toBe(MAX_FEEDBACK_MESSAGE_LENGTH + 1);
  });

  it("degrades invalid timestamps instead of throwing", () => {
    expect(
      formatPlatformFailure(makeFailure({ timestamp: Number.NaN })),
    ).toContain("[1970-01-01T00:00:00.000Z]");
    expect(
      formatPlatformFailure(makeFailure({ timestamp: Number.POSITIVE_INFINITY })),
    ).toContain("[1970-01-01T00:00:00.000Z]");
  });

  it("reconciles the 8-entry banner window with the 32-entry diagnostics list", () => {
    expect(summarizePlatformFailureCounts(0, null)).toEqual({
      totalCount: 0,
      bannerSummary: null,
    });
    expect(summarizePlatformFailureCounts(1, 1)).toEqual({
      totalCount: 1,
      bannerSummary: null,
    });
    expect(summarizePlatformFailureCounts(2, 2)).toEqual({
      totalCount: 2,
      bannerSummary: expect.stringContaining("共 2 条失败"),
    });
    const capped = summarizePlatformFailureCounts(8, 12);
    expect(capped.totalCount).toBe(12);
    expect(capped.bannerSummary).toContain("告警显示最近 8 条失败");
    expect(capped.bannerSummary).toContain("诊断面板保留最近 12 条");
    expect(capped.bannerSummary).toContain("32");
  });
});

describe("PlatformFeedbackOverlay rendering", () => {
  it("renders nothing before any failure is recorded", () => {
    const store = createPlatformFeedbackStore();
    expect(renderOverlay(store)).toBe("");
  });

  it("renders the failure banner and diagnostics panel with copy/retry states", () => {
    const store = createPlatformFeedbackStore({
      diagnosticsProvider: () =>
        makeDiagnostics({
          failures: [makeFailure({ message: "invalid external URL: blocked" })],
        }),
    });
    store.report(makeFailure({ message: "invalid external URL: blocked" }));

    const bannerHtml = renderOverlay(store);
    expect(bannerHtml).toContain("platform-failure-banner");
    expect(bannerHtml).toContain("平台操作失败：sync-void / openExternal");
    expect(bannerHtml).toContain("invalid external URL: blocked");
    expect(bannerHtml).toContain("查看诊断");
    expect(bannerHtml).toContain("关闭");
    expect(bannerHtml).not.toContain("platform-diagnostics-panel");

    store.openDiagnostics();
    const panelHtml = renderOverlay(store);
    expect(panelHtml).toContain("platform-diagnostics-panel");
    expect(panelHtml).toContain("复制诊断信息");
    expect(panelHtml).toContain("sync-void/openExternal: invalid external URL: blocked");
    expect(panelHtml).toContain("plugin-ui: status=disconnected");

    store.setCopyState("failed");
    const failedCopyHtml = renderOverlay(store);
    expect(failedCopyHtml).toContain("复制失败，请手动选择下方文本复制。");

    store.dismissBanner();
    store.setCopyState("copied");
    const dismissedHtml = renderOverlay(store);
    expect(dismissedHtml).not.toContain("platform-failure-banner");
    expect(dismissedHtml).toContain("platform-diagnostics-panel");
    expect(dismissedHtml).toContain("已复制");
  });

  it("keeps a diagnostics entry after the banner is dismissed", () => {
    const store = createPlatformFeedbackStore({
      diagnosticsProvider: () => makeDiagnostics(),
    });
    store.report(makeFailure());
    store.dismissBanner();
    const html = renderOverlay(store);
    expect(html).toContain("platform-diagnostics-toggle");
    expect(html).toContain("平台诊断 (1)");
    expect(html).not.toContain("platform-failure-banner");
  });

  it("shows the diagnostics total consistently in banner, toggle and panel", () => {
    const many = Array.from({ length: 12 }, (_, index) =>
      makeFailure({ name: `method-${index}` }),
    );
    const store = createPlatformFeedbackStore({
      maxFailures: 8,
      diagnosticsProvider: () => makeDiagnostics({ failures: many }),
    });
    for (const failure of many) store.report(failure);
    const bannerHtml = renderOverlay(store);
    expect(bannerHtml).toContain("告警显示最近 8 条失败，诊断面板保留最近 12 条（上限 32 条）");

    store.dismissBanner();
    const toggleHtml = renderOverlay(store);
    expect(toggleHtml).toContain("平台诊断 (12)");

    store.openDiagnostics();
    const panelHtml = renderOverlay(store);
    expect(panelHtml).toContain("最近失败 (12 / 最多 32 条)");
    expect(panelHtml).toContain(
      "诊断信息可能包含本机路径、URL 或令牌等敏感内容，复制或分享前请检查。",
    );
  });

  it("marks the diagnostics dialog as modal, labelled and focusable", () => {
    const store = createPlatformFeedbackStore({
      diagnosticsProvider: () => makeDiagnostics(),
    });
    store.report(makeFailure());
    store.openDiagnostics();
    const html = renderOverlay(store);
    expect(html).toContain('role="dialog"');
    expect(html).toContain('aria-modal="true"');
    expect(html).toContain('aria-labelledby="platform-diagnostics-title"');
    expect(html).toContain('id="platform-diagnostics-title"');
    expect(html).toContain('tabindex="-1"');
    // escape handling is configurable (rendering stays static without DOM).
    expect(renderOverlay(store, { closeOnEscape: false })).toContain(
      'data-testid="platform-diagnostics-panel"',
    );
  });
});

describe("diagnostics dialog keyboard policy", () => {
  it("closes on Escape by default and can be configured off", () => {
    expect(
      resolveDiagnosticsDialogKey({ key: "Escape", activeIndex: 0, focusableCount: 2 }),
    ).toEqual({ kind: "close" });
    expect(
      resolveDiagnosticsDialogKey({
        key: "Escape",
        activeIndex: 0,
        focusableCount: 2,
        closeOnEscape: false,
      }),
    ).toBeNull();
  });

  it("wraps Tab and Shift+Tab focus within the dialog", () => {
    expect(
      resolveDiagnosticsDialogKey({ key: "Tab", activeIndex: 0, focusableCount: 2 }),
    ).toEqual({ kind: "focus", index: 1 });
    expect(
      resolveDiagnosticsDialogKey({ key: "Tab", activeIndex: 1, focusableCount: 2 }),
    ).toEqual({ kind: "focus", index: 0 });
    expect(
      resolveDiagnosticsDialogKey({ key: "Tab", activeIndex: -1, focusableCount: 2 }),
    ).toEqual({ kind: "focus", index: 0 });
    expect(
      resolveDiagnosticsDialogKey({
        key: "Tab",
        shiftKey: true,
        activeIndex: 0,
        focusableCount: 2,
      }),
    ).toEqual({ kind: "focus", index: 1 });
    expect(
      resolveDiagnosticsDialogKey({
        key: "Tab",
        shiftKey: true,
        activeIndex: 1,
        focusableCount: 2,
      }),
    ).toEqual({ kind: "focus", index: 0 });
    expect(
      resolveDiagnosticsDialogKey({
        key: "Tab",
        shiftKey: true,
        activeIndex: -1,
        focusableCount: 2,
      }),
    ).toEqual({ kind: "focus", index: 1 });
    expect(
      resolveDiagnosticsDialogKey({ key: "Tab", activeIndex: 0, focusableCount: 0 }),
    ).toBeNull();
    expect(
      resolveDiagnosticsDialogKey({ key: "Enter", activeIndex: 0, focusableCount: 2 }),
    ).toBeNull();
  });

  it("stops Escape propagation, closes when enabled and does not leak keys to the background", () => {
    const close = vi.fn();
    const focus = vi.fn();
    const makeEvent = (key: string, shiftKey = false) => ({
      key,
      shiftKey,
      preventDefault: vi.fn(),
      stopPropagation: vi.fn(),
    });
    const focusables = [{ focus }, { focus }];

    const escape = makeEvent("Escape");
    expect(
      applyDiagnosticsDialogKey(escape, {
        activeElement: focusables[0],
        focusables,
        closeOnEscape: true,
        focus,
        close,
      }),
    ).toEqual({ kind: "close" });
    expect(escape.preventDefault).toHaveBeenCalledTimes(1);
    expect(escape.stopPropagation).toHaveBeenCalledTimes(1);
    expect(close).toHaveBeenCalledTimes(1);

    // With closeOnEscape disabled the modal still owns Escape (no app shortcut behind it).
    const disabledEscape = makeEvent("Escape");
    expect(
      applyDiagnosticsDialogKey(disabledEscape, {
        activeElement: focusables[0],
        focusables,
        closeOnEscape: false,
        focus,
        close,
      }),
    ).toBeNull();
    expect(disabledEscape.preventDefault).toHaveBeenCalledTimes(1);
    expect(disabledEscape.stopPropagation).toHaveBeenCalledTimes(1);
    expect(close).toHaveBeenCalledTimes(1);

    const tab = makeEvent("Tab");
    expect(
      applyDiagnosticsDialogKey(tab, {
        activeElement: focusables[0],
        focusables,
        closeOnEscape: true,
        focus,
        close,
      }),
    ).toEqual({ kind: "focus", index: 1 });
    expect(tab.preventDefault).toHaveBeenCalledTimes(1);
    expect(tab.stopPropagation).not.toHaveBeenCalled();
    expect(focus).toHaveBeenCalledWith(focusables[1]);

    // Focus escaped the dialog: Tab wraps to the first focusable element.
    const escapedFocus = makeEvent("Tab");
    expect(
      applyDiagnosticsDialogKey(escapedFocus, {
        activeElement: { notInDialog: true },
        focusables,
        closeOnEscape: true,
        focus,
        close,
      }),
    ).toEqual({ kind: "focus", index: 0 });
    expect(focus).toHaveBeenLastCalledWith(focusables[0]);

    const other = makeEvent("a");
    expect(
      applyDiagnosticsDialogKey(other, {
        activeElement: focusables[0],
        focusables,
        closeOnEscape: true,
        focus,
        close,
      }),
    ).toBeNull();
    expect(other.preventDefault).not.toHaveBeenCalled();
    expect(other.stopPropagation).not.toHaveBeenCalled();
  });
});

describe("diagnostics dialog modal containment helpers", () => {
  it("detects whether focus is inside the dialog container", () => {
    const inside = { id: "inside" };
    const outside = { id: "outside" };
    const container = { contains: (node: unknown) => node === inside };
    expect(isFocusInsideDialogContainer(container, inside)).toBe(true);
    expect(isFocusInsideDialogContainer(container, outside)).toBe(false);
    expect(isFocusInsideDialogContainer(container, null)).toBe(false);
    expect(isFocusInsideDialogContainer(null, inside)).toBe(false);
    const throwing = {
      contains: () => {
        throw new TypeError("not a Node");
      },
    };
    expect(isFocusInsideDialogContainer(throwing, inside)).toBe(false);
  });

  it("renders a full-screen backdrop beneath the modal dialog and blocks background clicks", () => {
    const store = createPlatformFeedbackStore({
      diagnosticsProvider: () => makeDiagnostics(),
    });
    store.report(makeFailure());
    store.openDiagnostics();
    const html = renderOverlay(store);
    const backdropIndex = html.indexOf('data-testid="platform-diagnostics-backdrop"');
    const panelIndex = html.indexOf('data-testid="platform-diagnostics-panel"');
    expect(backdropIndex).toBeGreaterThanOrEqual(0);
    expect(panelIndex).toBeGreaterThan(backdropIndex);
    expect(html).toContain('aria-hidden="true"');
    // Backdrop is an absolutely covering, click-intercepting layer.
    expect(html).toMatch(/platform-diagnostics-backdrop[^>]*style="[^"]*position:fixed/);
    expect(html).toMatch(/platform-diagnostics-backdrop[^>]*style="[^"]*pointer-events:auto/);
    expect(html).not.toContain("onKeyDown");
    // The dialog keeps modal semantics and sits above the backdrop.
    expect(html).toMatch(/platform-diagnostics-panel[^>]*style="[^"]*z-index:1/);
  });
});
