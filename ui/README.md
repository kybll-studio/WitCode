# WitCode UI — 4.2.0 桌面界面 + 极薄 Tauri 装配壳

本目录承载 4.2.0（commit `82a618d4`）桌面 UI（React 19 + TypeScript + Vite +
Tailwind v4）。界面代码来自上游 `packages/ui/src`，运行时依赖的浏览器安全 workspace 包
以只读形式放在 `ui/vendor/witcode/`（含 v4.2 新增 `client` 包；Apache-2.0，来源与修改说明见
`vendor/witcode/README.md`）。

## 结构

- `src/` — 界面源码（与上游唯一差异：`src/styles.css` 的 Tailwind `@source`
  路径指向 `ui/node_modules/streamdown`）。
- `vendor/witcode/` — `@witcode/shared`、`services`、`rpc`、`provider`、`provider-node`、
  `design-runtime`、`session-control`、`cua`、`model-option-map`、`client` 只读依赖，
  去掉了测试/契约示例与 Node 原生重依赖。
- `shell/` — 极薄的 Tauri 传输/平台装配壳（不做任何业务模型映射或服务方法映射）：
  - `shell/main.tsx` — 入口：建立 Tauri RPC 协议 → `ChannelClient` →
    `RemoteServiceAccess`，挂载 `AppErrorBoundary + WitCodeIntlProvider + Root`。
  - `shell/tauriRpcProtocol.ts` — `@witcode/rpc` `IMessagePassingProtocol` 的 Tauri 实现
    （`witcode_rpc_open/send/close` + `witcode://rpc-frame` 事件）。
  - `shell/tauriRpcCodec.ts` — base64 帧编解码与事件 payload 校验纯函数。
  - `shell/tauriPlatform.ts` — `IPlatformService` 的 Tauri 通用平台桥实现
    （`witcode_platform_call/subscribe/unsubscribe` + `witcode://platform-event` 事件）。
  - `shell/CONTRACT.md` — 前后端传输/平台契约与当前状态。
  - `shell/*.test.ts` — 不依赖真实 Tauri 运行时的纯函数/协议测试。

旧 `ui/app/` 适配层、设置分区、业务映射与空桩已全部删除；`IServiceAccessor`
的所有业务调用统一通过原生 `ChannelClient`/`RemoteServiceAccess` 走 Rust
`ChannelServer`。

## 开发

```bash
pnpm --dir ui install   # vendor workspace + WitCode UI 依赖
npm run dev             # 在仓库根目录启动 Tauri dev（Vite 5173 + Rust）
```

单独前端：

```bash
pnpm --dir ui test
pnpm --dir ui run typecheck
pnpm --dir ui run build
```

## 与上游的差异

- `ui/src/**` 与上游 `packages/ui/src` 完整同步；唯一本地补丁为 `ui/src/styles.css` 的
  `@source "../node_modules/streamdown/dist/*.js"` 路径。
- `ui/vendor/witcode/**` 只做浏览器安全裁剪（去掉测试/示例/CONTRACT 文档、精简
  `package.json`、移除 Node 原生重依赖），未修改上游源码。
- 构建侧保留 `vite.config.ts` 的 Tauri 相对 `base`、`@`/`@witcode/ui` 别名、Recharts
  `d3-path` 固定、PDF.js legacy/CMap 构建补丁、worker 摇树关闭与版本 define（4.2.0 /
  `82a618d4`）。
- `shell/tauriPlatform.ts` 对尚未实现的能力不伪造成功：同步能力位按 Tauri 现状给真实值；
  异步方法未实现时由 Rust 平台桥 reject `Platform method not implemented: <name>`。

## 已知限制（Phase 0）

- 业务服务（`IServiceAccessor`）与 `IPlatformService` 的实际能力由 Rust 侧
  `ChannelServer`/平台桥提供；Phase 0 仅完成传输与装配骨架，未实现的调用会明确失败或记录
  错误，不会静默成功。
- `ui/scripts/typecheck.mjs` 白名单保留 4 个 4.2.0 上游既有类型错误（`pptxRendererPreviewEngine.ts`
  3 处、`V4InteractionDialogs.tsx` 1 处）。
- 通用平台事件桥目前是单向通知；需要回传结果的订阅方法（如 `onAppControlNavigation`）
  待后续扩展契约。
