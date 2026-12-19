import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import {
  DEFAULT_EMBEDDED_BROWSER_VIEWPORT_PREFERENCE,
  type IPlatformService,
} from "@witcode/shared";
import type { IServiceAccessor } from "@witcode/services";
import { WitCodeIntlProvider } from "@/i18n/IntlProvider.js";
import { PlatformProvider } from "@/hooks/usePlatform.js";
import { ServiceProvider } from "@/hooks/useServices.js";
import { TooltipProvider } from "@/components/ui/tooltip.js";
import {
  INITIAL_BROWSER_STATE,
  type BrowserState,
} from "@/embeddedBrowserHelpers.js";
import { TabStoreProvider } from "@/store/TabStoreProvider.js";
import { BrowserViewportSurface } from "@/browser-use/BrowserViewportSurface.js";
import { UnifiedBrowserView } from "@/browser-use/UnifiedBrowserView.js";

const HUMAN_TAB_KEY = "browser:04acdee3-human";

function renderSurface(
  overrides: Partial<Parameters<typeof BrowserViewportSurface>[0]> = {},
): string {
  const browserState: BrowserState = {
    ...INITIAL_BROWSER_STATE,
    currentUrl: "https://www.baidu.com/",
    isReady: true,
  };
  const props: Parameters<typeof BrowserViewportSurface>[0] = {
    tabId: HUMAN_TAB_KEY,
    browserRegionRef: { current: null },
    browserState,
    desktopZoomFactor: 1,
    isResidencyRestore: false,
    formatMessage: ({ id }) => id,
    isEmptyBrowserState: false,
    isComposed: true,
    isResponsiveMode: false,
    onRetryGuest: () => {},
    onRetryLoad: () => {},
    onViewportResize: () => {},
    onViewportSizeChange: () => {},
    onWebviewRef: () => {},
    shouldMountWebview: true,
    showResizeWarning: false,
    webviewGeneration: 0,
    viewportSize: { width: 1024, height: 768 },
    viewportZoom: "fit",
    ...overrides,
  };
  return renderToStaticMarkup(
    <WitCodeIntlProvider initialLocale="zh-CN">
      <BrowserViewportSurface {...props} />
    </WitCodeIntlProvider>,
  );
}

function extractWebviewTags(markup: string): string[] {
  return markup.match(/<witcode-webview\b[^>]*>/g) ?? [];
}

describe("BrowserViewportSurface", () => {
  it("puts the browser key on the webview element for human browser tabs", () => {
    const tags = extractWebviewTags(renderSurface());
    expect(tags).toHaveLength(1);
    // Human tabs have no `data-browser-use-tab-id` ancestor: the element itself must carry
    // `data-tab-id` or the Tauri placeholder stays inert and the native WebView2 guest is never
    // attached (white pane regression).
    expect(tags[0]).toContain(`data-tab-id="${HUMAN_TAB_KEY}"`);
  });

  it("uses the same tab key after a guest generation swap", () => {
    const tags = extractWebviewTags(renderSurface({ webviewGeneration: 3 }));
    expect(tags).toHaveLength(1);
    expect(tags[0]).toContain(`data-tab-id="${HUMAN_TAB_KEY}"`);
  });

  it("does not render a webview before the deferred human guest is allowed to mount", () => {
    const markup = renderSurface({
      shouldMountWebview: false,
      isEmptyBrowserState: true,
    });
    expect(extractWebviewTags(markup)).toHaveLength(0);
    expect(markup).not.toContain(`data-tab-id="${HUMAN_TAB_KEY}"`);
  });
});

describe("UnifiedBrowserView human tab wiring", () => {
  function renderHumanBrowserView(browserKey: string): string {
    const platform = {
      getDesktopZoomLevel: async () => ({ zoomLevel: 0 }),
      onDesktopZoomLevelChanged: () => () => {},
    } as unknown as IPlatformService;
    const services = {
      pluginManagementService: {},
    } as unknown as IServiceAccessor;
    return renderToStaticMarkup(
      <WitCodeIntlProvider initialLocale="zh-CN">
        <TooltipProvider>
          <PlatformProvider platform={platform}>
            <ServiceProvider services={services}>
              <TabStoreProvider>
                <UnifiedBrowserView
                  browserKey={browserKey}
                  isVisible
                  isSelected
                  isCurrentTask
                  initialUrl="https://www.baidu.com/"
                  deferEmptyGuest
                  initialHumanViewportPreference={DEFAULT_EMBEDDED_BROWSER_VIEWPORT_PREFERENCE}
                  onHumanViewportPreferenceChange={() => {}}
                />
              </TabStoreProvider>
            </ServiceProvider>
          </PlatformProvider>
        </TooltipProvider>
      </WitCodeIntlProvider>,
    );
  }

  it("passes the human tab browserKey through to <witcode-webview data-tab-id>", () => {
    const markup = renderHumanBrowserView(HUMAN_TAB_KEY);
    const tags = extractWebviewTags(markup);
    expect(tags).toHaveLength(1);
    expect(tags[0]).toContain(`data-tab-id="${HUMAN_TAB_KEY}"`);
  });
});
