import { useWitCodeIntl } from "@/i18n/IntlProvider.js";
import {
  resetConversationContentWidthPx,
  setConversationContentWidthPx,
  useConversationContentWidthPx,
} from "@/lib/conversationWidthPreferences.js";
import { SettingsGroupCard, SettingsRow } from "@/settings/SettingsPageParts.js";
import { Button } from "@/components/ui/button.js";
import {
  CONVERSATION_CONTENT_WIDTH_STEP_PX,
  DEFAULT_CONVERSATION_CONTENT_WIDTH_PX,
  MAX_CONVERSATION_CONTENT_WIDTH_PX,
  MIN_CONVERSATION_CONTENT_WIDTH_PX,
} from "@/v4/conversationLayout.js";

/**
 * 外观分区：主对话内容列（消息与输入框）的最大宽度。偏好存于 renderer 本地
 * localStorage，滑动时经 CSS 变量实时生效，并在重启与其他窗口间保持。
 */
export function ConversationWidthSetting() {
  const { intl } = useWitCodeIntl();
  const widthPx = useConversationContentWidthPx();
  const label = intl.formatMessage({ id: "settings.conversationWidth" });
  const valueLabel = intl.formatMessage(
    { id: "settings.conversationWidthValue" },
    { width: widthPx },
  );
  const isDefault = widthPx === DEFAULT_CONVERSATION_CONTENT_WIDTH_PX;

  return (
    <div className="space-y-6">
      <SettingsGroupCard>
        <SettingsRow
          searchId="settings.conversationWidth"
          label={label}
          description={intl.formatMessage({
            id: "settings.conversationWidthDescription",
          })}
          controlLayout="wide"
          control={
            <div className="flex w-full min-w-0 flex-col gap-2">
              <div className="flex w-full min-w-0 items-center gap-3">
                <input
                  type="range"
                  min={MIN_CONVERSATION_CONTENT_WIDTH_PX}
                  max={MAX_CONVERSATION_CONTENT_WIDTH_PX}
                  step={CONVERSATION_CONTENT_WIDTH_STEP_PX}
                  value={widthPx}
                  aria-label={label}
                  aria-valuetext={valueLabel}
                  data-testid="conversation-width-slider"
                  onChange={(event) => {
                    setConversationContentWidthPx(Number(event.currentTarget.value));
                  }}
                  className="h-1.5 min-w-0 flex-1 cursor-pointer appearance-none rounded-full bg-secondary accent-primary"
                />
                <span
                  data-testid="conversation-width-value"
                  className="min-w-16 text-right text-ui-base font-medium tabular-nums text-foreground"
                >
                  {valueLabel}
                </span>
              </div>
              <div className="flex items-center justify-end">
                <Button
                  type="button"
                  variant="ghost"
                  size="sm"
                  data-testid="conversation-width-reset"
                  disabled={isDefault}
                  onClick={() => {
                    resetConversationContentWidthPx();
                  }}
                  className="h-6 px-2 text-ui-xs text-foreground-subtle"
                >
                  {intl.formatMessage({ id: "settings.conversationWidthReset" })}
                </Button>
              </div>
            </div>
          }
        />
      </SettingsGroupCard>
    </div>
  );
}
