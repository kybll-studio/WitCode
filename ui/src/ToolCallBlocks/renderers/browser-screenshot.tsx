import { ImageIcon } from "lucide-react";
import { ToolLayout } from "@/ToolCallBlocks/ToolLayout.js";
import { readToolResultDisplay } from "@/ToolCallBlocks/toolResultDisplay.js";
import type { ToolCallBlockRenderContext } from "@/ToolCallBlocks/shared.js";

const BROWSER_SCREENSHOT_ICON = <ImageIcon className="size-4 shrink-0 text-foreground-subtle" />;
const MAX_DISPLAY_BASE64_CHARS = 1_572_864;
const BROWSER_SCREENSHOT_BASE64 =
  /^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$/u;

/** 浏览器截图原始数据只在渲染线程的 data URL 中出现，不回写模型文本或协议。 */
function toLocalDataUrl(imageBase64: string): string | undefined {
  if (
    !imageBase64 ||
    imageBase64.length > MAX_DISPLAY_BASE64_CHARS ||
    !BROWSER_SCREENSHOT_BASE64.test(imageBase64)
  ) {
    return undefined;
  }
  return `data:image/png;base64,${imageBase64}`;
}

export function resolveBrowserScreenshotDataUrl(raw: unknown): string | undefined {
  // readToolResultDisplay 逐 kind 校验，空/非法/超限载荷都会退化成文本回退。
  const display = readToolResultDisplay(raw);
  return display?.kind === "browser_screenshot"
    ? toLocalDataUrl(display.imageBase64)
    : undefined;
}

export function BrowserScreenshotToolCallBlock(context: ToolCallBlockRenderContext) {
  const { toolCall } = context.toolCallNode;
  const src = resolveBrowserScreenshotDataUrl(toolCall.raw);
  const failed = toolCall.status === "failed";
  const renderContent = src
    ? () => (
        <div className="p-1" data-testid="browser-screenshot-inline">
          <img
            alt={toolCall.toolName}
            className="max-h-96 w-full rounded-lg border border-border object-contain"
            src={src}
          />
        </div>
      )
    : () => (
        <p className="p-3 text-ui-base whitespace-pre-wrap break-words text-foreground-subtle">
          {typeof toolCall.output === "string"
            ? toolCall.output
            : typeof toolCall.error === "string"
              ? toolCall.error
              : toolCall.toolName}
        </p>
      );

  return (
    <ToolLayout
      toolId={toolCall.toolId}
      icon={BROWSER_SCREENSHOT_ICON}
      showIcon={context.showIcon !== false}
      canToggle={context.canToggle ?? true}
      forceOpen={context.forceOpen ?? false}
      kindLabel={null}
      sourceLabel={context.sourceLabel}
      primaryText={
        <span className="font-normal text-foreground-subtle">{toolCall.toolName}</span>
      }
      autoOpen={Boolean(src)}
      statusLabel={failed ? toolCall.toolName : undefined}
      statusTooltip={failed && context.errorText ? context.errorText : undefined}
      showFailureStatus={failed}
      isRunning={context.isRunning}
      renderContent={renderContent}
    />
  );
}

export function isBrowserScreenshotToolCallName(toolName: string | undefined): boolean {
  return toolName === "browser_screenshot";
}
