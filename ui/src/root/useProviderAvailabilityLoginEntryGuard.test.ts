import { describe, expect, it } from "vitest";
import { shouldOpenProviderLoginEntryForGuard } from "@/root/useProviderAvailabilityLoginEntryGuard.js";

describe("shouldOpenProviderLoginEntryForGuard", () => {
  it("隐藏账号登录时即使未登录且无可用 provider 也不打开登录入口", () => {
    expect(
      shouldOpenProviderLoginEntryForGuard({
        enabled: true,
        hidden: true,
        providerFamilyDomain: null,
        hasUser: false,
        hasUsableProvider: false,
      }),
    ).toBe(false);
  });

  it("守卫未启用（Web 远控根/隐藏门禁）时永不打开", () => {
    expect(
      shouldOpenProviderLoginEntryForGuard({
        enabled: false,
        hidden: false,
        providerFamilyDomain: null,
        hasUser: false,
        hasUsableProvider: false,
      }),
    ).toBe(false);
  });

  it("恢复登录后沿用 provider 可用性判定", () => {
    expect(
      shouldOpenProviderLoginEntryForGuard({
        enabled: true,
        hidden: false,
        providerFamilyDomain: null,
        hasUser: true,
        hasUsableProvider: true,
      }),
    ).toBe(true);
    expect(
      shouldOpenProviderLoginEntryForGuard({
        enabled: true,
        hidden: false,
        providerFamilyDomain: "zai",
        hasUser: false,
        hasUsableProvider: false,
      }),
    ).toBe(true);
    expect(
      shouldOpenProviderLoginEntryForGuard({
        enabled: true,
        hidden: false,
        providerFamilyDomain: "zai",
        hasUser: true,
        hasUsableProvider: true,
      }),
    ).toBe(false);
  });
});