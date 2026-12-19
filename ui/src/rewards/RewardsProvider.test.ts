import { describe, expect, it } from "vitest";
import { resolveRewardsOpenIntent } from "./RewardsProvider.js";

describe("resolveRewardsOpenIntent", () => {
  it("opens rewards directly for an existing account", () => {
    expect(resolveRewardsOpenIntent({ accountLoginHidden: true, hasUser: true })).toBe("open");
  });

  it("never requests a login entry while account login is hidden", () => {
    expect(resolveRewardsOpenIntent({ accountLoginHidden: true, hasUser: false })).toBe(
      "local-only",
    );
  });

  it("keeps the login flow when account login is visible", () => {
    expect(resolveRewardsOpenIntent({ accountLoginHidden: false, hasUser: false })).toBe("login");
  });
});