import { useEffect, useMemo, useRef, useState } from "react";
import type { ConversationSnapshot } from "@witcode/shared/witcode-protocol-v4";
import { useOptionalServices } from "@/hooks/useServices.js";
import { getWorkspaceState } from "@/store/witcodeSessionStoreSelectors.js";
import { useWitCodeSessionStore } from "@/store/witcodeSessionStore.js";
import {
  buildUsageStatusBarModel,
  collectLatestTurnHeader,
  type UsageStatusBarModel,
  type UsageStatusBarSessionTotals,
  type UsageStatusBarTaskUsageResultLike,
  type UsageStatusBarTodayInput,
} from "@/v4/usage/usageStatusBarModel.js";
import { logger } from "@/logger.js";

export interface UseLiveTokenUsageParams {
  snapshot: ConversationSnapshot | null;
  sessionId?: string | null;
  workspacePath: string;
  workspaceIdentity?: string;
  /** 今日用量快照（getAppUsageSnapshot("today")）；缺省时今日项回退到 todayTokens。 */
  today?: UsageStatusBarTodayInput | null;
  /** 设置里的手动上下文窗口覆盖值；null/未设置 = 自动。 */
  contextWindowOverride?: number | null;
}

export interface UseLiveTokenUsageResult {
  model: UsageStatusBarModel;
  /** 会话累计/错误数读取失败或尚在途时为 null；模型会回退到快照累计值。 */
  sessionTotals: UsageStatusBarSessionTotals | null;
  /** 会话用量信号变化（每轮开始/每个模型请求完成/轮次结束/新错误）时变化；供今日合计刷新。 */
  completionKey: string;
  /** 当前会话最近一次成功读取的完整用量结果（含 details）；读取失败保持上一次结果。 */
  taskTokenUsage: UsageStatusBarTaskUsageResultLike | null;
}

function buildUsageSignal(snapshot: ConversationSnapshot | null, latestTurn: ReturnType<typeof collectLatestTurnHeader>): string {
  const cumulative = snapshot?.usage?.cumulative;
  const context = snapshot?.usage?.contextWindow;
  return [
    latestTurn?.turnId ?? "",
    latestTurn?.state ?? "",
    latestTurn?.outputTokens ?? "",
    latestTurn?.endedAt ?? "",
    cumulative?.inputTokens ?? "",
    cumulative?.outputTokens ?? "",
    cumulative?.cacheReadTokens ?? "",
    cumulative?.cacheWriteTokens ?? "",
    context?.usedTokens ?? "",
    context?.maxTokens ?? "",
    snapshot?.control.lastError?.message ?? "",
  ].join("|");
}

/**
 * 合并快照与 task 用量服务，产出状态条模型。
 *
 * 请求节奏：session 切换时读一次 getTaskTokenUsage；每个模型请求完成（快照累计用量 /
 * 本轮的 outputTokens 变化）、轮次状态变化或出现新错误时再读一次。空闲时不轮询、不新增
 * 定时请求。旧会话的迟到响应按 sessionKey + 请求序号丢弃，不会串到当前会话。
 */
export function useLiveTokenUsage({
  snapshot,
  sessionId,
  workspacePath,
  workspaceIdentity,
  today,
  contextWindowOverride,
}: UseLiveTokenUsageParams): UseLiveTokenUsageResult {
  const services = useOptionalServices();
  const taskUsage = useWitCodeSessionStore((state) => {
    if (!sessionId) return null;
    const workspace = getWorkspaceState(state, workspacePath, workspaceIdentity);
    return workspace.taskRuntimeByTaskId[sessionId]?.usage ?? null;
  });

  const rows = snapshot?.rows?.window;
  const latestTurn = useMemo(() => collectLatestTurnHeader(rows), [rows]);
  const sessionKey = `${sessionId ?? ""}\0${workspacePath}\0${workspaceIdentity ?? ""}`;
  const usageSignal = buildUsageSignal(snapshot, latestTurn);
  const completionKey = latestTurn ? usageSignal : "";

  // 完整结果按会话 key 归属；切换会话时旧结果即使尚未清空也不会被新会话读到。
  const [usageState, setUsageState] = useState<{
    sessionKey: string;
    result: UsageStatusBarTaskUsageResultLike;
  } | null>(null);
  const currentResult = usageState?.sessionKey === sessionKey ? usageState.result : null;
  const requestSeqRef = useRef(0);
  const fetchedRef = useRef<{ sessionKey: string; signal: string }>({
    sessionKey: "",
    signal: "",
  });

  useEffect(() => {
    if (!sessionId || !workspacePath) return;
    const taskService = services?.witcodeTaskService;
    if (!taskService) return;

    const previous = fetchedRef.current;
    const sessionChanged = previous.sessionKey !== sessionKey;
    const signalChanged = previous.signal !== usageSignal;
    if (!sessionChanged && !signalChanged) return;
    // 记录已取信号，避免同一会话相同状态重复请求；失败后信号再变化仍会重试。
    fetchedRef.current = { sessionKey, signal: usageSignal };

    const requestSeq = requestSeqRef.current + 1;
    requestSeqRef.current = requestSeq;
    let cancelled = false;

    void taskService
      .getTaskTokenUsage({
        taskId: sessionId,
        workspacePath,
        workspaceIdentity,
      })
      .then((result) => {
        if (cancelled || requestSeqRef.current !== requestSeq) return;
        setUsageState({ sessionKey, result });
      })
      .catch((error: unknown) => {
        if (cancelled || requestSeqRef.current !== requestSeq) return;
        // 读取失败只影响状态条明细精度，不能阻断输入框或状态条其余字段；
        // 同一会话保留上一次成功结果。
        logger.warn("[UsageStatusBar] 读取会话 token 用量失败", {
          sessionId,
          error: error instanceof Error ? error.message : String(error),
        });
      });

    return () => {
      cancelled = true;
    };
  }, [sessionKey, sessionId, usageSignal, workspacePath, workspaceIdentity, services]);

  const sessionTotals = useMemo<UsageStatusBarSessionTotals | null>(() => {
    if (!currentResult) return null;
    return {
      totalTokens: currentResult.totalTokens ?? 0,
      modelErrorCount: currentResult.modelErrorCount ?? 0,
      inputTokens: currentResult.inputTokens,
      outputTokens: currentResult.outputTokens,
      cacheReadTokens: currentResult.cacheReadTokens,
    };
  }, [currentResult]);

  const model = useMemo(
    () =>
      buildUsageStatusBarModel({
        rows,
        usage: snapshot?.usage,
        taskUsage,
        taskTokenUsage: currentResult,
        sessionTotals,
        today,
        contextWindowOverride,
        lastError: snapshot?.control.lastError?.message ?? null,
      }),
    [
      rows,
      snapshot?.usage,
      snapshot?.control.lastError?.message,
      taskUsage,
      currentResult,
      sessionTotals,
      today,
      contextWindowOverride,
    ],
  );

  return { model, sessionTotals, completionKey, taskTokenUsage: currentResult };
}
