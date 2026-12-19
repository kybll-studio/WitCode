import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import type { ProviderSettingsView } from "@witcode/services";

vi.mock("@/i18n/IntlProvider.js", () => ({
  useWitCodeIntl: () => ({
    intl: { formatMessage: (descriptor: { id: string }) => descriptor.id },
    locale: "en-US",
  }),
}));

vi.mock("@/ControlHintTooltip.js", () => ({
  ControlHintTooltip: ({ children }: { children?: ReactNode }) => <>{children}</>,
}));

vi.mock("./ProviderLogo.js", () => ({
  ProviderLogo: () => <span data-provider-logo />,
}));

vi.mock("./ProviderDetailFeedback.js", () => ({
  useProviderDetailFeedback: () => ({
    dismissFeedback: vi.fn(),
    showFeedback: vi.fn(),
  }),
}));

import {
  filterProviderTemplatePickerTemplates,
  ProviderTemplatePicker,
} from "./ProviderTemplatePicker.js";

const template = (templateId: string, name: string) => ({
  templateId,
  templateNameMap: { "en-US": name },
  config: { logo: { type: "builtin", key: templateId } },
});

const templates = [
  template("bigmodel-api", "BigModel Coding Plan"),
  template("zai-api", "Z.ai Coding Plan"),
  template("bigmodel-standard-api", "BigModel API"),
  template("zai-standard-api", "Z.ai API"),
  template("moonshot-kimi", "Kimi"),
] as unknown as ProviderSettingsView["providerTemplates"];

describe("ProviderTemplatePicker", () => {
  it("drops account-login-only Coding Plan templates and keeps API Key presets", () => {
    expect(filterProviderTemplatePickerTemplates(templates).map((item) => item.templateId)).toEqual(
      ["bigmodel-standard-api", "zai-standard-api", "moonshot-kimi"],
    );
  });

  it("renders one merged preset group with API Key templates and the custom entry", () => {
    const html = renderToStaticMarkup(
      <ProviderTemplatePicker
        templates={templates}
        onBack={() => {}}
        onCreateFromTemplate={async () => {}}
        onCreateCustom={async () => {}}
        creating={false}
      />,
    );

    expect(html.match(/data-provider-template-group=/g)).toHaveLength(1);
    expect(html).toContain('data-provider-template-group="preset"');
    expect(html).toContain("settings.modelProvider.templateGroup.preset");
    expect(html).not.toContain("settings.modelProvider.templateGroup.zhipu");
    expect(html).not.toContain("settings.modelProvider.templateGroup.other");

    expect(html).toContain('data-testid="model-provider-template-item-bigmodel-standard-api"');
    expect(html).toContain('data-testid="model-provider-template-item-zai-standard-api"');
    expect(html).toContain('data-testid="model-provider-template-item-moonshot-kimi"');
    expect(html).toContain('data-testid="model-provider-template-item-custom"');

    expect(html).not.toContain('data-testid="model-provider-template-item-bigmodel-api"');
    expect(html).not.toContain('data-testid="model-provider-template-item-zai-api"');
  });
});