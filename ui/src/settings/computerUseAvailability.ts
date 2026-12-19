import type { RemoteTarget } from "@witcode/shared";
import { isRemoteWorkspaceIdentity } from "@witcode/shared";

export type ComputerUseAvailabilityKind =
  | "local-macos"
  | "local-windows"
  | "local-linux"
  | "remote-ssh"
  | "remote-wsl"
  | "remote-docker"
  | "remote-server"
  | "web";

export interface ComputerUseAvailability {
  kind: ComputerUseAvailabilityKind;
  supported: boolean;
}

export interface ComputerUseAvailabilityInput {
  isDesktop?: boolean;
  isMacDesktop?: boolean;
  isWindowsDesktop?: boolean;
  remoteSessionId?: string | null;
  remoteTarget?: RemoteTarget | null;
  workspaceIdentity?: string | null;
}

export function resolveComputerUseAvailability({
  isDesktop = false,
  isMacDesktop = false,
  isWindowsDesktop = false,
  remoteSessionId,
  remoteTarget,
  workspaceIdentity,
}: ComputerUseAvailabilityInput = {}): ComputerUseAvailability {
  const isRemote = Boolean(
    remoteSessionId ||
    remoteTarget ||
    (workspaceIdentity?.trim() && isRemoteWorkspaceIdentity(workspaceIdentity.trim())),
  );
  if (isRemote) {
    const remoteKind: ComputerUseAvailabilityKind =
      remoteTarget?.kind === "ssh"
        ? "remote-ssh"
        : remoteTarget?.kind === "wsl"
          ? "remote-wsl"
          : remoteTarget?.kind === "docker"
            ? "remote-docker"
            : "remote-server";
    return {
      kind: remoteKind,
      supported: false,
    };
  }
  if (!isDesktop) return { kind: "web", supported: false };
  if (isMacDesktop) return { kind: "local-macos", supported: true };
  if (isWindowsDesktop) return { kind: "local-windows", supported: true };
  return { kind: "local-linux", supported: false };
}

const COMPUTER_USE_SEARCH_TERMS = ["电脑控制", "computer use", "zcode-cua", "cua"];

export function matchesComputerUseSearch(query: string): boolean {
  const normalized = query.trim().toLocaleLowerCase();
  if (!normalized) return true;
  return COMPUTER_USE_SEARCH_TERMS.some((term) => term.includes(normalized));
}

export function isComputerUseRemoteOrLinux(availability: ComputerUseAvailability): boolean {
  return !availability.supported && availability.kind !== "web";
}

export type ComputerUseUnsupportedDescriptionId =
  | "settings.computerUse.unsupported.localDescription"
  | "settings.computerUse.unsupported.remoteDescription"
  | "settings.computerUse.unsupported.linuxDescription";

export interface ComputerUseSettingsPlan {
  /** 是否展示 zcode-cua 总开关与输入框常驻入口开关。 */
  showSettings: boolean;
  /** 是否展示 macOS TCC 权限行与授权按钮；仅本地 macOS 且宿主具备权限 onboarding 能力时为 true。 */
  showMacPermissionRows: boolean;
  /** 本地 macOS 工作区缺少权限 onboarding 能力时，展示“权限面板不可用”的本地说明。 */
  showLocalMacPermissionUnavailableNotice: boolean;
  /** showSettings 为 false 时不可用卡片的说明文案 id；否则为 null。 */
  unsupportedDescriptionId: ComputerUseUnsupportedDescriptionId | null;
}

export interface ComputerUseSettingsPlanInput {
  availability: ComputerUseAvailability;
  isLocalWorkspace: boolean;
  supportsLocalMacPermissionOnboarding: boolean;
}

/**
 * 解析 Computer Use 设置页的展示计划（M1）。
 *
 * 权限 onboarding 能力只决定 macOS 权限行/授权按钮是否可见，不再把本地 macOS/Windows
 * 工作区的插件总开关与输入框常驻入口整段隐藏；不可用说明按本地/远端/Linux 区分。
 */
export function resolveComputerUseSettingsPlan({
  availability,
  isLocalWorkspace,
  supportsLocalMacPermissionOnboarding,
}: ComputerUseSettingsPlanInput): ComputerUseSettingsPlan {
  if (!availability.supported) {
    return {
      showSettings: false,
      showMacPermissionRows: false,
      showLocalMacPermissionUnavailableNotice: false,
      unsupportedDescriptionId:
        availability.kind === "local-linux"
          ? "settings.computerUse.unsupported.linuxDescription"
          : "settings.computerUse.unsupported.remoteDescription",
    };
  }
  if (!isLocalWorkspace) {
    return {
      showSettings: false,
      showMacPermissionRows: false,
      showLocalMacPermissionUnavailableNotice: false,
      unsupportedDescriptionId: "settings.computerUse.unsupported.remoteDescription",
    };
  }
  if (availability.kind === "local-macos") {
    return {
      showSettings: true,
      showMacPermissionRows: supportsLocalMacPermissionOnboarding,
      showLocalMacPermissionUnavailableNotice: !supportsLocalMacPermissionOnboarding,
      unsupportedDescriptionId: null,
    };
  }
  if (availability.kind === "local-windows") {
    return {
      showSettings: true,
      showMacPermissionRows: false,
      showLocalMacPermissionUnavailableNotice: false,
      unsupportedDescriptionId: null,
    };
  }
  return {
    showSettings: false,
    showMacPermissionRows: false,
    showLocalMacPermissionUnavailableNotice: false,
    unsupportedDescriptionId: "settings.computerUse.unsupported.localDescription",
  };
}
