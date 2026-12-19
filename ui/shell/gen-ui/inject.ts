/**
 * Gen UI sandbox HTML injector.
 *
 * The Rust `prepare_sandbox` template (crates/witcode-plugin-ui/src/gen_ui.rs)
 * and the vendored service template emit three placeholders:
 *
 *   <!--__WITCODE_GEN_UI_STYLES__-->
 *   <script src="__WITCODE_GEN_UI_RUNTIME__"></script>
 *   <!--__WITCODE_GEN_UI_INNER_KIT__-->
 *
 * The Gen UI content document runs in a `sandbox` iframe without
 * `allow-same-origin`, so CSP `'self'` is unusable there and the shell has no
 * static asset route. Everything must be inlined into the document before
 * `witcode_sandbox_register_content` is called. This module is a pure function
 * (no DOM/Tauri access) so it can be unit-tested in Node.
 */

/** Mirrors `SANDBOX_MAX_HTML_BYTES` in src-tauri/src/sandbox_host.rs. */
export const GEN_UI_SANDBOX_HTML_MAX_BYTES = 16 * 1024 * 1024;

export const GEN_UI_RUNTIME_TOKEN = "__WITCODE_GEN_UI_RUNTIME__";
export const GEN_UI_STYLES_SLOT = "<!--__WITCODE_GEN_UI_STYLES__-->";
export const GEN_UI_INNER_KIT_SLOT = "<!--__WITCODE_GEN_UI_INNER_KIT__-->";
export const GEN_UI_INLINE_FRAGMENT_MARKER = "<!--__INLINE_VISUALIZATION_FRAGMENT__-->";

/** Matches upstream protocol.ts: the same root variables are appended to visualize.css. */
export const GEN_UI_ROOT_VARIABLES =
  ":root { --visualize-paint-gutter: 5px; --viz-fg: var(--foreground); }";

/** Matches upstream protocol.ts: hides the root scrollbar without clipping author scroll areas. */
export const GEN_UI_SCROLLBAR_STYLE =
  '<style id="witcode-gen-ui-document-scrollbar">html,body{scrollbar-width:none!important}html::-webkit-scrollbar,body::-webkit-scrollbar{display:none!important}</style>';

/**
 * Vendor script slots left in the bundled inner kit (`assets/visualize.html`).
 * The upstream kit loads these libraries from `unpkg.com`; the shell has no
 * static asset route and the content iframe is an opaque origin, so the
 * injector inlines the local `assets/vendor/*` sources instead.
 */
export const GEN_UI_VENDOR_SLOTS = Object.freeze({
  floatingUiCore: "<!--__WITCODE_GEN_UI_VENDOR_FLOATING_UI_CORE__-->",
  floatingUiDom: "<!--__WITCODE_GEN_UI_VENDOR_FLOATING_UI_DOM__-->",
  lucide: "<!--__WITCODE_GEN_UI_VENDOR_LUCIDE__-->",
} as const);

/** Exact external URLs recorded in `assets/vendor/manifest.json`. */
export const GEN_UI_VENDOR_URLS = Object.freeze({
  floatingUiCore: "https://unpkg.com/@floating-ui/core@1.7.3/dist/floating-ui.core.umd.min.js",
  floatingUiDom: "https://unpkg.com/@floating-ui/dom@1.7.4/dist/floating-ui.dom.umd.min.js",
  lucide: "https://unpkg.com/lucide@1.17.0/dist/umd/lucide.js",
  d3: "https://cdn.jsdelivr.net/npm/d3@7.9.0/dist/d3.min.js",
} as const);

/** Attribute used to identify inlined local vendor scripts in the output HTML. */
export const GEN_UI_VENDOR_MARKER_ATTR = "data-gen-ui-vendor";

export interface GenUiVendorAssets {
  /** `@floating-ui/core` 1.7.3 UMD source. */
  floatingUiCoreJs: string;
  /** `@floating-ui/dom` 1.7.4 UMD source (expects `FloatingUICore` global). */
  floatingUiDomJs: string;
  /** `lucide` 1.17.0 UMD source. */
  lucideJs: string;
  /** `d3` 7.9.0 UMD source, inlined only when a fragment references its exact CDN URL. */
  d3Js: string;
}

export interface GenUiAssets {
  /** Zero-dependency runtime IIFE source. Required whenever any placeholder is present. */
  runtimeJs: string;
  /** Stylesheet inlined for `<!--__WITCODE_GEN_UI_STYLES__-->` (root variables are appended). */
  stylesCss: string;
  /** Inner kit HTML inserted at `<!--__WITCODE_GEN_UI_INNER_KIT__-->`; empty strips the slot. */
  innerKitHtml: string;
  /** Calendar custom-element source inlined before `</head>` when the fragment uses `viz-calendar`. */
  calendarJs: string;
  /** Local vendor libraries that replace the kit's and fragment's CDN script tags. */
  vendor: GenUiVendorAssets;
}

export class GenUiInjectionError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "GenUiInjectionError";
  }
}

// `<script src="__WITCODE_GEN_UI_RUNTIME__"></script>` with tolerant attribute
// order/whitespace/quotes. `\ssrc` (not `\bsrc`) keeps `data-src` from matching.
const RUNTIME_TAG_RE =
  /<script\b[^>]*\ssrc\s*=\s*["']__WITCODE_GEN_UI_RUNTIME__["'][^>]*>\s*<\/script\s*>/gi;
const VIZ_CALENDAR_RE = /\bviz-calendar\b/i;
const BODY_OPEN_RE = /<body\b[^>]*>/i;
const HEAD_CLOSE_RE = /<\/head\s*>/i;

export const escapeInlineScript = (source: string): string =>
  source.replace(/<\/script/gi, "<\\/script");

export const escapeInlineStyle = (source: string): string =>
  source.replace(/<\/style/gi, "<\\/style");

type VendorAssetKey = keyof GenUiVendorAssets;

interface KitVendorSlot {
  slot: string;
  key: VendorAssetKey;
  label: string;
  marker: string;
  id?: string;
}

const KIT_VENDOR_SLOTS: readonly KitVendorSlot[] = [
  {
    slot: GEN_UI_VENDOR_SLOTS.floatingUiCore,
    key: "floatingUiCoreJs",
    label: "vendor floating-ui core",
    marker: "floating-ui-core-1.7.3",
  },
  {
    slot: GEN_UI_VENDOR_SLOTS.floatingUiDom,
    key: "floatingUiDomJs",
    label: "vendor floating-ui dom",
    marker: "floating-ui-dom-1.7.4",
  },
  {
    slot: GEN_UI_VENDOR_SLOTS.lucide,
    key: "lucideJs",
    label: "vendor lucide",
    marker: "lucide-1.17.0",
    // The bundled lucide init script falls back to listening on this element.
    id: "witcode-visualization-lucide",
  },
];

interface FragmentVendorScript {
  url: string;
  key: VendorAssetKey;
  label: string;
  marker: string;
}

const FRAGMENT_VENDOR_SCRIPTS: readonly FragmentVendorScript[] = [
  {
    url: GEN_UI_VENDOR_URLS.floatingUiCore,
    key: "floatingUiCoreJs",
    label: "vendor floating-ui core",
    marker: "floating-ui-core-1.7.3",
  },
  {
    url: GEN_UI_VENDOR_URLS.floatingUiDom,
    key: "floatingUiDomJs",
    label: "vendor floating-ui dom",
    marker: "floating-ui-dom-1.7.4",
  },
  {
    url: GEN_UI_VENDOR_URLS.lucide,
    key: "lucideJs",
    label: "vendor lucide",
    marker: "lucide-1.17.0",
  },
  {
    url: GEN_UI_VENDOR_URLS.d3,
    key: "d3Js",
    label: "vendor d3",
    marker: "d3-7.9.0",
  },
];

function hasGenUiPlaceholder(html: string): boolean {
  return (
    html.includes(GEN_UI_RUNTIME_TOKEN) ||
    html.includes(GEN_UI_STYLES_SLOT) ||
    html.includes(GEN_UI_INNER_KIT_SLOT)
  );
}

function bodyFragment(html: string): string {
  const match = BODY_OPEN_RE.exec(html);
  if (!match) return html;
  return html.slice(match.index + match[0].length);
}

function requireAsset(value: string | undefined, label: string): void {
  if (typeof value !== "string" || value.trim().length === 0) {
    throw new GenUiInjectionError(`Gen UI sandbox asset is missing: ${label}`);
  }
}

function inlineVendorScript(source: string, options: { marker: string; id?: string }): string {
  const idAttr = options.id ? ` id="${options.id}"` : "";
  return `<script${idAttr} ${GEN_UI_VENDOR_MARKER_ATTR}="${options.marker}">${escapeInlineScript(source)}</script>`;
}

/**
 * Replace the kit's vendor slot comments with inline local vendor scripts.
 * Missing vendor sources fail closed, matching the other required assets.
 */
function inlineKitVendorSlots(
  kitHtml: string,
  vendor: Partial<GenUiVendorAssets> | undefined,
): string {
  let kit = kitHtml;
  for (const entry of KIT_VENDOR_SLOTS) {
    if (!kit.includes(entry.slot)) continue;
    const source = vendor?.[entry.key];
    requireAsset(source, entry.label);
    kit = kit.replace(entry.slot, () =>
      inlineVendorScript(source as string, { marker: entry.marker, id: entry.id }),
    );
  }
  return kit;
}

/* ------------------------- HTML lexical scanner ------------------------- */

interface ParsedTagTail {
  attrs: Map<string, string>;
  end: number;
  selfClosing: boolean;
  complete: boolean;
}

interface ParsedStartTag extends ParsedTagTail {
  name: string;
}

function isAsciiWhitespaceChar(ch: string | undefined): boolean {
  return ch === " " || ch === "\t" || ch === "\n" || ch === "\f" || ch === "\r";
}

function isAsciiAlphaCode(code: number): boolean {
  return (code >= 65 && code <= 90) || (code >= 97 && code <= 122);
}

/** Parse attributes from just after a tag name until the closing `>`. */
function parseTagTail(html: string, start: number): ParsedTagTail {
  const attrs = new Map<string, string>();
  let j = start;
  let complete = false;
  let selfClosing = false;
  const length = html.length;
  while (j < length) {
    while (j < length && isAsciiWhitespaceChar(html[j])) j++;
    if (j >= length) break;
    const ch = html[j]!;
    if (ch === ">") {
      j++;
      complete = true;
      break;
    }
    if (ch === "/") {
      if (html[j + 1] === ">") {
        j += 2;
        complete = true;
        selfClosing = true;
        break;
      }
      j++;
      continue;
    }
    if (ch === "=") {
      j++;
      continue;
    }
    const nameStart = j;
    while (j < length) {
      const c = html[j]!;
      if (isAsciiWhitespaceChar(c) || c === "=" || c === ">" || c === "/") break;
      j++;
    }
    if (j === nameStart) {
      j++;
      continue;
    }
    const attrName = html.slice(nameStart, j).toLowerCase();
    while (j < length && isAsciiWhitespaceChar(html[j])) j++;
    let value = "";
    if (j < length && html[j] === "=") {
      j++;
      while (j < length && isAsciiWhitespaceChar(html[j])) j++;
      if (j < length) {
        const quote = html[j]!;
        if (quote === '"' || quote === "'") {
          j++;
          const close = html.indexOf(quote, j);
          if (close < 0) {
            value = html.slice(j);
            j = length;
          } else {
            value = html.slice(j, close);
            j = close + 1;
          }
        } else {
          const valueStart = j;
          while (j < length) {
            const c = html[j]!;
            if (isAsciiWhitespaceChar(c) || c === ">") break;
            j++;
          }
          value = html.slice(valueStart, j);
        }
      }
    }
    // Duplicate attributes are ignored after the first occurrence, like HTML.
    if (!attrs.has(attrName)) attrs.set(attrName, value);
  }
  return { attrs, end: j, selfClosing, complete };
}

function parseStartTag(html: string, start: number): ParsedStartTag | null {
  let j = start + 1;
  const nameStart = j;
  while (j < html.length) {
    const c = html[j]!;
    if (isAsciiWhitespaceChar(c) || c === "/" || c === ">") break;
    j++;
  }
  if (j === nameStart) return null;
  const name = html.slice(nameStart, j).toLowerCase();
  const tail = parseTagTail(html, j);
  return { name, ...tail };
}

/** Find the matching closing tag for a raw-text element, skipping its body. */
function findRawTextClose(
  html: string,
  contentStart: number,
  tagName: string,
): { start: number; end: number } | null {
  let search = contentStart;
  while (search < html.length) {
    const index = html.indexOf("</", search);
    if (index < 0) return null;
    const nameEnd = index + 2 + tagName.length;
    if (
      nameEnd < html.length &&
      html.slice(index + 2, nameEnd).toLowerCase() === tagName &&
      (isAsciiWhitespaceChar(html[nameEnd]) || html[nameEnd] === "/" || html[nameEnd] === ">")
    ) {
      const tail = parseTagTail(html, nameEnd);
      if (!tail.complete) return null;
      return { start: index, end: tail.end };
    }
    search = index + 2;
  }
  return null;
}

function skipComment(html: string, start: number): number {
  if (html[start + 4] === ">") return start + 5;
  if (html[start + 4] === "-" && html[start + 5] === ">") return start + 6;
  let search = start + 4;
  while (search < html.length) {
    const end = html.indexOf("--", search);
    if (end < 0) return html.length;
    if (html[end + 2] === ">") return end + 3;
    if (html[end + 2] === "!" && html[end + 3] === ">") return end + 4;
    search = end + 1;
  }
  return html.length;
}

/**
 * HTML bogus comment / bogus declaration state: consume everything through the
 * first `>` (or to EOF). Quotes do not shield `>` from the tokenizer. Used for
 * `<!...`/`<?...` declarations (including `<![CDATA[` in plain HTML, which the
 * HTML tokenizer treats as a bogus comment rather than foreign-content CDATA)
 * and for `</` followed by a non-ASCII-alpha character.
 */
function skipBogusComment(html: string, start: number): number {
  const end = html.indexOf(">", start);
  return end < 0 ? html.length : end + 1;
}

function skipEndTag(html: string, start: number): number {
  let j = start + 2;
  while (j < html.length) {
    const c = html[j]!;
    if (isAsciiWhitespaceChar(c) || c === "/" || c === ">") break;
    j++;
  }
  return parseTagTail(html, j).end;
}

/** Elements whose content is raw text (or escapable raw text) to the tokenizer. */
const RAW_TEXT_ELEMENTS = new Set([
  "script",
  "style",
  "textarea",
  "title",
  "xmp",
  "iframe",
  "noembed",
  "noframes",
  "noscript",
]);

const FRAGMENT_VENDORS_BY_URL = new Map(
  FRAGMENT_VENDOR_SCRIPTS.map((entry) => [entry.url, entry] as const),
);

/**
 * Rewrite author-fragment `<script src="<manifest url>"></script>` tags to
 * inline local vendor scripts, mirroring upstream's `resolveGenUiVendorRedirect`
 * (exact URL match only; arbitrary CDN URLs are left untouched and degrade
 * offline). The rewrite runs on an HTML lexical scan so the URL is only matched
 * as the `src` attribute of a real, empty `<script>` element; comments,
 * attribute values, raw-text element bodies (`<style>`, `<textarea>`, `<title>`,
 * other scripts), and JavaScript strings inside scripts are never rewritten.
 *
 * Matching is exact and conservative: only a real, empty `<script>` element
 * whose `src` attribute equals a manifest URL is rewritten. The match is by
 * `src` alone, so tags carrying extra attributes are matched too, but none of
 * the original attributes (`defer`, `async`, `type="module"`, `nonce`,
 * `integrity`, `data-*`, ...) are preserved: the whole element is replaced by a
 * plain synchronous classic inline `<script>`, which changes semantics for
 * module/deferred tags (unsupported). Non-exact matches (entity-encoded URLs,
 * doubled-escape script text) are conservatively left untouched (offline
 * degradation) rather than widening the match.
 */
function inlineFragmentVendorScripts(
  html: string,
  vendor: Partial<GenUiVendorAssets> | undefined,
): string {
  if (!FRAGMENT_VENDOR_SCRIPTS.some((entry) => html.includes(entry.url))) return html;
  let out = "";
  let last = 0;
  let i = 0;
  const length = html.length;
  while (i < length) {
    const lt = html.indexOf("<", i);
    if (lt < 0) break;
    i = lt;
    if (html.startsWith("<!--", i)) {
      i = skipComment(html, i);
      continue;
    }
    if (html.startsWith("<!", i) || html.startsWith("<?", i)) {
      // Bogus comment up to the first `>`: matches the HTML tokenizer for
      // declarations with quotes and for `<![CDATA[` in plain HTML (no foreign
      // content tracking here; SVG/MathML CDATA is not matched as a script).
      i = skipBogusComment(html, i + 2);
      continue;
    }
    if (html.startsWith("</", i)) {
      if (i + 2 < length && isAsciiAlphaCode(html.charCodeAt(i + 2))) {
        i = skipEndTag(html, i);
      } else {
        // `</` followed by a non-ASCII-alpha character starts a bogus comment
        // that consumes through the first `>`.
        i = skipBogusComment(html, i + 2);
      }
      continue;
    }
    if (i + 1 < length && isAsciiAlphaCode(html.charCodeAt(i + 1))) {
      const tag = parseStartTag(html, i);
      if (!tag) {
        i += 1;
        continue;
      }
      if (tag.name === "plaintext") {
        i = length;
        continue;
      }
      if (RAW_TEXT_ELEMENTS.has(tag.name)) {
        const close = findRawTextClose(html, tag.end, tag.name);
        const elementEnd = close ? close.end : length;
        if (tag.name === "script" && close) {
          const src = tag.attrs.get("src");
          const entry = src === undefined ? undefined : FRAGMENT_VENDORS_BY_URL.get(src);
          if (entry && /^\s*$/.test(html.slice(tag.end, close.start))) {
            const source = vendor?.[entry.key];
            requireAsset(source, entry.label);
            out +=
              html.slice(last, i) +
              inlineVendorScript(source as string, { marker: entry.marker });
            last = elementEnd;
          }
        }
        i = elementEnd;
        continue;
      }
      i = tag.end;
      continue;
    }
    i += 1;
  }
  return last === 0 ? html : out + html.slice(last);
}

export interface InjectGenUiSandboxHtmlInput {
  html: string;
  assets: GenUiAssets;
  /** Test seam; defaults to `GEN_UI_SANDBOX_HTML_MAX_BYTES`. */
  maxBytes?: number;
}

/**
 * Replace the Gen UI placeholders with inlined runtime/style/inner-kit assets.
 *
 * - HTML without any placeholder is returned unchanged (legacy/already-injected
 *   documents and all non-Gen-UI content must not regress).
 * - Any placeholder presence switches to fail-closed validation: a missing or
 *   malformed runtime tag, missing required asset, missing inner-kit slot when
 *   an inner kit is configured, or any residual placeholder throws
 *   `GenUiInjectionError`. The caller must not register the raw document.
 */
export function injectGenUiSandboxHtml(input: InjectGenUiSandboxHtmlInput): string {
  const { html, assets } = input;
  const maxBytes = input.maxBytes ?? GEN_UI_SANDBOX_HTML_MAX_BYTES;
  if (!hasGenUiPlaceholder(html)) return html;

  requireAsset(assets.runtimeJs, "runtime");
  const runtimeMatches = html.match(RUNTIME_TAG_RE) ?? [];
  if (runtimeMatches.length === 0) {
    throw new GenUiInjectionError(
      "Gen UI document has an unrecognized runtime slot: expected <script src=\"__WITCODE_GEN_UI_RUNTIME__\"></script>",
    );
  }
  if (runtimeMatches.length > 1) {
    throw new GenUiInjectionError("Gen UI document contains multiple runtime slots");
  }

  let out = inlineFragmentVendorScripts(html, assets.vendor);

  if (out.includes(GEN_UI_STYLES_SLOT)) {
    requireAsset(assets.stylesCss, "styles");
    const styleMarkup = `<style>${escapeInlineStyle(assets.stylesCss)}\n${GEN_UI_ROOT_VARIABLES}</style>`;
    out = out.replace(GEN_UI_STYLES_SLOT, () => styleMarkup);
  }

  const runtimeMarkup = `<script>${escapeInlineScript(assets.runtimeJs)}</script>`;
  out = out.replace(RUNTIME_TAG_RE, () => runtimeMarkup);

  const hasKitSlot = out.includes(GEN_UI_INNER_KIT_SLOT);
  if (assets.innerKitHtml.trim().length > 0) {
    const index = out.lastIndexOf(GEN_UI_INNER_KIT_SLOT);
    if (index < 0) {
      throw new GenUiInjectionError("Gen UI document is missing its inner kit slot");
    }
    const kitMarkup =
      inlineKitVendorSlots(
        assets.innerKitHtml.replace(GEN_UI_INLINE_FRAGMENT_MARKER, ""),
        assets.vendor,
      ) + GEN_UI_SCROLLBAR_STYLE;
    out = out.slice(0, index) + kitMarkup + out.slice(index + GEN_UI_INNER_KIT_SLOT.length);
  } else if (hasKitSlot) {
    const index = out.lastIndexOf(GEN_UI_INNER_KIT_SLOT);
    out = out.slice(0, index) + out.slice(index + GEN_UI_INNER_KIT_SLOT.length);
  }

  if (VIZ_CALENDAR_RE.test(bodyFragment(html))) {
    requireAsset(assets.calendarJs, "calendar");
    const headClose = HEAD_CLOSE_RE.exec(out);
    if (!headClose) {
      throw new GenUiInjectionError("Gen UI document with viz-calendar is missing </head>");
    }
    const calendarMarkup = `<script>${escapeInlineScript(assets.calendarJs)}</script>`;
    out = out.slice(0, headClose.index) + calendarMarkup + out.slice(headClose.index);
  }

  for (const marker of [
    GEN_UI_RUNTIME_TOKEN,
    GEN_UI_STYLES_SLOT,
    GEN_UI_INNER_KIT_SLOT,
    GEN_UI_VENDOR_SLOTS.floatingUiCore,
    GEN_UI_VENDOR_SLOTS.floatingUiDom,
    GEN_UI_VENDOR_SLOTS.lucide,
  ]) {
    if (out.includes(marker)) {
      throw new GenUiInjectionError(`Gen UI injection left placeholder: ${marker}`);
    }
  }

  if (new TextEncoder().encode(out).byteLength > maxBytes) {
    throw new GenUiInjectionError(
      `Gen UI sandbox HTML exceeds the ${maxBytes} byte limit after injection`,
    );
  }
  return out;
}
