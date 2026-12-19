import { describe, expect, it } from "vitest";
import {
  shouldOpenAutoPreparedWorkspaceAfterCreate,
  shouldOpenFallbackWorkspaceAfterCreate,
} from "@/lib/rootStartupGate.js";

describe("shouldOpenFallbackWorkspaceAfterCreate", () => {
  it("挂载中且没有 active workspace 时才打开新建工作区", () => {
    expect(
      shouldOpenFallbackWorkspaceAfterCreate({
        isMounted: true,
        activeWorkspacePath: null,
      }),
    ).toBe(true);
    expect(
      shouldOpenFallbackWorkspaceAfterCreate({
        isMounted: true,
        activeWorkspacePath: "/workspace/a",
      }),
    ).toBe(false);
    expect(
      shouldOpenFallbackWorkspaceAfterCreate({
        isMounted: false,
        activeWorkspacePath: null,
      }),
    ).toBe(false);
  });
});

describe("shouldOpenAutoPreparedWorkspaceAfterCreate", () => {
  const idle = {
    isMounted: true,
    activeWorkspacePath: null,
    isSettingsTabActive: false,
  };

  it("启动期间没有其它 workspace 抢占时激活自动准备的对话工作区", () => {
    expect(shouldOpenAutoPreparedWorkspaceAfterCreate(idle)).toBe(true);
  });

  it("prepareSession 在途期间平台事件激活了其它 workspace 时保留用户焦点", () => {
    expect(
      shouldOpenAutoPreparedWorkspaceAfterCreate({
        ...idle,
        activeWorkspacePath: "/workspace/opened-during-prepare",
      }),
    ).toBe(false);
  });

  it("prepareSession 在途期间用户打开设置页时不抢焦点", () => {
    expect(
      shouldOpenAutoPreparedWorkspaceAfterCreate({
        ...idle,
        isSettingsTabActive: true,
      }),
    ).toBe(false);
  });

  it("组件已卸载时不再激活", () => {
    expect(
      shouldOpenAutoPreparedWorkspaceAfterCreate({
        ...idle,
        isMounted: false,
      }),
    ).toBe(false);
  });
});