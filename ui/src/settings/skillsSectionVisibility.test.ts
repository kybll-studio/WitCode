import type { SkillsCapability } from "@witcode/shared";
import { describe, expect, it } from "vitest";
import { shouldShowSkillsUserScopeDesktopOnlyNotice } from "./skillsSectionVisibility.js";

const capability = (userScopeAvailable: boolean): SkillsCapability =>
  ({ userScopeAvailable }) as SkillsCapability;

describe("shouldShowSkillsUserScopeDesktopOnlyNotice", () => {
  it("stays hidden while capability is still unknown (first frame / loading)", () => {
    // capability=null 是首帧与加载中的“未知”，不能当成 userScopeAvailable=false。
    expect(
      shouldShowSkillsUserScopeDesktopOnlyNotice({
        rpcReady: true,
        capability: null,
        loading: false,
        projectionMatchesTarget: true,
      }),
    ).toBe(false);
    expect(
      shouldShowSkillsUserScopeDesktopOnlyNotice({
        rpcReady: true,
        capability: null,
        loading: true,
        projectionMatchesTarget: true,
      }),
    ).toBe(false);
  });

  it("stays hidden while loading or while the projection still belongs to another target", () => {
    const unavailableCapability = capability(false);
    expect(
      shouldShowSkillsUserScopeDesktopOnlyNotice({
        rpcReady: true,
        capability: unavailableCapability,
        loading: true,
        projectionMatchesTarget: true,
      }),
    ).toBe(false);
    expect(
      shouldShowSkillsUserScopeDesktopOnlyNotice({
        rpcReady: true,
        capability: unavailableCapability,
        loading: false,
        projectionMatchesTarget: false,
      }),
    ).toBe(false);
    expect(
      shouldShowSkillsUserScopeDesktopOnlyNotice({
        rpcReady: false,
        capability: unavailableCapability,
        loading: false,
        projectionMatchesTarget: true,
      }),
    ).toBe(false);
  });

  it("shows only after the loaded capability reports user scope unavailable", () => {
    expect(
      shouldShowSkillsUserScopeDesktopOnlyNotice({
        rpcReady: true,
        capability: capability(false),
        loading: false,
        projectionMatchesTarget: true,
      }),
    ).toBe(true);
    expect(
      shouldShowSkillsUserScopeDesktopOnlyNotice({
        rpcReady: true,
        capability: capability(true),
        loading: false,
        projectionMatchesTarget: true,
      }),
    ).toBe(false);
  });
});
