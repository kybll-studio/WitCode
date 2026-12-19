import { describe, expect, it, vi } from "vitest";
import type { IPlatformService } from "@witcode/shared";
import {
  formatLocalizedAppMessage,
  isLocalFileUrl,
  isSignedLocalPreviewUrl,
  localHtmlPreviewFailureMessageId,
  resolveSignedLocalHtmlPreview,
} from "@/browser-use/localHtmlPreviewSigning.js";

const SIGNED_URL =
  "witcode-html://1790000000.abcd1234.abcd1234/C:%5Cwork%5Cdemo/pelican%20bike.html";
const FILE_URL = "file:///C:/work/demo/pelican%20bike.html";

function platformWithSign(
  signBrowserPreviewUrl: NonNullable<IPlatformService["signBrowserPreviewUrl"]>,
): Pick<IPlatformService, "signBrowserPreviewUrl"> {
  return { signBrowserPreviewUrl };
}

describe("localHtmlPreviewSigning", () => {
  it("detects only file: URLs as local files to sign", () => {
    expect(isLocalFileUrl(FILE_URL)).toBe(true);
    expect(isLocalFileUrl("FILE:///C:/work/a.html")).toBe(true);
    expect(isLocalFileUrl("https://example.test/a.html")).toBe(false);
    expect(isLocalFileUrl(SIGNED_URL)).toBe(false);
    expect(isLocalFileUrl("about:blank")).toBe(false);
    expect(isLocalFileUrl("  ")).toBe(false);
  });

  it("accepts only witcode-html:// signed preview URLs", () => {
    expect(isSignedLocalPreviewUrl(SIGNED_URL)).toBe(true);
    expect(isSignedLocalPreviewUrl(FILE_URL)).toBe(false);
    expect(isSignedLocalPreviewUrl("https://example.test/")).toBe(false);
    expect(isSignedLocalPreviewUrl("witcode-html:///no-host/index.html")).toBe(false);
    expect(isSignedLocalPreviewUrl("witcode-html://abc.def.ghi/")).toBe(false);
    expect(isSignedLocalPreviewUrl("not a url")).toBe(false);
  });

  it("signs a local HTML file through main and returns the witcode-html URL", async () => {
    const sign = vi.fn(async () => ({ success: true, url: SIGNED_URL }));
    const result = await resolveSignedLocalHtmlPreview({
      platform: platformWithSign(sign),
      workspaceRoot: "C:\\work\\demo",
      fileUrl: FILE_URL,
    });
    expect(result).toEqual({ ok: true, url: SIGNED_URL });
    expect(sign).toHaveBeenCalledWith({
      workspaceRoot: "C:\\work\\demo",
      filePath: FILE_URL,
    });
  });

  it("never accepts a non-preview URL returned by the bridge", async () => {
    const result = await resolveSignedLocalHtmlPreview({
      platform: platformWithSign(async () => ({ success: true, url: FILE_URL })),
      workspaceRoot: "C:\\work\\demo",
      fileUrl: FILE_URL,
    });
    expect(result.ok).toBe(false);
    if (result.ok) throw new Error("expected failure");
    expect(result.code).toBe("invalid_signed_url");
    expect(result.messageId).toBe("chat.previewCards.localHtmlPreview.unavailable");
  });

  it("maps main refusal codes to clear localized messages", async () => {
    const outside = await resolveSignedLocalHtmlPreview({
      platform: platformWithSign(async () => ({ success: false, code: "outside_workspace" })),
      workspaceRoot: "C:\\work\\demo",
      fileUrl: FILE_URL,
    });
    expect(outside).toEqual({
      ok: false,
      code: "outside_workspace",
      messageId: "chat.previewCards.localHtmlPreview.outsideWorkspace",
    });

    const unsafe = await resolveSignedLocalHtmlPreview({
      platform: platformWithSign(async () => ({ success: false, code: "workspace_root_unsafe" })),
      workspaceRoot: "C:\\",
      fileUrl: FILE_URL,
    });
    expect(unsafe).toMatchObject({
      ok: false,
      code: "workspace_root_unsafe",
      messageId: "chat.previewCards.localHtmlPreview.workspaceUnsupported",
    });

    const missing = await resolveSignedLocalHtmlPreview({
      platform: platformWithSign(async () => ({ success: false, code: "target_not_found" })),
      workspaceRoot: "C:\\work\\demo",
      fileUrl: FILE_URL,
    });
    expect(missing).toMatchObject({
      ok: false,
      messageId: "chat.previewCards.localHtmlPreview.fileNotFound",
    });

    const notHtml = await resolveSignedLocalHtmlPreview({
      platform: platformWithSign(async () => ({ success: false, code: "not_html" })),
      workspaceRoot: "C:\\work\\demo",
      fileUrl: FILE_URL,
    });
    expect(notHtml).toMatchObject({
      ok: false,
      messageId: "chat.previewCards.localHtmlPreview.notHtml",
    });
  });

  it("fails closed when signing is unavailable, the root is missing, or the bridge throws", async () => {
    const unavailable = await resolveSignedLocalHtmlPreview({
      platform: {},
      workspaceRoot: "C:\\work\\demo",
      fileUrl: FILE_URL,
    });
    expect(unavailable).toEqual({
      ok: false,
      code: "signing_unavailable",
      messageId: "chat.previewCards.localHtmlPreview.unavailable",
    });

    const noRoot = await resolveSignedLocalHtmlPreview({
      platform: platformWithSign(async () => ({ success: true, url: SIGNED_URL })),
      workspaceRoot: "   ",
      fileUrl: FILE_URL,
    });
    expect(noRoot).toEqual({
      ok: false,
      code: "workspace_unavailable",
      messageId: "chat.previewCards.localHtmlPreview.workspaceUnsupported",
    });

    const thrown = await resolveSignedLocalHtmlPreview({
      platform: platformWithSign(async () => {
        throw new Error("ipc rejected");
      }),
      workspaceRoot: "C:\\work\\demo",
      fileUrl: FILE_URL,
    });
    expect(thrown).toEqual({
      ok: false,
      code: "signing_failed",
      messageId: "chat.previewCards.localHtmlPreview.unavailable",
    });
  });

  it("maps every Rust refusal code and formats localized toast copy", () => {
    expect(localHtmlPreviewFailureMessageId("outside_workspace")).toBe(
      "chat.previewCards.localHtmlPreview.outsideWorkspace",
    );
    expect(localHtmlPreviewFailureMessageId("invalid_workspace_root")).toBe(
      "chat.previewCards.localHtmlPreview.workspaceUnsupported",
    );
    expect(localHtmlPreviewFailureMessageId("target_not_absolute")).toBe(
      "chat.previewCards.localHtmlPreview.fileNotFound",
    );
    expect(localHtmlPreviewFailureMessageId("remote_workspace")).toBe(
      "chat.previewCards.localHtmlPreview.remoteWorkspace",
    );
    expect(localHtmlPreviewFailureMessageId("signing_unavailable")).toBe(
      "chat.previewCards.localHtmlPreview.unavailable",
    );
    expect(localHtmlPreviewFailureMessageId("something-new")).toBe(
      "chat.previewCards.localHtmlPreview.unavailable",
    );

    expect(
      formatLocalizedAppMessage("chat.previewCards.localHtmlPreview.outsideWorkspace", "zh-CN"),
    ).toContain("不在当前工作区");
    expect(
      formatLocalizedAppMessage("chat.previewCards.localHtmlPreview.outsideWorkspace", "en-US"),
    ).toContain("outside the current workspace");
    expect(formatLocalizedAppMessage("missing.message.id", "zh-CN")).toBe("missing.message.id");
  });
});
