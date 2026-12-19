/** Query parameter / value used by the Rust-created standalone update window. */
export const WINDOW_QUERY_PARAM = "window";
export const UPDATE_STATUS_WINDOW_QUERY_VALUE = "update-status";
/** Must match `UPDATE_STATUS_WINDOW_LABEL` in `src-tauri/src/platform/update.rs`. */
export const UPDATE_STATUS_WINDOW_LABEL = "update-status";
/** Must match `UPDATE_STATUS_WINDOW_URL_PATH` in `src-tauri/src/platform/update.rs`. */
export const UPDATE_STATUS_WINDOW_ROUTE = "index.html?window=update-status";
/** Query value / label / route for the Rust-created standalone resource manager window. */
export const RESOURCE_MANAGER_WINDOW_QUERY_VALUE = "resource-manager";
/** Must match the Rust-created Tauri window label. */
export const RESOURCE_MANAGER_WINDOW_LABEL = "resource-manager";
export const RESOURCE_MANAGER_WINDOW_ROUTE = "index.html?window=resource-manager";

/**
 * Returns true only for the fixed `?window=update-status` query. Anything else (including a
 * missing location, e.g. in node tests) keeps the existing main-window entrypoint behavior.
 */
export function isUpdateStatusWindowSearch(search: string | null | undefined): boolean {
  if (typeof search !== "string" || search.length === 0) return false;
  const normalized = search.startsWith("?") ? search.slice(1) : search;
  if (normalized.length === 0) return false;
  try {
    return (
      new URLSearchParams(normalized).get(WINDOW_QUERY_PARAM) ===
      UPDATE_STATUS_WINDOW_QUERY_VALUE
    );
  } catch {
    return false;
  }
}

/**
 * Returns true only for the fixed `?window=resource-manager` query. Every other location keeps
 * the main-window entrypoint behavior (including the separate update-status branch).
 */
export function isResourceManagerWindowSearch(search: string | null | undefined): boolean {
  if (typeof search !== "string" || search.length === 0) return false;
  const normalized = search.startsWith("?") ? search.slice(1) : search;
  if (normalized.length === 0) return false;
  try {
    return (
      new URLSearchParams(normalized).get(WINDOW_QUERY_PARAM) ===
      RESOURCE_MANAGER_WINDOW_QUERY_VALUE
    );
  } catch {
    return false;
  }
}
