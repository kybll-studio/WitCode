import type { IPlatformService, Locale, UpdateStatePayload } from "@witcode/shared";
import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import { WitCodeIntlProvider } from "@/i18n/IntlProvider.js";
import { UpdateStatusDialogController } from "@/UpdateStatusDialogController.js";
import { ConfirmDialogHost } from "@/ConfirmDialog.js";
import { fetchUpdateStatusSnapshot } from "@/updateStatusModel.js";

export function UpdateStatusWindowRoot({
  platform,
  initialLocale,
  onRequestClose,
  overlay = null,
}: {
  platform: IPlatformService;
  initialLocale: Locale;
  onRequestClose: () => void;
  /** Optional shell-level feedback overlay (e.g. platform failure banner) rendered in this window. */
  overlay?: ReactNode;
}) {
  const [open, setOpen] = useState(true);
  const [locale, setLocale] = useState<Locale>(initialLocale);
  const [updateState, setUpdateState] = useState<UpdateStatePayload | null>(null);
  const [updateStateError, setUpdateStateError] = useState<string | null>(null);
  const [readyVersion, setReadyVersion] = useState<string | null>(null);
  const revisionRef = useRef(0);
  const closeRequestedRef = useRef(false);
  const handleOpenChange = useCallback(
    (nextOpen: boolean) => {
      setOpen(nextOpen);
      if (!nextOpen && !closeRequestedRef.current) {
        closeRequestedRef.current = true;
        onRequestClose();
      }
    },
    [onRequestClose],
  );

  useEffect(() => {
    const disposers: Array<() => void> = [];
    const eventRevision = () => {
      revisionRef.current += 1;
      return revisionRef.current;
    };

    // 独立更新窗口没有主窗口的 app chrome state，必须自己做一次
    // getUpdateState 快照补偿；同时用 revision 避免旧快照覆盖更晚的实时事件。
    // 快照失败或桥方法缺失要显式收敛为“状态不可用”，不能静默留白或触发自关。
    const snapshotRevision = revisionRef.current;
    void fetchUpdateStatusSnapshot(platform).then((result) => {
      if (revisionRef.current !== snapshotRevision) {
        return;
      }
      if (result.ok) {
        setUpdateStateError(null);
        setUpdateState(result.payload);
        return;
      }
      setUpdateStateError(result.error);
    });

    disposers.push(
      platform.onUpdateStateChanged?.((payload) => {
        eventRevision();
        setUpdateStateError(null);
        setUpdateState(payload);
      }) ?? (() => {}),
    );
    disposers.push(
      platform.onUpdateReady((version) => {
        setReadyVersion(version);
      }),
    );
    disposers.push(
      platform.onApplicationLocaleChanged?.((nextLocale) => {
        setLocale(nextLocale);
      }) ?? (() => {}),
    );

    return () => {
      for (const dispose of disposers) {
        dispose();
      }
    };
  }, [platform]);

  return (
    <div className="min-h-screen bg-transparent text-foreground">
      {/* 独立更新窗口不挂 workspace setting/broadcast service，不能只依赖启动时 locale。
          主窗口切语言后由 main 进程推送最新解析语言，这里重建 Provider 让弹窗文案实时跟随。 */}
      <WitCodeIntlProvider key={locale} initialLocale={locale}>
        <UpdateStatusDialogController
          platform={platform}
          version={readyVersion}
          updateState={updateState}
          updateStateError={updateStateError}
          open={open}
          onOpenChange={handleOpenChange}
          mode="window"
          edgeToEdge
          showOverlay={false}
        />
        <ConfirmDialogHost />
        {overlay}
      </WitCodeIntlProvider>
    </div>
  );
}
