import { describe, expect, it } from "vitest";
import {
  isResourceManagerWindowSearch,
  isUpdateStatusWindowSearch,
  RESOURCE_MANAGER_WINDOW_LABEL,
  RESOURCE_MANAGER_WINDOW_ROUTE,
  UPDATE_STATUS_WINDOW_LABEL,
  UPDATE_STATUS_WINDOW_ROUTE,
} from "./windowMode.js";

describe("shell window mode detection", () => {
  it("detects the standalone update window query and keeps route constants aligned", () => {
    expect(isUpdateStatusWindowSearch("?window=update-status")).toBe(true);
    expect(isUpdateStatusWindowSearch("?foo=1&window=update-status&bar=2")).toBe(true);
    expect(isUpdateStatusWindowSearch("window=update-status")).toBe(true);
    expect(UPDATE_STATUS_WINDOW_LABEL).toBe("update-status");
    expect(UPDATE_STATUS_WINDOW_ROUTE).toBe("index.html?window=update-status");
  });

  it("keeps the main window and malformed locations on the main branch", () => {
    expect(isUpdateStatusWindowSearch("")).toBe(false);
    expect(isUpdateStatusWindowSearch("?")).toBe(false);
    expect(isUpdateStatusWindowSearch("?window=main")).toBe(false);
    expect(isUpdateStatusWindowSearch("?window=")).toBe(false);
    expect(isUpdateStatusWindowSearch("?window=update-status-extra")).toBe(false);
    expect(isUpdateStatusWindowSearch("?window=UPDATE-STATUS")).toBe(false);
    expect(isUpdateStatusWindowSearch("?other=update-status")).toBe(false);
    expect(isUpdateStatusWindowSearch(null)).toBe(false);
    expect(isUpdateStatusWindowSearch(undefined)).toBe(false);
  });
});

describe("resource manager window mode detection", () => {
  it("detects only the fixed resource manager query and keeps route constants aligned", () => {
    expect(isResourceManagerWindowSearch("?window=resource-manager")).toBe(true);
    expect(isResourceManagerWindowSearch("?foo=1&window=resource-manager&bar=2")).toBe(true);
    expect(isResourceManagerWindowSearch("window=resource-manager")).toBe(true);
    expect(RESOURCE_MANAGER_WINDOW_LABEL).toBe("resource-manager");
    expect(RESOURCE_MANAGER_WINDOW_ROUTE).toBe("index.html?window=resource-manager");
  });

  it("keeps other windows and malformed locations off the resource manager branch", () => {
    expect(isResourceManagerWindowSearch("")).toBe(false);
    expect(isResourceManagerWindowSearch("?")).toBe(false);
    expect(isResourceManagerWindowSearch("?window=main")).toBe(false);
    expect(isResourceManagerWindowSearch("?window=")).toBe(false);
    expect(isResourceManagerWindowSearch("?window=resource-manager-extra")).toBe(false);
    expect(isResourceManagerWindowSearch("?window=RESOURCE-MANAGER")).toBe(false);
    expect(isResourceManagerWindowSearch("?other=resource-manager")).toBe(false);
    expect(isResourceManagerWindowSearch(null)).toBe(false);
    expect(isResourceManagerWindowSearch(undefined)).toBe(false);
  });

  it("is mutually exclusive with the update-status window route", () => {
    expect(isResourceManagerWindowSearch("?window=update-status")).toBe(false);
    expect(isUpdateStatusWindowSearch("?window=resource-manager")).toBe(false);
  });
});
