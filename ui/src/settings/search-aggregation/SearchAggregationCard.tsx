import { Checkbox } from "@/components/ui/checkbox.js";
import { Button } from "@/components/ui/button.js";
import { Input } from "@/components/ui/input.js";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select.js";
import { Switch } from "@/components/ui/switch.js";
import { useWitCodeIntl } from "@/i18n/IntlProvider.js";
import { SettingsGroupCard, SettingsRow } from "@/settings/SettingsPageParts.js";
import { SettingsFieldFeedback } from "@/settings/search-aggregation/SettingsFieldFeedback.js";
import {
  WEB_SEARCH_AGGREGATE_ENGINE_IDS,
  WEB_SEARCH_AGGREGATE_PROXY_MODES,
  decodeWebSearchAggregateEnginesDraft,
  isWebSearchAggregateProxyMode,
  toggleWebSearchAggregateEngineDraft,
  type WebSearchAggregateProxyMode,
} from "@/settings/search-aggregation/searchAggregationModel.js";

/** useSettingsDraftField 的结构化结果；卡片只消费，不持有状态机。 */
export type SearchAggregationDraftField = {
  draft: string;
  dirty: boolean;
  errorId: string | null;
  saving: boolean;
  savedHintId?: string;
  handleChange: (raw: string) => void;
  handleBlur: () => void;
  handleSave: () => Promise<void>;
};

export type SearchAggregationCardProps = {
  /** 聚合搜索总开关；关闭后模型调用 WebSearchAggregate 会得到配置错误。 */
  enabled: boolean;
  timeoutField: SearchAggregationDraftField;
  proxyMode: WebSearchAggregateProxyMode;
  proxyUrlField: SearchAggregationDraftField;
  enginesField: SearchAggregationDraftField;
  onEnabledChange: (enabled: boolean) => void;
  onProxyModeChange: (mode: WebSearchAggregateProxyMode) => void;
};

/**
 * 「搜索聚合」设置卡片：总开关（即时保存）、超时 / 手动代理地址 / 引擎多选
 * （草稿 + 保存按钮 + 字段级反馈）。所有字段的读写与 Host settings 快照同源。
 */
export function SearchAggregationCard({
  enabled,
  timeoutField,
  proxyMode,
  proxyUrlField,
  enginesField,
  onEnabledChange,
  onProxyModeChange,
}: SearchAggregationCardProps) {
  const { intl } = useWitCodeIntl();
  const saveLabel = intl.formatMessage({ id: "settings.webSearchAggregateSave" });
  const selectedEngines = decodeWebSearchAggregateEnginesDraft(enginesField.draft);

  return (
    <SettingsGroupCard>
      <SettingsRow
        searchId="settings.webSearchAggregate"
        label={intl.formatMessage({ id: "settings.webSearchAggregate" })}
        description={intl.formatMessage({
          id: enabled
            ? "settings.webSearchAggregateDescription"
            : "settings.webSearchAggregateDisabledHint",
        })}
        control={
          <Switch
            data-testid="settings-web-search-aggregate-enabled"
            aria-label={intl.formatMessage({ id: "settings.webSearchAggregate" })}
            checked={enabled}
            onCheckedChange={(checked) => onEnabledChange(checked)}
          />
        }
      />
      <SettingsRow
        searchId="settings.webSearchAggregateTimeout"
        label={intl.formatMessage({ id: "settings.webSearchAggregateTimeout" })}
        description={intl.formatMessage({
          id: "settings.webSearchAggregateTimeoutDescription",
        })}
        control={
          <Button
            type="button"
            size="lg"
            data-testid="settings-web-search-aggregate-timeout-save"
            disabled={!timeoutField.dirty || timeoutField.saving}
            onClick={() => void timeoutField.handleSave()}
          >
            {saveLabel}
          </Button>
        }
        detail={
          <>
            <Input
              size="lg"
              inputMode="numeric"
              value={timeoutField.draft}
              aria-label={intl.formatMessage({ id: "settings.webSearchAggregateTimeout" })}
              aria-invalid={Boolean(timeoutField.errorId)}
              data-testid="settings-web-search-aggregate-timeout-input"
              placeholder={intl.formatMessage({
                id: "settings.webSearchAggregateTimeoutPlaceholder",
              })}
              onChange={(event) => timeoutField.handleChange(event.currentTarget.value)}
              onBlur={timeoutField.handleBlur}
              onKeyDown={(event) => {
                if (event.key === "Enter" && timeoutField.dirty && !timeoutField.saving) {
                  void timeoutField.handleSave();
                }
              }}
              className="max-w-[220px] font-mono"
            />
            <SettingsFieldFeedback
              errorId={timeoutField.errorId}
              savedHintId={timeoutField.savedHintId}
            />
          </>
        }
      />
      <SettingsRow
        searchId="settings.webSearchAggregateProxyMode"
        label={intl.formatMessage({ id: "settings.webSearchAggregateProxyMode" })}
        description={intl.formatMessage({
          id: "settings.webSearchAggregateProxyModeDescription",
        })}
        control={
          <Select
            value={proxyMode}
            onValueChange={(value) => {
              if (isWebSearchAggregateProxyMode(value)) onProxyModeChange(value);
            }}
          >
            <SelectTrigger
              size="lg"
              className="w-[200px] min-w-0 justify-between"
              data-testid="settings-web-search-aggregate-proxy-mode"
              aria-label={intl.formatMessage({ id: "settings.webSearchAggregateProxyMode" })}
            >
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              {WEB_SEARCH_AGGREGATE_PROXY_MODES.map((mode) => (
                <SelectItem key={mode} value={mode}>
                  {intl.formatMessage({
                    id: `settings.webSearchAggregateProxyMode.${mode}`,
                  })}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        }
      />
      {/* 手动代理行始终渲染：设置搜索可直接定位；非 manual 模式禁用输入与保存，说明文字保留。 */}
      <SettingsRow
        searchId="settings.webSearchAggregateProxyUrl"
        label={intl.formatMessage({ id: "settings.webSearchAggregateProxyUrl" })}
        description={intl.formatMessage({
          id: "settings.webSearchAggregateProxyUrlDescription",
        })}
        control={
          <Button
            type="button"
            size="lg"
            data-testid="settings-web-search-aggregate-proxy-url-save"
            disabled={
              proxyMode !== "manual" || !proxyUrlField.dirty || proxyUrlField.saving
            }
            onClick={() => void proxyUrlField.handleSave()}
          >
            {saveLabel}
          </Button>
        }
        detail={
          <>
            <Input
              size="lg"
              value={proxyUrlField.draft}
              disabled={proxyMode !== "manual"}
              aria-label={intl.formatMessage({ id: "settings.webSearchAggregateProxyUrl" })}
              aria-invalid={Boolean(proxyUrlField.errorId)}
              data-testid="settings-web-search-aggregate-proxy-url-input"
              placeholder={intl.formatMessage({
                id: "settings.webSearchAggregateProxyUrlPlaceholder",
              })}
              onChange={(event) => proxyUrlField.handleChange(event.currentTarget.value)}
              onBlur={proxyUrlField.handleBlur}
              onKeyDown={(event) => {
                if (event.key === "Enter" && proxyUrlField.dirty && !proxyUrlField.saving) {
                  void proxyUrlField.handleSave();
                }
              }}
              className="max-w-[520px] font-mono"
            />
            <SettingsFieldFeedback
              errorId={proxyUrlField.errorId}
              savedHintId={proxyUrlField.savedHintId}
            />
          </>
        }
      />
      <SettingsRow
        searchId="settings.webSearchAggregateEngines"
        label={intl.formatMessage({ id: "settings.webSearchAggregateEngines" })}
        description={intl.formatMessage({
          id: "settings.webSearchAggregateEnginesDescription",
        })}
        control={
          <Button
            type="button"
            size="lg"
            data-testid="settings-web-search-aggregate-engines-save"
            disabled={!enginesField.dirty || enginesField.saving}
            onClick={() => void enginesField.handleSave()}
          >
            {saveLabel}
          </Button>
        }
        detail={
          <>
            <div className="grid grid-cols-2 gap-x-4 gap-y-2 sm:grid-cols-4">
              {WEB_SEARCH_AGGREGATE_ENGINE_IDS.map((id) => (
                <label
                  key={id}
                  className="flex items-center gap-2 text-ui-base text-foreground"
                >
                  <Checkbox
                    data-testid={`settings-web-search-aggregate-engine-${id}`}
                    checked={selectedEngines.includes(id)}
                    disabled={enginesField.saving}
                    onCheckedChange={(checked) =>
                      enginesField.handleChange(
                        toggleWebSearchAggregateEngineDraft(
                          enginesField.draft,
                          id,
                          checked === true,
                        ),
                      )
                    }
                  />
                  <span>
                    {intl.formatMessage({ id: `settings.webSearchAggregateEngine.${id}` })}
                  </span>
                </label>
              ))}
            </div>
            {selectedEngines.length === 0 ? (
              <p
                data-testid="settings-web-search-aggregate-engines-fallback"
                className="mt-2 text-ui-sm text-warning"
              >
                {intl.formatMessage({
                  id: "settings.webSearchAggregateEnginesFallbackHint",
                })}
              </p>
            ) : null}
            <SettingsFieldFeedback
              errorId={enginesField.errorId}
              savedHintId={enginesField.savedHintId}
            />
          </>
        }
      />
    </SettingsGroupCard>
  );
}