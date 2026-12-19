/**
 * 输入框底部用量状态条的本地显示偏好。
 *
 * 这里只放纯函数和常量：store、状态条与设置页共用同一套校验/默认值，
 * 避免损坏的 localStorage 值让状态条消失或出现不可控的显示项。
 */

export type UsageStatusBarItemKey = "speed" | "context" | "session" | "errors" | "today";

export interface UsageStatusBarDisplay {
  /** 速度 · 首字 · 缓存 */
  speed: boolean;
  /** 上下文占用 */
  context: boolean;
  /** 会话累计 */
  session: boolean;
  /** 会话错误 */
  errors: boolean;
  /** 今日合计 */
  today: boolean;
}

export type UsageStatusBarLanguage = "auto" | "zh" | "en";

export const USAGE_STATUS_BAR_ITEM_KEYS: readonly UsageStatusBarItemKey[] = [
  "speed",
  "context",
  "session",
  "errors",
  "today",
];

export const DEFAULT_USAGE_STATUS_BAR_DISPLAY: UsageStatusBarDisplay = {
  speed: true,
  context: true,
  session: true,
  errors: true,
  today: true,
};

export const DEFAULT_USAGE_STATUS_BAR_LANGUAGE: UsageStatusBarLanguage = "auto";

export const USAGE_STATUS_BAR_DISPLAY_STORAGE_KEY = "witcode-usage-status-bar-display";
export const USAGE_STATUS_BAR_CONTEXT_WINDOW_STORAGE_KEY = "witcode-usage-status-bar-context-window";
export const USAGE_STATUS_BAR_LANGUAGE_STORAGE_KEY = "witcode-usage-status-bar-language";

export const USAGE_STATUS_BAR_CONTEXT_WINDOW_MIN = 1000;
export const USAGE_STATUS_BAR_CONTEXT_WINDOW_MAX = 100_000_000;

export function normalizeUsageStatusBarDisplay(value: unknown): UsageStatusBarDisplay {
  if (!value || typeof value !== "object" || Array.isArray(value)) {
    return { ...DEFAULT_USAGE_STATUS_BAR_DISPLAY };
  }
  const record = value as Record<string, unknown>;
  const next: UsageStatusBarDisplay = { ...DEFAULT_USAGE_STATUS_BAR_DISPLAY };
  for (const key of USAGE_STATUS_BAR_ITEM_KEYS) {
    if (typeof record[key] === "boolean") {
      next[key] = record[key] as boolean;
    }
  }
  return next;
}

export function parseUsageStatusBarDisplay(raw: string | null | undefined): UsageStatusBarDisplay {
  if (!raw) return { ...DEFAULT_USAGE_STATUS_BAR_DISPLAY };
  try {
    return normalizeUsageStatusBarDisplay(JSON.parse(raw) as unknown);
  } catch {
    return { ...DEFAULT_USAGE_STATUS_BAR_DISPLAY };
  }
}

export function toggleUsageStatusBarDisplay(
  display: UsageStatusBarDisplay,
  key: UsageStatusBarItemKey,
  visible: boolean,
): UsageStatusBarDisplay {
  return { ...normalizeUsageStatusBarDisplay(display), [key]: visible };
}

export function hasVisibleUsageStatusBarItem(display: UsageStatusBarDisplay): boolean {
  return USAGE_STATUS_BAR_ITEM_KEYS.some((key) => display[key]);
}

/** 合法的上下文窗口覆盖值：正整数且在合理区间内；其余（含空）视为自动。 */
export function normalizeUsageStatusBarContextWindow(value: unknown): number | null {
  if (typeof value !== "number" || !Number.isFinite(value)) return null;
  const rounded = Math.round(value);
  if (rounded < USAGE_STATUS_BAR_CONTEXT_WINDOW_MIN || rounded > USAGE_STATUS_BAR_CONTEXT_WINDOW_MAX) {
    return null;
  }
  return rounded;
}

export function parseUsageStatusBarContextWindow(raw: string | null | undefined): number | null {
  if (!raw) return null;
  const trimmed = raw.trim();
  if (!trimmed) return null;
  if (!/^\d+$/.test(trimmed)) return null;
  return normalizeUsageStatusBarContextWindow(Number(trimmed));
}

export function normalizeUsageStatusBarLanguage(value: unknown): UsageStatusBarLanguage {
  return value === "zh" || value === "en" || value === "auto" ? value : DEFAULT_USAGE_STATUS_BAR_LANGUAGE;
}

export function parseUsageStatusBarLanguage(raw: string | null | undefined): UsageStatusBarLanguage {
  return normalizeUsageStatusBarLanguage(raw);
}
