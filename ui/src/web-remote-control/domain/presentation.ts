import type { WebRemoteControlStatus, WebRemoteControlFailure } from "@witcode/shared";
import { resolveWebRemoteControlWorkspaceKey } from "@witcode/shared";
import type { useWitCodeIntl } from "@/i18n/IntlProvider.js";

export function isSameWebRemoteControlTarget(
  status: WebRemoteControlStatus,
  workspacePath: string,
  workspaceIdentity?: string,
  remoteSessionId?: string,
): boolean {
  if (status.status === "idle" || status.status === "error") {
    return false;
  }

  // Bugfix: 之前这里仅凭 sessionId 存在就判定“同一目标”，会把其他 workspace 的旧会话误复用，
  // 导致当前 workspace 打开弹层时不触发 start，状态长期卡在 starting。
  // 这里改为严格比较 workspaceKey(identity 优先) + remoteSessionId，确保会话和目标一一对应。
  const statusWorkspacePath = status.workspacePath?.trim();
  if (!statusWorkspacePath) {
    return false;
  }

  const expectedWorkspaceKey = resolveWebRemoteControlWorkspaceKey({
    workspacePath,
    workspaceIdentity,
  });
  const statusWorkspaceKey = resolveWebRemoteControlWorkspaceKey({
    workspacePath: statusWorkspacePath,
    workspaceIdentity: status.workspaceIdentity,
  });
  if (statusWorkspaceKey !== expectedWorkspaceKey) {
    return false;
  }

  const expectedRemoteSessionId = remoteSessionId?.trim() || undefined;
  const statusRemoteSessionId = status.remoteSessionId?.trim() || undefined;
  if (statusRemoteSessionId !== expectedRemoteSessionId) {
    return false;
  }

  return Boolean(status.windowControlSessionId ?? status.sessionId);
}

export function isReusableWebRemoteControlSession(status: WebRemoteControlStatus): boolean {
  if (status.status === "idle" || status.status === "error") {
    return false;
  }

  // Bugfix: 打开桌面弹层只是查看/管理 window 级远控入口，不能因为当前桌面 workspace
  // 和手机已 bridge 的 workspace 不一致就重启 device relay 会话；否则会主动给手机发
  // desktop-disconnected。只有已经连上手机的会话才跨 workspace 复用，避免未连接的旧二维码
  // 继续把新扫码用户带回旧默认 workspace。
  return Boolean(status.mobileConnected && (status.windowControlSessionId ?? status.sessionId));
}

export function getStatusLabel(
  status: WebRemoteControlStatus,
  formatMessage: ReturnType<typeof useWitCodeIntl>["intl"]["formatMessage"],
): string {
  switch (status.status) {
    case "starting":
      return formatMessage({ id: "webRemoteControl.status.starting" });
    case "running":
      return formatMessage({ id: "webRemoteControl.status.running" });
    case "connecting":
      return formatMessage({ id: "webRemoteControl.status.connecting" });
    case "active":
      return formatMessage({ id: "webRemoteControl.status.active" });
    case "error":
      return formatMessage({ id: "webRemoteControl.status.error" });
    default:
      return formatMessage({ id: "webRemoteControl.status.idle" });
  }
}

export function getStatusDetail(
  status: WebRemoteControlStatus,
  formatMessage: ReturnType<typeof useWitCodeIntl>["intl"]["formatMessage"],
): string {
  switch (status.status) {
    case "starting":
      return formatMessage({ id: "webRemoteControl.statusDetail.starting" });
    case "running":
      return formatMessage({ id: "webRemoteControl.statusDetail.running" });
    case "connecting":
      return formatMessage({ id: "webRemoteControl.statusDetail.connecting" });
    case "active":
      return formatMessage({ id: "webRemoteControl.statusDetail.active" });
    case "error":
      return formatMessage({ id: "webRemoteControl.statusDetail.error" });
    default:
      return formatMessage({ id: "webRemoteControl.statusDetail.idle" });
  }
}

export function getStatusDotClassName(status: WebRemoteControlStatus): string {
  if (status.status === "error") {
    return "bg-destructive";
  }
  if (status.status === "active") {
    return "bg-success";
  }
  if (status.status === "idle") {
    return "bg-border";
  }
  return "bg-warning";
}

export function getWebRemoteControlStatusTagLabel(
  status: WebRemoteControlStatus,
  formatMessage: ReturnType<typeof useWitCodeIntl>["intl"]["formatMessage"],
): string {
  const deviceName =
    status.mobileDeviceInfo?.browserPlatform?.trim() || status.mobileDeviceInfo?.name?.trim();

  if (deviceName) {
    return deviceName;
  }

  if (status.mobileConnected) {
    return formatMessage({ id: "webRemoteControl.statusTag.phone" });
  }

  if (status.status === "idle") {
    return formatMessage({ id: "webRemoteControl.status.idle" });
  }

  if (status.status === "error") {
    return formatMessage({ id: "webRemoteControl.status.error" });
  }

  return formatMessage({ id: "webRemoteControl.statusTag.ready" });
}

export function isSameWebRemoteControlStatus(
  left: WebRemoteControlStatus,
  right: WebRemoteControlStatus,
): boolean {
  return (
    left.status === right.status &&
    left.sessionId === right.sessionId &&
    left.windowControlSessionId === right.windowControlSessionId &&
    left.deviceToken === right.deviceToken &&
    left.expiresAt === right.expiresAt &&
    left.mobileConnected === right.mobileConnected &&
    left.mobileDeviceInfo?.updatedAt === right.mobileDeviceInfo?.updatedAt &&
    left.mobileDeviceInfo?.userAgent === right.mobileDeviceInfo?.userAgent &&
    left.mobileDeviceInfo?.viewport?.width === right.mobileDeviceInfo?.viewport?.width &&
    left.mobileDeviceInfo?.viewport?.height === right.mobileDeviceInfo?.viewport?.height &&
    left.qrUrl === right.qrUrl &&
    left.connectUrl === right.connectUrl &&
    left.workspacePath === right.workspacePath &&
    left.workspaceIdentity === right.workspaceIdentity &&
    left.remoteSessionId === right.remoteSessionId &&
    left.error === right.error &&
    left.failure?.reason === right.failure?.reason &&
    left.failure?.message === right.failure?.message
  );
}

const WEB_REMOTE_CONTROL_STATUS_KINDS: readonly string[] = [
  "auth-required",
  "idle",
  "starting",
  "running",
  "connecting",
  "active",
  "error",
];

/** 平台事件 payload 的最小结构校验；畸形 payload 不得进入 UI 状态。 */
export function isWebRemoteControlStatusPayload(value: unknown): value is WebRemoteControlStatus {
  if (!value || typeof value !== "object") {
    return false;
  }
  const status = (value as { status?: unknown }).status;
  return typeof status === "string" && WEB_REMOTE_CONTROL_STATUS_KINDS.includes(status);
}

/**
 * 从 connectUrl 的 fragment 中精确解析 `pair=` 参数，语义与 Rust `controller::extract_pairing_code` 一致：
 * 只认第一个 `#` 后以 `&` 分隔的精确 `pair=` 参数，空值立即返回 null（不再继续匹配后续参数），
 * 防止 `#xpair=`、query 参数或多参数误读。
 */
export function extractWebRemoteControlPairingCode(connectUrl: string | undefined): string | null {
  if (!connectUrl) {
    return null;
  }
  const hashIndex = connectUrl.indexOf("#");
  if (hashIndex < 0) {
    return null;
  }
  const fragment = connectUrl.slice(hashIndex + 1);
  for (const parameter of fragment.split("&")) {
    if (parameter.startsWith("pair=")) {
      const code = parameter.slice("pair=".length);
      return code.length > 0 ? code : null;
    }
  }
  return null;
}

export function isLoopbackWebRemoteControlConnectUrl(connectUrl: string | undefined): boolean {
  const trimmed = connectUrl?.trim();
  if (!trimmed) {
    return false;
  }
  try {
    const hostname = new URL(trimmed).hostname.toLowerCase();
    return (
      hostname === "127.0.0.1" || hostname === "localhost" || hostname === "[::1]" || hostname === "::1"
    );
  } catch {
    return false;
  }
}

/**
 * 无 connectUrl 时桌面端仍只接入 loopback（Relay V2 未接线），因此同样按仅本机可访问处理，
 * 避免在拿到链接前展示会误导为手机可访问的文案。
 */
export function isWebRemoteControlLoopbackOnly(connectUrl: string | undefined): boolean {
  return !connectUrl?.trim() || isLoopbackWebRemoteControlConnectUrl(connectUrl);
}

/** R0 契约中的 expiresAt 是 Unix 秒（会话令牌过期时间），Date 需要毫秒；无效值返回 null。 */
export function toWebRemoteControlExpiryDate(expiresAt: number | undefined): Date | null {
  if (typeof expiresAt !== "number" || !Number.isFinite(expiresAt) || expiresAt <= 0) {
    return null;
  }
  const date = new Date(expiresAt * 1000);
  return Number.isNaN(date.getTime()) ? null : date;
}

export type WebRemoteControlRefreshDisabledReason =
  | "connected"
  | "inProgress"
  | "busy"
  | "unavailable";

export interface WebRemoteControlRefreshState {
  disabled: boolean;
  reason: WebRemoteControlRefreshDisabledReason | null;
}

/**
 * 刷新二维码 = stop + start（吊销旧配对码并生成新会话）。
 * 移动端已连接（active/mobileConnected）或会话正在启动/连接时禁用；加载中/无链接时也禁用。
 */
export function getWebRemoteControlRefreshState(
  status: Pick<WebRemoteControlStatus, "status" | "mobileConnected" | "connectUrl">,
  options: { loading?: boolean; refreshing?: boolean } = {},
): WebRemoteControlRefreshState {
  if (status.mobileConnected === true || status.status === "active") {
    return { disabled: true, reason: "connected" };
  }
  if (status.status === "starting" || status.status === "connecting") {
    return { disabled: true, reason: "inProgress" };
  }
  if (options.loading || options.refreshing) {
    return { disabled: true, reason: "busy" };
  }
  if (!status.connectUrl?.trim()) {
    return { disabled: true, reason: "unavailable" };
  }
  return { disabled: false, reason: null };
}

export interface WebRemoteControlDialogTarget {
  workspacePath: string;
  workspaceIdentity?: string;
  remoteSessionId?: string;
}

export interface WebRemoteControlDialogStatusUpdate {
  status: WebRemoteControlStatus;
  clearLocalError: boolean;
}

/**
 * 合并轮询 / 事件推送的状态到弹层本地状态。
 * start 失败写入的本地错误必须保留：preserveLocalError 为 true 时，idle 不能覆盖它；
 * 只有真实会话状态（同目标/可复用）或 auth-required 才替换，并清除本地错误标记。
 */
export function resolveWebRemoteControlDialogStatusUpdate(
  currentStatus: WebRemoteControlStatus,
  nextStatus: WebRemoteControlStatus,
  target: WebRemoteControlDialogTarget,
  options: { preserveLocalError?: boolean } = {},
): WebRemoteControlDialogStatusUpdate {
  const preserveLocalError = options.preserveLocalError === true;
  const isTargetStatus =
    isSameWebRemoteControlTarget(
      nextStatus,
      target.workspacePath,
      target.workspaceIdentity,
      target.remoteSessionId,
    ) || isReusableWebRemoteControlSession(nextStatus);
  const shouldApply =
    isTargetStatus ||
    nextStatus.status === "auth-required" ||
    nextStatus.status === "error" ||
    (!preserveLocalError && nextStatus.status === "idle");
  if (!shouldApply) {
    return { status: currentStatus, clearLocalError: false };
  }
  const unchanged = isSameWebRemoteControlStatus(currentStatus, nextStatus);
  return {
    status: unchanged ? currentStatus : nextStatus,
    clearLocalError: preserveLocalError && !unchanged && nextStatus.status !== "error",
  };
}

export function getFailureDescription(
  failure: WebRemoteControlFailure | undefined,
  formatMessage: ReturnType<typeof useWitCodeIntl>["intl"]["formatMessage"],
): string | null {
  if (!failure) {
    return null;
  }

  switch (failure.reason) {
    case "session-not-found":
      return formatMessage({ id: "webRemoteControl.failure.sessionNotFound" });
    case "session-expired":
      return formatMessage({ id: "webRemoteControl.failure.sessionExpired" });
    case "session-conflict":
      if (failure.message?.toLowerCase().includes("kicked")) {
        return formatMessage({ id: "webRemoteControl.failure.kicked" });
      }
      return formatMessage({ id: "webRemoteControl.failure.sessionConflict" });
    case "workspace-closed":
      return formatMessage({ id: "webRemoteControl.failure.workspaceClosed" });
    case "desktop-disconnected":
      return formatMessage({
        id: "webRemoteControl.failure.desktopDisconnected",
      });
    case "invalid-mobile-connection":
      return formatMessage({
        id: "webRemoteControl.failure.invalidMobileConnection",
      });
    case "desktop-bootstrap-timeout":
      return formatMessage({
        id: "webRemoteControl.failure.desktopBootstrapTimeout",
      });
    case "connection-recovery-timeout":
      return formatMessage({
        id: "webRemoteControl.failure.connectionRecoveryTimeout",
      });
    case "relay-unavailable":
      return formatMessage({ id: "webRemoteControl.failure.relayUnavailable" });
    case "unsupported-action":
      return formatMessage({
        id: "webRemoteControl.failure.unsupportedAction",
      });
    case "device-not-owned":
    case "auth-required":
      return failure.message ?? null;
    case "unexpected-error":
      return formatMessage({ id: "webRemoteControl.failure.unexpectedError" });
  }
}
