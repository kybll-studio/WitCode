import type {
  ElectronReleaseChannel,
  IPlatformService,
  PostUpdateReleaseNotesPayload,
  UpdateStatePayload,
} from "@witcode/shared";
import { toast } from "@/components/ui/toast.js";
import type { IntlInstance } from "@/i18n/IntlProvider.js";

export type UpdateStatusDialogPhase = "before-download" | "downloading" | "downloaded";

export type UpdateActionInFlight = "download" | "cancel" | "skip" | "restart" | null;

export type UpdateStatusSurfaceMode = "dialog" | "window";

/**
 * Standalone update window state when no update version can be displayed. Distinguishes
 * "not loaded yet" from "loaded and no update is available" and "failed to load" so the window
 * can show an honest surface instead of rendering blank or closing itself.
 */
export type UpdateStatusIdleState = "loading" | "checking" | "no-update" | "unavailable";

export const UPDATE_RELEASE_NOTES_LINK_DEDUPE_KEY = "update-release-notes-link";

export type UpdateStatusViewModel = {
  dialogPhase: UpdateStatusDialogPhase;
  displayVersion: string | null;
  installVerification: Extract<
    UpdateStatePayload,
    { kind: "update-downloaded" }
  >["installVerification"];
  progressLabel: string | null;
  progressValue: number;
  releaseNotesPayload: PostUpdateReleaseNotesPayload | undefined;
  skippableVersion: string | null;
  updateChannel: ElectronReleaseChannel | undefined;
};

export function deriveUpdateStatusViewModel({
  legacyReadyVersion,
  updateState,
}: {
  legacyReadyVersion: string | null;
  updateState: UpdateStatePayload | null;
}): UpdateStatusViewModel {
  const isDownloadingUpdate = updateState?.kind === "download-progress";
  const readyVersion = resolveReadyVersion({ legacyReadyVersion, updateState });
  const progressVersion = isDownloadingUpdate ? updateState.version : null;
  const availableVersion = updateState?.kind === "update-available" ? updateState.version : null;
  const displayVersion =
    readyVersion ??
    progressVersion ??
    availableVersion ??
    // download-progress.version 是协议可选字段。下载态必须按 kind 保持 UI，
    // 否则某一帧缺少版本号会让入口卸载并关闭已打开弹窗。
    (isDownloadingUpdate ? "…" : null);

  return {
    dialogPhase: readyVersion
      ? "downloaded"
      : isDownloadingUpdate
        ? "downloading"
        : "before-download",
    displayVersion,
    installVerification:
      updateState?.kind === "update-downloaded" ? updateState.installVerification : undefined,
    progressLabel: getUpdateDownloadProgressLabel(updateState),
    progressValue: getUpdateDownloadProgressValue(updateState),
    releaseNotesPayload: getUpdateReleaseNotesPayload(updateState),
    skippableVersion:
      updateState?.kind === "update-available" || updateState?.kind === "download-progress"
        ? (updateState.version ?? null)
        : null,
    updateChannel:
      updateState?.kind === "update-available" ||
      updateState?.kind === "download-progress" ||
      updateState?.kind === "update-downloaded"
        ? updateState.channel
        : undefined,
  };
}

/**
 * Release-notes links are rendered from Markdown; only allow explicit http(s) URLs to reach the
 * fire-and-forget `openExternal` bridge. Rust also enforces a scheme whitelist; rejecting here
 * gives the user an immediate toast instead of a silent void failure for `javascript:`/`file:`.
 */
export function isSupportedUpdateReleaseNotesUrl(url: string): boolean {
  try {
    const parsed = new URL(url);
    return (
      (parsed.protocol === "http:" || parsed.protocol === "https:") &&
      parsed.hostname.length > 0
    );
  } catch {
    return false;
  }
}

/**
 * Shared release-notes link opener for both the in-app update dialog and the standalone update
 * window. Invalid schemes never reach `platform.openExternal` and surface a deduped warning toast.
 */
export function openUpdateReleaseNotesExternalUrl({
  url,
  platform,
  intl,
}: {
  url: string;
  platform: Pick<IPlatformService, "openExternal">;
  intl: Pick<IntlInstance, "formatMessage">;
}): boolean {
  if (!isSupportedUpdateReleaseNotesUrl(url)) {
    toast(intl.formatMessage({ id: "updateReady.openExternalFailed" }), {
      variant: "warning",
      dedupeKey: UPDATE_RELEASE_NOTES_LINK_DEDUPE_KEY,
    });
    return false;
  }
  // Sync void bridge: if Rust rejects the URL, onPlatformError surfaces it in the shell's
  // failure banner and diagnostics.
  platform.openExternal(url);
  return true;
}

/**
 * Resolves what the standalone update window should render when there is no update version to
 * display. Returns `null` for update states (which carry a `displayVersion`).
 */
export function resolveUpdateStatusIdleState({
  updateState,
  statusUnavailable,
}: {
  updateState: UpdateStatePayload | null;
  statusUnavailable: boolean;
}): UpdateStatusIdleState | null {
  if (updateState === null) {
    return statusUnavailable ? "unavailable" : "loading";
  }
  if (updateState.kind === "checking") {
    return "checking";
  }
  if (updateState.kind === "idle") {
    return "no-update";
  }
  return null;
}

/**
 * The in-app dialog closes when an open update state collapses to idle/checking without a
 * version. The standalone window must never self-close in that case: the user explicitly opened
 * it, so it stays open and renders the idle/unavailable surface instead.
 */
export function shouldCloseUpdateDialogOnEmptyState({
  displayVersion,
  updateState,
  mode,
}: {
  displayVersion: string | null;
  updateState: UpdateStatePayload | null;
  mode: UpdateStatusSurfaceMode;
}): boolean {
  if (mode === "window") {
    return false;
  }
  return !displayVersion && updateState !== null;
}

/**
 * Pure Escape policy for the standalone update window. A nested confirmation dialog (e.g.
 * restart while tasks are running) owns Escape first, and in-flight actions keep the window
 * open until they settle so the window never disappears mid-operation.
 */
export function shouldCloseUpdateWindowOnKeyDown({
  key,
  defaultPrevented = false,
  isComposing = false,
  confirmationOpen = false,
  actionPending = false,
}: {
  key: string;
  defaultPrevented?: boolean;
  isComposing?: boolean;
  confirmationOpen?: boolean;
  actionPending?: boolean;
}): boolean {
  if (key !== "Escape") {
    return false;
  }
  if (defaultPrevented || isComposing) {
    return false;
  }
  if (confirmationOpen || actionPending) {
    return false;
  }
  return true;
}

export type UpdateStatusSnapshotResult =
  | { ok: true; payload: UpdateStatePayload }
  | { ok: false; error: string };

/**
 * Reads the initial update-state snapshot for the standalone window. A missing bridge method or
 * a rejected call is reported as an explicit failure instead of an unhandled rejection/blank UI.
 */
export async function fetchUpdateStatusSnapshot(
  platform: Pick<IPlatformService, "getUpdateState">,
): Promise<UpdateStatusSnapshotResult> {
  const getUpdateState = platform.getUpdateState;
  if (typeof getUpdateState !== "function") {
    return { ok: false, error: "getUpdateState is unavailable" };
  }
  try {
    const payload = await getUpdateState();
    const candidate = payload as unknown;
    if (
      !candidate ||
      typeof candidate !== "object" ||
      typeof (candidate as { kind?: unknown }).kind !== "string"
    ) {
      return { ok: false, error: "invalid update state payload" };
    }
    return { ok: true, payload };
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    return { ok: false, error: message.trim() || "unknown error" };
  }
}

export function isUpdateActionCompleted(
  action: UpdateActionInFlight,
  stateKind: UpdateStatePayload["kind"] | undefined,
) {
  return (
    // 点击下载后 main 侧可能先广播 checking/idle 等过渡态。
    // 这些状态不代表下载已经进入可观察阶段，不能释放按钮锁并触发弹窗卸载；
    // 只有真正进入下载进度或下载完成，才算下载命令完成。
    (action === "download" &&
      (stateKind === "download-progress" || stateKind === "update-downloaded")) ||
    (action === "cancel" && stateKind !== "download-progress") ||
    (action === "skip" && stateKind !== "update-available" && stateKind !== "download-progress")
  );
}

export function getUpdateDownloadProgressLabel(updateState: UpdateStatePayload | null) {
  if (updateState?.kind !== "download-progress") {
    return null;
  }

  const { totalBytes, transferredBytes } = updateState;
  if (
    typeof transferredBytes === "number" &&
    Number.isFinite(transferredBytes) &&
    transferredBytes >= 0 &&
    typeof totalBytes === "number" &&
    Number.isFinite(totalBytes) &&
    totalBytes > 0
  ) {
    return `${formatMegabytes(transferredBytes)} / ${formatMegabytes(totalBytes)}`;
  }

  // 下载进度文案已经改为展示已下载/总大小。只有百分比时继续显示
  // “0% / 42%” 会和新的大小口径冲突，且启动下载的临时态会残留一个 0%。
  return null;
}

function resolveReadyVersion({
  legacyReadyVersion,
  updateState,
}: {
  legacyReadyVersion: string | null;
  updateState: UpdateStatePayload | null;
}) {
  if (updateState?.kind === "update-downloaded") {
    return updateState.version;
  }

  // legacy UpdateReady 只是一份“曾经 ready”的缓存。
  // 一旦新的 UpdateState 已明确同步到 renderer，idle/checking/error 都应以新状态为准，
  // 不能继续用旧 version 撑出“重启以更新”按钮。
  return updateState === null ? legacyReadyVersion : null;
}

function getUpdateDownloadProgressValue(updateState: UpdateStatePayload | null) {
  const rawProgressValue =
    updateState?.kind === "download-progress" ? Number(updateState.progress) : 0;
  return Number.isFinite(rawProgressValue) ? Math.max(0, Math.min(100, rawProgressValue)) : 0;
}

function getUpdateReleaseNotesPayload(updateState: UpdateStatePayload | null) {
  return updateState?.kind === "update-available" ||
    updateState?.kind === "download-progress" ||
    updateState?.kind === "update-downloaded"
    ? updateState.releaseNotes
    : undefined;
}

function formatMegabytes(bytes: number) {
  return `${(bytes / 1024 / 1024).toFixed(1)}MB`;
}
