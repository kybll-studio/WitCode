import { describe, expect, it, vi } from "vitest";
import type {
  CaptureBrowserGuestPageRequest,
  CaptureBrowserGuestPageResult,
  SaveFileRequest,
  SaveFileResult,
} from "@witcode/shared";
import {
  browserExportFileName,
  canExportBrowserPageKind,
  exportBrowserPage,
  type BrowserPageExportWebview,
} from "@/browser-use/browserPageExport.js";

function createWebview(overrides: Partial<BrowserPageExportWebview> = {}): BrowserPageExportWebview {
  return {
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
    getWebContentsId: vi.fn(() => 41),
    getTitle: vi.fn(() => "Demo"),
    ...overrides,
  };
}

describe("browserPageExport truthful capabilities", () => {
  it("requires printToPDF for PDF and a webContentsId for PNG", () => {
    const placeholder = createWebview();
    expect(canExportBrowserPageKind(placeholder, "pdf")).toBe(false);
    expect(canExportBrowserPageKind(placeholder, "png")).toBe(true);
    expect(canExportBrowserPageKind({ getWebContentsId: vi.fn() }, "pdf")).toBe(false);
    expect(
      canExportBrowserPageKind(
        { getWebContentsId: vi.fn(() => 1), printToPDF: vi.fn() },
        "pdf",
      ),
    ).toBe(true);
    expect(
      canExportBrowserPageKind(
        { getWebContentsId: undefined as never, printToPDF: vi.fn() },
        "png",
      ),
    ).toBe(false);
    expect(canExportBrowserPageKind(null, "pdf")).toBe(false);
  });

  it("fails PDF export honestly instead of calling a missing printToPDF", async () => {
    const saveFile = vi.fn(async (_request: SaveFileRequest): Promise<SaveFileResult> => ({
      success: true,
      path: "C:\\out\\demo.pdf",
    }));
    const result = await exportBrowserPage({
      captureGuestPage: vi.fn(),
      kind: "pdf",
      saveFile,
      webview: createWebview(),
    });
    expect(result).toEqual({ status: "failed", error: "print_unsupported" });
    expect(saveFile).not.toHaveBeenCalled();
  });

  it("exports PDF when printToPDF exists and saves the bytes", async () => {
    const pdfBytes = new Uint8Array([0x25, 0x50, 0x44, 0x46, 0x2d]);
    const printToPDF = vi.fn(async () => pdfBytes);
    const saveFile = vi.fn(async (_request: SaveFileRequest): Promise<SaveFileResult> => ({
      success: true,
      path: "C:\\out\\Demo.pdf",
    }));
    const result = await exportBrowserPage({
      captureGuestPage: undefined,
      kind: "pdf",
      saveFile,
      webview: createWebview({ printToPDF }),
    });
    expect(result).toEqual({ status: "saved", path: "C:\\out\\Demo.pdf" });
    expect(printToPDF).toHaveBeenCalledWith({
      printBackground: true,
      preferCSSPageSize: true,
    });
    expect(saveFile).toHaveBeenCalledTimes(1);
    const savedRequest = saveFile.mock.calls[0]?.[0];
    expect(savedRequest?.suggestedName).toBe("Demo.pdf");
    expect(savedRequest?.data).toBeInstanceOf(ArrayBuffer);
    expect(Array.from(new Uint8Array(savedRequest?.data as ArrayBuffer))).toEqual([
      0x25, 0x50, 0x44, 0x46, 0x2d,
    ]);
  });

  it("keeps PNG export working through the main-process capture path", async () => {
    const pngBytes = new Uint8Array([0x89, 0x50, 0x4e, 0x47]).buffer;
    const captureGuestPage = vi.fn(
      async (_request: CaptureBrowserGuestPageRequest): Promise<CaptureBrowserGuestPageResult> => ({
        success: true,
        data: pngBytes,
      }),
    );
    const saveFile = vi.fn(async (_request: SaveFileRequest): Promise<SaveFileResult> => ({
      success: true,
      path: "C:\\out\\Demo.png",
    }));
    const result = await exportBrowserPage({
      captureGuestPage,
      kind: "png",
      saveFile,
      webview: createWebview(),
    });
    expect(result).toEqual({ status: "saved", path: "C:\\out\\Demo.png" });
    expect(captureGuestPage).toHaveBeenCalledWith({ webContentsId: 41 });
    expect(saveFile.mock.calls[0]?.[0]?.suggestedName).toBe("Demo.png");
  });

  it("reports capture failures without claiming success", async () => {
    const captureGuestPage = vi.fn(async () => ({ success: false, error: "capture_failed" }));
    const saveFile = vi.fn(async () => ({ success: true, path: "C:\\out\\Demo.png" }));
    const result = await exportBrowserPage({
      captureGuestPage,
      kind: "png",
      saveFile,
      webview: createWebview(),
    });
    expect(result).toEqual({ status: "failed", error: "capture_failed" });
    expect(saveFile).not.toHaveBeenCalled();
    expect(browserExportFileName("  Demo  ", "png")).toBe("Demo.png");
  });
});
