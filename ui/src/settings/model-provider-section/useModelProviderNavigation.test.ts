import { describe, expect, it } from "vitest";
import { BUILTIN_MODEL_PROVIDER_IDS } from "@witcode/shared";
import { buildModelProviderNavigationGroups } from "./useModelProviderNavigation.js";

const intl = {
  formatMessage: (descriptor: { id: string }) => descriptor.id,
} as never;

describe("buildModelProviderNavigationGroups", () => {
  it("keeps only the preset and custom provider groups without plan entries", () => {
    const groups = buildModelProviderNavigationGroups({
      presetProviders: [
        {
          id: BUILTIN_MODEL_PROVIDER_IDS.zaiStartPlan,
          displayName: "Z.ai",
          provider: null,
        },
        {
          id: BUILTIN_MODEL_PROVIDER_IDS.bigmodelStartPlan,
          displayName: "BigModel",
          provider: null,
        },
      ],
      customProviders: [],
      modelProviders: [],
      intl,
    });

    expect(groups.map((group) => group.id)).toEqual(["preset", "custom"]);
    expect(groups[0]?.title).toBe("settings.modelProvider.presetTitle");

    const items = groups.flatMap((group) => group.items);
    expect(items.map((item) => item.type)).toEqual(["preset", "preset"]);
    expect(items.some((item) => "label" in item && item.label === "Start Plan")).toBe(false);
    expect(
      groups.some((group) =>
        group.items.some(
          (item) =>
            item.type === "codingPlan" ||
            item.type === "teamPlan" ||
            item.type === "codingPlanLoading",
        ),
      ),
    ).toBe(false);
  });
});