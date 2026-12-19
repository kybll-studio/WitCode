import { cn } from "@/components/lib/utils.js";

/**
 * 工具栏单行标签（模型名 / 思考强度 / 模式）。
 *
 * 旧实现用 AnimatePresence `mode="popLayout"` + 上下位移与透明度翻滚：
 * popLayout 会把退出项改为绝对定位，容器宽度立即塌到新文案宽度；同时进出两层
 * 半透明文字叠在同一 1.3em 行内，200ms 内文字被裁切、变淡，看起来就是“闪烁/抖一下”。
 * 标签切换本身就是即时的状态反馈，这里直接原子替换，只保留相同的单行高度与截断约束。
 */
export function RollingToolbarLabel({
  label,
  className,
  prefix,
  prefixClassName,
  value,
}: {
  label: string;
  className?: string;
  prefix?: string;
  prefixClassName?: string;
  value?: string;
}) {
  const content =
    prefix !== undefined && value !== undefined ? (
      <>
        <span className={prefixClassName}>{prefix}</span>
        <span>{value}</span>
      </>
    ) : (
      label
    );

  return (
    <span
      className={cn(
        "relative inline-flex h-[1.3em] min-w-0 items-center overflow-hidden leading-[1.25]",
        className,
      )}
      title={label}
    >
      <span className="inline-flex min-w-0 whitespace-nowrap leading-[1.25]">{content}</span>
    </span>
  );
}
