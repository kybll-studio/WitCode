import type { IPlatformService } from "@witcode/shared";

// macOS 才具备 TCC 权限、授权引导和 Helper 状态轮询；Windows 本地桌面仅复用
// zcode-cua 插件总开关，不读取 TCC 或 Helper 状态。Linux、普通 Web 和手机远控不展示电脑控制设置。
// 因此权限弹窗、预检和 Helper 状态轮询都必须先判定本地是 macOS desktop。
// 用 navigator.userAgent 判定，并显式排除 iOS（iPhone/iPad 的 UA 含 Macintosh 子串）。
//
// 由模块级常量改为惰性函数。原常量在模块 import 时求值，导致按 UA 分支的单测
// 无法在同一进程内覆盖多平台（改 navigator.userAgent 对已求值的常量无效）。运行时行为等价——
// 真实环境里 UA 不会中途变化。
function isMacOsDesktopUserAgent(): boolean {
  return (
    typeof navigator !== "undefined" &&
    /Macintosh|Mac OS X/.test(navigator.userAgent) &&
    !/iPhone|iPad|iPod/.test(navigator.userAgent)
  );
}

function isWindowsDesktopUserAgent(): boolean {
  return typeof navigator !== "undefined" && /Windows/i.test(navigator.userAgent);
}

/**
 * CUA 权限能力门的平台入参。
 *
 * `cuaPermissionOnboardingSupported` 是 Tauri 平台的显式能力标记：本桌面壳在包括 macOS 在内的
 * 所有平台都没有实现 macOS TCC/Helper 权限面板，桥方法存在但诚实返回 `{ success: false }`，
 * 因此必须让探针返回 false（上游 Electron preload 不提供该字段，仍按方法存在判真）。
 */
export type MacCuaPermissionOnboardingPlatform = Pick<
  IPlatformService,
  "openCuaPermissionOnboarding"
> & {
  cuaPermissionOnboardingSupported?: boolean;
};

/**
 * 平台是否具备 macOS CUA 权限 onboarding 能力（不检查 UA）。
 *
 * onboarding 方法必须可调用，且宿主没有显式声明 `cuaPermissionOnboardingSupported === false`。
 * 上游 Electron preload 不提供该标记，按方法存在判真；Tauri 桌面壳显式置 false，即使桥方法
 * 存在（诚实返回失败）也不得视为可用。
 */
export function isCuaPermissionOnboardingCapabilityAvailable(
  platform: MacCuaPermissionOnboardingPlatform | null | undefined,
): boolean {
  if (typeof platform?.openCuaPermissionOnboarding !== "function") return false;
  return platform.cuaPermissionOnboardingSupported !== false;
}

/**
 * CUA 权限 UI 的真实平台能力门。
 *
 * 仅看 UA 会把 macOS Safari/Web 误判成 desktop，打开一个无法执行任何本机 IPC 的权限弹窗。
 * desktop preload 只在具备该能力时注入 onboarding 方法，因此 UA + capability 必须同时满足；
 * 若平台显式声明 `cuaPermissionOnboardingSupported === false`（Tauri 桌面壳），即使方法存在
 * 也不视为可用。
 */
export function supportsLocalMacCuaPermissionOnboarding(
  platform: MacCuaPermissionOnboardingPlatform | null | undefined,
): boolean {
  if (!isMacOsDesktopUserAgent()) return false;
  return isCuaPermissionOnboardingCapabilityAvailable(platform);
}

export interface LocalMacCuaWorkspaceGateInput {
  /** Host-provided desktop platform flag (e.g. `navigator.userAgent` in `ui/shell/main.tsx`). */
  isMacDesktop?: boolean;
  isWindowsDesktop?: boolean;
  isLocalWorkspace: boolean;
  platform: MacCuaPermissionOnboardingPlatform | null | undefined;
}

/**
 * 设置页“本机 macOS CUA 工作区”的有效能力门（权限行与授权引导入口）。
 *
 * 显式宿主标志不能绕过能力标记：即使宿主传入 `isMacDesktop=true`，只要
 * `cuaPermissionOnboardingSupported === false` 或 onboarding 方法缺失，也不得展示不可用的
 * mac CUA 权限引导入口/按钮。没有显式标志时回退到 UA + 能力探针；上游 Electron 无标记时
 * 仍按方法存在判真。
 */
export function supportsLocalMacCuaWorkspace({
  isMacDesktop,
  isWindowsDesktop = false,
  isLocalWorkspace,
  platform,
}: LocalMacCuaWorkspaceGateInput): boolean {
  if (isWindowsDesktop || !isLocalWorkspace) return false;
  if (!isCuaPermissionOnboardingCapabilityAvailable(platform)) return false;
  if (isMacDesktop === false) return false;
  if (isMacDesktop === true) return true;
  return isMacOsDesktopUserAgent();
}

/**
 * Windows 本地桌面的 CUA 能力门（与上面的 mac 门对称）。
 *
 * Windows 无 TCC，不读 Helper 权限，因此不能用 openCuaPermissionOnboarding 当 capability 判据；
 * 改用 executeDesktopCommand——它只在 desktop preload 注入，能把 Windows 上的普通浏览器排除掉。
 */
export function supportsLocalWindowsCuaEntry(
  platform: Pick<IPlatformService, "executeDesktopCommand"> | null | undefined,
): boolean {
  return isWindowsDesktopUserAgent() && typeof platform?.executeDesktopCommand === "function";
}
