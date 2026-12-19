import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import type { ToolCallRow } from "@witcode/shared/witcode-protocol-v4";
import { WitCodeIntlProvider } from "@/i18n/IntlProvider.js";
import { toolCallRowToLegacyNode } from "@/v4/toolCallRowAdapter.js";
import { buildNodeReplDisplayModel } from "@/lib/nodeReplToolDisplay.js";
import {
  FriendlyCodeBlock,
  NodeReplToolCallBlock,
} from "@/ToolCallBlocks/renderers/node-repl.js";
import { ExecuteToolCallBlock } from "@/ToolCallBlocks/renderers/execute.js";
import type { ToolCallBlockRenderContext } from "@/ToolCallBlocks/shared.js";
import { TooltipProvider } from "@/components/ui/tooltip.js";

function makeRow(overrides: Partial<ToolCallRow> & Record<string, unknown>): ToolCallRow {
  return {
    assistantResponseId: "msg_1",
    createdAt: 1797561545194,
    createdAtSeq: 445,
    entityId: "call_1",
    inputText: "",
    kind: "toolCall",
    rowId: 15,
    startedAt: 1797561547160,
    status: "success",
    toolCallId: "call_1",
    toolName: "Bash",
    turnId: "turn_1",
    ...overrides,
  } as unknown as ToolCallRow;
}

const realJsRow = makeRow({
  entityId: "call_1a3b88f46035f400902fd029__rk16__r79r1Xp5xm-Lil4t",
  toolCallId: "call_1a3b88f46035f400902fd029__rk16__r79r1Xp5xm-Lil4t",
  toolName: "js",
  rowId: 16,
  input: {
    code: "const fs = await importModule('fs');\nconsole.log('fs ok:', typeof fs.writeFileSync);\ntry { const zlib = await importModule('zlib'); console.log('zlib ok:', typeof zlib.deflateSync); } catch(e) { console.log('zlib fail', e.message); }\nconsole.log('cwd', process.cwd ? process.cwd() : 'n/a');",
    title: "检查 REPL 的文件与 zlib 能力",
  },
  inputText:
    "{\"code\":\"const fs = await importModule('fs');\\nconsole.log('fs ok:', typeof fs.writeFileSync);\",\"title\":\"检查 REPL 的文件与 zlib 能力\"}",
  output: {
    text: "fs ok: function\nzlib ok: function\ncwd C:\\Users\\demo\\.witcode\\workspace\\draft-e030ba0f\n",
  },
});

const realBashSpawnErrorRow = makeRow({
  entityId: "call_1677f9983224ec029b7192f6__rk16__C-KIatjc8n-TTPa0",
  toolCallId: "call_1677f9983224ec029b7192f6__rk16__C-KIatjc8n-TTPa0",
  toolName: "Bash",
  input: {
    command:
      "python3 -c \"import PIL; print('PIL', PIL.__version__)\" 2>&1; which ffmpeg convert 2>&1",
    description: "Check Python PIL, ffmpeg and ImageMagick availability",
  },
  output: { text: "Failed to start shell `bash`: program not found" },
});

function renderBlock(
  Block: typeof NodeReplToolCallBlock | typeof ExecuteToolCallBlock,
  row: ToolCallRow,
  context: Partial<ToolCallBlockRenderContext> = {},
) {
  const renderContext = {
    toolCallNode: toolCallRowToLegacyNode(row),
    isRunning: false,
    canToggle: true,
    forceOpen: true,
    showIcon: true,
    isOfficeMode: false,
    workspacePath: "C:\\workspace",
    ...context,
  } as unknown as ToolCallBlockRenderContext;
  return renderToStaticMarkup(
    createElement(WitCodeIntlProvider, {
      initialLocale: "zh-CN",
      children: createElement(TooltipProvider, {
        children: createElement(Block, renderContext),
      }),
    }),
  );
}

describe("v4 tool card feedback rendering", () => {
  it("maps the real js tool row into full code and result text", () => {
    const node = toolCallRowToLegacyNode(realJsRow);
    expect(node.toolCall.input).toMatchObject({
      title: "检查 REPL 的文件与 zlib 能力",
    });
    expect(node.toolCall.output).toContain("fs ok: function");
    const model = buildNodeReplDisplayModel(node.toolCall);
    expect(model.userTitle).toBe("检查 REPL 的文件与 zlib 能力");
    expect(model.code).toContain("importModule('fs')");
    expect(model.resultText).toBe(
      "fs ok: function\nzlib ok: function\ncwd C:\\Users\\demo\\.witcode\\workspace\\draft-e030ba0f\n",
    );
  });

  it("renders js result and execution details as CSP-safe plain text", () => {
    const markup = renderBlock(NodeReplToolCallBlock, realJsRow);
    expect(markup).toContain("检查 REPL 的文件与 zlib 能力");
    expect(markup).toContain("结果");
    expect(markup).toContain("fs ok: function");
    expect(markup).toContain("zlib ok: function");
    expect(markup).toContain("查看执行细节");
    // 桌面端 CSP 未允许 wasm-unsafe-eval，结果区不能依赖 @pierre/diffs / shiki-wasm。
    expect(markup).not.toContain("diffs-container");
  });

  it("renders the execution-detail code panel as plain text without WASM highlighting", () => {
    const code = "const fs = await importModule('fs');\nconsole.log('fs ok:', typeof fs.writeFileSync);";
    const markup = renderToStaticMarkup(
      createElement(FriendlyCodeBlock, {
        code,
        copyLabel: "复制执行内容",
        eagerLayout: true,
        label: "执行内容",
      }),
    );
    expect(markup).toContain("执行内容");
    expect(markup).toContain("const fs = await importModule");
    expect(markup).toContain('data-testid="node-repl-code-text"');
    expect(markup).not.toContain("diffs-container");
  });

  it("shows explicit empty-result feedback for js calls without output", () => {
    const emptyJsRow = makeRow({
      toolName: "js",
      toolCallId: "call-js-empty",
      input: { code: "1 + 1", title: "空结果检查" },
      output: { text: "" },
    });
    const markup = renderBlock(NodeReplToolCallBlock, emptyJsRow);
    expect(markup).toContain("空结果检查");
    expect(markup).toContain("没有可展示的结果。");
    expect(markup).toContain("查看执行细节");
  });

  it("shows explicit empty-result feedback when js call has neither output nor code", () => {
    const bareJsRow = makeRow({
      toolName: "js",
      toolCallId: "call-js-bare",
      input: {},
    });
    const markup = renderBlock(NodeReplToolCallBlock, bareJsRow);
    expect(markup).toContain("没有可展示的结果。");
  });

  it("renders Bash command, description and real shell error output", () => {
    const markup = renderBlock(ExecuteToolCallBlock, realBashSpawnErrorRow);
    expect(markup).toContain("Check Python PIL, ffmpeg and ImageMagick availability");
    expect(markup).toContain("python3 -c");
    expect(markup).toContain("Failed to start shell `bash`: program not found");
  });

  it("renders stdout, stderr and the non-zero exit code status line", () => {
    const failingRow = makeRow({
      toolCallId: "call-bash-exit-2",
      input: { command: "echo PY_OK; echo ERR_LINE >&2; exit 2", description: "退出码检查" },
      output: { text: "PY_OK\nERR_LINE\n<exit_code>2</exit_code>" },
    });
    const markup = renderBlock(ExecuteToolCallBlock, failingRow);
    expect(markup).toContain("PY_OK");
    expect(markup).toContain("ERR_LINE");
    expect(markup).toContain("退出码 2");
    expect(markup).toContain('data-testid="execute-exit-code"');
    // 机器标记只用于状态行，不应作为原始文本泄漏到输出区。
    expect(markup).not.toContain("&lt;exit_code&gt;");
    expect(markup).not.toContain("<exit_code>");
  });

  it("renders an explicit status line for marker-only failures", () => {
    const timeoutRow = makeRow({
      toolCallId: "call-bash-timeout",
      input: { command: "sleep 30" },
      output: { text: "<status>timed_out</status>" },
    });
    const markup = renderBlock(ExecuteToolCallBlock, timeoutRow);
    expect(markup).toContain("超时");
    expect(markup).not.toContain("<status>");
    expect(markup).not.toContain("没有输出。");
  });

  it("shows localized no-output feedback for empty Bash output and executor placeholder", () => {
    const emptyRow = makeRow({
      toolCallId: "call-bash-empty",
      input: { command: "true" },
      output: { text: "" },
    });
    const emptyMarkup = renderBlock(ExecuteToolCallBlock, emptyRow);
    expect(emptyMarkup).toContain("没有输出。");

    const placeholderRow = makeRow({
      toolCallId: "call-bash-placeholder",
      input: { command: "true" },
      output: { text: "(Bash completed with no output)" },
    });
    const placeholderMarkup = renderBlock(ExecuteToolCallBlock, placeholderRow);
    expect(placeholderMarkup).toContain("没有输出。");
    expect(placeholderMarkup).not.toContain("completed with no output");
  });

  it("renders head/tail long output with a truncation notice", () => {
    const longRow = makeRow({
      toolCallId: "call-bash-long",
      input: { command: "seq 1 50000" },
      output: {
        text: "FIRST_OUTPUT_LINE\n…\nLAST_OUTPUT_LINE",
        truncated: { totalBytes: 160_000, ref: "tool-output/call-bash-long" },
      },
    });
    const markup = renderBlock(ExecuteToolCallBlock, longRow);
    expect(markup).toContain("FIRST_OUTPUT_LINE");
    expect(markup).toContain("LAST_OUTPUT_LINE");
    expect(markup).toContain("后续内容已省略。");
    expect(markup).toContain('data-testid="execute-output-truncated"');
  });

  it("keeps real stdout visible when a failed row also carries a generic error", () => {
    const failedRow = makeRow({
      toolCallId: "call-bash-failed",
      status: "error",
      input: { command: "cat missing.txt" },
      output: { text: "cat: missing.txt: No such file or directory" },
      error: { code: "fault.toolFailed", message: "Tool execution failed." },
    });
    const markup = renderBlock(ExecuteToolCallBlock, failedRow);
    expect(markup).toContain("cat: missing.txt: No such file or directory");
  });
});
