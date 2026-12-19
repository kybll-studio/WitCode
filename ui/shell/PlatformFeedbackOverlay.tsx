import { useEffect, useRef, useState, type CSSProperties } from "react";
import {
  copyDiagnosticsToClipboard,
  formatPlatformDiagnostics,
  summarizePlatformFailureCounts,
  type PlatformFeedbackSnapshot,
  type PlatformFeedbackStore,
} from "./platformFeedback.js";
import type { PlatformFailure } from "./tauriPlatform.js";

const buttonStyle: CSSProperties = {
  cursor: "pointer",
  padding: "4px 10px",
  borderRadius: 6,
  border: "1px solid #475569",
  background: "#1e293b",
  color: "#e2e8f0",
  fontSize: 12,
  lineHeight: "18px",
};

const FOCUSABLE_SELECTOR =
  'button:not([disabled]), [href], input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])';

const DIAGNOSTICS_TITLE_ID = "platform-diagnostics-title";

function failureHeadline(failure: PlatformFailure): string {
  return `平台操作失败：${failure.source} / ${failure.name}`;
}

export type DiagnosticsDialogKeyResult =
  | { kind: "close" }
  | { kind: "focus"; index: number }
  | null;

export interface DiagnosticsDialogKeyInput {
  key: string;
  shiftKey?: boolean;
  /** Index of the active element within the dialog's focusable elements, or -1. */
  activeIndex: number;
  focusableCount: number;
  /** Defaults to true; pass false to disable Escape-to-close. */
  closeOnEscape?: boolean;
}

/**
 * Pure keyboard policy for the diagnostics modal dialog: Escape closes (configurable) and Tab
 * wraps focus inside the dialog. Kept DOM-free so it is testable without jsdom.
 */
export function resolveDiagnosticsDialogKey({
  key,
  shiftKey = false,
  activeIndex,
  focusableCount,
  closeOnEscape = true,
}: DiagnosticsDialogKeyInput): DiagnosticsDialogKeyResult {
  if (key === "Escape") {
    return closeOnEscape ? { kind: "close" } : null;
  }
  if (key !== "Tab" || focusableCount <= 0) return null;
  const inRange = activeIndex >= 0 && activeIndex < focusableCount;
  if (shiftKey) {
    const index = inRange && activeIndex > 0 ? activeIndex - 1 : focusableCount - 1;
    return { kind: "focus", index };
  }
  const index = inRange && activeIndex < focusableCount - 1 ? activeIndex + 1 : 0;
  return { kind: "focus", index };
}

export interface DiagnosticsDialogFocusTarget {
  focus?: () => void;
}

export interface DiagnosticsDialogKeyContext {
  /** Currently focused element (compared by identity against focusables), or null. */
  activeElement: unknown;
  /** Focusable elements inside the dialog, in DOM order. */
  focusables: ReadonlyArray<DiagnosticsDialogFocusTarget>;
  closeOnEscape: boolean;
  focus(target: DiagnosticsDialogFocusTarget): void;
  close(): void;
}

export interface DiagnosticsDialogKeyEvent {
  key: string;
  shiftKey?: boolean;
  preventDefault?(): void;
  stopPropagation?(): void;
}

/**
 * Applies the dialog keyboard policy to an event: Escape/Tab never reach the background app
 * (Escape is stopped from propagating and both keys prevent default), Escape closes when
 * enabled, and Tab/Shift+Tab focus the next wrapped element.
 */
export function applyDiagnosticsDialogKey(
  event: DiagnosticsDialogKeyEvent,
  context: DiagnosticsDialogKeyContext,
): DiagnosticsDialogKeyResult {
  const activeIndex =
    context.activeElement == null
      ? -1
      : context.focusables.indexOf(context.activeElement as DiagnosticsDialogFocusTarget);
  const result = resolveDiagnosticsDialogKey({
    key: event.key,
    shiftKey: event.shiftKey,
    activeIndex,
    focusableCount: context.focusables.length,
    closeOnEscape: context.closeOnEscape,
  });
  if (event.key === "Escape") {
    // A modal dialog owns Escape even when closing is disabled, so background shortcuts and
    // app-level modals do not react behind it.
    event.preventDefault?.();
    event.stopPropagation?.();
    if (result?.kind === "close") context.close();
    return result;
  }
  if (!result) return null;
  event.preventDefault?.();
  if (result.kind === "close") {
    context.close();
    return result;
  }
  const target = context.focusables[result.index];
  if (target) context.focus(target);
  return result;
}

/**
 * True when target is container or one of its descendants. Safe for non-Node targets
 * (e.g. window) and minimal DOM mocks.
 */
export function isFocusInsideDialogContainer(
  container: { contains(node: unknown): boolean } | null | undefined,
  target: unknown,
): boolean {
  if (!container || target == null) return false;
  try {
    return container.contains(target);
  } catch {
    return false;
  }
}

export interface PlatformFeedbackOverlayProps {
  store: PlatformFeedbackStore;
  /** Allow Escape or a backdrop click to dismiss the diagnostics dialog (default true). */
  closeOnEscape?: boolean;
}

/**
 * Shell-level failure banner + diagnostics panel for the main window.
 *
 * `createTauriPlatform({ onPlatformError })` feeds `store.report`, so sync-void failures and hub
 * peer startup degradation become user-visible instead of only reaching the console. The panel
 * renders `TauriPlatformControl.getDiagnostics()` and lets the user copy the sanitized snapshot.
 */
export function PlatformFeedbackOverlay({
  store,
  closeOnEscape = true,
}: PlatformFeedbackOverlayProps) {
  const [snapshot, setSnapshot] = useState<PlatformFeedbackSnapshot>(() => store.getSnapshot());
  const dialogRef = useRef<HTMLDivElement | null>(null);
  const closeButtonRef = useRef<HTMLButtonElement | null>(null);

  useEffect(() => {
    setSnapshot(store.getSnapshot());
    return store.subscribe(() => setSnapshot(store.getSnapshot()));
  }, [store]);

  // Modal isolation: keyboard handling and focus containment live on document (capture phase)
  // so Tab/Escape still work if focus is moved outside the dialog, Escape does not reach app
  // shortcuts, and pointer/programmatic focus outside the dialog is pulled back inside.
  useEffect(() => {
    if (!snapshot.diagnosticsOpen || typeof document === "undefined") return;
    const handleKeyDown = (event: KeyboardEvent): void => {
      const dialog = dialogRef.current;
      if (!dialog) return;
      const focusables = Array.from(
        dialog.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR),
      );
      applyDiagnosticsDialogKey(event, {
        activeElement: document.activeElement,
        focusables,
        closeOnEscape,
        focus: (target) => target.focus?.(),
        close: () => store.closeDiagnostics(),
      });
    };
    const handleFocusIn = (event: FocusEvent): void => {
      const dialog = dialogRef.current;
      if (!dialog) return;
      if (isFocusInsideDialogContainer(dialog, event.target)) return;
      (closeButtonRef.current ?? dialog).focus?.();
    };
    document.addEventListener("keydown", handleKeyDown, true);
    document.addEventListener("focusin", handleFocusIn, true);
    return () => {
      document.removeEventListener("keydown", handleKeyDown, true);
      document.removeEventListener("focusin", handleFocusIn, true);
    };
  }, [snapshot.diagnosticsOpen, closeOnEscape, store]);

  // Move focus into the modal dialog on open and restore it on close. No-ops without a DOM.
  // Declared after the listener effect so its cleanup (listener removal) runs first on close
  // and focus restoration is not intercepted by the focusin guard.
  useEffect(() => {
    if (!snapshot.diagnosticsOpen || typeof document === "undefined") return;
    const previous = document.activeElement;
    const target = closeButtonRef.current ?? dialogRef.current;
    target?.focus?.();
    return () => {
      if (
        previous instanceof HTMLElement &&
        typeof previous.focus === "function" &&
        (typeof document.contains !== "function" || document.contains(previous))
      ) {
        previous.focus();
      }
    };
  }, [snapshot.diagnosticsOpen]);

  const latestFailure = snapshot.failures[0] ?? null;
  const diagnosticsText = snapshot.diagnostics
    ? formatPlatformDiagnostics(snapshot.diagnostics)
    : null;
  const failureCounts = summarizePlatformFailureCounts(
    snapshot.failures.length,
    snapshot.diagnostics ? snapshot.diagnostics.failures.length : null,
  );

  const handleCopy = (): void => {
    if (!diagnosticsText) {
      store.setCopyState("failed");
      return;
    }
    const clipboard =
      typeof navigator === "undefined" ? undefined : navigator.clipboard;
    void copyDiagnosticsToClipboard(diagnosticsText, clipboard).then((state) => {
      store.setCopyState(state);
    });
  };

  if (!snapshot.bannerVisible && !snapshot.diagnosticsOpen && !snapshot.hasDiagnostics) {
    return null;
  }

  return (
    <div
      style={{
        position: "fixed",
        inset: 0,
        zIndex: 2147483000,
        pointerEvents: "none",
        fontFamily: "system-ui, sans-serif",
      }}
    >
      {snapshot.bannerVisible && latestFailure ? (
        <div
          role="alert"
          data-testid="platform-failure-banner"
          style={{
            pointerEvents: "auto",
            position: "absolute",
            top: 12,
            right: 12,
            maxWidth: 440,
            padding: "12px 14px",
            borderRadius: 10,
            border: "1px solid #7f1d1d",
            background: "#1c1917",
            color: "#fef2f2",
            boxShadow: "0 8px 24px rgba(0,0,0,0.35)",
            fontSize: 13,
            lineHeight: 1.5,
          }}
        >
          <div style={{ fontWeight: 600 }}>{failureHeadline(latestFailure)}</div>
          <div style={{ marginTop: 4, wordBreak: "break-word", color: "#fecaca" }}>
            {latestFailure.message}
          </div>
          {failureCounts.bannerSummary ? (
            <div style={{ marginTop: 4, color: "#fca5a5", fontSize: 12 }}>
              {failureCounts.bannerSummary}
            </div>
          ) : null}
          <div style={{ display: "flex", gap: 8, marginTop: 10, justifyContent: "flex-end" }}>
            <button type="button" onClick={() => store.openDiagnostics()} style={buttonStyle}>
              查看诊断
            </button>
            <button type="button" onClick={() => store.dismissBanner()} style={buttonStyle}>
              关闭
            </button>
          </div>
        </div>
      ) : null}

      {!snapshot.diagnosticsOpen && snapshot.hasDiagnostics ? (
        <button
          type="button"
          data-testid="platform-diagnostics-toggle"
          onClick={() => store.openDiagnostics()}
          style={{
            ...buttonStyle,
            pointerEvents: "auto",
            position: "absolute",
            right: 12,
            bottom: 12,
            opacity: 0.85,
          }}
        >
          平台诊断{failureCounts.totalCount > 0 ? ` (${failureCounts.totalCount})` : ""}
        </button>
      ) : null}

      {snapshot.diagnosticsOpen ? (
        <div
          data-testid="platform-diagnostics-backdrop"
          aria-hidden="true"
          onClick={() => {
            if (closeOnEscape) store.closeDiagnostics();
          }}
          style={{
            pointerEvents: "auto",
            position: "fixed",
            top: 0,
            right: 0,
            bottom: 0,
            left: 0,
            zIndex: 0,
            background: "rgba(2, 6, 23, 0.6)",
          }}
        />
      ) : null}

      {snapshot.diagnosticsOpen ? (
        <div
          ref={dialogRef}
          role="dialog"
          aria-modal="true"
          aria-labelledby={DIAGNOSTICS_TITLE_ID}
          tabIndex={-1}
          data-testid="platform-diagnostics-panel"
          style={{
            pointerEvents: "auto",
            position: "absolute",
            zIndex: 1,
            top: "50%",
            left: "50%",
            transform: "translate(-50%, -50%)",
            width: "min(720px, calc(100vw - 32px))",
            maxHeight: "calc(100vh - 48px)",
            display: "flex",
            flexDirection: "column",
            gap: 10,
            padding: 16,
            borderRadius: 12,
            border: "1px solid #334155",
            background: "#0f172a",
            color: "#e2e8f0",
            boxShadow: "0 16px 48px rgba(0,0,0,0.5)",
            fontSize: 13,
          }}
        >
          <div
            style={{
              display: "flex",
              alignItems: "center",
              justifyContent: "space-between",
              gap: 12,
            }}
          >
            <strong id={DIAGNOSTICS_TITLE_ID}>平台诊断</strong>
            <div style={{ display: "flex", gap: 8 }}>
              <button
                type="button"
                data-testid="platform-diagnostics-copy"
                onClick={handleCopy}
                disabled={!diagnosticsText}
                style={buttonStyle}
              >
                {snapshot.copyState === "copied" ? "已复制" : "复制诊断信息"}
              </button>
              <button
                type="button"
                ref={closeButtonRef}
                data-testid="platform-diagnostics-close"
                onClick={() => store.closeDiagnostics()}
                style={buttonStyle}
              >
                关闭
              </button>
            </div>
          </div>
          <div style={{ color: "#94a3b8", fontSize: 12 }}>
            诊断信息可能包含本机路径、URL 或令牌等敏感内容，复制或分享前请检查。
          </div>
          {snapshot.copyState === "failed" ? (
            <div role="status" style={{ color: "#fca5a5" }}>
              复制失败，请手动选择下方文本复制。
            </div>
          ) : null}
          <pre
            data-testid="platform-diagnostics-text"
            style={{
              margin: 0,
              padding: 12,
              borderRadius: 8,
              background: "#020617",
              color: "#cbd5e1",
              overflow: "auto",
              whiteSpace: "pre-wrap",
              wordBreak: "break-word",
              maxHeight: "60vh",
              userSelect: "text",
            }}
          >
            {diagnosticsText ?? "（暂无可读取的平台诊断信息）"}
          </pre>
        </div>
      ) : null}
    </div>
  );
}
