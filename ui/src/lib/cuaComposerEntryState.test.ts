import { describe, expect, it } from "vitest";
import {
  resolveCuaComposerEntryView,
  type CuaComposerEntryInputs,
} from "./cuaComposerEntryState.js";

function windowsInputs(overrides: Partial<CuaComposerEntryInputs> = {}): CuaComposerEntryInputs {
  return {
    macLocalDesktop: false,
    windowsLocalDesktop: true,
    hiddenBySettings: false,
    permissionServiceAvailable: false,
    pluginEnabled: true,
    pluginToggling: false,
    pluginError: false,
    permissionStatus: null,
    sessionBusy: false,
    ...overrides,
  };
}

describe("resolveCuaComposerEntryView", () => {
  it("shows a clickable ready entry on local Windows when Computer Use is enabled and not hidden", () => {
    const view = resolveCuaComposerEntryView(windowsInputs());
    expect(view).toEqual({
      visible: true,
      uiState: "ready",
      tone: "subtle",
      spinning: false,
      tooltipMessageId: "chat.toolbar.computerUse.tooltip.ready",
      clickAction: "open-settings",
      interactionDisabled: false,
    });
  });

  it("hides the entry when Computer Use is disabled, hidden by settings, or unsupported by the platform", () => {
    expect(resolveCuaComposerEntryView(windowsInputs({ pluginEnabled: false }))).toEqual({
      visible: false,
    });
    expect(resolveCuaComposerEntryView(windowsInputs({ hiddenBySettings: true }))).toEqual({
      visible: false,
    });
    expect(
      resolveCuaComposerEntryView(
        windowsInputs({ macLocalDesktop: false, windowsLocalDesktop: false }),
      ),
    ).toEqual({ visible: false });
  });

  it("keeps the toggling spinner visible while the plugin switches on from disabled", () => {
    const view = resolveCuaComposerEntryView(
      windowsInputs({ pluginEnabled: false, pluginToggling: true }),
    );
    expect(view).toMatchObject({
      visible: true,
      uiState: "starting",
      spinning: true,
      clickAction: "open-settings",
    });
  });

  it("requires the permission service only for macOS local desktop", () => {
    expect(
      resolveCuaComposerEntryView(
        windowsInputs({ macLocalDesktop: true, windowsLocalDesktop: false }),
      ),
    ).toEqual({ visible: false });
    const macView = resolveCuaComposerEntryView(
      windowsInputs({
        macLocalDesktop: true,
        windowsLocalDesktop: false,
        permissionServiceAvailable: true,
      }),
    );
    expect(macView).toMatchObject({
      visible: true,
      uiState: "idle",
      clickAction: "open-settings",
      interactionDisabled: false,
    });
  });

  it("keeps the entry clickable during a busy session", () => {
    const view = resolveCuaComposerEntryView(windowsInputs({ sessionBusy: true }));
    expect(view).toMatchObject({
      visible: true,
      uiState: "ready",
      clickAction: "open-settings",
      interactionDisabled: false,
    });
  });
});
