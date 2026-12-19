import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import type { IPlatformService } from "@witcode/shared";

vi.mock("@/ConfirmDialog.js", () => ({
  ConfirmDialogHost: () => null,
}));

import { UpdateStatusWindowRoot } from "@/UpdateStatusWindowRoot.js";

describe("UpdateStatusWindowRoot standalone window wiring", () => {
  it("wires the controller in window mode so idle/loading state renders instead of an empty self-closing window", () => {
    const onRequestClose = vi.fn();
    const platform = {} as unknown as IPlatformService;
    const markup = renderToStaticMarkup(
      createElement(UpdateStatusWindowRoot, {
        platform,
        initialLocale: "en-US",
        onRequestClose,
        overlay: createElement("div", { "data-testid": "platform-overlay" }),
      }),
    );

    expect(onRequestClose).not.toHaveBeenCalled();
    expect(markup).toContain('role="dialog"');
    expect(markup).toContain("Check for updates");
    expect(markup).toContain("Checking for updates...");
    expect(markup).toContain(">Close<");
    expect(markup).toContain('data-testid="platform-overlay"');
  });

  it("renders without an overlay prop", () => {
    const markup = renderToStaticMarkup(
      createElement(UpdateStatusWindowRoot, {
        platform: {} as unknown as IPlatformService,
        initialLocale: "zh-CN",
        onRequestClose: () => {},
      }),
    );

    expect(markup).toContain("检查更新");
    expect(markup).toContain("正在检查更新...");
    expect(markup).toContain("关闭");
  });
});
