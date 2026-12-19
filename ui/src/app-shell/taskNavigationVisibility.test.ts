import { describe, expect, it } from "vitest";
import { shouldHideTaskNavigationButtons } from "@/app-shell/taskNavigationVisibility.js";

describe("shouldHideTaskNavigationButtons", () => {
  it("hides task navigation buttons on desktop", () => {
    expect(
      shouldHideTaskNavigationButtons({
        isDesktop: true,
        simplifyHeaderForNarrowRemote: false,
      }),
    ).toBe(true);
  });

  it("keeps the existing hidden state for narrow web remote control", () => {
    expect(
      shouldHideTaskNavigationButtons({
        isDesktop: false,
        simplifyHeaderForNarrowRemote: true,
      }),
    ).toBe(true);
  });

  it("keeps task navigation buttons on wide web remote control and web", () => {
    expect(
      shouldHideTaskNavigationButtons({
        isDesktop: false,
        simplifyHeaderForNarrowRemote: false,
      }),
    ).toBe(false);
  });
});