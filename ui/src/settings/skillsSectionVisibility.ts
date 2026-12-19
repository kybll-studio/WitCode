import type { SkillsCapability } from "@witcode/shared";

/**
 * 技能页“当前阶段用户级技能仅支持桌面端”提示的展示条件。
 *
 * capability 为 null 表示目标尚未完成首次读取；loading / 投影未对齐表示当前列表仍属于
 * 旧目标或仍在加载。这些阶段 capability 的缺失只代表“未知”，不能当成“不可用”，
 * 否则切换设置分区或首屏时会先闪出桌面端限制提示再消失。
 */
export function shouldShowSkillsUserScopeDesktopOnlyNotice({
  rpcReady,
  capability,
  loading,
  projectionMatchesTarget,
}: {
  rpcReady: boolean;
  capability: SkillsCapability | null;
  loading: boolean;
  projectionMatchesTarget: boolean;
}): boolean {
  if (!rpcReady || loading || !projectionMatchesTarget) {
    return false;
  }
  if (capability === null) {
    return false;
  }
  return !capability.userScopeAvailable;
}
