import { describe, expect, it, vi } from "vitest";
import { validateEndpointOrigin } from "@/WitCodeEndpointDialog.js";

describe("validateEndpointOrigin", () => {
  it("accepts http/https origins and normalizes them", () => {
    expect(validateEndpointOrigin("https://example.com")).toBe("https://example.com");
    expect(validateEndpointOrigin("  http://localhost:3000  ")).toBe("http://localhost:3000");
    expect(validateEndpointOrigin("https://example.com/")).toBe("https://example.com");
  });

  it("rejects empty, non-origin, credentialed or non-http values", () => {
    for (const bad of [
      "",
      "  ",
      "not a url",
      "file:///C:/Windows/System32",
      "javascript:alert(1)",
      "https://user:pass@example.com",
      "https://example.com/path",
      "https://example.com?x=1",
      "https://example.com/#frag",
    ]) {
      expect(validateEndpointOrigin(bad), bad).toBeNull();
    }
  });
});
