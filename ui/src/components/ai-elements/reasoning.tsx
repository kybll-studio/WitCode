/*
 * Derived from vercel/ai-elements (packages/elements/src/reasoning.tsx).
 * Copyright 2023 Vercel, Inc. Licensed under Apache-2.0.
 * Modified by WitCode: local integration, formatting and adaptations.
 * See THIRD-PARTY-NOTICES.md in the repository root for license and provenance.
 */
"use client";

import { SummaryPreviewContext } from "@/v4/conversationRowContext.js";

import { useControllableState } from "@radix-ui/react-use-controllable-state";
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "../ui/collapsible.js";
import { cn } from "../lib/utils.js";
import { TID_CHAT_REASONING_CONTENT, TID_CHAT_REASONING_TRIGGER } from "@witcode/shared/test-ids";
import { BrainIcon, ChevronRightIcon } from "lucide-react";
import { useWitCodeIntl } from "@/i18n/IntlProvider.js";
import type { ComponentProps, CSSProperties, ReactNode } from "react";
import { useBottomFollowingScroll } from "@/mentions/components/scrollMask.js";
import {
  createContext,
  memo,
  useCallback,
  useContext,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";

interface ReasoningContextValue {
  isStreaming: boolean;
  isOpen: boolean;
  shouldRenderContent: boolean;
  setIsOpen: (open: boolean) => void;
  duration: number | undefined;
}

const ReasoningContext = createContext<ReasoningContextValue | null>(null);

export const useReasoning = () => {
  const context = useContext(ReasoningContext);
  if (!context) {
    throw new Error("Reasoning components must be used within Reasoning");
  }
  return context;
};

export type ReasoningProps = ComponentProps<typeof Collapsible> & {
  isStreaming?: boolean;
  autoCollapseKey?: string | number | null;
  open?: boolean;
  defaultOpen?: boolean;
  onOpenChange?: (open: boolean) => void;
  duration?: number;
};

const MS_IN_S = 1000;
const REASONING_CONTENT_COLLAPSE_UNMOUNT_DELAY_MS = 300;

export function shouldAutoCollapseReasoning({
  autoCollapseKey,
  previousAutoCollapseKey,
  userInteracted,
}: {
  autoCollapseKey: string | number | null | undefined;
  previousAutoCollapseKey: string | number | null | undefined;
  userInteracted: boolean;
}) {
  return autoCollapseKey != null && autoCollapseKey !== previousAutoCollapseKey && !userInteracted;
}

export const Reasoning = memo(
  ({
    className,
    isStreaming = false,
    autoCollapseKey = null,
    open,
    defaultOpen = false,
    onOpenChange,
    duration: durationProp,
    children,
    ...props
  }: ReasoningProps) => {
    const preview = useContext(SummaryPreviewContext);
    const isOpenControlled = preview || open !== undefined;
    const [isOpen, setIsOpen] = useControllableState<boolean>({
      defaultProp: defaultOpen,
      onChange: onOpenChange,
      prop: preview ? false : open,
    });
    const [duration, setDuration] = useControllableState<number | undefined>({
      defaultProp: undefined,
      prop: durationProp,
    });

    const startTimeRef = useRef<number | null>(null);
    const contentUnmountDelayRef = useRef<number | null>(null);
    const userInteractedRef = useRef(false);
    const previousAutoCollapseKeyRef = useRef<string | number | null>(null);
    const [shouldRenderContent, setShouldRenderContent] = useState(() => isOpen);
    const handleOpenChange = useCallback(
      (nextOpen: boolean) => {
        userInteractedRef.current = true;
        if (nextOpen) {
          setShouldRenderContent(true);
        }
        setIsOpen(nextOpen);
      },
      [setIsOpen],
    );

    useEffect(() => {
      if (!isStreaming) {
        if (startTimeRef.current !== null) {
          setDuration(Math.ceil((Date.now() - startTimeRef.current) / MS_IN_S));
        }
        startTimeRef.current = null;
        return;
      }

      if (startTimeRef.current === null) {
        startTimeRef.current = Date.now();
      }

      // 收起态展示流式摘要，不需要为了隐藏的耗时每秒触发整块 reasoning 重渲染；
      // 展开时再按同一个开始时间补算并持续更新时间。
      if (!isOpen) {
        return;
      }

      const updateDuration = () => {
        if (startTimeRef.current === null) {
          return;
        }
        setDuration(Math.max(1, Math.ceil((Date.now() - startTimeRef.current) / MS_IN_S)));
      };

      updateDuration();
      const durationTimer = window.setInterval(updateDuration, MS_IN_S);
      return () => window.clearInterval(durationTimer);
    }, [isOpen, isStreaming, setDuration]);

    useEffect(() => {
      const previousAutoCollapseKey = previousAutoCollapseKeyRef.current;
      previousAutoCollapseKeyRef.current = autoCollapseKey;

      if (isOpenControlled) {
        return;
      }

      // 输出边界是结束收起的补充信号；用户手动操作后，自动规则不能覆盖选择。
      if (
        shouldAutoCollapseReasoning({
          autoCollapseKey,
          previousAutoCollapseKey,
          userInteracted: userInteractedRef.current,
        })
      ) {
        setIsOpen(false);
      }
    }, [autoCollapseKey, isOpenControlled, setIsOpen]);

    useEffect(() => {
      if (isOpen) {
        if (contentUnmountDelayRef.current !== null) {
          window.clearTimeout(contentUnmountDelayRef.current);
          contentUnmountDelayRef.current = null;
        }
        setShouldRenderContent(true);
        return;
      }

      if (!shouldRenderContent) {
        return;
      }

      // 思考内容收起时不能立刻卸载 children。Radix 的高度动画需要
      // closed 阶段仍能读到真实内容高度；先让 300ms 收起动画跑完，再卸载重 DOM。
      contentUnmountDelayRef.current = window.setTimeout(() => {
        setShouldRenderContent(false);
        contentUnmountDelayRef.current = null;
      }, REASONING_CONTENT_COLLAPSE_UNMOUNT_DELAY_MS);

      return () => {
        if (contentUnmountDelayRef.current !== null) {
          window.clearTimeout(contentUnmountDelayRef.current);
          contentUnmountDelayRef.current = null;
        }
      };
    }, [isOpen, shouldRenderContent]);

    useEffect(() => {
      return () => {
        if (contentUnmountDelayRef.current !== null) {
          window.clearTimeout(contentUnmountDelayRef.current);
        }
      };
    }, []);

    const contextValue = useMemo(
      () => ({ duration, isOpen, isStreaming, setIsOpen, shouldRenderContent }),
      [duration, isOpen, isStreaming, setIsOpen, shouldRenderContent],
    );

    return (
      <ReasoningContext.Provider value={contextValue}>
        <Collapsible
          // 分组预览把思考块放进 flex 摘要，默认 min-width:auto 会撑开视口，令溢出测量失效。
          className={cn("not-prose min-w-0 flex flex-col", className)}
          onOpenChange={handleOpenChange}
          open={isOpen}
          {...props}
        >
          {children}
        </Collapsible>
      </ReasoningContext.Provider>
    );
  },
);

export type ReasoningTriggerProps = ComponentProps<typeof CollapsibleTrigger> & {
  getThinkingMessage?: (isStreaming: boolean, duration?: number) => ReactNode;
  streamingText?: string;
};

export function isReasoningSummaryOverflowing({
  clientWidth,
  scrollWidth,
}: Pick<HTMLElement, "clientWidth" | "scrollWidth">) {
  // clientWidth 为 0 表示视口尚未完成布局/处于隐藏态，此时“溢出”没有可滚动距离，
  // 不能据 scrollWidth 触发遮罩或写入非零 scrollLeft（否则可见首帧会先露出空白）。
  return clientWidth > 0 && scrollWidth > clientWidth + 1;
}

/**
 * 计算单行摘要的目标 scrollLeft。
 *
 * 不溢出时必须归 0：若沿用旧偏移（或写 scrollWidth），视口会先露出左侧空白，
 * 随后才被浏览器重排钳制回 0。溢出时对齐真正的最大滚动距离
 * maxScrollLeft = scrollWidth - clientWidth，而不是会越界的 scrollWidth。
 */
export function resolveReasoningSummaryScrollLeft({
  clientWidth,
  scrollWidth,
}: Pick<HTMLElement, "clientWidth" | "scrollWidth">): number {
  if (!isReasoningSummaryOverflowing({ clientWidth, scrollWidth })) {
    return 0;
  }
  return Math.max(0, scrollWidth - clientWidth);
}

export function scrollReasoningSummaryToEnd(
  viewport: Pick<HTMLElement, "clientWidth" | "scrollLeft" | "scrollWidth">,
) {
  viewport.scrollLeft = resolveReasoningSummaryScrollLeft(viewport);
}

export function resolveReasoningStreamingSummary(
  streamingText: string,
): { key: string; text: string } | null {
  const lines = streamingText.replace(/\r\n?/gu, "\n").split("\n");
  for (let index = lines.length - 1; index >= 0; index -= 1) {
    const text = lines[index]?.trim() ?? "";
    if (text.length > 0) {
      return { key: String(index), text };
    }
  }
  return null;
}

const REASONING_SUMMARY_MASK =
  "linear-gradient(to right, transparent 0, black 16px, black calc(100% - 16px), transparent 100%)";

export function getReasoningSummaryMaskStyle(isOverflowing: boolean): CSSProperties | undefined {
  if (!isOverflowing) {
    return undefined;
  }
  return {
    WebkitMaskImage: REASONING_SUMMARY_MASK,
    maskImage: REASONING_SUMMARY_MASK,
    WebkitMaskRepeat: "no-repeat",
    maskRepeat: "no-repeat",
    WebkitMaskSize: "100% 100%",
    maskSize: "100% 100%",
  };
}

export const ReasoningTrigger = memo(
  ({
    className,
    children,
    getThinkingMessage,
    streamingText = "",
    ...props
  }: ReasoningTriggerProps) => {
    const preview = useContext(SummaryPreviewContext);
    const { isStreaming, isOpen, duration } = useReasoning();
    const { intl } = useWitCodeIntl();
    const streamingSummary =
      isStreaming && !isOpen ? resolveReasoningStreamingSummary(streamingText) : null;
    const streamingSummaryRef = useRef<HTMLSpanElement | null>(null);
    const streamingSummaryTextRef = useRef<HTMLSpanElement | null>(null);
    const [isStreamingSummaryOverflowing, setIsStreamingSummaryOverflowing] = useState(false);
    const streamingSummaryText = streamingSummary?.text;

    useLayoutEffect(() => {
      const viewport = streamingSummaryRef.current;
      if (!viewport || !streamingSummaryText) {
        return;
      }

      let frame: number | null = null;
      const cancelScheduledScroll = () => {
        if (frame === null) {
          return;
        }
        if (typeof cancelAnimationFrame === "function") {
          cancelAnimationFrame(frame);
        }
        frame = null;
      };

      const syncSummaryOverflow = () => {
        const next = isReasoningSummaryOverflowing(viewport);
        // #185：连续同步更新时，函数 updater 即使返回旧值也可能留下待处理更新。
        // 溢出状态未变就不 dispatch；只有遮罩实际切换时才更新 React state。
        if (next !== isStreamingSummaryOverflowing) {
          setIsStreamingSummaryOverflowing(next);
        }
      };

      // 流式摘要超过可用宽度后，普通 overflow-hidden 会固定显示旧前缀，
      // 最新 token 被裁在右侧。文本变更走 layout effect：DOM 已提交、绘制尚未开始，
      // 读取 clientWidth/scrollWidth 会强制完成本次新文本布局，再按 resolve 出的
      // 精确偏移写入（不溢出归 0、溢出对齐 maxScrollLeft），避免沿用旧偏移露出左侧空白。
      const syncSummaryScrollNow = () => {
        syncSummaryOverflow();
        scrollReasoningSummaryToEnd(viewport);
      };

      // ResizeObserver 可能由容器/字体/内容尺寸变化触发；延后一帧合并连续通知，
      // 避免在尺寸回调里同步写 scrollLeft 触发重复布局循环。
      const scheduleSummaryScroll = () => {
        cancelScheduledScroll();
        if (typeof requestAnimationFrame !== "function") {
          syncSummaryScrollNow();
          return;
        }
        frame = requestAnimationFrame(() => {
          frame = null;
          syncSummaryScrollNow();
        });
      };

      syncSummaryScrollNow();
      if (typeof ResizeObserver === "undefined") {
        return cancelScheduledScroll;
      }
      const resizeObserver = new ResizeObserver(scheduleSummaryScroll);
      resizeObserver.observe(viewport);
      if (streamingSummaryTextRef.current) {
        resizeObserver.observe(streamingSummaryTextRef.current);
      }
      return () => {
        resizeObserver.disconnect();
        cancelScheduledScroll();
      };
    }, [streamingSummaryText, isStreamingSummaryOverflowing]);

    // 末尾思考完成后，未闭合的收起组头仍需扫光；保留真实完成文案和耗时。
    const thoughtLabelClassName = cn(
      "font-normal text-foreground-subtle",
      preview && "animated-gradient-text animated-gradient-text-foreground",
    );
    const thinkingMessage =
      getThinkingMessage?.(isStreaming, duration) ??
      (isStreaming && !isOpen ? (
        <span className="animated-gradient-text animated-gradient-text-foreground font-normal text-foreground-subtle">
          {intl.formatMessage({ id: "chat.reasoning.thinking" })}
        </span>
      ) : duration === undefined ? (
        <span className="inline-flex items-center gap-2">
          <span className={thoughtLabelClassName}>
            {intl.formatMessage({ id: "chat.reasoning.thought" })}
          </span>
          <span className="font-normal text-foreground-subtlest">
            {intl.formatMessage({ id: "chat.reasoning.durationFewSeconds" })}
          </span>
        </span>
      ) : (
        <span className="inline-flex items-center gap-2">
          <span className={thoughtLabelClassName}>
            {intl.formatMessage({ id: "chat.reasoning.thought" })}
          </span>
          <span className="font-normal text-foreground-subtlest">
            {intl.formatMessage(
              { id: "chat.reasoning.durationSeconds" },
              { seconds: String(duration) },
            )}
          </span>
        </span>
      ));

    const summaryClassName = cn(
      "summary-hover-text group/reasoning inline-flex max-w-full min-w-0 items-center gap-2 self-start text-ui-base transition-colors",
      className,
    );
    const summaryContent = (
      <>
        {children ?? (
          <>
            {/* thinking 会在长流式回复里持续存在，旋转 loader 会长期占用渲染资源；
            运行态保留文案扫光，图标固定为静态思考语义。 */}
            <BrainIcon
              data-summary-leading-icon
              className="size-4 shrink-0 text-foreground-subtle group-hover/reasoning:text-foreground"
            />
            {/* 右侧流式摘要是可伸缩内容；如果左侧标签也参与 flex shrink，
                长摘要会把思考状态标签挤成多行。固定语义标签宽度，只让摘要占剩余空间。 */}
            <span className="shrink-0 whitespace-nowrap" data-reasoning-label="true">
              {thinkingMessage}
            </span>
            {streamingSummary ? (
              <span
                ref={streamingSummaryRef}
                className="min-w-0 flex-1 overflow-hidden whitespace-nowrap text-foreground-subtlest"
                data-reasoning-streaming-mask={isStreamingSummaryOverflowing ? "both" : "none"}
                data-reasoning-streaming-line="true"
                style={getReasoningSummaryMaskStyle(isStreamingSummaryOverflowing)}
              >
                {/* 修复原因：思考摘要不走 QueuedSummaryContent 的滚动队列转场，只渲染唯一当前层。
                    1) 摘要是逐 token 增长的连续文本，不是离散事件；队列会在换行后最多滞后 800ms 才切到最新一行。
                    2) 队列的 AnimatePresence popLayout 依赖运行时注入 <style> 定位退出层；桌面端 Tauri 的
                       style CSP nonce 会拦截该 <style>，换行时旧层留在流内与当前层并排（残影/重叠），
                       选中文本时旧选区也会跟着淡出层残留。
                    静态单层更新不会产生旧层/退出透明度，选择与复制只命中当前文本；贴尾滚动与遮罩仍由上面的
                    useLayoutEffect 负责（QA-005）。 */}
                <span
                  ref={streamingSummaryTextRef}
                  className="inline-block min-w-max"
                  data-reasoning-streaming-text="true"
                >
                  {streamingSummary.text}
                </span>
              </span>
            ) : null}
            {!preview ? (
              <ChevronRightIcon
                data-summary-chevron
                className={cn(
                  "size-4 shrink-0 text-foreground-subtlest transition-opacity transition-transform",
                  isOpen
                    ? "rotate-90 opacity-100"
                    : "rotate-0 opacity-0 group-hover/reasoning:opacity-100",
                )}
              />
            ) : null}
          </>
        )}
      </>
    );
    if (preview) return <div className={summaryClassName}>{summaryContent}</div>;
    return (
      <CollapsibleTrigger
        data-testid={TID_CHAT_REASONING_TRIGGER}
        className={summaryClassName}
        {...props}
      >
        {summaryContent}
      </CollapsibleTrigger>
    );
  },
);

export type ReasoningContentProps = ComponentProps<typeof CollapsibleContent> & {
  children: string;
  variant?: "default" | "nested";
};

export const ReasoningContent = memo(
  ({ className, children, forceMount, variant = "default", ...props }: ReasoningContentProps) => {
    const { isOpen, shouldRenderContent } = useReasoning();
    const shouldRenderChildren = isOpen || shouldRenderContent || Boolean(forceMount);
    const {
      scrollRef,
      contentRef,
      onScroll: handleScroll,
      maskData: scrollMaskData,
      maskStyle: scrollMaskStyle,
    } = useBottomFollowingScroll(shouldRenderChildren, children);

    return (
      <CollapsibleContent
        data-reasoning-content="true"
        data-reasoning-content-variant={variant}
        data-testid={TID_CHAT_REASONING_CONTENT}
        forceMount={forceMount}
        className={className}
        {...props}
      >
        {shouldRenderChildren ? (
          <div className="pt-3">
            <div
              ref={scrollRef}
              className={cn(
                "max-h-60 space-y-2 overflow-auto text-ui-base text-foreground-subtlest",
                // CUA Group 已提供清晰的父级边界；子思考继续显示左导线与缩进会形成重复层级。
                variant === "default" && "ml-2 border-border border-l pl-3.5",
              )}
              data-reasoning-scroll-mask={scrollMaskData}
              onScroll={handleScroll}
              style={scrollMaskStyle}
            >
              {/* 思考块之前打开时把 Radix content 一起按需挂载并强制 forceMount，
                  content 首帧已经是 open 状态，高度动画来不及从 closed 状态过渡，看起来像突然展开。
                  这里和工具详情保持一致：CollapsibleContent 只负责 Presence/高度动画，重内容单独延迟卸载；
                  间距放在动画内容内部，避免 closed 动画结束时父级 gap/padding 被移除造成末帧跳动。
                  性能修复：thought 内容可能非常长且会流式追加，展开后如果继续走 MessageResponse/Streamdown，
                  每次 chunk 都会重跑 Markdown 解析和插件渲染，字数越多越卡；这里按纯文本展示并保留换行。 */}
              <div
                ref={contentRef}
                className="min-w-0 whitespace-pre-wrap break-words text-foreground-subtlest"
              >
                {children}
              </div>
            </div>
          </div>
        ) : null}
      </CollapsibleContent>
    );
  },
);

Reasoning.displayName = "Reasoning";
ReasoningTrigger.displayName = "ReasoningTrigger";
ReasoningContent.displayName = "ReasoningContent";
