import type { CSSProperties } from "react";

/** 主对话内容列（消息与输入框 dock）的默认最大宽度。 */
export const DEFAULT_CONVERSATION_CONTENT_WIDTH_PX = 880;
export const MIN_CONVERSATION_CONTENT_WIDTH_PX = 600;
export const MAX_CONVERSATION_CONTENT_WIDTH_PX = 1280;
export const CONVERSATION_CONTENT_WIDTH_STEP_PX = 20;
export const CONVERSATION_CONTENT_WIDTH_STORAGE_KEY =
  "witcode-conversation-content-width-px";
/** 由偏好写入根节点与时间线根节点，内容列通过 max-width 继承实现实时调整。 */
export const CONVERSATION_CONTENT_WIDTH_CSS_VARIABLE = "--conversation-content-width";

const CONVERSATION_CONTENT_WIDTH_CLASS_NAME = "w-full";

/**
 * 草稿居中态、首条消息与后续消息共用的水平框架：桌面端 16px/48px gutter，
 * 宽屏（>=800px）恒定预留问题导航 rail 的 48px 轨道，不随 query 数量或面板显隐切换。
 */
export const CONVERSATION_STABLE_CONTENT_FRAME_CLASS_NAME =
  "v4-conversation-inset @min-[800px]/conversation:mx-6 @min-[800px]/conversation:[--conversation-inset:48px]";

/** 表格增强滚动左边界与恒定 rail 轨道保持一致，避免第二条消息出现时滚动范围跳动。 */
export const CONVERSATION_TABLE_LEFT_INSET_CLASS_NAME =
  "@min-[800px]/conversation:[--markdown-table-layout-left-inset:48px]";

export function normalizeConversationContentWidthPx(value: unknown): number {
  const numeric =
    typeof value === "number"
      ? value
      : typeof value === "string" && value.trim() !== ""
        ? Number(value)
        : Number.NaN;
  if (!Number.isFinite(numeric)) {
    return DEFAULT_CONVERSATION_CONTENT_WIDTH_PX;
  }

  const clamped = Math.min(
    MAX_CONVERSATION_CONTENT_WIDTH_PX,
    Math.max(MIN_CONVERSATION_CONTENT_WIDTH_PX, numeric),
  );
  const stepped =
    Math.round(
      (clamped - MIN_CONVERSATION_CONTENT_WIDTH_PX) / CONVERSATION_CONTENT_WIDTH_STEP_PX,
    ) *
      CONVERSATION_CONTENT_WIDTH_STEP_PX +
    MIN_CONVERSATION_CONTENT_WIDTH_PX;
  return Math.min(
    MAX_CONVERSATION_CONTENT_WIDTH_PX,
    Math.max(MIN_CONVERSATION_CONTENT_WIDTH_PX, Math.round(stepped)),
  );
}

/**
 * 草稿居中态与已有消息态共用同一内容列宽度规则。
 * 宽度只由 `--conversation-content-width` 与容器可用宽度决定，不再按
 * `renderUnitCount` 在 `max-w-2xl` / `max-w-6xl` 之间切换，避免首条顶满、后续缩窄。
 */
export function getConversationContentWidthClassName(_params?: {
  centeredEmptyLayout?: boolean;
}): string {
  return CONVERSATION_CONTENT_WIDTH_CLASS_NAME;
}

/** 内容列最大宽度的内联样式；CSS 变量变化时无需重挂载即可实时收缩/放宽。 */
export function getConversationContentColumnStyle(): CSSProperties {
  return {
    maxWidth: `var(${CONVERSATION_CONTENT_WIDTH_CSS_VARIABLE}, ${DEFAULT_CONVERSATION_CONTENT_WIDTH_PX}px)`,
  };
}

export interface ConversationContentColumnAttributes {
  className: string;
  style: CSSProperties;
}

export function getConversationContentColumnAttributes(params?: {
  centeredEmptyLayout?: boolean;
}): ConversationContentColumnAttributes {
  return {
    className: getConversationContentWidthClassName(params),
    style: getConversationContentColumnStyle(),
  };
}

/** 写入时间线根节点的局部变量，确保多 pane 与跨窗口偏好变化都同步生效。 */
export function getConversationContentWidthRootStyle(widthPx: number): CSSProperties {
  return {
    [CONVERSATION_CONTENT_WIDTH_CSS_VARIABLE]: `${normalizeConversationContentWidthPx(widthPx)}px`,
  } as CSSProperties;
}
