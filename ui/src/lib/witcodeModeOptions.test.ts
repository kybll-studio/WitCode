import { describe, expect, it } from "vitest";
import {
  WITCODE_AUTONOMOUS_MODE_ENABLED,
  getWitCodeAgentAvailableModes,
  getWitCodeAgentModeSelectOptions,
  normalizeAvailableWitCodeMode,
  type WitCodeConfigOption,
} from "@witcode/shared";
import {
  normalizeWitCodeSessionMode,
  resolveProviderModeIdFromConfigOptions,
} from "../../vendor/witcode/services/src/session/sessionModeOptions.js";
import { resolveProviderNativeModeIdFromSemantic } from "./planModeTool.js";
import { toWitCodeTaskMode } from "./witcodeSessionProjection.js";

const YOLO_ALIASES = [
  "yolo",
  "full-access",
  "full_access",
  "fullAccess",
  "agent-full-access",
  "agent_full_access",
  "bypassPermissions",
  "dontAsk",
  "full-auto",
] as const;

const modeConfigOptions: WitCodeConfigOption[] = [
  {
    id: "mode",
    name: "Mode",
    category: "mode",
    type: "select",
    currentValue: "build",
    options: [
      { value: "build", name: "Ask before changes" },
      { value: "plan", name: "Plan mode" },
      { value: "yolo", name: "Full access" },
    ],
  },
];

describe("collaboration mode aliases", () => {
  it("normalizes full-access aliases to yolo instead of silently degrading to build", () => {
    for (const alias of YOLO_ALIASES) {
      expect(normalizeWitCodeSessionMode(alias), alias).toBe("yolo");
      expect(toWitCodeTaskMode(alias), alias).toBe("yolo");
      expect(normalizeAvailableWitCodeMode(alias), alias).toBe("yolo");
      expect(
        resolveProviderModeIdFromConfigOptions({
          configOptions: modeConfigOptions,
          modeId: alias,
        }),
        alias,
      ).toBe("yolo");
      expect(
        resolveProviderNativeModeIdFromSemantic(modeConfigOptions, alias, "glm"),
        alias,
      ).toBe("yolo");
    }
  });

  it("keeps edit/plan/guarded/auto/build semantics consistent", () => {
    expect(toWitCodeTaskMode("edit")).toBe("edit");
    expect(toWitCodeTaskMode("plan")).toBe("plan");
    expect(toWitCodeTaskMode("read-only")).toBe("plan");
    expect(toWitCodeTaskMode("guarded")).toBe("guarded");
    expect(toWitCodeTaskMode("auto")).toBe("auto");
    for (const buildAlias of ["build", "default", "acceptEdits", "autoEdit"]) {
      expect(toWitCodeTaskMode(buildAlias), buildAlias).toBe("build");
    }
    expect(toWitCodeTaskMode("unknown-mode")).toBeUndefined();
    expect(normalizeWitCodeSessionMode("unknown-mode")).toBeUndefined();
  });
});

describe("autonomous mode visibility", () => {
  it("hides the guarded entry by default while preserving legacy value normalization", () => {
    expect(WITCODE_AUTONOMOUS_MODE_ENABLED).toBe(false);
    const availableIds = getWitCodeAgentAvailableModes().map((mode) => mode.id);
    expect(availableIds).toEqual(["build", "plan", "yolo"]);
    const selectValues = getWitCodeAgentModeSelectOptions().map((option) =>
      String(option.value),
    );
    expect(selectValues).toEqual(["build", "plan", "yolo"]);
    expect(normalizeAvailableWitCodeMode("guarded")).toBe("guarded");
    expect(normalizeWitCodeSessionMode("guarded")).toBe("guarded");
  });
});
