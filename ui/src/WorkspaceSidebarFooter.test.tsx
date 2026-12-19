import type { CSSProperties, ComponentProps, ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const h = vi.hoisted(() => ({
  platform: {} as Record<string, unknown>,
  isRestoringOAuthSession: false,
  formatMessage: (descriptor: { id: string }) => {
    const labels: Record<string, string> = {
      "sidebar.profile.localMode": "本地使用",
      "sidebar.profile.notLoggedIn": "连接使用",
      "common.loading": "加载中",
    };
    return labels[descriptor.id] ?? descriptor.id;
  },
}));

vi.mock("@/lib/appTelemetry.js", () => ({
  useSetInterfaceModeWithTelemetry: () => vi.fn(),
}));
vi.mock("@/ControlHintTooltip.js", () => ({
  SidebarNativeTooltip: ({ children }: { children?: ReactNode }) => <>{children}</>,
  ControlHintTooltip: ({ children }: { children?: ReactNode }) => <>{children}</>,
}));
vi.mock("@/components/lib/utils.js", () => ({
  cn: (...parts: unknown[]) => parts.filter(Boolean).join(" "),
}));
vi.mock("@/components/ui/avatar.js", () => ({
  Avatar: ({ children }: { children?: ReactNode }) => (
    <span data-slot="avatar">{children}</span>
  ),
  AvatarImage: ({ src, alt }: { src?: string; alt?: string }) =>
    src ? <img src={src} alt={alt ?? ""} /> : null,
  AvatarFallback: ({
    children,
    className,
    style,
  }: {
    children?: ReactNode;
    className?: string;
    style?: CSSProperties;
  }) => (
    <span data-slot="avatar-fallback" className={className} style={style}>
      {children}
    </span>
  ),
}));
vi.mock("@/components/ui/button.js", () => ({
  Button: ({ children, ...props }: { children?: ReactNode } & Record<string, unknown>) => (
    <button {...props}>{children}</button>
  ),
}));
vi.mock("@/components/ui/toast.js", () => ({ toast: vi.fn() }));
vi.mock("@/components/ui/badge.js", () => ({
  Badge: ({ children }: { children?: ReactNode }) => <span>{children}</span>,
}));
vi.mock("@/components/ui/dropdown-menu.js", () => {
  const PassThrough = ({ children }: { children?: ReactNode }) => <>{children}</>;
  const MenuItem = ({ children }: { children?: ReactNode }) => <div>{children}</div>;
  return {
    DropdownMenu: PassThrough,
    DropdownMenuContent: PassThrough,
    DropdownMenuItem: MenuItem,
    DropdownMenuRadioGroup: PassThrough,
    DropdownMenuRadioItem: MenuItem,
    DropdownMenuSeparator: () => null,
    DropdownMenuShortcut: ({ children }: { children?: ReactNode }) => <span>{children}</span>,
    DropdownMenuSub: PassThrough,
    DropdownMenuSubContent: PassThrough,
    DropdownMenuSubTrigger: PassThrough,
    DropdownMenuTrigger: PassThrough,
  };
});
vi.mock("lucide-react", () => {
  const Icon =
    (name: string) =>
    (props: Record<string, unknown>) => <svg data-icon={name} {...props} />;
  return {
    Copy: Icon("copy"),
    Globe: Icon("globe"),
    Gift: Icon("gift"),
    LoaderCircle: Icon("loader-circle"),
    LogInIcon: Icon("log-in"),
    LogOut: Icon("log-out"),
    Maximize: Icon("maximize"),
    Palette: Icon("palette"),
    PencilRuler: Icon("pencil-ruler"),
    Settings: Icon("settings"),
    User: Icon("user"),
    ZoomIn: Icon("zoom-in"),
    ZoomOut: Icon("zoom-out"),
  };
});
vi.mock("@/hooks/usePlatform.js", () => ({
  usePlatform: () => h.platform,
}));
vi.mock("@/rewards/RewardsProvider.js", () => ({
  useOpenRewards: () => undefined,
}));
vi.mock("@/i18n/IntlProvider.js", () => ({
  useWitCodeIntl: () => ({ intl: { formatMessage: h.formatMessage } }),
}));
vi.mock("@/shortcuts/useShortcutBindings.js", () => ({
  useShortcutCommandLabel: () => "Ctrl+Shift+R",
}));
vi.mock("@/store/StoreProvider.js", () => ({
  useWitCodeStore: (
    selector: (state: { interfaceMode: string; isRestoringOAuthSession: boolean }) => unknown,
  ) =>
    selector({
      interfaceMode: "coding",
      isRestoringOAuthSession: h.isRestoringOAuthSession,
    }),
}));
vi.mock("@/lib/interfaceMode.js", () => ({
  normalizeInterfaceMode: (value: string) => value,
}));
vi.mock("@/WorkspaceSidebarFooterUsageSummary.js", () => ({
  WorkspaceSidebarFooterPlanBadge: () => null,
  WorkspaceSidebarFooterUsageSummaryContent: () => null,
  useWorkspaceSidebarFooterUsageSummaryState: () => ({}),
}));

import { getProfileAvatarColors, setCachedComputerUsernameForTest } from "@/lib/profileAvatar.js";
import { WorkspaceSidebarFooter } from "@/WorkspaceSidebarFooter.js";

function createBasePlatform(): Record<string, unknown> {
  return {
    executeDesktopCommand: vi.fn(async () => undefined),
    getDesktopZoomLevel: vi.fn(async () => ({ zoomLevel: 0 })),
    onDesktopZoomLevelChanged: vi.fn(() => () => {}),
  };
}

function renderFooter(
  overrides: Partial<ComponentProps<typeof WorkspaceSidebarFooter>> = {},
): string {
  return renderToStaticMarkup(
    <WorkspaceSidebarFooter
      theme="zai-dark"
      localeMenuValue="system"
      onLocaleChange={() => {}}
      onThemeChange={() => {}}
      onSettingsButtonClick={() => {}}
      isDesktop
      workspacePath="C:/workspace"
      {...overrides}
    />,
  );
}

beforeEach(() => {
  h.isRestoringOAuthSession = false;
  h.platform = createBasePlatform();
  setCachedComputerUsernameForTest(null);
});

afterEach(() => {
  setCachedComputerUsernameForTest(null);
});

describe("WorkspaceSidebarFooter local profile", () => {
  it("shows the computer username and colored initial instead of the local-mode label", () => {
    setCachedComputerUsernameForTest("Admin");
    const html = renderFooter();
    const colors = getProfileAvatarColors("Admin");

    expect(html).toContain(">Admin<");
    expect(html).toContain(">A<");
    expect(html).not.toContain("本地使用");
    expect(html.toLowerCase()).toContain(`background-color:${colors.background.toLowerCase()}`);
    expect(html.toLowerCase()).toContain(`color:${colors.foreground.toLowerCase()}`);
  });

  it("shows a stable placeholder while the computer username is still loading", () => {
    h.platform = {
      ...createBasePlatform(),
      getComputerUsername: vi.fn(async () => "Admin"),
    };
    const html = renderFooter();

    expect(html).not.toContain("本地使用");
    expect(html).toContain("animate-pulse");
    expect(html).toContain('data-icon="loader-circle"');
  });

  it("falls back to the original logged-out presentation when the platform has no username capability", () => {
    const html = renderFooter();

    expect(html).toContain("本地使用");
    expect(html).toContain('data-icon="user"');
  });

  it("keeps the OAuth restore loading state ahead of the computer username", () => {
    setCachedComputerUsernameForTest("Admin");
    h.isRestoringOAuthSession = true;
    const html = renderFooter();

    expect(html).toContain("本地使用");
    expect(html).toContain("animate-spin");
    expect(html).toContain('data-icon="loader-circle"');
    expect(html).not.toContain(">Admin<");
  });

  it("hides the mobile/web remote control entry in the sidebar footer", () => {
    setCachedComputerUsernameForTest("Admin");
    const html = renderFooter({ isDesktop: true, workspacePath: "C:/workspace" });

    expect(html).not.toContain("webRemoteControl.trigger");
    expect(html).not.toContain('data-icon="smartphone"');
  });
});

describe("WorkspaceSidebarFooter account profile", () => {
  it("uses the colored initial when the signed-in account has no avatar image", () => {
    const html = renderFooter({
      user: { id: "u1", username: "lin", displayName: "Lin Tao" },
    });
    const colors = getProfileAvatarColors("Lin Tao");

    expect(html).toContain(">Lin Tao<");
    expect(html).toContain(">L<");
    expect(html.toLowerCase()).toContain(`background-color:${colors.background.toLowerCase()}`);
    expect(html).not.toContain('data-icon="user"');
  });

  it("keeps the avatar image for signed-in accounts while still coloring the fallback initial", () => {
    const html = renderFooter({
      user: {
        id: "u1",
        username: "lin",
        displayName: "Lin Tao",
        avatarUrl: "https://example.test/avatar.png",
      },
    });
    const colors = getProfileAvatarColors("Lin Tao");

    expect(html).toContain('src="https://example.test/avatar.png"');
    expect(html).toContain('alt="Lin Tao"');
    expect(html).toContain(">L<");
    expect(html.toLowerCase()).toContain(`background-color:${colors.background.toLowerCase()}`);
  });
});
