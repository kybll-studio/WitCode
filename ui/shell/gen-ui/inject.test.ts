import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { GEN_UI_SANDBOX_ASSETS } from "./assets.js";
import {
  GEN_UI_INLINE_FRAGMENT_MARKER,
  GEN_UI_INNER_KIT_SLOT,
  GEN_UI_ROOT_VARIABLES,
  GEN_UI_RUNTIME_TOKEN,
  GEN_UI_SANDBOX_HTML_MAX_BYTES,
  GEN_UI_SCROLLBAR_STYLE,
  GEN_UI_STYLES_SLOT,
  GEN_UI_VENDOR_MARKER_ATTR,
  GEN_UI_VENDOR_SLOTS,
  GEN_UI_VENDOR_URLS,
  GenUiInjectionError,
  escapeInlineScript,
  escapeInlineStyle,
  injectGenUiSandboxHtml,
  type GenUiAssets,
  type GenUiVendorAssets,
} from "./inject.js";

function genUiTemplate(fragment = '<div class="card">hello</div>', initial = "null"): string {
  return (
    '<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">' +
    "<!--__WITCODE_GEN_UI_STYLES__-->" +
    `<script type="application/json" id="witcode-gen-ui-initial-state">${initial}</script>` +
    '<script src="__WITCODE_GEN_UI_RUNTIME__"></script>' +
    `</head><body>${fragment}<!--__WITCODE_GEN_UI_INNER_KIT__--></body></html>`
  );
}

function fakeVendor(overrides: Partial<GenUiVendorAssets> = {}): GenUiVendorAssets {
  return {
    floatingUiCoreJs: '(() => { globalThis.__fakeFloatingUICore = true; })();',
    floatingUiDomJs: '(() => { globalThis.__fakeFloatingUIDOM = true; })();',
    lucideJs: '(() => { globalThis.lucide = { createIcons() {} }; })();',
    d3Js: '(() => { globalThis.d3 = { version: "fake" }; })();',
    ...overrides,
  };
}

function fakeAssets(overrides: Partial<GenUiAssets> = {}): GenUiAssets {
  return {
    runtimeJs: '(() => { globalThis.__fakeRuntime = "runtime"; })();',
    stylesCss: "body { color: red; }",
    innerKitHtml: "<div id='fake-kit'></div>",
    calendarJs: '(() => { globalThis.__fakeCalendar = "calendar"; })();',
    vendor: fakeVendor(),
    ...overrides,
  };
}

const EXTERNAL_RESOURCE_PATTERNS: readonly RegExp[] = [
  /<script\b[^>]*\bsrc\s*=\s*["']https?:\/\//i,
  /<link\b[^>]*\bhref\s*=\s*["']https?:\/\//i,
  /@import\s+(?:url\()?["']?https?:\/\//i,
  /url\(\s*["']?https?:\/\//i,
];

function expectNoExternalResourceTags(html: string): void {
  expect(html).not.toContain("unpkg.com");
  for (const pattern of EXTERNAL_RESOURCE_PATTERNS) {
    expect(pattern.test(html), String(pattern)).toBe(false);
  }
}

const sha256File = (relative: string): string =>
  createHash("sha256")
    .update(readFileSync(new URL(relative, import.meta.url)))
    .digest("hex");

describe("injectGenUiSandboxHtml", () => {
  it("inlines styles, runtime, and inner kit into the Rust shell template", () => {
    const fragment = '<div class="card">hello</div>';
    const html = genUiTemplate(fragment);
    const out = injectGenUiSandboxHtml({ html, assets: GEN_UI_SANDBOX_ASSETS });

    for (const placeholder of [
      GEN_UI_RUNTIME_TOKEN,
      GEN_UI_STYLES_SLOT,
      GEN_UI_INNER_KIT_SLOT,
      GEN_UI_INLINE_FRAGMENT_MARKER,
    ]) {
      expect(out).not.toContain(placeholder);
    }
    expect(out).not.toContain('src="__WITCODE_GEN_UI_RUNTIME__"');
    expect(out).toContain("<style>");
    expect(out).toContain("--gen-ui-card");
    expect(out).toContain(GEN_UI_ROOT_VARIABLES);
    expect(out).toContain("<script>");
    expect(out).toContain("(function (global)");
    expect(out).toContain("__witcodeGenUiRuntime");
    expect(out).toContain('id="witcode-gen-ui-document-scrollbar"');
    expect(out).toContain(GEN_UI_SCROLLBAR_STYLE);
    // Kit markup comes after the generated fragment and before </body>.
    expect(out.indexOf(fragment)).toBeGreaterThan(-1);
    expect(out.indexOf('id="witcode-visualization-tabs"')).toBeGreaterThan(out.indexOf(fragment));
    expect(out.indexOf("</body>")).toBeGreaterThan(out.indexOf('id="witcode-visualization-tabs"'));
    // Initial state script stays untouched inside the head.
    expect(out).toContain(
      '<script type="application/json" id="witcode-gen-ui-initial-state">null</script>',
    );
  });

  it("does not inline calendar.js unless the fragment references viz-calendar", () => {
    const calendarMarker = 'if (customElements.get("viz-calendar")) return;';
    const withoutCalendar = injectGenUiSandboxHtml({
      html: genUiTemplate("<div>plain</div>"),
      assets: GEN_UI_SANDBOX_ASSETS,
    });
    expect(withoutCalendar).not.toContain(calendarMarker);

    const withCalendar = injectGenUiSandboxHtml({
      html: genUiTemplate('<viz-calendar id="cal"></viz-calendar>'),
      assets: GEN_UI_SANDBOX_ASSETS,
    });
    expect(withCalendar).toContain(calendarMarker);
    const calendarIndex = withCalendar.indexOf(calendarMarker);
    const headClose = withCalendar.indexOf("</head>");
    const bodyStart = withCalendar.indexOf("<body>");
    expect(calendarIndex).toBeGreaterThan(0);
    expect(calendarIndex).toBeLessThan(headClose);
    expect(headClose).toBeLessThan(bodyStart);

    // Class-name match (case-insensitive word boundary) also triggers it.
    const withClass = injectGenUiSandboxHtml({
      html: genUiTemplate('<div class="viz-calendar"></div>'),
      assets: GEN_UI_SANDBOX_ASSETS,
    });
    expect(withClass).toContain(calendarMarker);
  });

  it("ignores viz-calendar text that only appears in initial state head JSON", () => {
    const calendarMarker = 'if (customElements.get("viz-calendar")) return;';
    const out = injectGenUiSandboxHtml({
      html: genUiTemplate('<div>plain</div>', '{"modelContent":{"name":"viz-calendar"}}'),
      assets: GEN_UI_SANDBOX_ASSETS,
    });
    expect(out).not.toContain(calendarMarker);
  });

  it("tolerates attribute order, quoting, and case in the runtime script tag", () => {
    const html =
      '<!doctype html><html><head>' +
      "<script defer data-x='1' SRC='__WITCODE_GEN_UI_RUNTIME__' ></SCRIPT >" +
      "</head><body><p>x</p><!--__WITCODE_GEN_UI_INNER_KIT__--></body></html>";
    const out = injectGenUiSandboxHtml({ html, assets: fakeAssets() });
    expect(out).not.toContain(GEN_UI_RUNTIME_TOKEN);
    expect(out).toContain("<script>(() => { globalThis.__fakeRuntime = \"runtime\"; })();</script>");
    expect(out).not.toContain("data-x");
  });

  it("escapes closing script/style sequences in inlined assets and removes the fragment marker", () => {
    const assets = fakeAssets({
      runtimeJs: 'var r = "</script><script>alert(1)</script>";',
      stylesCss: "body{} /* </style><script>alert(2)</script> */",
      innerKitHtml: `<section>${GEN_UI_INLINE_FRAGMENT_MARKER}<b>kit</b></section>`,
      calendarJs: 'var c = "</script>";',
    });
    const out = injectGenUiSandboxHtml({
      html: genUiTemplate('<div class="viz-calendar"></div>'),
      assets,
    });

    expect(out).toContain('<\\/script><script>alert(1)<\\/script>');
    expect(out).not.toContain('"</script><script>alert(1)</script>"');
    expect(out).toContain("/* <\\/style><script>alert(2)</script> */");
    expect(out).not.toContain("/* </style>");
    expect(out).toContain('var c = "<\\/script>";');
    expect(out).not.toContain(GEN_UI_INLINE_FRAGMENT_MARKER);
    expect(out).toContain("<section><b>kit</b></section>");
    // Only the real closing tags remain unescaped: the inlined style block and
    // the hidden-scrollbar style appended after the inner kit.
    expect(out.match(/<\/style>/gi)).toHaveLength(2);
  });

  it("escapes helper functions directly", () => {
    expect(escapeInlineScript("a</script>b</SCRIPT>c")).toBe("a<\\/script>b<\\/script>c");
    expect(escapeInlineStyle("a</style>b</STYLE>c")).toBe("a<\\/style>b<\\/style>c");
  });

  it("returns non-Gen-UI and already-injected HTML unchanged (idempotent)", () => {
    const plain = "<!doctype html><html><body><div>plain</div></body></html>";
    expect(injectGenUiSandboxHtml({ html: plain, assets: GEN_UI_SANDBOX_ASSETS })).toBe(plain);

    const injected = injectGenUiSandboxHtml({
      html: genUiTemplate(),
      assets: GEN_UI_SANDBOX_ASSETS,
    });
    expect(
      injectGenUiSandboxHtml({ html: injected, assets: GEN_UI_SANDBOX_ASSETS }),
    ).toBe(injected);
  });

  it("allows a template with runtime + kit slots but no styles slot", () => {
    const html =
      '<!doctype html><html><head><script src="__WITCODE_GEN_UI_RUNTIME__"></script></head>' +
      "<body><p>ok</p><!--__WITCODE_GEN_UI_INNER_KIT__--></body></html>";
    const out = injectGenUiSandboxHtml({ html, assets: fakeAssets() });
    expect(out).not.toContain(GEN_UI_RUNTIME_TOKEN);
    expect(out).not.toContain(GEN_UI_INNER_KIT_SLOT);
    expect(out).toContain("__fakeRuntime");
    expect(out).toContain("fake-kit");
    expect(out).not.toContain("<style>");
  });

  it("strips the inner kit slot when no inner kit asset is configured (stage-1 compatibility)", () => {
    const out = injectGenUiSandboxHtml({
      html: genUiTemplate(),
      assets: fakeAssets({ innerKitHtml: "" }),
    });
    expect(out).not.toContain(GEN_UI_INNER_KIT_SLOT);
    expect(out).toContain("<body><div class=\"card\">hello</div></body>");
    expect(out).not.toContain("witcode-gen-ui-document-scrollbar");
  });

  it("fails closed on missing or malformed placeholders", () => {
    const assets = fakeAssets();
    const cases: Array<[string, string]> = [
      [
        "bare runtime token",
        "<!doctype html><html><head>__WITCODE_GEN_UI_RUNTIME__</head><body></body></html>",
      ],
      [
        "styles slot without runtime tag",
        `<!doctype html><html><head>${GEN_UI_STYLES_SLOT}</head><body></body></html>`,
      ],
      [
        "kit slot without runtime tag",
        `<!doctype html><html><head></head><body>${GEN_UI_INNER_KIT_SLOT}</body></html>`,
      ],
      [
        "unclosed runtime script tag",
        '<!doctype html><html><head><script src="__WITCODE_GEN_UI_RUNTIME__"></head><body></body></html>',
      ],
      [
        "multiple runtime tags",
        '<!doctype html><html><head><script src="__WITCODE_GEN_UI_RUNTIME__"></script>' +
          '<script src="__WITCODE_GEN_UI_RUNTIME__"></script></head><body></body></html>',
      ],
      [
        "missing inner kit slot when kit asset is configured",
        '<!doctype html><html><head><script src="__WITCODE_GEN_UI_RUNTIME__"></script></head><body></body></html>',
      ],
      [
        "residual placeholder in fragment",
        genUiTemplate(`${GEN_UI_STYLES_SLOT}`),
      ],
      [
        "viz-calendar without closing head tag",
        '<script src="__WITCODE_GEN_UI_RUNTIME__"></script><body><div class="viz-calendar"></div><!--__WITCODE_GEN_UI_INNER_KIT__--></body>',
      ],
    ];
    for (const [label, html] of cases) {
      expect(
        () => injectGenUiSandboxHtml({ html, assets }),
        label,
      ).toThrow(GenUiInjectionError);
    }
  });

  it("fails closed when a required asset is missing", () => {
    expect(() =>
      injectGenUiSandboxHtml({ html: genUiTemplate(), assets: fakeAssets({ runtimeJs: " " }) }),
    ).toThrow(/runtime/);
    expect(() =>
      injectGenUiSandboxHtml({ html: genUiTemplate(), assets: fakeAssets({ stylesCss: "" }) }),
    ).toThrow(/styles/);
    expect(() =>
      injectGenUiSandboxHtml({
        html: genUiTemplate('<div class="viz-calendar"></div>'),
        assets: fakeAssets({ calendarJs: "" }),
      }),
    ).toThrow(/calendar/);
  });

  it("enforces the UTF-8 byte cap including the default 16 MiB sandbox limit", () => {
    expect(GEN_UI_SANDBOX_HTML_MAX_BYTES).toBe(16 * 1024 * 1024);
    const html = genUiTemplate();
    const assets = fakeAssets();
    const baseline = injectGenUiSandboxHtml({ html, assets });
    const baselineBytes = new TextEncoder().encode(baseline).byteLength;

    expect(() =>
      injectGenUiSandboxHtml({ html, assets, maxBytes: baselineBytes - 1 }),
    ).toThrow(/exceeds/);
    expect(injectGenUiSandboxHtml({ html, assets, maxBytes: baselineBytes })).toBe(baseline);

    // Multi-byte fragment content must be measured as UTF-8 bytes, not string length.
    const cjkHtml = genUiTemplate('<p>中文内容</p>');
    const cjkOut = injectGenUiSandboxHtml({ html: cjkHtml, assets });
    const cjkBytes = new TextEncoder().encode(cjkOut).byteLength;
    expect(cjkBytes).toBeGreaterThan(cjkOut.length);
    expect(() =>
      injectGenUiSandboxHtml({ html: cjkHtml, assets, maxBytes: cjkBytes - 1 }),
    ).toThrow(/exceeds/);
  });

  it("inlines local vendor scripts into the real kit and emits no external resource references", () => {
    const fragment =
      '<div class="card"><a href="https://example.com/guide">guide</a></div>';
    const out = injectGenUiSandboxHtml({
      html: genUiTemplate(fragment),
      assets: GEN_UI_SANDBOX_ASSETS,
    });

    expectNoExternalResourceTags(out);
    for (const slot of Object.values(GEN_UI_VENDOR_SLOTS)) {
      expect(out).not.toContain(slot);
    }
    expect(out).toContain(`${GEN_UI_VENDOR_MARKER_ATTR}="floating-ui-core-1.7.3"`);
    expect(out).toContain(`${GEN_UI_VENDOR_MARKER_ATTR}="floating-ui-dom-1.7.4"`);
    expect(out).toContain(
      `id="witcode-visualization-lucide" ${GEN_UI_VENDOR_MARKER_ATTR}="lucide-1.17.0"`,
    );
    expect(out).toContain("FloatingUICore");
    expect(out).toContain("FloatingUIDOM");
    expect(out).toContain("lucide v1.17.0");
    // Vendors run before the kit scripts that consume their globals.
    expect(out.indexOf(`${GEN_UI_VENDOR_MARKER_ATTR}="floating-ui-dom-1.7.4"`)).toBeLessThan(
      out.indexOf("tooltipPlacements"),
    );
    expect(out.indexOf(`${GEN_UI_VENDOR_MARKER_ATTR}="lucide-1.17.0"`)).toBeLessThan(
      out.indexOf("globalThis.lucide?.createIcons"),
    );
    // Navigable author anchors stay as-is (not a script/style/import resource).
    expect(out).toContain('<a href="https://example.com/guide">guide</a>');
    // d3 is only inlined when a fragment references its exact manifest URL.
    expect(out).not.toContain("d3js.org");
  });

  it("rewrites exact manifest vendor URLs in fragments to inline local scripts", () => {
    const fragment =
      '<div id="root"></div>' +
      `<script src="${GEN_UI_VENDOR_URLS.d3}"></script>` +
      `<script defer src='${GEN_UI_VENDOR_URLS.floatingUiCore}'></script>` +
      '<script src="https://cdn.jsdelivr.net/npm/d3@7/dist/d3.min.js"></script>' +
      '<link rel="stylesheet" href="https://example.com/theme.css">';
    const out = injectGenUiSandboxHtml({
      html: genUiTemplate(fragment),
      assets: fakeAssets(),
    });

    expect(out).not.toContain(GEN_UI_VENDOR_URLS.d3);
    expect(out).not.toContain(GEN_UI_VENDOR_URLS.floatingUiCore);
    expect(out).toContain(`${GEN_UI_VENDOR_MARKER_ATTR}="d3-7.9.0"`);
    expect(out).toContain('globalThis.d3 = { version: "fake" }');
    expect(out).toContain("__fakeFloatingUICore");
    // Unlisted versions/other CDNs are left untouched and documented as offline degradation.
    expect(out).toContain('src="https://cdn.jsdelivr.net/npm/d3@7/dist/d3.min.js"');
    expect(out).toContain('href="https://example.com/theme.css"');
  });

  it("only rewrites real empty vendor script tags, not text, attributes, comments, or raw text", () => {
    const d3Url = GEN_UI_VENDOR_URLS.d3;
    const coreUrl = GEN_UI_VENDOR_URLS.floatingUiCore;
    const fragment = [
      `<style>.x::after { content: "${d3Url}"; }</style>`,
      `<textarea><script src="${coreUrl}"></script></textarea>`,
      `<title><script src="${d3Url}"></script></title>`,
      `<!-- <script src="${d3Url}"></script> -->`,
      `<div data-src="${d3Url}" title='<script src="${coreUrl}"></script>'>text ${d3Url}</div>`,
      `<script data-src="${coreUrl}"></script>`,
      // The `</script>` inside the string closes the script element for the
      // HTML tokenizer; the pseudo `<script src=...>` before it is script text.
      `<script>const pseudo = "<script src='${d3Url}'></script>";</script>`,
      `<p>&lt;script src="${coreUrl}"&gt;&lt;/script&gt;</p>`,
    ].join("");
    const out = injectGenUiSandboxHtml({
      html: genUiTemplate(fragment),
      assets: fakeAssets(),
    });

    expect(out).toContain(fragment);
    expect(out).not.toContain(`${GEN_UI_VENDOR_MARKER_ATTR}="d3-7.9.0"`);
    expect(out).not.toContain(`${GEN_UI_VENDOR_MARKER_ATTR}="floating-ui-core-1.7.3"`);
  });

  it("ignores pseudo script tags inside script text while inlining later real tags", () => {
    const d3Url = GEN_UI_VENDOR_URLS.d3;
    const pseudo = `<script>const html = "<script src='${d3Url}'></script>";</script>`;
    const fragment = `${pseudo}<script src="${d3Url}"></script>`;
    const out = injectGenUiSandboxHtml({
      html: genUiTemplate(fragment),
      assets: fakeAssets(),
    });

    expect(out).toContain(pseudo);
    expect(out).toContain(`${GEN_UI_VENDOR_MARKER_ATTR}="d3-7.9.0"`);
    expect(out.indexOf(pseudo)).toBeLessThan(
      out.indexOf(`${GEN_UI_VENDOR_MARKER_ATTR}="d3-7.9.0"`),
    );
  });

  it("treats </ followed by a non-letter as a bogus comment up to the first >", () => {
    const d3Url = GEN_UI_VENDOR_URLS.d3;
    // HTML tokenizer: `</` + non-alpha enters bogus comment state, consuming
    // through the first `>` (the end of the pseudo opening tag), so the pseudo
    // tag is comment text and the following `</script>` is a stray end tag.
    const bogus = `</ <script src="${d3Url}"></script>`;
    const real = `<script src="${d3Url}"></script>`;
    const out = injectGenUiSandboxHtml({
      html: genUiTemplate(`${bogus}${real}`),
      assets: fakeAssets(),
    });

    expect(out).toContain(bogus);
    // Only the pseudo tag inside the bogus comment remains; the later real tag
    // was replaced by exactly one inlined vendor script.
    expect(out.split(`<script src="${d3Url}"></script>`).length - 1).toBe(1);
    expect(out).toContain(`${GEN_UI_VENDOR_MARKER_ATTR}="d3-7.9.0"`);
    expect(out.split(GEN_UI_VENDOR_MARKER_ATTR).length - 1).toBe(1);
    expect(out.split(d3Url).length - 1).toBe(1);
  });

  it("treats <! and <? declarations as bogus comments ending at the first > despite quotes", () => {
    const d3Url = GEN_UI_VENDOR_URLS.d3;
    for (const prefix of ['<!x ">" ', '<?x ">" ']) {
      const real = `<script src="${d3Url}"></script>`;
      const out = injectGenUiSandboxHtml({
        html: genUiTemplate(`${prefix}${real}`),
        assets: fakeAssets(),
      });

      // The quote does not shield the `>`: the declaration ends there and the
      // following script is a real element the browser would load.
      expect(out, prefix).toContain(prefix);
      expect(out, prefix).not.toContain(real);
      expect(out, prefix).toContain(`${GEN_UI_VENDOR_MARKER_ATTR}="d3-7.9.0"`);
      expect(out.split(GEN_UI_VENDOR_MARKER_ATTR).length - 1, prefix).toBe(1);
      expect(out.split(d3Url).length - 1, prefix).toBe(0);
    }
  });

  it("treats <![CDATA[ in plain HTML as a bogus comment, not foreign-content CDATA", () => {
    const d3Url = GEN_UI_VENDOR_URLS.d3;

    // The pseudo tag closes the bogus comment at its first `>`; the trailing
    // `</script>` is a stray end tag, so nothing is rewritten.
    const pseudo = `<![CDATA[ <script src="${d3Url}"></script>`;
    const pseudoOut = injectGenUiSandboxHtml({
      html: genUiTemplate(pseudo),
      assets: fakeAssets(),
    });
    expect(pseudoOut).toContain(pseudo);
    expect(pseudoOut).not.toContain(GEN_UI_VENDOR_MARKER_ATTR);
    expect(pseudoOut.split(d3Url).length - 1).toBe(1);

    // A `>` inside the CDATA-looking text ends the bogus comment, so the real
    // script that follows must still be inlined (old CDATA scanning swallowed it).
    const prefix = "<![CDATA[x> ";
    const real = `<script src="${d3Url}"></script>`;
    const out = injectGenUiSandboxHtml({
      html: genUiTemplate(`${prefix}${real}`),
      assets: fakeAssets(),
    });
    expect(out).toContain(prefix);
    expect(out).not.toContain(real);
    expect(out).toContain(`${GEN_UI_VENDOR_MARKER_ATTR}="d3-7.9.0"`);
    expect(out.split(GEN_UI_VENDOR_MARKER_ATTR).length - 1).toBe(1);
    expect(out.split(d3Url).length - 1).toBe(0);
  });

  it("inlines real vendor script tags with attribute, quoting, case, and whitespace variants", () => {
    const fragment =
      '<div id="root"></div>' +
      `<script\n  defer\n  src = "${GEN_UI_VENDOR_URLS.d3}"\n></script >` +
      `<script src=${GEN_UI_VENDOR_URLS.floatingUiCore}></script>` +
      `<script type="text/javascript" SRC='${GEN_UI_VENDOR_URLS.lucide}' data-x="1" >  \n </SCRIPT>`;
    const out = injectGenUiSandboxHtml({
      html: genUiTemplate(fragment),
      assets: fakeAssets(),
    });

    expect(out).not.toContain(GEN_UI_VENDOR_URLS.d3);
    expect(out).not.toContain(GEN_UI_VENDOR_URLS.floatingUiCore);
    expect(out).not.toContain(GEN_UI_VENDOR_URLS.lucide);
    expect(out).not.toContain('data-x="1"');
    expect(out).toContain(`${GEN_UI_VENDOR_MARKER_ATTR}="d3-7.9.0"`);
    expect(out).toContain(`${GEN_UI_VENDOR_MARKER_ATTR}="floating-ui-core-1.7.3"`);
    expect(out).toContain(`${GEN_UI_VENDOR_MARKER_ATTR}="lucide-1.17.0"`);
    expect(out).toContain('globalThis.d3 = { version: "fake" }');
    expect(out).toContain("__fakeFloatingUICore");
    expect(out).toContain("createIcons");
  });

  it("fails closed when a kit vendor slot or manifest script has no local asset", () => {
    const kitWithCore =
      '<div>kit</div><!--__WITCODE_GEN_UI_VENDOR_FLOATING_UI_CORE__-->';
    expect(() =>
      injectGenUiSandboxHtml({
        html: genUiTemplate(),
        assets: fakeAssets({
          innerKitHtml: kitWithCore,
          vendor: fakeVendor({ floatingUiCoreJs: "" }),
        }),
      }),
    ).toThrow(/vendor floating-ui core/);
    expect(() =>
      injectGenUiSandboxHtml({
        html: genUiTemplate(`<script src="${GEN_UI_VENDOR_URLS.d3}"></script>`),
        assets: fakeAssets({ vendor: fakeVendor({ d3Js: " " }) }),
      }),
    ).toThrow(/vendor d3/);
  });

  it("escapes closing script sequences in inlined vendor sources and rejects residual vendor slots", () => {
    const kit =
      "<div>kit</div>" +
      "<!--__WITCODE_GEN_UI_VENDOR_FLOATING_UI_CORE__-->" +
      "<!--__WITCODE_GEN_UI_VENDOR_FLOATING_UI_DOM__-->" +
      "<!--__WITCODE_GEN_UI_VENDOR_LUCIDE__-->";
    const out = injectGenUiSandboxHtml({
      html: genUiTemplate(),
      assets: fakeAssets({
        innerKitHtml: kit,
        vendor: fakeVendor({
          floatingUiCoreJs: 'var c = "</script><script>alert(1)</script>";',
          floatingUiDomJs: 'var d = "</SCRIPT>";',
          lucideJs: 'var l = "</script>";',
        }),
      }),
    });
    expect(out).toContain('var c = "<\\/script><script>alert(1)<\\/script>";');
    expect(out).not.toContain('"</script><script>alert(1)</script>"');
    expect(out).toContain('var d = "<\\/script>";');
    expect(out).toContain('var l = "<\\/script>";');

    expect(() =>
      injectGenUiSandboxHtml({
        html: genUiTemplate("<!--__WITCODE_GEN_UI_VENDOR_LUCIDE__-->"),
        assets: fakeAssets(),
      }),
    ).toThrow(GenUiInjectionError);

    const fragmentOut = injectGenUiSandboxHtml({
      html: genUiTemplate(`<script src="${GEN_UI_VENDOR_URLS.d3}"></script>`),
      assets: fakeAssets({ vendor: fakeVendor({ d3Js: 'var x = "</script>";' }) }),
    });
    expect(fragmentOut).toContain('var x = "<\\/script>";');
  });

  it("ships assets whose bytes match the bundled integrity manifests", () => {
    const runtimeManifest = JSON.parse(
      readFileSync(new URL("./assets/runtime-manifest.json", import.meta.url), "utf8"),
    ) as { files: Record<string, { sha256: string }> };
    const localFiles: Record<string, string> = {
      "visualize.css": "./assets/visualize.css.txt",
      "visualize.html": "./assets/visualize.html",
      "calendar.js": "./assets/calendar.js",
    };
    for (const file of ["visualize.css", "visualize.html", "calendar.js"]) {
      expect(runtimeManifest.files[file]?.sha256, file).toBe(sha256File(localFiles[file]));
    }

    const vendorManifest = JSON.parse(
      readFileSync(new URL("./assets/vendor/manifest.json", import.meta.url), "utf8"),
    ) as {
      resources: Array<{ file: string; sha256: string; licenseFile: string; licenseSha256: string }>;
    };
    expect(vendorManifest.resources.length).toBeGreaterThan(0);
    for (const resource of vendorManifest.resources) {
      expect(sha256File(`./assets/vendor/${resource.file}`), resource.file).toBe(resource.sha256);
      expect(
        sha256File(`./assets/vendor/${resource.licenseFile}`),
        resource.licenseFile,
      ).toBe(resource.licenseSha256);
    }

    const license = readFileSync(new URL("./assets/LICENSE.md", import.meta.url), "utf8");
    expect(license).toContain("Apache-2.0");
    expect(license).toContain("Floating UI");
  });

  it("exports non-empty bundled assets with no premature closing tags in script/css sources", () => {
    expect(GEN_UI_SANDBOX_ASSETS.runtimeJs.length).toBeGreaterThan(1000);
    expect(GEN_UI_SANDBOX_ASSETS.stylesCss).toContain("--gen-ui-card");
    expect(GEN_UI_SANDBOX_ASSETS.innerKitHtml).toContain("witcode-visualization-tabs");
    expect(GEN_UI_SANDBOX_ASSETS.calendarJs).toContain('customElements.define("viz-calendar"');

    expect(/<\/script/i.test(GEN_UI_SANDBOX_ASSETS.runtimeJs)).toBe(false);
    expect(/<\/script/i.test(GEN_UI_SANDBOX_ASSETS.calendarJs)).toBe(false);
    expect(/<\/style/i.test(GEN_UI_SANDBOX_ASSETS.stylesCss)).toBe(false);

    // The bundled kit uses local vendor slots instead of unpkg scripts, and the
    // vendor sources are bundled with matching contents.
    expect(GEN_UI_SANDBOX_ASSETS.innerKitHtml).not.toContain("unpkg.com");
    expect(
      /<script\b[^>]*\bsrc\s*=\s*["']https?:\/\//i.test(
        GEN_UI_SANDBOX_ASSETS.innerKitHtml,
      ),
    ).toBe(false);
    for (const slot of Object.values(GEN_UI_VENDOR_SLOTS)) {
      expect(GEN_UI_SANDBOX_ASSETS.innerKitHtml).toContain(slot);
    }
    expect(GEN_UI_SANDBOX_ASSETS.vendor.floatingUiCoreJs).toContain("FloatingUICore");
    expect(GEN_UI_SANDBOX_ASSETS.vendor.floatingUiDomJs).toContain("FloatingUIDOM");
    expect(GEN_UI_SANDBOX_ASSETS.vendor.lucideJs).toContain("lucide v1.17.0");
    expect(GEN_UI_SANDBOX_ASSETS.vendor.d3Js).toContain("d3js.org");
    for (const source of Object.values(GEN_UI_SANDBOX_ASSETS.vendor)) {
      expect(/<\/script/i.test(source)).toBe(false);
    }
  });
});
