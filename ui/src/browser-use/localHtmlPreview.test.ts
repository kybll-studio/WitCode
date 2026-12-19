import { describe, expect, it } from "vitest";
import {
  isLocalHtmlFileUrl,
  isLocalOnlyBrowserUrl,
} from "@/browser-use/localHtmlPreview.js";

describe("local HTML preview URL classification", () => {
  it("recognizes direct local HTML file inputs", () => {
    expect(isLocalHtmlFileUrl("file:///C:/work/index.html")).toBe(true);
    expect(isLocalHtmlFileUrl("file:///home/user/INDEX.HTM?x=1#top")).toBe(true);
    expect(isLocalHtmlFileUrl("file:///C:/work/PAGE.HTML?cache=1#section")).toBe(true);
    expect(isLocalHtmlFileUrl("file:///C:/work/readme.md")).toBe(false);
    expect(isLocalHtmlFileUrl("file://server/share/index.html")).toBe(false);
    expect(isLocalHtmlFileUrl("file:////server/share/index.html")).toBe(false);
    expect(isLocalHtmlFileUrl("file://///server/share/index.html")).toBe(false);
    expect(isLocalHtmlFileUrl("https://example.test/index.html")).toBe(false);
    expect(isLocalHtmlFileUrl("not a url")).toBe(false);
  });

  it("blocks file and signed-preview schemes from non-embedded-origin fallbacks", () => {
    expect(isLocalOnlyBrowserUrl("file:///C:/work/index.html")).toBe(true);
    expect(isLocalOnlyBrowserUrl("witcode-html://abc/root/index.html")).toBe(true);
    expect(isLocalOnlyBrowserUrl("https://example.test/")).toBe(false);
    expect(isLocalOnlyBrowserUrl("about:blank")).toBe(false);
    expect(isLocalOnlyBrowserUrl("javascript:alert(1)")).toBe(false);
    expect(isLocalOnlyBrowserUrl("not a url")).toBe(false);
  });
});
