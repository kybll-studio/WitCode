import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { WebRemoteControlStatus } from "@witcode/shared";
import { WebRemoteControlDialog } from "@/web-remote-control/WebRemoteControlDialog.js";

const mocks = vi.hoisted(() => {
  const platform = {
    getWebRemoteControlStatus: vi.fn(async (): Promise<WebRemoteControlStatus> => ({ status: "idle" })),
    startWebRemoteControl: vi.fn(async () => ({ status: "cancelled" as const })),
    stopWebRemoteControl: vi.fn(async () => {}),
  };
  const formatMessage = vi.fn(
    (descriptor: { id: string }, values?: Record<string, string | number>) => {
      if (!values) {
        return descriptor.id;
      }
      const parts = Object.entries(values)
        .map(([key, value]) => `${key}=${String(value)}`)
        .join(",");
      return `${descriptor.id}(${parts})`;
    },
  );
  const store = {
    user: { id: "user-1" },
    requestLoginEntry: vi.fn(),
  };
  const oauth = {
    activeProvider: "telegram" as const,
    loadingProviders: false,
    refreshProviders: vi.fn(async () => {}),
  };
  return {
    platform,
    formatMessage,
    intl: { formatMessage },
    store,
    oauth,
    toast: vi.fn(),
    logger: { info: vi.fn(), error: vi.fn() },
  };
});

vi.mock("@/hooks/usePlatform.js", () => ({
  usePlatform: () => mocks.platform,
}));

vi.mock("@/hooks/useOAuth.js", () => ({
  useOAuth: () => mocks.oauth,
}));

vi.mock("@/hooks/useWebRemoteControlStatus.js", () => ({
  subscribeWebRemoteControlStatusChanged: vi.fn(() => vi.fn()),
}));

vi.mock("@/store/StoreProvider.js", () => ({
  useWitCodeStore: (selector: (state: typeof mocks.store) => unknown) => selector(mocks.store),
}));

vi.mock("@/i18n/IntlProvider.js", () => ({
  useWitCodeIntl: () => ({ intl: mocks.intl, locale: "en-US" }),
}));

vi.mock("@/components/ui/toast.js", () => ({
  toast: mocks.toast,
}));

vi.mock("@/logger.js", () => ({
  logger: mocks.logger,
}));

vi.mock("@/components/ui/dialog.js", () => ({
  Dialog: ({ open, children }: { open?: boolean; children?: ReactNode }) =>
    open ? <div data-mock="dialog">{children}</div> : null,
  DialogContent: ({ children }: { children?: ReactNode }) => (
    <div data-mock="dialog-content">{children}</div>
  ),
  DialogHeader: ({ children }: { children?: ReactNode }) => (
    <div data-mock="dialog-header">{children}</div>
  ),
  DialogTitle: ({ children }: { children?: ReactNode }) => <h2>{children}</h2>,
  DialogDescription: ({ children }: { children?: ReactNode }) => <p>{children}</p>,
}));

vi.mock("@/components/ui/button.js", () => ({
  Button: ({
    children,
    variant,
    size,
    className,
    ...rest
  }: {
    children?: ReactNode;
    variant?: string;
    size?: string;
    className?: string;
  }) => (
    <button type="button" {...rest}>
      {children}
    </button>
  ),
}));

vi.mock("@/BotsDialog.js", () => ({
  BotsDialog: () => null,
}));

vi.mock("@/BotsDialog/shared.js", () => ({
  ProviderIcon: () => null,
}));

vi.mock("@/botsUi.js", () => ({
  getBotProviderRegionTagLabelId: () => null,
}));

vi.mock("qrcode", () => ({
  default: {
    toDataURL: vi.fn(async () => "data:image/png;base64,QR"),
  },
}));

vi.mock("lucide-react", () => {
  const Icon = () => null;
  return {
    Bot: Icon,
    CopyIcon: Icon,
    FileDown: Icon,
    LoaderCircle: Icon,
    MonitorSmartphone: Icon,
    RefreshCw: Icon,
    Smartphone: Icon,
    TriangleAlertIcon: Icon,
    Unplug: Icon,
    XIcon: Icon,
  };
});

const PAIR_CODE = "abcDEF0123456789_-AB";
const WORKSPACE_PATH = "C:\\work\\project";
const LOOPBACK_URL = `http://127.0.0.1:45123/remote#pair=${PAIR_CODE}`;
const REMOTE_RELAY_URL = `https://relay.example.com/remote#pair=${PAIR_CODE}`;

function runningStatus(overrides: Partial<WebRemoteControlStatus> = {}): WebRemoteControlStatus {
  return {
    status: "running",
    sessionId: "session-1",
    windowControlSessionId: "session-1",
    deviceToken: "device-token",
    tokenKind: "window-pairing",
    expiresAt: 1_800_000_000,
    mobileConnected: false,
    qrUrl: LOOPBACK_URL,
    connectUrl: LOOPBACK_URL,
    workspacePath: WORKSPACE_PATH,
    ...overrides,
  };
}

function renderDialog(props: {
  open?: boolean;
  initialStatus?: WebRemoteControlStatus;
  remoteSessionId?: string;
} = {}): string {
  return renderToStaticMarkup(
    <WebRemoteControlDialog
      open={props.open ?? true}
      onOpenChange={() => {}}
      workspacePath={WORKSPACE_PATH}
      remoteSessionId={props.remoteSessionId}
      initialStatus={props.initialStatus}
    />,
  );
}

function tagByTestId(html: string, testId: string): string {
  const marker = `data-testid="${testId}"`;
  const index = html.indexOf(marker);
  expect(index, `missing data-testid=${testId}`).toBeGreaterThanOrEqual(0);
  const start = html.lastIndexOf("<", index);
  const end = html.indexOf(">", index);
  return html.slice(start, end + 1);
}

function textContentByTestId(html: string, testId: string): string {
  const marker = `data-testid="${testId}"`;
  const index = html.indexOf(marker);
  expect(index, `missing data-testid=${testId}`).toBeGreaterThanOrEqual(0);
  const openEnd = html.indexOf(">", index) + 1;
  const closeStart = html.indexOf("</", openEnd);
  return html.slice(openEnd, closeStart);
}

beforeEach(() => {
  vi.clearAllMocks();
});

describe("WebRemoteControlDialog DOM rendering", () => {
  it("renders the idle state with loopback warning and disabled actions", () => {
    const html = renderDialog();

    expect(html).toContain('data-testid="web-remote-control-dialog-scroll"');
    expect(tagByTestId(html, "web-remote-control-scan-card")).toBeTruthy();
    expect(html).toContain(">webRemoteControl.title<");
    expect(html).toContain(">webRemoteControl.status.idle<");
    expect(html).toContain(">webRemoteControl.statusDetail.idle<");
    expect(html).toContain(">webRemoteControl.description.loopback<");
    expect(html).toContain(">webRemoteControl.loopbackNotice<");
    expect(tagByTestId(html, "web-remote-control-loopback-notice")).toBeTruthy();
    expect(html).toContain(">webRemoteControl.generating<");
    expect(html).toContain(">webRemoteControl.linkPending<");
    expect(html).not.toContain('data-testid="web-remote-control-pairing-code"');
    expect(tagByTestId(html, "web-remote-control-copy-link")).toContain("disabled");
    expect(tagByTestId(html, "web-remote-control-refresh-qr")).toContain("disabled");
    expect(tagByTestId(html, "web-remote-control-refresh-qr")).toContain(
      'title="webRemoteControl.refreshQr.disabled.unavailable"',
    );
    expect(tagByTestId(html, "web-remote-control-stop")).toContain("disabled");
    expect(textContentByTestId(html, "web-remote-control-refresh-hint")).toBe(
      "webRemoteControl.refreshQr.disabled.unavailable",
    );
    expect(html).not.toContain('data-testid="web-remote-control-qr-unavailable"');
  });

  it("renders running state with pairing code, loopback details, expiry and enabled controls", () => {
    const html = renderDialog({ initialStatus: runningStatus() });

    expect(html).not.toContain('data-testid="web-remote-control-auth-required"');
    expect(html).toContain(">webRemoteControl.status.running<");
    expect(html).toContain(">webRemoteControl.statusDetail.running<");
    expect(html).toContain(">webRemoteControl.description.loopback<");
    expect(tagByTestId(html, "web-remote-control-pairing-code")).toBeTruthy();
    expect(html).toContain(`>${PAIR_CODE}<`);
    expect(html).toContain(">webRemoteControl.pairingCode.label<");
    expect(html).toContain(">webRemoteControl.pairingCode.copy<");
    expect(html).toContain(">webRemoteControl.pairingCode.hint<");
    expect(tagByTestId(html, "web-remote-control-copy-pair-code")).not.toContain("disabled");
    expect(html).toContain(">webRemoteControl.copyLink.loopbackDescription<");
    expect(tagByTestId(html, "web-remote-control-link-text")).toBeTruthy();
    const linkText = html.slice(
      html.indexOf('data-testid="web-remote-control-link-text"'),
      html.indexOf("</div>", html.indexOf('data-testid="web-remote-control-link-text"')),
    );
    expect(linkText).toContain(LOOPBACK_URL);
    expect(tagByTestId(html, "web-remote-control-session-expiry")).toBeTruthy();
    expect(html).toContain(">webRemoteControl.sessionExpiry.label(time=");
    expect(html).toContain(">webRemoteControl.sessionExpiry.hint<");
    expect(html).toContain(">webRemoteControl.refreshQr<");
    expect(tagByTestId(html, "web-remote-control-refresh-qr")).not.toContain("disabled");
    expect(tagByTestId(html, "web-remote-control-copy-link")).not.toContain("disabled");
    expect(tagByTestId(html, "web-remote-control-stop")).not.toContain("disabled");
    expect(html).toContain(">webRemoteControl.stop<");
    expect(html).not.toContain('data-testid="web-remote-control-refresh-hint"');
  });

  it("renders non-loopback description and remote copy hint for a relay URL", () => {
    const html = renderDialog({
      initialStatus: runningStatus({
        qrUrl: REMOTE_RELAY_URL,
        connectUrl: REMOTE_RELAY_URL,
      }),
    });

    expect(html).toContain(">webRemoteControl.description<");
    expect(html).not.toContain(">webRemoteControl.description.loopback<");
    expect(html).not.toContain('data-testid="web-remote-control-loopback-notice"');
    expect(html).toContain(">webRemoteControl.copyLink.description<");
    expect(html).toContain(">webRemoteControl.mobileQr.description<");
    expect(html).toContain(`>${PAIR_CODE}<`);
  });

  it("shows pairing-code-unavailable when the link has no usable pair parameter", () => {
    const html = renderDialog({
      initialStatus: runningStatus({
        qrUrl: "http://127.0.0.1:45123/remote#theme=dark",
        connectUrl: "http://127.0.0.1:45123/remote#theme=dark",
      }),
    });

    expect(tagByTestId(html, "web-remote-control-pair-code-unavailable")).toBeTruthy();
    expect(html).toContain(">webRemoteControl.pairingCode.unavailable<");
    expect(html).not.toContain('data-testid="web-remote-control-copy-pair-code"');
    expect(html).not.toContain('data-testid="web-remote-control-pair-code"');
  });

  it("renders auth-required without scan or connection controls", () => {
    const html = renderDialog({ initialStatus: { status: "auth-required" } });

    expect(tagByTestId(html, "web-remote-control-auth-required")).toBeTruthy();
    expect(html).toContain(">webRemoteControl.authRequired.title<");
    expect(html).toContain(">webRemoteControl.authRequired.description<");
    // 隐藏账号登录：不渲染登录按钮，改为本地说明和关闭路径。
    expect(html).not.toContain('data-testid="web-remote-control-login"');
    expect(html).not.toContain(">webRemoteControl.authRequired.login<");
    expect(html).toContain(">webRemoteControl.authRequired.localOnlyNotice<");
    expect(tagByTestId(html, "web-remote-control-auth-required-close")).toBeTruthy();
    expect(html).not.toContain('data-testid="web-remote-control-connection-card"');
    expect(html).not.toContain('data-testid="web-remote-control-copy-link-row"');
    expect(html).not.toContain('data-testid="web-remote-control-refresh-qr"');
  });

  it("renders the error state with error text, unavailable QR and refresh hint", () => {
    const html = renderDialog({
      initialStatus: {
        status: "error",
        workspacePath: WORKSPACE_PATH,
        error: "bind failed",
      },
    });

    expect(html).toContain(">webRemoteControl.status.error<");
    expect(html).toContain(">webRemoteControl.statusDetail.error<");
    expect(html).toContain(">bind failed<");
    expect(tagByTestId(html, "web-remote-control-qr-unavailable")).toBeTruthy();
    expect(html).toContain(">webRemoteControl.qrUnavailable<");
    expect(tagByTestId(html, "web-remote-control-refresh-qr")).toContain("disabled");
    expect(tagByTestId(html, "web-remote-control-refresh-qr")).toContain(
      'title="webRemoteControl.refreshQr.disabled.unavailable"',
    );
    expect(textContentByTestId(html, "web-remote-control-refresh-hint")).toBe(
      "webRemoteControl.refreshQr.disabled.unavailable",
    );
    expect(tagByTestId(html, "web-remote-control-copy-link")).toContain("disabled");
    expect(tagByTestId(html, "web-remote-control-stop")).not.toContain("disabled");
  });

  it("renders connected phone state with device tag, disabled refresh, pull-logs and failure detail", () => {
    const html = renderDialog({
      initialStatus: runningStatus({
        status: "active",
        mobileConnected: true,
        mobileDeviceInfo: {
          platform: "android",
          version: "4.2.0",
          name: "Pixel 9",
          browserPlatform: "Android",
          updatedAt: 1_800_000_000,
        },
        failure: {
          reason: "workspace-closed",
          message: "raw failure detail",
        },
      }),
    });

    expect(html).toContain(">webRemoteControl.status.active<");
    expect(html).toContain(">webRemoteControl.statusDetail.active<");
    expect(html).toContain(">Android<");
    expect(tagByTestId(html, "web-remote-control-refresh-qr")).toContain("disabled");
    expect(tagByTestId(html, "web-remote-control-refresh-qr")).toContain(
      'title="webRemoteControl.refreshQr.disabled.connected"',
    );
    expect(textContentByTestId(html, "web-remote-control-refresh-hint")).toBe(
      "webRemoteControl.refreshQr.disabled.connected",
    );
    expect(tagByTestId(html, "web-remote-control-pull-mobile-logs")).toContain("disabled");
    expect(html).toContain(">webRemoteControl.pullMobileLogs<");
    expect(textContentByTestId(html, "web-remote-control-pull-mobile-logs-unavailable")).toBe(
      "webRemoteControl.pullMobileLogsUnavailable",
    );
    expect(html).toContain(">webRemoteControl.failure.workspaceClosed<");
    expect(html).toContain(">raw failure detail<");
  });

  it("maps kicked session-conflict failure text", () => {
    const html = renderDialog({
      initialStatus: runningStatus({
        failure: {
          reason: "session-conflict",
          message: "kicked by another phone",
        },
      }),
    });

    expect(html).toContain(">webRemoteControl.failure.kicked<");
    expect(html).toContain(">kicked by another phone<");
    expect(html).not.toContain(">webRemoteControl.failure.sessionConflict<");
  });

  it("keeps markup minimal when closed", () => {
    const html = renderDialog({ open: false, initialStatus: runningStatus() });

    expect(html).toBe("");
  });
});
