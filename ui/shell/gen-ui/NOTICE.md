# Gen UI 运行时资产来源与许可证说明

本目录下的 `assets/` 拷贝自上游 ZCode 仓库（[`zai-org/ZCode`](https://github.com/zai-org/ZCode)，版本 4.2.0，commit `82a618d4`）的
`apps/zcode-cli/packages/visualize-plugin/skills/visualize/assets/`，用于 WitCode Tauri
外壳的 Gen UI 沙箱内容文档内联注入。拷贝文件均按 LF 规范化；除下述为离线化而做的
本地修改外，字节内容与上游一致，并由 `ui/shell/gen-ui/inject.test.ts` 校验
`assets/runtime-manifest.json` / `assets/vendor/manifest.json` 中的 sha256。

## 本地修改（离线 vendor 内联）

沙箱内容 iframe 为 opaque origin（无 `allow-same-origin`，CSP `'self'` 不可用），且
Tauri shell 没有静态资源路由；为消除对 `unpkg.com` 的在线依赖，做了如下本地修改：

1. `assets/visualize.html` 中的 3 个外链 `<script src="https://unpkg.com/...">` 被替换为
   本地占位注释：
   - `<!--__WITCODE_GEN_UI_VENDOR_FLOATING_UI_CORE__-->` ← `@floating-ui/core@1.7.3`
   - `<!--__WITCODE_GEN_UI_VENDOR_FLOATING_UI_DOM__-->` ← `@floating-ui/dom@1.7.4`
   - `<!--__WITCODE_GEN_UI_VENDOR_LUCIDE__-->` ← `lucide@1.17.0`（替换时保留
     `id="witcode-visualization-lucide"` 以兼容 kit 内后续初始化脚本）
   除上述 3 行外，仅品牌标识（元素 id 与注释中的上游 URL）改为 WitCode（kit 内其余 URL
   仅出现在注释中，不产生网络加载）。
2. `assets/runtime-manifest.json` 的 `visualize.html` sha256 更新为修改后文件的哈希
   （`30046ca7…d25021`）；`visualize.css`、`calendar.js`、`tweak.js` 条目保持上游原值。
3. `inject.ts` 在注入时把 vendor 占位替换为 `<script>` 内联本地 `assets/vendor/*` 源码
   （经 `</script>` 安全转义）；同时把作者片段中 `src` 精确等于
   `assets/vendor/manifest.json` 所列 URL 的 `<script src="…"></script>` 标签
   （`floating-ui/core`、`floating-ui/dom`、`lucide`、`d3` 7.9.0）改写为内联本地脚本，
   对齐上游 Electron 的 `resolveGenUiVendorRedirect`。不在清单中的任意 CDN URL / 版本
   仍保持原样（离线时降级，不伪造替换）。
4. `assets.ts` 通过 Vite `?raw` 导入上述 vendor 文件并挂到
   `GEN_UI_SANDBOX_ASSETS.vendor`；注入输出带 `data-gen-ui-vendor="<包-版本>"` 标记。

## 拷贝的资产

| 本地文件 | 上游文件 | 说明 / 许可证 |
|---|---|---|
| `assets/visualize.css.txt` | `visualize.css` | Visualize 样式（仓库整体 Apache-2.0）。因 Vitest 默认把任意 `*.css?query` 导入替换为空模块，这里以 `.txt` 后缀存放，由 Vite `?raw` 原样导入；内容仍是上游 `visualize.css`（sha256 `f75125ca…c00a41`） |
| `assets/visualize.html` | `visualize.html` | Inner kit HTML（Apache-2.0）；**本地修改**：3 个 `unpkg.com` 脚本标签改为本地 vendor 占位注释（见上）；运行时注入时去掉 `<!--__INLINE_VISUALIZATION_FRAGMENT__-->` 占位、内联 vendor 并追加隐藏根滚动条样式 |
| `assets/calendar.js` | `calendar.js` | `viz-calendar` 自定义元素（Apache-2.0）；仅当片段出现 `viz-calendar` 时内联 |
| `assets/LICENSE.md` | `LICENSE.md` | 上游 Visualize 资源许可证说明 |
| `assets/runtime-manifest.json` | `runtime-manifest.json` | 运行时资产 sha256 清单（**本地修改**：`visualize.html` 哈希更新为修改后文件；`tweak.js` 未单独拷贝，Tweak 运行时已内联实现于 `runtime/gen-ui-runtime.js`） |
| `assets/vendor/manifest.json` | `vendor/manifest.json` | 第三方库清单与许可证/哈希 |
| `assets/vendor/*.js`、`*.LICENSE` | `vendor/*` | 第三方浏览器库及其许可证原文（见下表） |

## 第三方 vendor 库

| 文件 | 包 / 版本 | 许可证 | 许可证文件 | 注入位置 |
|---|---|---|---|---|
| `assets/vendor/floating-ui-core-1.7.3.min.js` | `@floating-ui/core` 1.7.3 | MIT | `floating-ui-core-1.7.3.min.js.LICENSE` | kit 占位 / 片段精确 URL |
| `assets/vendor/floating-ui-dom-1.7.4.min.js` | `@floating-ui/dom` 1.7.4 | MIT | `floating-ui-dom-1.7.4.min.js.LICENSE` | kit 占位 / 片段精确 URL |
| `assets/vendor/lucide-1.17.0.js` | `lucide` 1.17.0 | ISC | `lucide-1.17.0.js.LICENSE` | kit 占位 / 片段精确 URL |
| `assets/vendor/d3-7.9.0.min.js` | `d3` 7.9.0 | ISC | `d3-7.9.0.min.js.LICENSE` | 仅片段精确 URL（kit 不使用） |

`assets/vendor/` 的 JS 源码由 `inject.ts` 内联进注册文档，不再经 `unpkg.com` /
`cdn.jsdelivr.net` 在线加载；`d3` 仅在片段显式引用 manifest 中的精确 URL 时才内联，
避免每个文档无谓增加约 280 KB。`assets/vendor/*.js` 中出现的 `http://` 字符串仅为
XML/SVG 命名空间常量（非资源加载）。

## 自有文件

以下文件为 WitCode 自有实现，不含第三方代码：

- `inject.ts` / `inject.test.ts`
- `assets.ts` / `raw.d.ts`
- `runtime/gen-ui-runtime.js` / `runtime/gen-ui-runtime.d.ts` / `runtime/gen-ui-runtime.test.ts`
- `runtime/gen-ui-tweak.test.ts`

`runtime/gen-ui-runtime.js` 为单文件零依赖 IIFE，不引入任何 npm 依赖；协议常量对齐
`ui/vendor/witcode/shared/src/gen-ui/contract.ts`。其中的 Tweak 对象绑定运行时
（`globalThis.Tweak` → `witcode/gen-ui/tweak`）按上游 Apache-2.0 的
`packages/desktop/src/renderer/src/plugin-sandbox/genUiTweakRuntime.js` 行为与
`ui/vendor/witcode/shared/src/gen-ui/tweakProtocol.ts` 协议适配实现，未单独拷贝 `tweak.js`。
