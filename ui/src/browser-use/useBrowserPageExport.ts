import { useCallback, useRef, useState } from "react";
import {
  canExportBrowserPage,
  canExportBrowserPageKind,
  exportBrowserPage,
  type BrowserPageExportKind,
} from "@/browser-use/browserPageExport.js";
import { toast } from "@/components/ui/toast.js";
import { usePlatform } from "@/hooks/usePlatform.js";
import { useWitCodeIntl } from "@/i18n/IntlProvider.js";
import { logger } from "@/logger.js";

/**
 * Browser 工具栏「导出为 PNG / PDF」的接线：可用条件、同 tab 互斥与结果提示。
 * 导出本身见 browserPageExport.ts；不改变 guest viewport、预览缩放或滚动位置。
 */
export function useBrowserPageExport({
  currentUrl,
  isReady,
  webview,
}: {
  currentUrl: string;
  isReady: boolean;
  webview: ElectronWebviewTag | null;
}) {
  const platform = usePlatform();
  const { intl } = useWitCodeIntl();
  const [isExporting, setIsExporting] = useState(false);
  const inFlightRef = useRef(false);
  const saveFile = platform.saveFile;
  const captureGuestPage = platform.captureBrowserGuestPage;
  const exportableUrl = Boolean(webview && isReady && saveFile && canExportBrowserPage(currentUrl));
  // PDF 需要 Electron 原生 printToPDF；Tauri 占位视图没有该方法，菜单项如实隐藏。
  const canExportPdf = Boolean(exportableUrl && canExportBrowserPageKind(webview, "pdf"));
  // PNG 走 main 取帧，需要真实 webContentsId 与 captureBrowserGuestPage。
  const canExportPng = Boolean(
    exportableUrl && captureGuestPage && canExportBrowserPageKind(webview, "png"),
  );
  const canExport = canExportPdf || canExportPng;

  const runExport = useCallback(
    async (kind: BrowserPageExportKind) => {
      if (
        !webview ||
        !saveFile ||
        inFlightRef.current ||
        !canExportBrowserPage(currentUrl) ||
        (kind === "pdf" ? !canExportPdf : !canExportPng)
      ) {
        return;
      }
      inFlightRef.current = true;
      setIsExporting(true);
      try {
        const result = await exportBrowserPage({ captureGuestPage, kind, saveFile, webview });
        if (result.status === "saved") {
          toast(intl.formatMessage({ id: "browser.export.success" }, { path: result.path }));
        } else if (result.status === "failed") {
          logger.warn("[browser-use] 导出页面失败", { error: result.error, kind });
          toast(intl.formatMessage({ id: "browser.export.failed" }));
        }
      } finally {
        inFlightRef.current = false;
        setIsExporting(false);
      }
    },
    [canExportPdf, canExportPng, captureGuestPage, currentUrl, intl, saveFile, webview],
  );

  return {
    canExport,
    canExportPdf,
    canExportPng,
    exportPdf: useCallback(() => void runExport("pdf"), [runExport]),
    exportPng: useCallback(() => void runExport("png"), [runExport]),
    isExporting,
  };
}
