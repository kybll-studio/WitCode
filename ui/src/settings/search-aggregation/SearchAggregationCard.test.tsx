import { describe, expect, it, vi } from "vitest";

vi.mock("@/i18n/IntlProvider.js", () => ({
  useWitCodeIntl: () => ({
    intl: {
      formatMessage: (descriptor: { id: string }) => descriptor.id,
    },
    locale: "en-US",
  }),
}));
vi.mock("@/components/ui/select.js", () => ({
  Select: (props: Record<string, unknown>) => ({ type: "select", props }),
  SelectContent: (props: Record<string, unknown>) => ({ type: "select-content", props }),
  SelectItem: (props: Record<string, unknown>) => ({ type: "select-item", props }),
  SelectTrigger: (props: Record<string, unknown>) => ({ type: "select-trigger", props }),
  SelectValue: (props: Record<string, unknown>) => ({ type: "select-value", props }),
}));
vi.mock("@/components/ui/switch.js", () => ({
  Switch: (props: Record<string, unknown>) => ({ type: "switch", props }),
}));
vi.mock("@/components/ui/input.js", () => ({
  Input: (props: Record<string, unknown>) => ({ type: "input", props }),
}));
vi.mock("@/components/ui/button.js", () => ({
  Button: (props: Record<string, unknown>) => ({ type: "button", props }),
}));
vi.mock("@/components/ui/checkbox.js", () => ({
  Checkbox: (props: Record<string, unknown>) => ({ type: "checkbox", props }),
}));
vi.mock("@/settings/SettingsPageParts.js", () => ({
  SettingsGroupCard: (props: Record<string, unknown>) => ({ type: "settings-group", props }),
  SettingsRow: (props: Record<string, unknown>) => ({ type: "settings-row", props }),
}));

import {
  SearchAggregationCard,
  type SearchAggregationCardProps,
  type SearchAggregationDraftField,
} from "./SearchAggregationCard.js";

type TestElement = { type: string; props: Record<string, any> };

function isElement(value: unknown): value is { type: unknown; props?: Record<string, unknown> } {
  return Boolean(value) && typeof value === "object" && "type" in (value as object);
}

function renderDeep(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(renderDeep);
  if (!isElement(value)) return value;
  if (typeof value.type === "function") {
    return renderDeep((value.type as (props: Record<string, unknown>) => unknown)(value.props ?? {}));
  }
  const props: Record<string, unknown> = {};
  for (const [key, propValue] of Object.entries(value.props ?? {})) {
    props[key] = renderDeep(propValue);
  }
  return { type: String(value.type), props };
}

function collectElements(node: unknown, out: TestElement[] = []): TestElement[] {
  if (Array.isArray(node)) {
    for (const item of node) collectElements(item, out);
    return out;
  }
  if (!isElement(node)) return out;
  const element: TestElement = { type: String(node.type), props: node.props ?? {} };
  out.push(element);
  for (const [key, propValue] of Object.entries(element.props)) {
    if (key === "children") continue;
    if (isElement(propValue) || Array.isArray(propValue)) collectElements(propValue, out);
  }
  collectElements(element.props.children, out);
  return out;
}

function textOf(node: unknown): string {
  if (typeof node === "string" || typeof node === "number") return String(node);
  if (Array.isArray(node)) return node.map(textOf).join("");
  if (!isElement(node)) return "";
  return textOf(node.props?.children);
}

function byTestId(tree: unknown, testId: string): TestElement | undefined {
  return collectElements(tree).find((element) => element.props["data-testid"] === testId);
}

function feedbackByRole(tree: unknown, role: "alert" | "status"): TestElement | undefined {
  return collectElements(tree).find(
    (element) => element.type === "p" && element.props.role === role,
  );
}

function proxyModeSelect(tree: unknown): TestElement | undefined {
  return collectElements(tree).find(
    (element) =>
      element.type === "select" &&
      collectElements(element.props.children).some(
        (child) => child.props["data-testid"] === "settings-web-search-aggregate-proxy-mode",
      ),
  );
}

function makeField(
  draft: string,
  overrides: Partial<SearchAggregationDraftField> = {},
): SearchAggregationDraftField {
  return {
    draft,
    dirty: false,
    errorId: null,
    saving: false,
    handleChange: vi.fn(),
    handleBlur: vi.fn(),
    handleSave: vi.fn(async () => {}),
    ...overrides,
  };
}

function renderCard(overrides: Partial<SearchAggregationCardProps> = {}): {
  tree: unknown;
  props: SearchAggregationCardProps;
} {
  const props: SearchAggregationCardProps = {
    enabled: true,
    timeoutField: makeField("15000"),
    proxyMode: "auto",
    proxyUrlField: makeField(""),
    enginesField: makeField("baidu,bing,so,sogou,github"),
    onEnabledChange: vi.fn(),
    onProxyModeChange: vi.fn(),
    ...overrides,
  };
  return {
    tree: renderDeep(SearchAggregationCard(props)),
    props,
  };
}

describe("SearchAggregationCard", () => {
  it("renders the switch, timeout, proxy mode and eight engine checkboxes", () => {
    const { tree } = renderCard();

    expect(byTestId(tree, "settings-web-search-aggregate-enabled")?.props.checked).toBe(true);
    expect(byTestId(tree, "settings-web-search-aggregate-timeout-input")?.props.value).toBe(
      "15000",
    );
    expect(proxyModeSelect(tree)?.props.value).toBe("auto");
    const checkboxes = collectElements(tree).filter((element) => element.type === "checkbox");
    expect(checkboxes).toHaveLength(8);
    expect(
      checkboxes.filter((checkbox) => checkbox.props.checked === true).map(
        (checkbox) => checkbox.props["data-testid"],
      ),
    ).toEqual([
      "settings-web-search-aggregate-engine-baidu",
      "settings-web-search-aggregate-engine-bing",
      "settings-web-search-aggregate-engine-so",
      "settings-web-search-aggregate-engine-sogou",
      "settings-web-search-aggregate-engine-github",
    ]);
    // 手动代理行始终渲染，自动模式下输入与保存均禁用。
    expect(byTestId(tree, "settings-web-search-aggregate-proxy-url-input")?.props.disabled).toBe(
      true,
    );
    expect(byTestId(tree, "settings-web-search-aggregate-proxy-url-save")?.props.disabled).toBe(
      true,
    );
    expect(byTestId(tree, "settings-web-search-aggregate-engines-fallback")).toBeUndefined();
  });

  it("calls the switch and proxy mode handlers", () => {
    const onEnabledChange = vi.fn();
    const onProxyModeChange = vi.fn();
    const { tree } = renderCard({
      enabled: false,
      onEnabledChange,
      onProxyModeChange,
    });

    expect(byTestId(tree, "settings-web-search-aggregate-enabled")?.props.checked).toBe(false);
    byTestId(tree, "settings-web-search-aggregate-enabled")?.props.onCheckedChange(true);
    expect(onEnabledChange).toHaveBeenCalledWith(true);

    proxyModeSelect(tree)?.props.onValueChange("manual");
    expect(onProxyModeChange).toHaveBeenCalledWith("manual");
    proxyModeSelect(tree)?.props.onValueChange("system");
    expect(onProxyModeChange).toHaveBeenCalledTimes(1);
  });

  it("shows the manual proxy row only in manual mode and renders field errors", () => {
    const { tree } = renderCard({
      proxyMode: "manual",
      timeoutField: makeField("abc", {
        dirty: true,
        errorId: "settings.webSearchAggregateTimeoutError.integer",
      }),
      proxyUrlField: makeField("file:///etc/passwd", {
        dirty: true,
        errorId: "settings.webSearchAggregateProxyUrlError.invalidScheme",
      }),
    });

    expect(byTestId(tree, "settings-web-search-aggregate-proxy-url-input")?.props.value).toBe(
      "file:///etc/passwd",
    );
    expect(byTestId(tree, "settings-web-search-aggregate-proxy-url-input")?.props.disabled).toBe(
      false,
    );
    expect(byTestId(tree, "settings-web-search-aggregate-proxy-url-save")?.props.disabled).toBe(
      false,
    );
    expect(textOf(feedbackByRole(tree, "alert")?.props.children)).toBe(
      "settings.webSearchAggregateTimeoutError.integer",
    );
    expect(
      collectElements(tree)
        .filter((element) => element.type === "p" && element.props.role === "alert")
        .map((element) => textOf(element.props.children)),
    ).toEqual([
      "settings.webSearchAggregateTimeoutError.integer",
      "settings.webSearchAggregateProxyUrlError.invalidScheme",
    ]);
  });

  it("toggles an engine through the draft string and shows the fallback hint when empty", () => {
    const enginesField = makeField("baidu,bing,so,sogou,github");
    const { tree } = renderCard({ enginesField });

    byTestId(tree, "settings-web-search-aggregate-engine-google")?.props.onCheckedChange(true);
    expect(enginesField.handleChange).toHaveBeenCalledWith("baidu,bing,so,sogou,github,google");

    byTestId(tree, "settings-web-search-aggregate-engine-github")?.props.onCheckedChange(false);
    expect(enginesField.handleChange).toHaveBeenLastCalledWith("baidu,bing,so,sogou");

    const { tree: emptyTree } = renderCard({
      enginesField: makeField("", { dirty: true }),
    });
    expect(byTestId(emptyTree, "settings-web-search-aggregate-engines-fallback")).toBeDefined();
  });

  it("shows saved feedback and calls save handlers when dirty", () => {
    const timeoutField = makeField("30000", {
      dirty: true,
      savedHintId: "settings.webSearchAggregateSaved",
    });
    const enginesField = makeField("baidu,bing", { dirty: true });
    const { tree } = renderCard({ timeoutField, enginesField });

    expect(byTestId(tree, "settings-web-search-aggregate-timeout-save")?.props.disabled).toBe(
      false,
    );
    byTestId(tree, "settings-web-search-aggregate-timeout-save")?.props.onClick();
    expect(timeoutField.handleSave).toHaveBeenCalledTimes(1);

    byTestId(tree, "settings-web-search-aggregate-engines-save")?.props.onClick();
    expect(enginesField.handleSave).toHaveBeenCalledTimes(1);
    expect(textOf(feedbackByRole(tree, "status")?.props.children)).toBe(
      "settings.webSearchAggregateSaved",
    );
  });
});