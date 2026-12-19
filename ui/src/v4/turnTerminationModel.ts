import type { TurnHeaderRow } from "@witcode/shared/witcode-protocol-v4";

/**
 * 本轮终止提示的分类。
 *
 * `completedInterrupted`（用户主动停止）和正常完成不产生提示；只有投影
 * 把本轮判成 `failed` 时才展示，避免把用户操作说成错误。
 */
export type TurnTerminationKind = "maxTurns" | "maxBudget" | "maxToolCalls" | "failed";

export interface TurnTerminationNoticeModel {
  kind: TurnTerminationKind;
  messageId: string;
  /** `error_max_turns` 的实际轮数；缺失时退回不带计数的文案。 */
  count?: number;
}

export type TurnTerminationHeader = Pick<
  TurnHeaderRow,
  "state" | "resultType" | "historyRoundCount"
>;

/**
 * 把权威 turnHeader 映射成轮尾提示；返回 `null` 表示不显示。
 *
 * 纯函数，供渲染与单元测试共用，不依赖 React / i18n 运行时。
 */
export function resolveTurnTerminationNotice(
  header: TurnTerminationHeader | undefined | null,
): TurnTerminationNoticeModel | null {
  if (!header || header.state !== "failed") return null;

  switch (header.resultType) {
    case "error_max_turns":
      return header.historyRoundCount !== undefined
        ? {
            kind: "maxTurns",
            messageId: "chat.turnTermination.maxTurns",
            count: header.historyRoundCount,
          }
        : { kind: "maxTurns", messageId: "chat.turnTermination.maxTurnsUnknown" };
    case "error_max_budget":
      return { kind: "maxBudget", messageId: "chat.turnTermination.maxBudget" };
    case "error_max_tool_calls":
      return { kind: "maxToolCalls", messageId: "chat.turnTermination.maxToolCalls" };
    default:
      return { kind: "failed", messageId: "chat.turnTermination.failed" };
  }
}