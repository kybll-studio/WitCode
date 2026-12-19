import { describe, expect, it } from "vitest";
import { resolveBrowserScreenshotDataUrl } from "@/ToolCallBlocks/renderers/browser-screenshot.js";
import { toolCallRowToLegacyNode } from "@/v4/toolCallRowAdapter.js";
import type { ToolCallRow } from "@witcode/shared/witcode-protocol-v4";

const validBase64 = "QUJDRA==";

function rowWithDisplay(display: unknown): ToolCallRow {
  return {
    rowId: 1,
    turnId: "turn-1",
    createdAt: 1,
    createdAtSeq: 1,
    kind: "toolCall",
    assistantResponseId: "msg-1",
    toolCallId: "shot-1",
    toolName: "browser_screenshot",
    status: "success",
    inputText: "{}",
    input: {},
    cuaApp: undefined,
    output: {
      text: "[Attached image/png]",
      display: display as never,
      truncated: undefined,
    },
    display: undefined,
    error: undefined,
    progress: undefined,
    outputPreview: undefined,
    approvalInteractionId: undefined,
    backgrounded: undefined,
    workId: undefined,
    startedAt: undefined,
    endedAt: undefined,
  };
}

describe("browser screenshot tool card", () => {
  it("adapts a V4 tool call row into a local-only image data URL", () => {
    const node = toolCallRowToLegacyNode(
      rowWithDisplay({
        kind: "browser_screenshot",
        imageBase64: validBase64,
        mimeType: "image/png",
      }),
    );
    const raw = node.toolCall.raw as { display?: unknown } | undefined;
    expect(raw?.display).toEqual({
      kind: "browser_screenshot",
      imageBase64: validBase64,
      mimeType: "image/png",
    });
    expect(resolveBrowserScreenshotDataUrl(node.toolCall.raw)).toBe(
      `data:image/png;base64,${validBase64}`,
    );
  });

  it("falls back to text when the payload is empty, malformed or over budget", () => {
    const invalid = [
      { kind: "browser_screenshot", imageBase64: "", mimeType: "image/png" },
      { kind: "browser_screenshot", imageBase64: "not!base64", mimeType: "image/png" },
      { kind: "browser_screenshot", imageBase64: "QUJDRA=", mimeType: "image/png" },
      { kind: "browser_screenshot", imageBase64: validBase64, mimeType: "image/jpeg" },
      {
        kind: "browser_screenshot",
        imageBase64: "A".repeat(1_572_868),
        mimeType: "image/png",
      },
    ];
    for (const display of invalid) {
      const node = toolCallRowToLegacyNode(rowWithDisplay(display));
      expect(resolveBrowserScreenshotDataUrl(node.toolCall.raw)).toBeUndefined();
      expect(node.toolCall.output).toBe("[Attached image/png]");
    }
  });
});
