type TaskNavigationVisibilityOptions = {
  // 桌面端左上角只保留侧栏开关等核心操作，任务历史前进/后退改由快捷键承担。
  isDesktop: boolean;
  // Web 远控窄屏左上角空间有限，按钮会与主操作拥挤重叠，沿用既有隐藏行为。
  simplifyHeaderForNarrowRemote: boolean;
};

export function shouldHideTaskNavigationButtons({
  isDesktop,
  simplifyHeaderForNarrowRemote,
}: TaskNavigationVisibilityOptions): boolean {
  return isDesktop || simplifyHeaderForNarrowRemote;
}