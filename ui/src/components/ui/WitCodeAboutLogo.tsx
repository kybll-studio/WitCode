import { cn } from "@/components/lib/utils.js";

export function WitCodeAboutLogo({ className }: { className?: string }) {
  return (
    <svg
      xmlns="http://www.w3.org/2000/svg"
      width="256"
      height="256"
      fill="none"
      viewBox="0 0 256 256"
      className={cn("shrink-0 text-current", className)}
      aria-hidden="true"
      focusable="false"
    >
      <path
        d="M60 70 L92 186 L128 82 L164 186 L196 70"
        fill="none"
        stroke="currentColor"
        strokeWidth={32}
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

// WitCode 文字标志：使用通用无衬线字体渲染，textLength 固定总宽度，
// 避免不同平台回退字体造成宽度漂移或溢出；颜色继承 currentColor 以适配深浅主题。
export function WitCodeWordmarkLogo({ className }: { className?: string }) {
  return (
    <svg
      width="300"
      height="54"
      viewBox="0 0 300 54"
      fill="none"
      xmlns="http://www.w3.org/2000/svg"
      className={cn("shrink-0 text-current", className)}
      aria-hidden="true"
      focusable="false"
    >
      <text
        x="9"
        y="50.5"
        textLength="282"
        lengthAdjust="spacingAndGlyphs"
        fontFamily="'Segoe UI', system-ui, -apple-system, sans-serif"
        fontSize="66"
        fontWeight="600"
        letterSpacing="-1.2"
        fill="currentColor"
      >
        WitCode
      </text>
    </svg>
  );
}
