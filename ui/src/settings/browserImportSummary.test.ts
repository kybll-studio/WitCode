import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { describe, expect, it, vi } from "vitest";
import type { ChromeBrowserDataImportResult } from "@witcode/shared";
import {
  effectiveImportError,
  formatImportSummary,
  importNeedsElevation,
  requiresElevatedChromeImport,
} from "./browserImportSummary.js";

type FormatMessage = Parameters<typeof formatImportSummary>[1];

const formatMessage = vi.fn((descriptor: { id: string }, values?: Record<string, string | number>) => {
  if (!values || Object.keys(values).length === 0) return descriptor.id;
  const parts = Object.entries(values)
    .map(([key, value]) => `${key}=${String(value)}`)
    .join(",");
  return `${descriptor.id}(${parts})`;
}) as unknown as FormatMessage;

type ResultOverrides = {
  success?: boolean;
  cookies?: Partial<ChromeBrowserDataImportResult["cookies"]>;
  localStorage?: Partial<ChromeBrowserDataImportResult["localStorage"]>;
  issues?: string[];
  error?: string;
};

function makeResult(overrides: ResultOverrides = {}): ChromeBrowserDataImportResult {
  return {
    success: overrides.success ?? true,
    cookies: { imported: 0, skipped: 0, failed: 0, ...overrides.cookies },
    localStorage: {
      originsImported: 0,
      entriesImported: 0,
      originsSkipped: 0,
      originsFailed: 0,
      ...overrides.localStorage,
    },
    ...(overrides.issues !== undefined
      ? { issues: overrides.issues as ChromeBrowserDataImportResult["issues"] }
      : {}),
    ...(overrides.error !== undefined
      ? { error: overrides.error as ChromeBrowserDataImportResult["error"] }
      : {}),
  };
}

const LOCALE_DIR = fileURLToPath(new URL("../i18n/locales/", import.meta.url));
const LOCALES = [
  "en-US",
  "zh-CN",
  "ja-JP",
  "ko-KR",
  "es-ES",
  "pt-BR",
  "ru-RU",
  "id-ID",
  "hi-IN",
  "tr-TR",
];

const REQUIRED_IMPORT_KEYS = [
  "accessDenied",
  "elevationRequired",
  "elevationCancelled",
  "helperVerificationFailed",
  "helperNotFound",
  "appBoundUnavailable",
  "appBoundFailed",
  "adminConfirmDescription",
  "cookieProtected",
  "profileLocked",
  "localStorageFailed",
  "success",
  "successWithSkipped",
  "partialCookieProtected",
  "partialAppBound",
  "partialLocalStorage",
  "browserPageRequired",
  "dataImportFailed",
  "notSupported",
  "nothingToImport",
  "nothingImported",
  "partialFailure",
  "cookiesSkipped",
  "cookiesFailed",
  "originsSkippedNote",
  "originsFailedNote",
  "notImportedCounts",
  "adminRetryAction",
];

describe("formatImportSummary", () => {
  it("reports actual success counts and never leaks raw payload fields", () => {
    const result = makeResult({
      cookies: { imported: 2, skipped: 0, failed: 0 },
      localStorage: { originsImported: 1, entriesImported: 3 },
    });
    (result as unknown as Record<string, unknown>).cookieValues = ["sid=super-secret-cookie"];
    (result as unknown as Record<string, unknown>).profilePath = "C:\\Users\\alice\\Chrome\\Default";

    const summary = formatImportSummary(result, formatMessage);
    expect(summary).toContain("settings.browser.import.success");
    expect(summary).toContain("cookies=2");
    expect(summary).toContain("entries=3");
    expect(summary).toContain("origins=1");
    expect(summary).not.toContain("super-secret-cookie");
    expect(summary).not.toContain("C:\\Users\\alice");
  });

  it("explains skipped and failed counts alongside partial success issues", () => {
    const result = makeResult({
      cookies: { imported: 2, skipped: 1, failed: 1 },
      localStorage: { originsImported: 1, entriesImported: 3 },
      issues: ["chrome_cookie_protection_unsupported"],
    });
    const summary = formatImportSummary(result, formatMessage);
    expect(summary).toContain("settings.browser.import.success");
    expect(summary).toContain("settings.browser.import.cookieProtected");
    expect(summary).toContain("settings.browser.import.cookiesSkipped(");
    expect(summary).toContain("settings.browser.import.cookiesFailed(");
    expect(summary).toContain("skipped=1");
    expect(summary).toContain("failed=1");
  });

  it("uses the dedicated partial messages for the common partial outcomes", () => {
    const appBound = makeResult({
      cookies: { imported: 1, failed: 2 },
      localStorage: { originsImported: 1, entriesImported: 2 },
      issues: ["chrome_cookie_elevation_required"],
    });
    expect(formatImportSummary(appBound, formatMessage)).toContain(
      "settings.browser.import.partialAppBound(cookies=1,origins=1,entries=2,skipped=0,failed=2",
    );

    const protectedCookies = makeResult({
      cookies: { imported: 1, failed: 2 },
      localStorage: { originsImported: 1, entriesImported: 2 },
      issues: ["chrome_cookie_protection_unsupported"],
    });
    const protectedSummary = formatImportSummary(protectedCookies, formatMessage);
    expect(protectedSummary).toContain("settings.browser.import.partialCookieProtected");
    // Backend counts unsupported protection as failed, not skipped.
    expect(protectedSummary).toContain("failed=2");

    const skipped = makeResult({
      cookies: { imported: 3, skipped: 1 },
      localStorage: { originsImported: 1, entriesImported: 2 },
    });
    expect(formatImportSummary(skipped, formatMessage)).toContain(
      "settings.browser.import.successWithSkipped(cookies=3,origins=1,entries=2,skipped=1",
    );
  });

  it("reports a real empty profile distinctly from a failed/empty import", () => {
    expect(formatImportSummary(makeResult(), formatMessage)).toBe(
      "settings.browser.import.nothingToImport",
    );
    const emptyWithFailure = makeResult({
      cookies: { failed: 1 },
      issues: ["chrome_cookie_elevation_required"],
    });
    const summary = formatImportSummary(emptyWithFailure, formatMessage);
    expect(summary).toContain("settings.browser.import.nothingImported");
    expect(summary).toContain("settings.browser.import.elevationRequired");
    expect(summary).toContain("settings.browser.import.cookiesFailed(");
    expect(summary).toContain("failed=1");
  });

  it("maps profile discovery and access errors to localized messages", () => {
    expect(formatImportSummary(makeResult({ success: false, error: "chrome_profile_not_found" }), formatMessage)).toBe(
      "settings.browser.import.notFound",
    );
    expect(
      formatImportSummary(
        makeResult({ success: false, error: "chrome_default_profile_not_found" }),
        formatMessage,
      ),
    ).toBe("settings.browser.import.notFound");
    expect(formatImportSummary(makeResult({ success: false, error: "chrome_profile_ambiguous" }), formatMessage)).toBe(
      "settings.browser.import.ambiguous",
    );
    expect(formatImportSummary(makeResult({ success: false, error: "chrome_profile_locked" }), formatMessage)).toBe(
      "settings.browser.import.profileLocked",
    );
    expect(formatImportSummary(makeResult({ success: false, error: "chrome_cookie_access_denied" }), formatMessage)).toBe(
      "settings.browser.import.accessDenied",
    );
  });

  it("maps helper, App-Bound and unsupported-platform backend error codes", () => {
    expect(
      formatImportSummary(makeResult({ success: false, error: "chrome_cookie_helper_not_found" }), formatMessage),
    ).toBe("settings.browser.import.helperNotFound");
    expect(
      formatImportSummary(makeResult({ success: false, error: "chrome_cookie_app_bound_unavailable" }), formatMessage),
    ).toBe("settings.browser.import.appBoundUnavailable");
    expect(
      formatImportSummary(makeResult({ success: false, error: "chrome_cookie_helper_invalid_response" }), formatMessage),
    ).toBe("settings.browser.import.helperVerificationFailed");
    expect(
      formatImportSummary(makeResult({ success: false, error: "chrome_cookie_helper_verification_failed" }), formatMessage),
    ).toBe("settings.browser.import.helperVerificationFailed");
    expect(
      formatImportSummary(makeResult({ success: false, error: "chrome_cookie_app_bound_decryption_failed" }), formatMessage),
    ).toBe("settings.browser.import.appBoundFailed");
    expect(
      formatImportSummary(makeResult({ success: false, error: "chrome_data_import_failed" }), formatMessage),
    ).toBe("settings.browser.import.dataImportFailed");
    expect(
      formatImportSummary(makeResult({ success: false, error: "chrome_import_not_supported" }), formatMessage),
    ).toBe("settings.browser.import.notSupported");
  });

  it("explains the no-active-guest failure and shows skipped counts", () => {
    const result = makeResult({
      success: false,
      error: "chrome_browser_data_import_unavailable",
      cookies: { skipped: 4 },
      localStorage: { originsSkipped: 2 },
    });
    const summary = formatImportSummary(result, formatMessage);
    expect(summary).toContain("settings.browser.import.browserPageRequired");
    expect(summary).toContain("settings.browser.import.notImportedCounts");
    expect(summary).toContain("skipped=4");
    expect(summary).toContain("originsSkipped=2");
    expect(summary).not.toContain("settings.browser.import.failed");
    expect(summary).not.toContain("cookiesSkipped");
  });

  it("keeps overall failure explicit while showing already imported data", () => {
    const result = makeResult({
      success: false,
      error: "chrome_local_storage_import_failed",
      cookies: { imported: 3 },
      localStorage: { originsFailed: 1 },
    });
    const summary = formatImportSummary(result, formatMessage);
    expect(summary).toContain("settings.browser.import.partialFailure");
    expect(summary).toContain("cookies=3");
    expect(summary).toContain("reason=settings.browser.import.localStorageFailed");
    expect(summary).toContain("settings.browser.import.originsFailedNote");
    expect(summary).not.toContain("settings.browser.import.success");
  });

  it("treats elevation_required after explicit admin opt-in as non-granted terminal state", () => {
    const elevatedAttempt = makeResult({
      success: false,
      error: "chrome_cookie_elevation_required",
      cookies: { failed: 2 },
      issues: ["chrome_cookie_app_bound_decryption_failed", "chrome_cookie_elevation_required"],
    });
    expect(requiresElevatedChromeImport(elevatedAttempt)).toBe(true);
    expect(importNeedsElevation(elevatedAttempt)).toBe(true);
    expect(effectiveImportError(elevatedAttempt, { elevatedRequested: true })).toBe(
      "chrome_cookie_elevation_cancelled",
    );
    expect(requiresElevatedChromeImport(elevatedAttempt, { elevatedRequested: true })).toBe(false);
    expect(importNeedsElevation(elevatedAttempt, { elevatedRequested: true })).toBe(false);

    const cancelledSummary = formatImportSummary(elevatedAttempt, formatMessage, {
      elevatedRequested: true,
    });
    expect(cancelledSummary).toBe("settings.browser.import.elevationCancelled");
    expect(cancelledSummary).not.toContain("elevationRequired");
  });

  it("offers admin retry for partial success that skipped App-Bound cookies", () => {
    const result = makeResult({
      cookies: { imported: 1, failed: 2 },
      localStorage: { originsImported: 1, entriesImported: 2 },
      issues: ["chrome_cookie_elevation_required"],
    });
    expect(importNeedsElevation(result)).toBe(true);
    expect(importNeedsElevation(result, { elevatedRequested: true })).toBe(false);
  });

  it("redacts unknown error codes and unexpected issues", () => {
    const result = makeResult({
      success: false,
      error: "C:\\Users\\alice\\Cookies=secret-value",
    });
    const summary = formatImportSummary(result, formatMessage);
    expect(summary).toBe("settings.browser.import.failed");
    expect(summary).not.toContain("alice");
    expect(summary).not.toContain("secret-value");

    const unknownIssue = makeResult({
      cookies: { imported: 1 },
      localStorage: { originsImported: 1, entriesImported: 1 },
      issues: ["secret-issue-value\u0000"],
    });
    const partSummary = formatImportSummary(unknownIssue, formatMessage);
    expect(partSummary).toContain("settings.browser.import.success");
    expect(partSummary).not.toContain("secret-issue-value");
  });

  it("falls back to localStorage.error when top-level error is absent", () => {
    const result = makeResult({ success: false });
    (result.localStorage as { error?: string }).error = "chrome_local_storage_import_failed";
    expect(formatImportSummary(result, formatMessage)).toBe(
      "settings.browser.import.localStorageFailed",
    );
  });
});

describe("browser import locale consistency", () => {
  it("keeps all import keys across every locale and removes stale misleading copy", () => {
    const keySets = new Map<string, Set<string>>();
    for (const locale of LOCALES) {
      const source = readFileSync(`${LOCALE_DIR}${locale}.ts`, "utf8");
      const keys = new Set<string>();
      for (const match of source.matchAll(/"settings\.browser\.import\.([A-Za-z0-9]+)"/g)) {
        keys.add(match[1]!);
      }
      keySets.set(locale, keys);
      for (const required of REQUIRED_IMPORT_KEYS) {
        expect(keys.has(required), `${locale} missing settings.browser.import.${required}`).toBe(true);
      }
      const blockStart = source.indexOf('"settings.browser.import.title"');
      const blockEnd = source.indexOf('"settings.browser.clearCache.title"');
      expect(blockStart).toBeGreaterThanOrEqual(0);
      expect(blockEnd).toBeGreaterThan(blockStart);
      const block = source.slice(blockStart, blockEnd).toLowerCase();
      // Old misleading copy: macOS-only accessDenied text, "system service" consent copy, and
      // cookieProtected claiming LocalStorage is unavailable.
      for (const stale of [
        "keychain",
        "钥匙串",
        "system service",
        "启动系统服务",
        "临时系统服务",
        "системную службу",
        "sistema tempor",
        "serviço de sistema",
        "layanan sistem",
        "sistem hizmeti",
        "システムサービス",
        "시스템 서비스",
        "सिस्टम सेवा",
      ]) {
        expect(block.includes(stale), `${locale} still contains stale copy: ${stale}`).toBe(false);
      }
    }
    const reference = keySets.get("en-US")!;
    for (const locale of LOCALES) {
      expect([...keySets.get(locale)!].sort(), `${locale} import key set mismatch`).toEqual(
        [...reference].sort(),
      );
    }
  });
});
