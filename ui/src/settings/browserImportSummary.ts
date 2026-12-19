import type { ChromeBrowserDataImportResult } from "@witcode/shared";
import type { useWitCodeIntl } from "@/i18n/IntlProvider.js";

export interface ImportSummaryOptions {
  /**
   * True when the call was made after explicit admin consent. The backend maps UAC
   * cancellation/failure to `chrome_cookie_elevation_required`, so in this context the same code
   * is a terminal "not granted" result instead of a fresh consent prompt.
   */
  elevatedRequested?: boolean;
}

type FormatMessage = ReturnType<typeof useWitCodeIntl>["intl"]["formatMessage"];

const ERROR_MESSAGE_KEYS: Readonly<Record<string, string>> = {
  chrome_profile_not_found: "settings.browser.import.notFound",
  chrome_default_profile_not_found: "settings.browser.import.notFound",
  chrome_profile_ambiguous: "settings.browser.import.ambiguous",
  chrome_executable_not_found: "settings.browser.import.executableNotFound",
  chrome_cookie_access_denied: "settings.browser.import.accessDenied",
  chrome_cookie_elevation_required: "settings.browser.import.elevationRequired",
  chrome_cookie_elevation_cancelled: "settings.browser.import.elevationCancelled",
  chrome_cookie_helper_verification_failed: "settings.browser.import.helperVerificationFailed",
  chrome_cookie_helper_invalid_response: "settings.browser.import.helperVerificationFailed",
  chrome_cookie_helper_not_found: "settings.browser.import.helperNotFound",
  chrome_cookie_app_bound_unavailable: "settings.browser.import.appBoundUnavailable",
  chrome_cookie_app_bound_decryption_failed: "settings.browser.import.appBoundFailed",
  chrome_cookie_protection_unsupported: "settings.browser.import.cookieProtected",
  chrome_profile_locked: "settings.browser.import.profileLocked",
  chrome_local_storage_import_failed: "settings.browser.import.localStorageFailed",
  chrome_browser_data_import_unavailable: "settings.browser.import.browserPageRequired",
  chrome_data_import_failed: "settings.browser.import.dataImportFailed",
  chrome_import_not_supported: "settings.browser.import.notSupported",
};

/** Error codes whose localized message already explains the failed cookies. */
const COOKIE_FAILURE_CODES = new Set([
  "chrome_cookie_access_denied",
  "chrome_cookie_elevation_required",
  "chrome_cookie_elevation_cancelled",
  "chrome_cookie_helper_verification_failed",
  "chrome_cookie_helper_invalid_response",
  "chrome_cookie_helper_not_found",
  "chrome_cookie_app_bound_unavailable",
  "chrome_cookie_app_bound_decryption_failed",
  "chrome_cookie_protection_unsupported",
  "chrome_profile_locked",
  "chrome_data_import_failed",
  "chrome_import_not_supported",
]);

interface Counts {
  cookiesImported: number;
  cookiesSkipped: number;
  cookiesFailed: number;
  originsImported: number;
  entriesImported: number;
  originsSkipped: number;
  originsFailed: number;
}

function safeCount(value: unknown): number {
  return typeof value === "number" && Number.isFinite(value) && value > 0
    ? Math.floor(value)
    : 0;
}

function readCounts(result: ChromeBrowserDataImportResult): Counts {
  return {
    cookiesImported: safeCount(result.cookies?.imported),
    cookiesSkipped: safeCount(result.cookies?.skipped),
    cookiesFailed: safeCount(result.cookies?.failed),
    originsImported: safeCount(result.localStorage?.originsImported),
    entriesImported: safeCount(result.localStorage?.entriesImported),
    originsSkipped: safeCount(result.localStorage?.originsSkipped),
    originsFailed: safeCount(result.localStorage?.originsFailed),
  };
}

function readIssues(result: ChromeBrowserDataImportResult): string[] {
  const issues = (result as { issues?: unknown }).issues;
  if (!Array.isArray(issues)) return [];
  const seen = new Set<string>();
  const out: string[] = [];
  for (const issue of issues) {
    if (typeof issue !== "string" || issue.length === 0 || seen.has(issue)) continue;
    seen.add(issue);
    out.push(issue);
  }
  return out;
}

/**
 * Resolves the error code that should be shown to the user. Only known codes are mapped to
 * localized copy; raw unknown codes are never interpolated into the UI.
 */
export function effectiveImportError(
  result: ChromeBrowserDataImportResult,
  options: ImportSummaryOptions = {},
): string | undefined {
  const raw = result.error ?? result.localStorage?.error;
  if (typeof raw !== "string" || raw.length === 0) return undefined;
  if (options.elevatedRequested && raw === "chrome_cookie_elevation_required") {
    return "chrome_cookie_elevation_cancelled";
  }
  return raw;
}

export function importErrorMessageId(code: string | undefined): string {
  return (code && ERROR_MESSAGE_KEYS[code]) || "settings.browser.import.failed";
}

/** App-Bound cookies require an explicit admin consent step before the elevated helper runs. */
export function requiresElevatedChromeImport(
  result: ChromeBrowserDataImportResult,
  options: ImportSummaryOptions = {},
): boolean {
  return !result.success && effectiveImportError(result, options) === "chrome_cookie_elevation_required";
}

/**
 * True when the import still needs an explicit admin retry (either the whole import failed for
 * elevation, or partial success left App-Bound cookies behind). A cancelled/failed elevation
 * attempt is terminal and must not immediately re-prompt.
 */
export function importNeedsElevation(
  result: ChromeBrowserDataImportResult,
  options: ImportSummaryOptions = {},
): boolean {
  if (options.elevatedRequested) return false;
  if (!result.success) {
    return effectiveImportError(result, options) === "chrome_cookie_elevation_required";
  }
  return readIssues(result).includes("chrome_cookie_elevation_required");
}

function pushCountNotes(
  parts: string[],
  counts: Counts,
  formatMessage: FormatMessage,
  options: { includeCookiesFailed: boolean } = { includeCookiesFailed: true },
): void {
  const values = {
    cookies: String(counts.cookiesImported),
    origins: String(counts.originsImported),
    entries: String(counts.entriesImported),
    skipped: String(counts.cookiesSkipped),
    failed: String(counts.cookiesFailed),
    originsSkipped: String(counts.originsSkipped),
    originsFailed: String(counts.originsFailed),
  };
  if (counts.cookiesSkipped > 0) {
    parts.push(formatMessage({ id: "settings.browser.import.cookiesSkipped" }, values));
  }
  if (counts.cookiesFailed > 0 && options.includeCookiesFailed) {
    parts.push(formatMessage({ id: "settings.browser.import.cookiesFailed" }, values));
  }
  if (counts.originsSkipped > 0) {
    parts.push(formatMessage({ id: "settings.browser.import.originsSkippedNote" }, values));
  }
  if (counts.originsFailed > 0) {
    parts.push(formatMessage({ id: "settings.browser.import.originsFailedNote" }, values));
  }
}

export function formatImportSummary(
  result: ChromeBrowserDataImportResult,
  formatMessage: FormatMessage,
  options: ImportSummaryOptions = {},
): string {
  const counts = readCounts(result);
  const values = {
    cookies: String(counts.cookiesImported),
    origins: String(counts.originsImported),
    entries: String(counts.entriesImported),
    skipped: String(counts.cookiesSkipped),
    failed: String(counts.cookiesFailed),
    originsSkipped: String(counts.originsSkipped),
    originsFailed: String(counts.originsFailed),
  };
  const issues = readIssues(result);
  const importedAny =
    counts.cookiesImported > 0 || counts.entriesImported > 0 || counts.originsImported > 0;

  if (!result.success) {
    const errorCode = effectiveImportError(result, options);
    const reason = formatMessage({ id: importErrorMessageId(errorCode) });
    const parts: string[] = [];
    if (importedAny) {
      // Backend reports success=false whenever a cookie or LocalStorage stage errored, even if an
      // earlier stage already imported data. Keep the failure explicit and show the real counts.
      parts.push(
        formatMessage({ id: "settings.browser.import.partialFailure" }, { ...values, reason }),
      );
      pushCountNotes(parts, counts, formatMessage);
      return parts.join(" ");
    }
    parts.push(reason);
    if (errorCode === "chrome_browser_data_import_unavailable") {
      // Skipped counts here mean "no active built-in browser page", not invalid cookies.
      if (counts.cookiesSkipped > 0 || counts.originsSkipped > 0) {
        parts.push(formatMessage({ id: "settings.browser.import.notImportedCounts" }, values));
      }
      return parts.join(" ");
    }
    pushCountNotes(parts, counts, formatMessage, {
      includeCookiesFailed: !(errorCode && COOKIE_FAILURE_CODES.has(errorCode)),
    });
    return parts.join(" ");
  }

  const mappedIssueKeys: string[] = [];
  const seenIssueKeys = new Set<string>();
  for (const issue of issues) {
    const messageId = ERROR_MESSAGE_KEYS[issue];
    if (!messageId || seenIssueKeys.has(messageId)) continue;
    seenIssueKeys.add(messageId);
    mappedIssueKeys.push(messageId);
  }

  if (!importedAny) {
    const hasDetails =
      mappedIssueKeys.length > 0 ||
      counts.cookiesSkipped > 0 ||
      counts.cookiesFailed > 0 ||
      counts.originsSkipped > 0 ||
      counts.originsFailed > 0;
    const parts = [
      formatMessage({
        id: hasDetails
          ? "settings.browser.import.nothingImported"
          : "settings.browser.import.nothingToImport",
      }),
    ];
    for (const messageId of mappedIssueKeys) {
      parts.push(formatMessage({ id: messageId }));
    }
    pushCountNotes(parts, counts, formatMessage);
    return parts.join(" ");
  }

  // Preserve dedicated combined copy for the single-issue partial outcomes that occur most often.
  if (issues.length === 1 && counts.cookiesSkipped === 0 && counts.originsSkipped === 0) {
    const issue = issues[0];
    if (issue === "chrome_cookie_elevation_required" && counts.originsFailed === 0) {
      return formatMessage({ id: "settings.browser.import.partialAppBound" }, values);
    }
    if (issue === "chrome_cookie_protection_unsupported" && counts.originsFailed === 0) {
      return formatMessage({ id: "settings.browser.import.partialCookieProtected" }, values);
    }
    if (issue === "chrome_local_storage_import_failed") {
      return formatMessage({ id: "settings.browser.import.partialLocalStorage" }, values);
    }
  }
  if (
    issues.length === 0 &&
    counts.cookiesSkipped > 0 &&
    counts.cookiesFailed === 0 &&
    counts.originsSkipped === 0 &&
    counts.originsFailed === 0
  ) {
    return formatMessage({ id: "settings.browser.import.successWithSkipped" }, values);
  }

  const parts = [formatMessage({ id: "settings.browser.import.success" }, values)];
  for (const messageId of mappedIssueKeys) {
    parts.push(formatMessage({ id: messageId }));
  }
  pushCountNotes(parts, counts, formatMessage);
  return parts.join(" ");
}
