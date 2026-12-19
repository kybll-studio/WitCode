import { describe, expect, it } from "vitest";
import { filterSkillsForProvider, resolveSkillSourceType } from "@/lib/skillSourceFilter.js";

describe("resolveSkillSourceType", () => {
  it("识别用户级与项目级 .witcode 技能", () => {
    expect(resolveSkillSourceType("/home/demo/.witcode/skills/review/SKILL.md")).toBe("glm");
    expect(resolveSkillSourceType("C:\\Users\\demo\\.witcode\\skills\\review\\SKILL.md")).toBe("glm");
    // 项目级技能同样落在 `.witcode/skills` 布局。
    expect(resolveSkillSourceType("C:\\work\\proj\\.witcode\\skills\\review\\SKILL.md")).toBe("glm");
  });

  it("只识别 CLI plugin cache 布局", () => {
    expect(resolveSkillSourceType("/home/demo/.witcode/cli/plugins/cache/foo/SKILL.md")).toBe("glm");
    expect(resolveSkillSourceType("/home/demo/legacy-cli/plugins/cache/foo/SKILL.md")).toBe(
      "unknown",
    );
  });

  it("普通工作区路径不识别", () => {
    expect(resolveSkillSourceType("/home/demo/project/skills/review/SKILL.md")).toBe("unknown");
  });
});

describe("filterSkillsForProvider", () => {
  it("保留插件技能与用户级技能", () => {
    const skills = [
      { id: "plugin:foo", path: "/tmp/foo", scope: "plugin" },
      { id: "plain", path: "/home/demo/.witcode/skills/review/SKILL.md" },
      { id: "plain", path: "/home/demo/project/README.md" },
    ];
    expect(filterSkillsForProvider(skills, "glm")).toEqual([skills[0], skills[1]]);
  });
});