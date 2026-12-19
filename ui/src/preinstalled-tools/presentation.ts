import type {
  PreinstalledToolState,
  PreinstalledToolsState,
} from "@witcode/shared/preinstalled-tools";

/**
 * Snapshot returned by `getPreinstalledToolsState` / `onPreinstalledToolsState`.
 *
 * The Tauri bridge adds two additive fields on top of the shared strict contract:
 * - `runtimeAvailable`: `true` only after the real installer runtime initializes successfully;
 *   `false` while it is uninitialized, disposed or failed to start (with a stable
 *   `unavailableReason`). The UI fails closed for missing/false values so it never offers
 *   controls backed by commands that fail.
 * - `unavailableReason`: stable short code (no local paths/internal detail) explaining why the
 *   runtime is unavailable, e.g. `installer-runtime-unavailable` or `installer-init-failed`.
 */
export interface PreinstalledToolsSnapshot extends PreinstalledToolsState {
  runtimeAvailable?: boolean;
  unavailableReason?: string;
}

export type PreinstalledToolsAutoInstallDescriptionKey =
  | "preinstalledTools.autoInstallDescription"
  | "preinstalledTools.autoInstallUnavailable";

export type PreinstalledToolsDialogViewKind =
  | "loading"
  | "load-failed"
  | "runtime-unavailable"
  | "empty"
  | "tools";

export interface PreinstalledToolsDialogView {
  kind: PreinstalledToolsDialogViewKind;
  /** Stable unavailable reason code, or null when available/unknown/invalid. */
  unavailableReason: string | null;
  /** Tools renderable as cards; always empty unless `kind === "tools"`. */
  tools: readonly PreinstalledToolState[];
  /** Value shown by the auto-install switch; never true while the runtime is unavailable. */
  autoInstallEnabled: boolean;
  /** Whether the user may toggle auto-install (or run tool commands) right now. */
  canToggleAutoInstall: boolean;
  /** i18n key for the auto-install description; explains why the switch is disabled. */
  autoInstallDescriptionKey: PreinstalledToolsAutoInstallDescriptionKey;
}

const STABLE_REASON_PATTERN = /^[a-z0-9][a-z0-9-]{0,63}$/;

function normalizeUnavailableReason(value: unknown): string | null {
  return typeof value === "string" && STABLE_REASON_PATTERN.test(value) ? value : null;
}

/**
 * Fail-closed runtime availability probe: only an explicit `runtimeAvailable: true` enables
 * controls. Snapshots without the field (including legacy `{ autoInstallEnabled, tools }`
 * payloads) are treated as unavailable so the UI never invokes a command that always fails.
 */
export function isPreinstalledToolsRuntimeAvailable(
  snapshot: PreinstalledToolsSnapshot | null | undefined,
): boolean {
  return snapshot?.runtimeAvailable === true;
}

export function resolvePreinstalledToolsDialogView(
  snapshot: PreinstalledToolsSnapshot | null | undefined,
  loadFailed: boolean,
): PreinstalledToolsDialogView {
  if (snapshot) {
    if (!isPreinstalledToolsRuntimeAvailable(snapshot)) {
      return {
        kind: "runtime-unavailable",
        unavailableReason: normalizeUnavailableReason(snapshot.unavailableReason),
        tools: [],
        autoInstallEnabled: false,
        canToggleAutoInstall: false,
        autoInstallDescriptionKey: "preinstalledTools.autoInstallUnavailable",
      };
    }
    const tools = Array.isArray(snapshot.tools) ? snapshot.tools : [];
    const available = {
      unavailableReason: null,
      tools,
      autoInstallEnabled: snapshot.autoInstallEnabled === true,
      canToggleAutoInstall: true,
      autoInstallDescriptionKey: "preinstalledTools.autoInstallDescription" as const,
    };
    return tools.length === 0
      ? { kind: "empty", ...available }
      : { kind: "tools", ...available };
  }
  if (loadFailed) {
    return {
      kind: "load-failed",
      unavailableReason: null,
      tools: [],
      autoInstallEnabled: false,
      canToggleAutoInstall: false,
      autoInstallDescriptionKey: "preinstalledTools.autoInstallDescription",
    };
  }
  return {
    kind: "loading",
    unavailableReason: null,
    tools: [],
    autoInstallEnabled: false,
    canToggleAutoInstall: false,
    autoInstallDescriptionKey: "preinstalledTools.autoInstallDescription",
  };
}
