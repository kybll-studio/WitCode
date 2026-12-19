import { useWitCodeIntl } from "@/i18n/IntlProvider.js";

/**
 * 单字段保存反馈：优先展示字段级错误，否则展示“已保存”提示。
 * 与通用设置页代理/WebSearch 字段共用，避免各卡片各写一套错误样式。
 */
export function SettingsFieldFeedback({
  errorId,
  savedHintId,
}: {
  errorId: string | null;
  savedHintId?: string;
}) {
  const { intl } = useWitCodeIntl();
  if (errorId) {
    return (
      <p role="alert" className="mt-1.5 text-ui-sm text-destructive">
        {intl.formatMessage({ id: errorId })}
      </p>
    );
  }
  if (savedHintId) {
    return (
      <p role="status" className="mt-1.5 text-ui-sm text-foreground-subtle">
        {intl.formatMessage({ id: savedHintId })}
      </p>
    );
  }
  return null;
}