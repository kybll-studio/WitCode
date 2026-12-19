import { describe, expect, it } from "vitest";
import { resolveCodingPlanAccountLoginVisibility } from "./constants.js";

const base = {
  loginActionVisible: true,
  loginActionPlacement: "trailing" as const,
  actionIsDisconnected: false,
  recoverableUnavailable: false,
  reloginOnFailure: false,
  retryVisible: false,
  hasLoginHandler: true,
};

describe("resolveCodingPlanAccountLoginVisibility", () => {
  it("closes every login action in hidden mode and replaces it with a local notice", () => {
    expect(
      resolveCodingPlanAccountLoginVisibility({
        ...base,
        accountLoginHidden: true,
        actionIsDisconnected: true,
      }),
    ).toEqual({
      reloginVisible: false,
      trailingLoginVisible: false,
      inlineLoginVisible: false,
      localOnlyNoticeVisible: true,
    });
  });

  it("shows the local notice for credential failures that would otherwise ask to sign in again", () => {
    const result = resolveCodingPlanAccountLoginVisibility({
      ...base,
      accountLoginHidden: true,
      recoverableUnavailable: true,
      reloginOnFailure: true,
    });
    expect(result.reloginVisible).toBe(false);
    expect(result.localOnlyNoticeVisible).toBe(true);
  });

  it("keeps a plain retry state free of login wording in hidden mode", () => {
    const result = resolveCodingPlanAccountLoginVisibility({
      ...base,
      accountLoginHidden: true,
      recoverableUnavailable: true,
      retryVisible: true,
    });
    expect(result.localOnlyNoticeVisible).toBe(false);
  });

  it("keeps the original trailing login behavior when login is visible", () => {
    expect(
      resolveCodingPlanAccountLoginVisibility({
        ...base,
        accountLoginHidden: false,
        actionIsDisconnected: true,
      }),
    ).toEqual({
      reloginVisible: false,
      trailingLoginVisible: true,
      inlineLoginVisible: false,
      localOnlyNoticeVisible: false,
    });
  });

  it("prioritizes relogin on credential failure when login is visible", () => {
    expect(
      resolveCodingPlanAccountLoginVisibility({
        ...base,
        accountLoginHidden: false,
        recoverableUnavailable: true,
        reloginOnFailure: true,
      }),
    ).toEqual({
      reloginVisible: true,
      trailingLoginVisible: false,
      inlineLoginVisible: false,
      localOnlyNoticeVisible: false,
    });
  });

  it("renders the inline login button when the card uses inline placement", () => {
    expect(
      resolveCodingPlanAccountLoginVisibility({
        ...base,
        accountLoginHidden: false,
        loginActionPlacement: "inline",
        actionIsDisconnected: true,
      }),
    ).toEqual({
      reloginVisible: false,
      trailingLoginVisible: false,
      inlineLoginVisible: true,
      localOnlyNoticeVisible: false,
    });
  });
});