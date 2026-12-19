import { fileURLToPath } from "node:url";
import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import tailwindcss from "@tailwindcss/vite";
import { pdfJsCMapsPlugin } from "./vite/pdfJsCMapsPlugin.ts";

const resolveHere = (relativePath: string): string =>
  fileURLToPath(new URL(relativePath, import.meta.url));

export default defineConfig(({ mode }) => ({
  // Tauri / WebView 加载本地 dist 资源需要相对路径。
  base: "./",
  plugins: [pdfJsCMapsPlugin(), react(), tailwindcss()],
  resolve: {
    alias: [
      // 上游 packages/ui 源码内部使用 `@/...` 指向自己的 src；这里保持源码不变。
      { find: "@", replacement: resolveHere("./src") },
      { find: /^@witcode\/ui\/styles\.css$/, replacement: resolveHere("./src/styles.css") },
      { find: /^@witcode\/ui$/, replacement: resolveHere("./src/index.ts") },
      // Recharts 依赖 d3-shape@3.x，需要 d3-path 3.x 的 Path 导出；
      // hoisted node_modules 里可能存在旧 d3-path@1.x，显式固定解析边界。
      // 注：d3-path@3.1.1 发布包只含 dist/d3-path.mjs（上游写的是 src/index.js）。
      { find: "d3-path", replacement: resolveHere("./node_modules/d3-path/dist/d3-path.mjs") },
      // pdf.js legacy 构建自带 polyfill（Chrome < 126 的 URL.parse / Promise.withResolvers）。
      { find: /^pdfjs-dist$/, replacement: "pdfjs-dist/legacy/build/pdf.mjs" },
      {
        find: /^pdfjs-dist\/build\/pdf\.worker\.min\.mjs(?=$|\?)/,
        replacement: "pdfjs-dist/legacy/build/pdf.worker.min.mjs",
      },
    ],
  },
  optimizeDeps: {
    include: ["react", "react-dom", "react/jsx-runtime", "react/jsx-dev-runtime"],
    exclude: ["pdfjs-dist"],
  },
  worker: {
    rollupOptions: {
      // @pierre/diffs 的 worker 入口依赖 import 后注册 message 监听，
      // 关闭 worker 子构建的摇树，避免 worker 被摇成 0B。
      treeshake: false,
    },
  },
  define: {
    __WITCODE_VERSION__: JSON.stringify("1.0.0"),
    __WITCODE_MIN_COMPATIBLE_VERSION__: JSON.stringify("4.2.0"),
    __WITCODE_COMMIT__: JSON.stringify("82a618d4"),
    __WITCODE_ENV__: JSON.stringify("test"),
  },
  server: {
    port: 5173,
  },
  build: {
    outDir: "dist",
    // Web 端用 hidden sourcemap 便于错误上报；当前基线先不产 map，避免 dist 膨胀 120MB+。
    sourcemap: false,
  },
}));
