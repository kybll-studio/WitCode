import type { PlatformFailure, TauriPlatformDiagnostics } from "./tauriPlatform.js";
import {
  MAX_DIAGNOSTIC_MESSAGE_LENGTH,
  sanitizeDiagnosticMessage,
} from "./diagnosticSanitize.js";

/** Maximum number of recent failures retained for the shell feedback banner. */
export const MAX_PLATFORM_FEEDBACK_FAILURES = 8;
/** Maximum number of failures retained by `TauriPlatformControl.getDiagnostics()`. */
export const MAX_PLATFORM_DIAGNOSTIC_FAILURES = 32;
/** Bound / redact before showing or copying a failure. */
export const MAX_FEEDBACK_MESSAGE_LENGTH = MAX_DIAGNOSTIC_MESSAGE_LENGTH;

export type DiagnosticsCopyState = "idle" | "copied" | "failed";

export interface PlatformFeedbackSnapshot {
  /** Recent failures, newest first. */
  failures: PlatformFailure[];
  bannerVisible: boolean;
  diagnosticsOpen: boolean;
  diagnostics: TauriPlatformDiagnostics | null;
  copyState: DiagnosticsCopyState;
  /** True when failures exist so the diagnostics entry stays reachable after dismissing. */
  hasDiagnostics: boolean;
}

export interface PlatformFeedbackStoreOptions {
  maxFailures?: number;
  diagnosticsProvider?: () => TauriPlatformDiagnostics | null;
}

export interface PlatformFeedbackStore {
  /** Record a failure from `onPlatformError`; shows the dismissible banner. */
  report(failure: PlatformFailure): void;
  dismissBanner(): void;
  openDiagnostics(): void;
  closeDiagnostics(): void;
  setCopyState(state: DiagnosticsCopyState): void;
  getDiagnostics(): TauriPlatformDiagnostics | null;
  getSnapshot(): PlatformFeedbackSnapshot;
  subscribe(listener: () => void): () => void;
}

function sanitizeMessage(message: string): string {
  return sanitizeDiagnosticMessage(message, MAX_FEEDBACK_MESSAGE_LENGTH);
}

function cloneFailure(failure: PlatformFailure): PlatformFailure {
  return { ...failure };
}

function cloneDiagnostics(
  diagnostics: TauriPlatformDiagnostics | null,
): TauriPlatformDiagnostics | null {
  if (!diagnostics) return null;
  const clonePeer = (
    peer: TauriPlatformDiagnostics["peers"]["plugin-ui"],
  ): TauriPlatformDiagnostics["peers"]["plugin-ui"] => ({
    status: peer.status ? { ...peer.status } : null,
    lastFailure: peer.lastFailure ? cloneFailure(peer.lastFailure) : null,
  });
  return {
    failures: diagnostics.failures.map(cloneFailure),
    peers: {
      "plugin-ui": clonePeer(diagnostics.peers["plugin-ui"]),
      "session-agent": clonePeer(diagnostics.peers["session-agent"]),
    },
  };
}

function cloneSnapshot(snapshot: PlatformFeedbackSnapshot): PlatformFeedbackSnapshot {
  return {
    ...snapshot,
    failures: snapshot.failures.map(cloneFailure),
    diagnostics: cloneDiagnostics(snapshot.diagnostics),
  };
}

function formatFailureTimestamp(timestamp: number): string {
  const value = Number.isFinite(timestamp) ? timestamp : 0;
  const date = new Date(value);
  return (Number.isNaN(date.getTime()) ? new Date(0) : date).toISOString();
}

export function formatPlatformFailure(failure: PlatformFailure): string {
  return `[${formatFailureTimestamp(failure.timestamp)}] ${failure.source}/${failure.name}: ${sanitizeMessage(failure.message)}`;
}

export interface PlatformFailureCountSummary {
  /** Count shown next to the diagnostics toggle; prefers the larger diagnostics list. */
  totalCount: number;
  /** Banner secondary line, or null when no summary is needed. */
  bannerSummary: string | null;
}

/**
 * Reconciles the store's 8-entry banner window with the platform diagnostics
 * list (up to 32 entries) so the banner, toggle and panel use one count.
 */
export function summarizePlatformFailureCounts(
  storeFailureCount: number,
  diagnosticFailureCount: number | null,
): PlatformFailureCountSummary {
  const totalCount = Math.max(storeFailureCount, diagnosticFailureCount ?? 0);
  if (diagnosticFailureCount !== null && diagnosticFailureCount > storeFailureCount) {
    return {
      totalCount,
      bannerSummary: `告警显示最近 ${storeFailureCount} 条失败，诊断面板保留最近 ${diagnosticFailureCount} 条（上限 ${MAX_PLATFORM_DIAGNOSTIC_FAILURES} 条）。`,
    };
  }
  if (totalCount > 1) {
    return {
      totalCount,
      bannerSummary: `共 ${totalCount} 条失败，可在诊断中查看完整记录（最多保留最近 ${MAX_PLATFORM_DIAGNOSTIC_FAILURES} 条）。`,
    };
  }
  return { totalCount, bannerSummary: null };
}

function formatPeer(
  name: string,
  peer: TauriPlatformDiagnostics["peers"]["plugin-ui"],
): string[] {
  const lines: string[] = [];
  const status = peer.status;
  lines.push(
    `- ${name}: status=${status ? (status.connected ? "connected" : "disconnected") : "none"}` +
      (status
        ? ` owner=${status.ownerLabel ?? "null"} generation=${status.generation}` +
          ` pending=${status.pendingCount} listeners=${status.listenerCount}`
        : ""),
  );
  if (peer.lastFailure) {
    lines.push(`  lastFailure: ${formatPlatformFailure(peer.lastFailure)}`);
  }
  return lines;
}

/** Human-readable diagnostics text shown in the panel and copied to the clipboard. */
export function formatPlatformDiagnostics(diagnostics: TauriPlatformDiagnostics): string {
  const lines: string[] = [
    "WitCode 平台诊断",
    `生成时间: ${formatFailureTimestamp(Date.now())}`,
    `最近失败 (${diagnostics.failures.length} / 最多 ${MAX_PLATFORM_DIAGNOSTIC_FAILURES} 条):`,
  ];
  if (diagnostics.failures.length === 0) {
    lines.push("  （无）");
  } else {
    diagnostics.failures.forEach((failure, index) => {
      lines.push(`  ${index + 1}. ${formatPlatformFailure(failure)}`);
    });
  }
  lines.push("Peer 状态:");
  lines.push(...formatPeer("plugin-ui", diagnostics.peers["plugin-ui"]));
  lines.push(...formatPeer("session-agent", diagnostics.peers["session-agent"]));
  return lines.join("\n");
}

export async function copyDiagnosticsToClipboard(
  text: string,
  clipboard: { writeText?: (text: string) => Promise<void> } | null | undefined,
): Promise<DiagnosticsCopyState> {
  if (!clipboard || typeof clipboard.writeText !== "function") return "failed";
  try {
    await clipboard.writeText(text);
    return "copied";
  } catch {
    return "failed";
  }
}

export function createPlatformFeedbackStore(
  options: PlatformFeedbackStoreOptions = {},
): PlatformFeedbackStore {
  const maxFailures = Math.max(1, options.maxFailures ?? MAX_PLATFORM_FEEDBACK_FAILURES);
  const diagnosticsProvider = options.diagnosticsProvider ?? null;
  let failures: PlatformFailure[] = [];
  let bannerVisible = false;
  let diagnosticsOpen = false;
  let copyState: DiagnosticsCopyState = "idle";
  let snapshot: PlatformFeedbackSnapshot | null = null;
  const listeners = new Set<() => void>();

  const getDiagnostics = (): TauriPlatformDiagnostics | null => {
    if (!diagnosticsProvider) return null;
    try {
      return diagnosticsProvider();
    } catch (error) {
      console.error("[witcode-shell] failed to read platform diagnostics", error);
      return null;
    }
  };

  const hasAnyFailure = (diagnostics: TauriPlatformDiagnostics | null): boolean => {
    if (failures.length > 0) return true;
    if (!diagnostics) return false;
    if (diagnostics.failures.length > 0) return true;
    return Boolean(
      diagnostics.peers["plugin-ui"].lastFailure ||
        diagnostics.peers["session-agent"].lastFailure,
    );
  };

  const rebuild = (): PlatformFeedbackSnapshot => {
    const diagnostics = diagnosticsOpen || failures.length > 0 ? getDiagnostics() : null;
    snapshot = {
      failures: failures.map((failure) => ({ ...failure })),
      bannerVisible,
      diagnosticsOpen,
      diagnostics,
      copyState,
      hasDiagnostics: hasAnyFailure(diagnostics),
    };
    return snapshot;
  };

  const notify = (): void => {
    rebuild();
    for (const listener of [...listeners]) {
      try {
        listener();
      } catch (error) {
        console.error("[witcode-shell] platform feedback listener failed", error);
      }
    }
  };

  return {
    report(failure) {
      failures = [
        { ...failure, message: sanitizeMessage(failure.message) },
        ...failures,
      ].slice(0, maxFailures);
      bannerVisible = true;
      notify();
    },
    dismissBanner() {
      if (!bannerVisible) return;
      bannerVisible = false;
      notify();
    },
    openDiagnostics() {
      diagnosticsOpen = true;
      copyState = "idle";
      notify();
    },
    closeDiagnostics() {
      if (!diagnosticsOpen) return;
      diagnosticsOpen = false;
      notify();
    },
    setCopyState(state) {
      if (copyState === state) return;
      copyState = state;
      notify();
    },
    getDiagnostics,
    getSnapshot() {
      return cloneSnapshot(snapshot ?? rebuild());
    },
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
  };
}
