import { createRoot } from "react-dom/client";
import { invoke } from "@tauri-apps/api/core";
import { AppErrorBoundary, UpdateStatusWindowRoot } from "@witcode/ui";
import {
  isLocale,
  isLocalePreference,
  resolveLocaleFromLanguageTag,
  type IPlatformService,
  type Locale,
} from "@witcode/shared";
import { createPlatformFeedbackStore } from "./platformFeedback.js";
import { PlatformFeedbackOverlay } from "./PlatformFeedbackOverlay.js";
import {
  createTauriPlatform,
  getTauriPlatformControl,
  type TauriPlatformControl,
} from "./tauriPlatform.js";
import { UPDATE_STATUS_WINDOW_LABEL } from "./windowMode.js";

/**
 * Same localStorage key `WitCodeIntlProvider` uses (`ui/src/i18n/IntlProvider.tsx`). The main
 * window mirrors the resolved setting here, which is the best cross-window source for the
 * standalone update window (it has no settingService).
 */
export const LOCALE_PREFERENCE_STORAGE_KEY = "witcode-locale-preference";
export const FALLBACK_UPDATE_WINDOW_LOCALE: Locale = "en-US";
/** Must match the Rust `plugin:window|close` command target label. */
export const UPDATE_STATUS_WINDOW_CLOSE_COMMAND = "plugin:window|close";

export type UpdateStatusWindowInvoke = (
  command: string,
  args?: Record<string, unknown>,
) => Promise<unknown>;

export type UpdateStatusLocalePlatform = Pick<IPlatformService, "getSystemLocale">;

function readStoredLocalePreference(): string | null {
  try {
    return globalThis.localStorage?.getItem(LOCALE_PREFERENCE_STORAGE_KEY) ?? null;
  } catch {
    return null;
  }
}

function readNavigatorLanguage(): string | null {
  try {
    return typeof navigator !== "undefined" && typeof navigator.language === "string"
      ? navigator.language
      : null;
  } catch {
    return null;
  }
}

/**
 * Pure locale resolution for the update window: explicit stored preference → Rust system
 * locale → navigator.language → en-US. Unknown tags map through the shared locale table.
 */
export function resolveUpdateStatusInitialLocale(input: {
  storedPreference?: string | null;
  systemLocale?: string | null;
  navigatorLanguage?: string | null;
}): Locale {
  const stored = input.storedPreference;
  if (isLocalePreference(stored) && stored !== "system") {
    return stored;
  }
  if (isLocale(input.systemLocale)) {
    return input.systemLocale;
  }
  if (typeof input.systemLocale === "string" && input.systemLocale.trim().length > 0) {
    return resolveLocaleFromLanguageTag(input.systemLocale);
  }
  if (typeof input.navigatorLanguage === "string" && input.navigatorLanguage.trim().length > 0) {
    return resolveLocaleFromLanguageTag(input.navigatorLanguage);
  }
  return FALLBACK_UPDATE_WINDOW_LOCALE;
}

/**
 * Resolves the initial locale without blocking startup: a failed bridge call logs a warning
 * and falls back to navigator.language / en-US.
 */
export async function resolveInitialUpdateStatusLocale(
  platform: UpdateStatusLocalePlatform,
  env: {
    readStoredPreference?: () => string | null;
    navigatorLanguage?: string | null;
  } = {},
): Promise<Locale> {
  const readStored = env.readStoredPreference ?? readStoredLocalePreference;
  const navigatorLanguage = env.navigatorLanguage ?? readNavigatorLanguage();
  let storedPreference: string | null = null;
  try {
    storedPreference = readStored();
  } catch {
    storedPreference = null;
  }
  let systemLocale: string | null = null;
  if (!(isLocalePreference(storedPreference) && storedPreference !== "system")) {
    try {
      systemLocale = (await platform.getSystemLocale?.()) ?? null;
    } catch (error) {
      console.warn(
        "[witcode-shell] failed to resolve system locale for update status window",
        error,
      );
      systemLocale = null;
    }
  }
  return resolveUpdateStatusInitialLocale({
    storedPreference,
    systemLocale,
    navigatorLanguage,
  });
}

/**
 * Closes this standalone update window through the Tauri window plugin. Requires the
 * `core:window:allow-close` permission granted to the `update-status` label. Failures are
 * logged and reported to the caller instead of rejecting the UI close handler.
 */
export async function closeUpdateStatusWindow(
  invokeFn: UpdateStatusWindowInvoke = invoke,
  label: string = UPDATE_STATUS_WINDOW_LABEL,
): Promise<boolean> {
  try {
    await invokeFn(UPDATE_STATUS_WINDOW_CLOSE_COMMAND, { label });
    return true;
  } catch (error) {
    console.error("[witcode-shell] failed to close update status window", error);
    return false;
  }
}

/**
 * Standalone update status window entrypoint (`index.html?window=update-status`).
 * Only creates the platform bridge needed by `UpdateStatusWindowRoot`; it never opens the RPC
 * connection, plugin/session hub peers or the sandbox webview element used by the main window.
 */
export async function bootstrapUpdateStatusWindow(): Promise<void> {
  const container = document.getElementById("root");
  if (!container) {
    throw new Error("WitCode UI: #root element not found");
  }

  let platformControl: TauriPlatformControl | null = null;
  const feedback = createPlatformFeedbackStore({
    diagnosticsProvider: () => platformControl?.getDiagnostics() ?? null,
  });
  // 独立更新窗口没有主窗口的 PlatformFeedbackOverlay：把 sync-void/订阅/dispose 失败接到
  // 轻量 banner + 诊断面板，避免外链打开被拒等失败只留在 console.error。
  const platform = createTauriPlatform({ onPlatformError: feedback.report });
  platformControl = getTauriPlatformControl(platform);
  let released = false;
  const releaseResources = (): void => {
    if (released) return;
    released = true;
    void platformControl?.dispose();
  };
  window.addEventListener("beforeunload", releaseResources, { once: true });
  window.addEventListener("pagehide", releaseResources, { once: true });

  const isMacDesktop = navigator.userAgent.includes("Mac");
  const isWindowsDesktop = navigator.userAgent.includes("Windows");

  try {
    const initialLocale = await resolveInitialUpdateStatusLocale(platform);
    // Release platform subscriptions (Rust-side unsubscribe) before destroying the window so
    // closed windows do not leave orphaned platform subscriptions behind.
    const requestClose = (): void => {
      void (async () => {
        try {
          await platformControl?.dispose();
        } catch (error) {
          console.error("[witcode-shell] failed to dispose update status platform", error);
        }
        await closeUpdateStatusWindow();
      })();
    };
    createRoot(container).render(
      <AppErrorBoundary isDesktop isMacDesktop={isMacDesktop} isWindowsDesktop={isWindowsDesktop}>
        <UpdateStatusWindowRoot
          platform={platform}
          initialLocale={initialLocale}
          onRequestClose={requestClose}
          overlay={<PlatformFeedbackOverlay store={feedback} />}
        />
      </AppErrorBoundary>,
    );
  } catch (error) {
    releaseResources();
    throw error;
  }
}
