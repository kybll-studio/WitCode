import { describe, expect, it } from "vitest";
import {
  getLoggedOutProfileBadgeMessageId,
  shouldAttemptAutoPrepareConversationWorkspace,
  shouldAutoPrepareConversationWorkspace,
  shouldEnableProviderLoginGuard,
  shouldExposeLoginEntry,
  shouldOpenProviderLoginEntry,
  shouldRequestOAuthReauthenticationPrompt,
} from "@/lib/accountLoginVisibility.js";

describe("shouldOpenProviderLoginEntry", () => {
  it("隐藏账号登录时永远不打开登录入口", () => {
    for (const hasProviderFamilyDomain of [true, false]) {
      for (const hasUser of [true, false]) {
        for (const hasUsableProvider of [true, false]) {
          expect(
            shouldOpenProviderLoginEntry({
              hidden: true,
              hasProviderFamilyDomain,
              hasUser,
              hasUsableProvider,
            }),
          ).toBe(false);
        }
      }
    }
  });

  it("恢复登录后沿用原语义：缺 provider family domain 时要求登录", () => {
    expect(
      shouldOpenProviderLoginEntry({
        hidden: false,
        hasProviderFamilyDomain: false,
        hasUser: true,
        hasUsableProvider: true,
      }),
    ).toBe(true);
  });

  it("恢复登录后：未登录且没有可用 provider 时要求登录", () => {
    expect(
      shouldOpenProviderLoginEntry({
        hidden: false,
        hasProviderFamilyDomain: true,
        hasUser: false,
        hasUsableProvider: false,
      }),
    ).toBe(true);
  });

  it("恢复登录后：已登录且有可用 provider 时不要求登录", () => {
    for (const hasUser of [true, false]) {
      expect(
        shouldOpenProviderLoginEntry({
          hidden: false,
          hasProviderFamilyDomain: true,
          hasUser,
          hasUsableProvider: true,
        }),
      ).toBe(false);
    }
  });
});

describe("shouldExposeLoginEntry", () => {
  it("隐藏模式下不向设置页/侧栏暴露登录入口", () => {
    for (const hasUser of [true, false]) {
      expect(shouldExposeLoginEntry({ hidden: true, hasUser })).toBe(false);
    }
  });

  it("恢复后只在未登录时展示登录入口", () => {
    expect(shouldExposeLoginEntry({ hidden: false, hasUser: false })).toBe(true);
    expect(shouldExposeLoginEntry({ hidden: false, hasUser: true })).toBe(false);
  });
});

describe("getLoggedOutProfileBadgeMessageId", () => {
  it("隐藏登录时未登录标签显示本地使用", () => {
    expect(getLoggedOutProfileBadgeMessageId({ hidden: true })).toBe("sidebar.profile.localMode");
  });

  it("恢复登录后未登录标签回到原连接使用文案", () => {
    expect(getLoggedOutProfileBadgeMessageId({ hidden: false })).toBe(
      "sidebar.profile.notLoggedIn",
    );
  });
});

describe("shouldEnableProviderLoginGuard", () => {
  it("隐藏模式或 Web 远控根都不启用 provider 登录门禁", () => {
    expect(shouldEnableProviderLoginGuard({ hidden: true, isWebRemoteControlRoot: false })).toBe(
      false,
    );
    expect(shouldEnableProviderLoginGuard({ hidden: false, isWebRemoteControlRoot: true })).toBe(
      false,
    );
  });

  it("恢复后桌面本地根启用门禁", () => {
    expect(shouldEnableProviderLoginGuard({ hidden: false, isWebRemoteControlRoot: false })).toBe(
      true,
    );
  });
});

describe("shouldAutoPrepareConversationWorkspace", () => {
  const ready = {
    hidden: true,
    workspaceShellPath: null,
    isSettingsTabActive: false,
    allowOpenWorkspace: true,
    isWebRemoteControlRoot: false,
    startupReady: true,
  };

  it("隐藏模式且启动就绪、无工作区时自动准备对话工作区", () => {
    expect(shouldAutoPrepareConversationWorkspace(ready)).toBe(true);
  });

  it("恢复登录后不自动创建，仍交给原有登录/兜底流程", () => {
    expect(shouldAutoPrepareConversationWorkspace({ ...ready, hidden: false })).toBe(false);
  });

  it("已有可恢复 workspace 时不抢首屏", () => {
    expect(
      shouldAutoPrepareConversationWorkspace({ ...ready, workspaceShellPath: "/workspace/a" }),
    ).toBe(false);
  });

  it("设置页打开时等待用户退出设置", () => {
    expect(shouldAutoPrepareConversationWorkspace({ ...ready, isSettingsTabActive: true })).toBe(
      false,
    );
  });

  it("远程会话列表非空但未恢复成 workspace tab 时仍要自动准备（否则白屏）", () => {
    // 远程历史（conversation-purpose / 禁止远程恢复）可能只存在于会话列表，
    // 判定只看实际恢复出的 workspaceShellPath。
    expect(shouldAutoPrepareConversationWorkspace({ ...ready, workspaceShellPath: null })).toBe(
      true,
    );
  });

  it("Web 远控根或不允许打开工作区时不创建本地对话工作区", () => {
    expect(
      shouldAutoPrepareConversationWorkspace({ ...ready, isWebRemoteControlRoot: true }),
    ).toBe(false);
    expect(shouldAutoPrepareConversationWorkspace({ ...ready, allowOpenWorkspace: false })).toBe(
      false,
    );
  });

  it("启动恢复（tab/provider/初始 workspace）未完成时不提前创建", () => {
    expect(shouldAutoPrepareConversationWorkspace({ ...ready, startupReady: false })).toBe(false);
  });
});

describe("shouldAttemptAutoPrepareConversationWorkspace", () => {
  it("未达上限时允许发起/重试", () => {
    expect(
      shouldAttemptAutoPrepareConversationWorkspace({ attemptCount: 0, maxAttempts: 2 }),
    ).toBe(true);
    expect(
      shouldAttemptAutoPrepareConversationWorkspace({ attemptCount: 1, maxAttempts: 2 }),
    ).toBe(true);
  });

  it("达到上限后不再重试", () => {
    expect(
      shouldAttemptAutoPrepareConversationWorkspace({ attemptCount: 2, maxAttempts: 2 }),
    ).toBe(false);
    expect(
      shouldAttemptAutoPrepareConversationWorkspace({ attemptCount: 3, maxAttempts: 2 }),
    ).toBe(false);
  });

  it("上限至少为 1，避免配置成 0 时永久不创建", () => {
    expect(
      shouldAttemptAutoPrepareConversationWorkspace({ attemptCount: 0, maxAttempts: 0 }),
    ).toBe(true);
  });
});

describe("shouldRequestOAuthReauthenticationPrompt", () => {
  it("隐藏登录模式下不弹重新登录对话框", () => {
    expect(shouldRequestOAuthReauthenticationPrompt({ hidden: true })).toBe(false);
  });

  it("恢复登录入口后仍按原逻辑提示", () => {
    expect(shouldRequestOAuthReauthenticationPrompt({ hidden: false })).toBe(true);
  });
});