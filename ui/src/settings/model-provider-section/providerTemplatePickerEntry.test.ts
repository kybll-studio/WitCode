import { describe, expect, it } from "vitest";
import { BUILTIN_MODEL_PROVIDER_IDS } from "@witcode/shared";
import {
  shouldAutoOpenProviderTemplatePicker,
  shouldShowPresetProviderForActiveOAuth,
} from "./providerTemplatePickerEntry.js";

const blankDevice = {
  accountAvailabilityLoaded: true,
  signedIn: false,
  customProviderCount: 0,
  templatePickerOpen: false,
  hasExplicitProviderTarget: false,
  navigationUnavailable: false,
};

describe("shouldAutoOpenProviderTemplatePicker", () => {
  it("opens the template picker for a blank logged-out device", () => {
    expect(shouldAutoOpenProviderTemplatePicker(blankDevice)).toBe(true);
  });

  it("waits until account availability has loaded", () => {
    expect(
      shouldAutoOpenProviderTemplatePicker({
        ...blankDevice,
        accountAvailabilityLoaded: false,
      }),
    ).toBe(false);
  });

  it("does not open for signed-in users", () => {
    expect(
      shouldAutoOpenProviderTemplatePicker({
        ...blankDevice,
        signedIn: true,
      }),
    ).toBe(false);
  });

  it("does not open when custom providers already exist", () => {
    expect(
      shouldAutoOpenProviderTemplatePicker({
        ...blankDevice,
        customProviderCount: 1,
      }),
    ).toBe(false);
  });

  it("does not reopen while the picker is already visible", () => {
    expect(
      shouldAutoOpenProviderTemplatePicker({
        ...blankDevice,
        templatePickerOpen: true,
      }),
    ).toBe(false);
  });

  it("does not cover an explicit provider target", () => {
    expect(
      shouldAutoOpenProviderTemplatePicker({
        ...blankDevice,
        hasExplicitProviderTarget: true,
      }),
    ).toBe(false);
  });

  it("does not open while navigation is unavailable", () => {
    expect(
      shouldAutoOpenProviderTemplatePicker({
        ...blankDevice,
        navigationUnavailable: true,
      }),
    ).toBe(false);
  });
});

describe("shouldShowPresetProviderForActiveOAuth", () => {
  it("hides presets when logged out", () => {
    expect(
      shouldShowPresetProviderForActiveOAuth(
        BUILTIN_MODEL_PROVIDER_IDS.zaiStartPlan,
        null,
        false,
      ),
    ).toBe(false);
    expect(
      shouldShowPresetProviderForActiveOAuth(
        BUILTIN_MODEL_PROVIDER_IDS.bigmodelStartPlan,
        "zai",
        false,
        ["zai", "bigmodel"],
      ),
    ).toBe(false);
  });

  it("keeps the active family preset when signed in", () => {
    expect(
      shouldShowPresetProviderForActiveOAuth(
        BUILTIN_MODEL_PROVIDER_IDS.zaiStartPlan,
        "zai",
        true,
      ),
    ).toBe(true);
    expect(
      shouldShowPresetProviderForActiveOAuth(
        BUILTIN_MODEL_PROVIDER_IDS.bigmodelStartPlan,
        "bigmodel",
        true,
      ),
    ).toBe(true);
  });

  it("hides the other family preset when signed in", () => {
    expect(
      shouldShowPresetProviderForActiveOAuth(
        BUILTIN_MODEL_PROVIDER_IDS.bigmodelStartPlan,
        "zai",
        true,
      ),
    ).toBe(false);
    expect(
      shouldShowPresetProviderForActiveOAuth(
        BUILTIN_MODEL_PROVIDER_IDS.zaiStartPlan,
        "bigmodel",
        true,
      ),
    ).toBe(false);
  });

  it("shows presets where the linked account has available families", () => {
    expect(
      shouldShowPresetProviderForActiveOAuth(
        BUILTIN_MODEL_PROVIDER_IDS.bigmodelStartPlan,
        "zai",
        true,
        ["zai", "bigmodel"],
      ),
    ).toBe(true);
  });

  it("keeps the previous fallback when a signed-in account has no family domain yet", () => {
    expect(
      shouldShowPresetProviderForActiveOAuth(BUILTIN_MODEL_PROVIDER_IDS.zaiStartPlan, null, true),
    ).toBe(true);
  });
});