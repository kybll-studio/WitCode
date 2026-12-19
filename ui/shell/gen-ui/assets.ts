import runtimeJs from "./runtime/gen-ui-runtime.js?raw";
// Stored with a `.txt` suffix: Vitest replaces any `.css?query` import with an
// empty stub unless CSS processing is enabled, while the production Vite
// `?raw` loader returns the raw text for any extension. The file content is
// still the upstream visualize.css (sha256 checked against runtime-manifest).
import visualizeCss from "./assets/visualize.css.txt?raw";
import innerKitHtml from "./assets/visualize.html?raw";
import calendarJs from "./assets/calendar.js?raw";
import floatingUiCoreJs from "./assets/vendor/floating-ui-core-1.7.3.min.js?raw";
import floatingUiDomJs from "./assets/vendor/floating-ui-dom-1.7.4.min.js?raw";
import lucideJs from "./assets/vendor/lucide-1.17.0.js?raw";
import d3Js from "./assets/vendor/d3-7.9.0.min.js?raw";
import type { GenUiAssets } from "./inject.js";

/**
 * Bundled Gen UI sandbox assets, imported with Vite's built-in `?raw` loader.
 *
 * The sandbox content document runs in an opaque origin (`sandbox` without
 * `allow-same-origin`), where CSP `'self'` matches nothing; everything the
 * document needs must therefore be inlined by `injectGenUiSandboxHtml`. The
 * vendor libraries are inlined too, so the kit no longer depends on `unpkg.com`
 * and offline/non-networked sandboxes render completely.
 */
export const GEN_UI_SANDBOX_ASSETS: GenUiAssets = Object.freeze({
  runtimeJs,
  stylesCss: visualizeCss,
  innerKitHtml,
  calendarJs,
  vendor: Object.freeze({
    floatingUiCoreJs,
    floatingUiDomJs,
    lucideJs,
    d3Js,
  }),
});
