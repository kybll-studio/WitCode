import type { ReactNode } from "react";

/**
 * 模型触发器在“模型名”与“菜单展开态（选择模型 + 图标）”之间切换的容器。
 *
 * 旧实现同样使用 AnimatePresence `mode="popLayout"` + y/opacity 翻滚；展开/关闭菜单时
 * 进出两层文字叠在同一触发器内，配合按钮宽度切换会出现明显闪烁。这里保留
 * `data-composer-trigger-frame` 锚点与布局类，直接切换内容，不再播放位移/淡出动画。
 */
export function ComposerTriggerTransition({
  open,
  children,
}: {
  open: boolean;
  children: ReactNode;
}) {
  return (
    <span className="relative flex min-w-0 flex-1 items-center overflow-hidden">
      <span
        data-composer-trigger-frame={open ? "open" : "closed"}
        className="relative flex h-[1.3em] w-full min-w-0 items-center gap-1 group-data-[composer-model-icon=true]/toolbar:transform-none! group-data-[composer-model-icon=true]/toolbar:opacity-100!"
      >
        {children}
      </span>
    </span>
  );
}
