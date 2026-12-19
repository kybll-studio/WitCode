import { TriangleAlertIcon } from "lucide-react";
import { useWitCodeIntl } from "@/i18n/IntlProvider.js";
import {
  resolveTurnTerminationNotice,
  type TurnTerminationHeader,
} from "@/v4/turnTerminationModel.js";

/**
 * 轮尾非阻断终止提示。
 *
 * 此前 max_steps 只有 8，普通多工具轮会以 `error_max_turns` 静默收尾，
 * 界面上既没有“为什么停”也没有“怎么继续”，用户只能看到执行突然结束。
 */
export function TurnTerminationNotice({
  header,
}: {
  header: TurnTerminationHeader | undefined;
}) {
  const { intl } = useWitCodeIntl();
  const notice = resolveTurnTerminationNotice(header);
  if (!notice) return null;

  return (
    <div
      role="status"
      data-turn-termination={notice.kind}
      className="mx-auto flex w-full items-start gap-2 rounded-lg border border-[var(--color-border)]/60 bg-hover px-3 py-2 text-ui-base text-foreground-subtle"
    >
      <TriangleAlertIcon
        aria-hidden="true"
        className="mt-0.5 size-4 shrink-0 text-warning"
      />
      <span className="min-w-0 whitespace-pre-wrap break-words">
        {notice.count !== undefined
          ? intl.formatMessage({ id: notice.messageId }, { count: notice.count })
          : intl.formatMessage({ id: notice.messageId })}
      </span>
    </div>
  );
}