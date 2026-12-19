import { describe, expect, it, vi } from "vitest";
import {
  canExportPptxToPdf,
  classifyPptxPdfExportResult,
} from "@/components/ui/pptx-preview-viewer.js";

describe("pptx-preview-viewer PDF export capability probe", () => {
  it("requires callable printPageToPdf and saveFile methods", () => {
    const platform = {
      printPageToPdf: vi.fn(),
      saveFile: vi.fn(),
    };
    expect(canExportPptxToPdf(platform)).toBe(true);
    expect(canExportPptxToPdf({ printPageToPdf: vi.fn() })).toBe(false);
    expect(canExportPptxToPdf({ saveFile: vi.fn() })).toBe(false);
    expect(canExportPptxToPdf(platform)).toBe(true);
  });

  it("hides the export entry when methods are missing or not functions", () => {
    expect(canExportPptxToPdf(null)).toBe(false);
    expect(canExportPptxToPdf(undefined)).toBe(false);
    expect(canExportPptxToPdf({})).toBe(false);
    expect(canExportPptxToPdf({ printPageToPdf: true, saveFile: true })).toBe(false);
    expect(canExportPptxToPdf({ printPageToPdf: undefined, saveFile: vi.fn() })).toBe(false);
  });
});

describe("pptx-preview-viewer PDF export result classification", () => {
  it("keeps the success path for real print output", () => {
    const data = new ArrayBuffer(5);
    expect(classifyPptxPdfExportResult({ success: true, data })).toEqual({ kind: "ok", data });
    // A success without bytes is still a failure, never fabricated success.
    expect(classifyPptxPdfExportResult({ success: true })).toEqual({
      kind: "failed",
      error: "print_failed",
    });
  });

  it("rejects empty, non-ArrayBuffer and non-byte truthy payloads", () => {
    expect(classifyPptxPdfExportResult({ success: true, data: new ArrayBuffer(0) })).toEqual({
      kind: "failed",
      error: "print_failed",
    });
    expect(classifyPptxPdfExportResult({ success: true, data: "pdf" })).toEqual({
      kind: "failed",
      error: "print_failed",
    });
    expect(classifyPptxPdfExportResult({ success: true, data: { byteLength: 10 } })).toEqual({
      kind: "failed",
      error: "print_failed",
    });
    expect(classifyPptxPdfExportResult({ success: true, data: new Uint8Array(5) })).toEqual({
      kind: "failed",
      error: "print_failed",
    });
  });

  it("maps print_unsupported to the explicit unsupported outcome", () => {
    expect(
      classifyPptxPdfExportResult({ success: false, error: "print_unsupported" }),
    ).toEqual({ kind: "unsupported" });
  });

  it("keeps other print errors as failures", () => {
    expect(
      classifyPptxPdfExportResult({ success: false, error: "print_in_progress" }),
    ).toEqual({ kind: "failed", error: "print_in_progress" });
    expect(classifyPptxPdfExportResult({ success: false })).toEqual({
      kind: "failed",
      error: "print_failed",
    });
    expect(classifyPptxPdfExportResult(null)).toEqual({
      kind: "failed",
      error: "print_failed",
    });
  });
});
