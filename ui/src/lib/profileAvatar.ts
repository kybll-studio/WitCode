import type { IPlatformService, UserInfo } from "@witcode/shared";

/** 头像背景/前景色组合。 */
export interface ProfileAvatarColors {
  background: string;
  foreground: string;
}

export interface ResolvedProfileAvatar {
  initial: string;
  colors: ProfileAvatarColors;
}

/**
 * 本地用户 / 账号头像调色板。
 *
 * 每个组合都使用深饱和底色 + 白字：白字与底色对比度均 ≥ 4.5:1，
 * 同时底色在深色侧栏（#18181b）上也保持 ≥ 3:1 的图形对比度，
 * 因此浅色与深色主题下都能清晰辨认。
 */
export const PROFILE_AVATAR_PALETTE: readonly ProfileAvatarColors[] = [
  { background: "#2563EB", foreground: "#FFFFFF" },
  { background: "#7C3AED", foreground: "#FFFFFF" },
  { background: "#DB2777", foreground: "#FFFFFF" },
  { background: "#DC2626", foreground: "#FFFFFF" },
  { background: "#C2410C", foreground: "#FFFFFF" },
  { background: "#B45309", foreground: "#FFFFFF" },
  { background: "#15803D", foreground: "#FFFFFF" },
  { background: "#0F766E", foreground: "#FFFFFF" },
  { background: "#0E7490", foreground: "#FFFFFF" },
  { background: "#4D7C0F", foreground: "#FFFFFF" },
];

const MAX_COMPUTER_USERNAME_CHARS = 128;

/**
 * 清洗宿主用户名：去掉控制/格式字符，压缩空白并限制长度。
 * 非字符串、空值或仅含控制字符时返回空串。
 */
export function sanitizeComputerUsername(raw: unknown): string {
  if (typeof raw !== "string") {
    return "";
  }
  const cleaned = raw.replace(/\p{C}/gu, "").replace(/\s+/gu, " ").trim();
  if (!cleaned) {
    return "";
  }
  return Array.from(cleaned).slice(0, MAX_COMPUTER_USERNAME_CHARS).join("").trim();
}

/**
 * 取显示名/用户名的头像首字母：
 * 取首个字母或数字（英文转大写、中文取首字），标点/符号/空白/控制字符跳过；
 * 没有可用字符时返回 fallback。
 */
export function getProfileAvatarInitial(
  name: string | null | undefined,
  fallback = "?",
): string {
  const trimmed = typeof name === "string" ? name.trim() : "";
  if (!trimmed) {
    return fallback;
  }
  const characters = Array.from(trimmed);
  const chosen = characters.find((character) => /[\p{L}\p{N}]/u.test(character));
  if (!chosen) {
    return fallback;
  }
  const upper = chosen.toUpperCase();
  return Array.from(upper)[0] ?? chosen;
}

function hashProfileAvatarKey(value: string): number {
  let hash = 2166136261;
  for (const character of value) {
    hash ^= character.codePointAt(0) ?? 0;
    hash = Math.imul(hash, 16777619);
  }
  return hash >>> 0;
}

/**
 * 根据首字母确定性地选择调色板槽位：
 * - 同一用户名/首字母每次得到相同颜色；
 * - ASCII 字母使用互质步长 7，A–J 恰好覆盖全部 10 个颜色，其余字母循环复用；
 * - 中文、数字、符号等按首字符码点哈希分散。
 */
export function getProfileAvatarColorIndex(
  nameOrInitial: string | null | undefined,
  paletteLength = PROFILE_AVATAR_PALETTE.length,
): number {
  if (paletteLength <= 0) {
    return 0;
  }
  const initial = getProfileAvatarInitial(nameOrInitial, "");
  if (!initial) {
    return 0;
  }
  const codePoint = initial.codePointAt(0) ?? 0;
  if (/^[A-Z]$/.test(initial)) {
    return ((codePoint - 65) * 7) % paletteLength;
  }
  return hashProfileAvatarKey(initial) % paletteLength;
}

export function getProfileAvatarColors(
  nameOrInitial: string | null | undefined,
): ProfileAvatarColors {
  const index = getProfileAvatarColorIndex(nameOrInitial);
  return PROFILE_AVATAR_PALETTE[index] ?? PROFILE_AVATAR_PALETTE[0]!;
}

export function resolveProfileAvatar(
  name: string | null | undefined,
  fallback = "?",
): ResolvedProfileAvatar {
  const initial = getProfileAvatarInitial(name, fallback);
  return {
    initial,
    colors: getProfileAvatarColors(initial || fallback),
  };
}

export type SidebarProfileDisplay =
  | {
      kind: "account" | "local";
      badge: string;
      avatar: ResolvedProfileAvatar;
    }
  | { kind: "restoring"; badge: string }
  | { kind: "pending"; badge: "" }
  | { kind: "logged-out"; badge: string };

export interface ResolveSidebarProfileDisplayInput {
  user?: UserInfo | null;
  computerUsername?: string | null;
  usernameLoading?: boolean;
  loginHidden: boolean;
  authRestoring: boolean;
  loggedOutLabel: string;
}

/**
 * 解析侧栏左下角资料区的最终展示状态：
 * 1. 已登录：姓名优先 displayName，其次 username，回退 WitCode；
 * 2. 未登录且 OAuth 恢复中：保持原 loading 表现（spinner + 原未登录文案）；
 * 3. 未登录且隐藏登录入口：显示当前计算机用户名与彩色首字母，取用户名期间保持占位不闪文案；
 * 4. 恢复登录入口或平台不支持/取不到用户名：回退原有“本地使用 / 连接使用”文案。
 */
export function resolveSidebarProfileDisplay(
  input: ResolveSidebarProfileDisplayInput,
): SidebarProfileDisplay {
  const {
    user,
    computerUsername,
    usernameLoading = false,
    loginHidden,
    authRestoring,
    loggedOutLabel,
  } = input;

  if (user) {
    const displayName = user.displayName?.trim();
    const username = user.username?.trim();
    const badge = displayName || username || "WitCode";
    return { kind: "account", badge, avatar: resolveProfileAvatar(badge, "W") };
  }

  if (authRestoring) {
    return { kind: "restoring", badge: loggedOutLabel };
  }

  if (loginHidden) {
    const sanitized = sanitizeComputerUsername(computerUsername);
    if (sanitized) {
      return { kind: "local", badge: sanitized, avatar: resolveProfileAvatar(sanitized, "?") };
    }
    if (usernameLoading) {
      return { kind: "pending", badge: "" };
    }
  }

  return { kind: "logged-out", badge: loggedOutLabel };
}

let cachedComputerUsername: string | null = null;
let pendingComputerUsernameRequest: Promise<string | null> | null = null;

/** 读取已缓存的计算机用户名（同步；用于首屏初始值与多 footer 实例共享，避免闪烁）。 */
export function readCachedComputerUsername(): string | null {
  return cachedComputerUsername;
}

/** 仅用于测试：注入或清空计算机用户名缓存。 */
export function setCachedComputerUsernameForTest(value: string | null): void {
  const sanitized = sanitizeComputerUsername(value);
  cachedComputerUsername = sanitized || null;
  pendingComputerUsernameRequest = null;
}

/**
 * 通过平台能力解析当前计算机用户名，成功结果模块级缓存并合并并发请求。
 * 平台未实现该方法、返回空值或调用失败时返回 null，由调用方回退默认展示。
 */
export async function resolveComputerUsername(
  platform: Pick<IPlatformService, "getComputerUsername"> | null | undefined,
): Promise<string | null> {
  if (cachedComputerUsername) {
    return cachedComputerUsername;
  }
  if (pendingComputerUsernameRequest) {
    return pendingComputerUsernameRequest;
  }
  const getComputerUsername = platform?.getComputerUsername;
  if (typeof getComputerUsername !== "function") {
    return null;
  }
  const request = Promise.resolve()
    .then(() => getComputerUsername.call(platform))
    .then((raw) => {
      const username = sanitizeComputerUsername(raw);
      if (username) {
        cachedComputerUsername = username;
      }
      return username.length > 0 ? username : null;
    })
    .catch(() => null)
    .finally(() => {
      pendingComputerUsernameRequest = null;
    });
  pendingComputerUsernameRequest = request;
  return request;
}
