# ui/shell ↔ Rust Tauri 契约

本文档记录 `ui/shell` 与 Rust 侧之间的 Tauri 传输/平台桥契约。命令参数与事件 payload
字段均为 camelCase（与 Tauri 默认 JS 参数命名一致）。

## 1. RPC 传输（`ui/shell/tauriRpcProtocol.ts`）

渲染层实现 `@witcode/rpc` 的 `IMessagePassingProtocol`，把 `VSBuffer` 字节序列化为标准
base64 字符串跨 Tauri IPC 传输；`ChannelClient` + `RemoteServiceAccess` 保持上游原样。

| 方向 | 名称 | 参数 / payload | 返回 |
| --- | --- | --- | --- |
| JS → Rust | `invoke("witcode_rpc_open")` | `{ clientMode?: string }`（未指定时不传该键） | `{ connectionId: string }` |
| JS → Rust | `invoke("witcode_rpc_send")` | `{ connectionId: string, frame: string /* base64 */ }` | `void` |
| JS → Rust | `invoke("witcode_rpc_close")` | `{ connectionId: string }` | `void` |
| Rust → JS | event `"witcode://rpc-frame"` | `{ connectionId: string, frame: string /* base64 */ }` | — |

建立顺序与不丢帧约定：

1. TS 先调用 `listen("witcode://rpc-frame", ...)` 注册全局监听；若此时连接尚未建立，收到的帧
   会暂存在本地（上限 64 帧，满时丢弃最旧帧并 `console.error`，避免其他连接的广播噪声把
   本连接的 `Initialize` 挤掉）。
2. TS 再 `invoke("witcode_rpc_open", ...)` 取得 `connectionId`；打开失败/返回空
   `connectionId` 时清理已注册的监听并抛错。
3. Rust 在 `open` 时注册连接并发送 `Initialize` 帧（`ResponseType.Initialize = 200`）。
4. TS 得到 `connectionId` 后只投递该连接的帧，并回放暂存帧中 `connectionId` 匹配的部分。
   `onMessage` 在首个监听器挂载前到达的消息暂存在 `pendingIncoming`（上限 64 条），避免
   `ChannelClient` 构造前丢失 `Initialize`。
5. `send(VSBuffer)` 调用按顺序串行执行 `witcode_rpc_send`，可用 `await protocol.drain()`
   等待已排队发送完成；失败通过 `console.error` 明确上报，不做静默吞错。协议层若在连接
   打开前/销毁后调用 `send`，会记录错误并且不发送。
6. `close()` / `dispose()` 幂等：先移除 `witcode://rpc-frame` 监听、等待已排队发送完成，再
   `invoke("witcode_rpc_close", { connectionId })`。多连接并存时每个连接各自过滤
   `connectionId`，关闭一个连接不会影响其他连接。
7. 消息监听器隔离：同一帧的多个 `onMessage` 监听器逐个 `try/catch` 分发，单个监听器抛错只
   记录 `console.error`，不会阻断同一帧的其他监听器或后续帧（`pendingIncoming` 回放同样逐个
   隔离）；RPC 连接与发送队列保持可用。

base64 编解码在 `ui/shell/tauriRpcCodec.ts`，只处理字节，不经过字符串/Unicode 转换；
编解码按循环处理，避免大帧触发函数调用栈溢出。解码严格校验：

- `encodeBase64` 输入必须是 `Uint8Array`，`decodeBase64` 输入必须是 `string`；
  空帧/空 `connectionId`/空 `subscriptionId` 视为畸形 payload。
- 仅接受标准 base64 字母表，`=` 填充最多 2 个且长度必须为 4 的倍数（允许无填充输入，
  如 `"aGk"`）；末尾多余 bit 必须为 0，否则解码失败（与 Rust `STANDARD` 解码一致）。
- 非法帧事件只记录 `console.error` 并忽略，不会破坏后续帧。

嵌套 `Uint8Array` 由 `@witcode/rpc` 的 VQL 序列化/反序列化负责，跨 Tauri 后仍还原为
`Uint8Array`；顶层二进制作为 `VSBuffer`/`Buffer` 帧负载传输。

## 2. 平台桥（`ui/shell/tauriPlatform.ts`）

`createTauriPlatform()` 返回 `@witcode/shared` 的 `IPlatformService`，通过通用平台桥调用 Rust：

| 方向 | 名称 | 参数 / payload | 返回 |
| --- | --- | --- | --- |
| JS → Rust | `invoke("witcode_platform_call")` | `{ method: string, args: unknown[] }` | `unknown` |
| JS → Rust | `invoke("witcode_platform_subscribe")` | `{ event: string, args: unknown[] }` | `{ subscriptionId: string }` |
| JS → Rust | `invoke("witcode_platform_unsubscribe")` | `{ subscriptionId: string }` | `void` |
| Rust → JS | event `"witcode://platform-event"` | `{ subscriptionId: string, payload: unknown }` | — |

约定：

- 普通异步方法：TS 调用 `witcode_platform_call`，`method` 为 `IPlatformService` 方法名
  （如 `"selectDirectory"`），`args` 为原调用参数数组。
- `on*` 订阅方法：`event` 为 `IPlatformService` 方法名（如 `"onSettingsChanged"`），当前
  所有订阅方法只接受一个 handler 回调（handler 留在 JS 侧），额外参数放入 `args` 并打印
  warning。订阅返回同步 disposer：移除本地订阅并调用 `witcode_platform_unsubscribe`。
  全局 `witcode://platform-event` 监听在首次订阅前注册；若 Rust 在 `subscribe` 返回到达 JS
  之前就推送事件，TS 会按 `subscriptionId` 暂存并在登记后回放（单订阅最多 64 条、最多
  128 个早期订阅，按插入顺序淘汰最旧项）。`subscribe` 迟到 resolve 时若订阅器已取消或
  平台桥已 dispose，会立即补发 `witcode_platform_unsubscribe`。畸形事件 payload 记录错误
  并忽略；监听注册失败不会缓存失败状态，下次订阅会重试，并把底层监听错误细节写入诊断。
  `ensureEventBridge` 每次尝试返回 `{ ready, error }` 快照，失败订阅使用本次尝试捕获的错误，
  不会被并发重试成功后的状态覆盖（错误详情经脱敏/截断后再进入诊断与日志）。
  平台桥 dispose 后再调用 `on*` 订阅器不会发起 `subscribe`，而是记录带事件名的订阅失败并
  返回 no-op disposer。
  说明：通用事件桥默认只支持单向通知；若其他订阅回调需要把返回值传回 Rust（如
  `onAppControlNavigation`），仍无回传通道，Rust 侧对未实现事件应返回错误。
  G8 P2a 特例：仅 `onWebRemoteControlReconnectWorkspace` 与
  `onWebRemoteControlRendererAction` 两个事件携带请求-响应结果。桥会等待回调返回值（或
  Promise 完成），从事件 payload 读取非空字符串 `requestId` 后调用
  `invoke("witcode_platform_respond", { event, requestId, response })` 回传 Rust
  （`result === undefined` 时以 `null` 传递；payload 无合法 `requestId` 时不调用并记录
  `console.error`）。回调同步抛错或 Promise reject 时，在拿到合法 `requestId` 时回传结构化
  失败 `{ requestId, success: false, error }`，并保留原 `platform event handler threw/rejected`
  日志；`witcode_platform_respond` 调用失败会 `console.error` 并写入诊断
  （`source: "subscription"`、`name` 为事件名）。其他事件保持原有单向语义。
  事件 handler 隔离：handler 同步调用与返回值 thenable 判定（读取 `.then`）位于同一
  `try/catch` 内；handler 同步抛错或返回带抛出型 `then` getter 的对象时记录
  `platform event handler threw for <event>: <message>`，不向 `witcode://platform-event`
  监听器外冒泡，也不阻断同一事件的其他订阅或后续事件投递；返回 rejected Promise 时记录
  `platform event handler rejected ...`。
- 未实现的方法：不在能力清单 `IMPLEMENTED_PLATFORM_METHODS` 中的方法不再由 Proxy 生成
  函数，访问结果为 `undefined`（`if (!platform.x)` / `typeof platform.x === "function"`
  能力探测为 false）；未知非契约属性同样返回 `undefined`。直接 `witcode_platform_call` 时
  Rust 仍必须 reject `Platform method not implemented: <method>`（或由 TS 在桥命令未注册/
  错误信息为空时规范化为该消息）。TS 不会用默认值静默成功。Rust 返回的结构化错误（含
  `message`）会保留消息文本并规范化错误对象。
- 可观测失败与诊断（`PlatformFailure`）：同步 `void` 方法、事件订阅（含 disposed 后订阅、
  `ensureEventBridge` 监听失败、`witcode_platform_respond` 失败）、hub peer 启动与 dispose
  失败时，除原有带方法/事件名的 `console.error` 外，会记录到
  `TauriPlatformControl.getDiagnostics()`（`failures` 最近 32 条，`peers` 记录
  `plugin-ui` / `session-agent` 的 `status` 与 `lastFailure`），并调用可选的
  `options.onPlatformError(failure)`（回调抛错不会影响主流程）。失败条目为
  `{ source: "sync-void" | "subscription" | "peer-start" | "dispose", name, message,
  timestamp }`；`message` 会剔除控制字符、修剪空白、做 best-effort 脱敏（本机绝对路径
  替换为 `<path>`，覆盖带引号/空格目录、Windows 盘符、UNC、`file:` URL 与常见 Unix 绝对
  路径；URL userinfo/敏感 query 与 fragment 参数、`Authorization`/`Bearer`/`Basic`、
  `key=value`/JSON 字段、常见 provider token 前缀与裸 JWT 替换为 `<redacted>`；启发式
  脱敏不保证捕获自由文本中的全部路径/令牌，诊断面板仍提示复制/分享前人工检查），再按
  Unicode 码点截断到 500 字符（超出加 `…`，不撕裂代理对），`getDiagnostics()` 返回防御性
  拷贝（修改返回值不会污染内部状态）。同步 `void` 方法无法向调用方抛错，但失败不再只留在
  控制台。
- 控制接口：`getTauriPlatformControl(platform)` 返回 `TauriPlatformControl`
  （`primeDeviceId()`、`startPluginUiPeer(listSurfaces?)`、`startSessionPeer()`、
  `dispose()`、`getDiagnostics()`），仅供入口编排/诊断使用。`primeDeviceId()` 调用 Rust
  `getDeviceId` 并把合法结果写入设备 ID 缓存与 localStorage（失败仅 `console.warn` 并返回
  `null`）。`startPluginUiPeer()` / `startSessionPeer()` 见 §3：返回 `HubPeerStatus`，
  连接失败记录 `console.error`、写入 `getDiagnostics().peers[role].lastFailure` 并返回
  `null`，不阻塞 UI 挂载；重试成功后清除 `lastFailure` 并更新 `status`。两个 hub peer 通过
  `HubPeerClient.addConnectionLostListener` 感知已建立连接丢失（如 best-effort re-assert
  失败）：`PluginSandboxHost` / `SessionMentionPeer` 清空本地连接状态并隔离转发可选
  `onConnectionLost(failure)`；`tauriPlatform` 接线后以 `source: "peer-start"` 记录
  `console.error`、写入 `failures` 与 `peers[role].lastFailure`、调用 `onPlatformError`，
  并把 `peers[role].status` 同步为当前 `peerStatus`（丢失后为未连接）。
  `PluginSandboxHost.start()` 在连接丢失或未连接时重建连接（并发 `start()` 共享同一在飞
  connect；失败清空缓存以便后续重试）；`dispose()` 开始即移除 connection-lost 监听，
  避免释放后迟到回调。`dispose()` 幂等：
  先释放已登记的沙箱文档、断开两个 hub peer，再移除所有活跃订阅与
  `witcode://platform-event` 监听，并等待已发出的 `witcode_platform_unsubscribe` 完成；
  `HubPeerClient.dispose()` 在清理本地监听后会把 Rust `disconnect` 失败以 rejection 传播，
  `PluginSandboxHost.dispose()`（含文档 release 失败）与 `SessionMentionPeer.dispose()` 同样
  传播首个失败；`dispose()` 捕获这些失败，记录 `console.error` 并写入
  `dispose` 诊断（`plugin-ui` / `session-agent` / `platform-event-listener`），对外仍不抛出
  未处理 rejection。
- 用户诊断面板（`platformFeedback.ts` / `PlatformFeedbackOverlay.tsx`）：入口创建
  `createPlatformFeedbackStore({ diagnosticsProvider })` 并作为 `onPlatformError` 接收上述
  失败。有失败时页面显示可关闭的告警 banner（方法/来源与消息、失败计数）和“平台诊断”
  入口；诊断面板展示按失败时间格式化（非法 timestamp 降级为 epoch）的诊断文本，可一键复制
  （优先 `navigator.clipboard.writeText`；复制失败显示“复制失败，请手动选择下方文本复制”并
  保留可选文本），面板内提示诊断信息可能包含本机路径、URL 或令牌等敏感内容，复制/分享前
  请检查（该提示语保持不变）。面板为 `role="dialog" aria-modal="true"` 且通过
  `aria-labelledby` 关联标题；打开时渲染全屏 backdrop（`aria-hidden="true"`、拦截背景
  点击）并将 dialog 提层；打开期间在 `document` 捕获阶段监听 `keydown`/`focusin`（卸载时
  移除），焦点被移出面板时拉回关闭按钮，关闭时先移除守护再还原原焦点；Tab/Shift+Tab 在
  面板内循环；Escape 统一 `preventDefault` + `stopPropagation`（即使 `closeOnEscape=false`
  也由模态吞掉），`closeOnEscape` 同时控制 Escape 与 backdrop 点击是否关闭面板。store 仅
  保留最近 8 条失败并同样脱敏/截断消息；
  告警/toggle/面板计数口径统一：toggle 与面板优先使用诊断列表（最多 32 条）计数，当诊断
  列表多于告警窗口时 banner 明确说明“告警显示最近 8 条失败，诊断面板保留最近 N 条（上限
  32 条）”；关闭告警 banner 不会丢失诊断入口与失败记录。
- 结果校验与用户反馈：
  - `printPageToPdf`：`success: true` 的 `dataBase64` 必须能解码为以 `%PDF-` 开头的非空
    PDF；`ArrayBuffer` 路径同样校验非空且以 `%PDF-` 开头（不再透传任意字节）。畸形/空/
    非 PDF 的成功载荷转为 `{ success: false, error: "print_failed" }`，`print_in_progress` /
    `print_failed` / `print_unsupported` 等显式失败码原样保留。PPTX 导出分类器只接受非空
    `ArrayBuffer`（空 buffer/非 ArrayBuffer/非字节 truthy 载荷一律失败）；`%PDF-` 仅为魔数
    sanity check，不是完整性或安全认证。PPTX 预览导出 PDF 遇到 `print_unsupported` 时显示
    本地化 toast（`codeViewer.pptx.exportPdfUnsupported`）并隐藏导出按钮；其他失败按原错误
    抛出，不伪造成功。
  - `microphone.openSettings`：Rust 返回 `boolean`，`false` 表示未打开（非 Windows 未实现）。
    UI 麦克风权限引导在返回 `false`、抛错或桥方法缺失时显示 warning toast
    （`voiceInput.settings.openFailed`），不会表现为已打开设置。
  - `cuaPermissionOnboardingSupported`（见下）为 `false` 时
    `ui/src/lib/cuaPlatform.ts` 的 `supportsLocalMacCuaPermissionOnboarding` 返回 `false`，
    `supportsLocalMacCuaWorkspace` 同样返回 `false`；`ComputerUseSection` 使用该能力门
    （即使宿主传入 `isMacDesktop=true` 也不会 `??` 旁路），`CuaPermissionObservationAttachment`
    在订阅前校验能力标记，UI 不展示 macOS CUA 权限 onboarding 入口/按钮（见 G9 L2）。
- 同步属性/常量（Phase 0 真实值）：
  - `isLocalDevelopmentRuntime`: UI 侧提示值，默认取 Vite 构建期 `import.meta.env.DEV`
    （构建产物为 false），构造时可用 `options.isLocalDevelopmentRuntime` 覆盖（测试/诊断）。
    Rust 侧同名 action（`isLocalDevelopmentRuntime`，见 `src-tauri/src/platform/execute.rs`）
    返回 `cfg!(debug_assertions)`；两者来源不同，调试二进制搭配生产前端资源或 release 二进制
    搭配开发资源时可能不一致。该标志**仅用于 UI 提示**（例如开发态在远端连接表单中显示
    `server` 类型），**不作安全门控**；当前 UI/桥接代码无安全判断依赖它，权限与能力必须由
    Rust 侧校验（如未接线的 server endpoint/transport 返回明确的 fail-closed 错误）。
  - `getDeviceId()`: 优先使用 `primeDeviceId()` 从 Rust `telemetry-state.json` 取得的
    `deviceMid`；尚未 prime 或 Rust 不可用时回退 localStorage `witcode.deviceId` 持久化的
    UUID（不可用时进程内生成稳定值）。Rust 侧也可通过 `options.deviceId` 注入显式值。
  - `getPathForFile()`: 返回 `null`（Tauri WebView 无宿主机本地路径；Rust 同名 action
    当前同样返回 `Null`）。
  - `getWindowControlsOverlayMetrics()`: 返回 `null`（无 Electron windowControlsOverlay；
    Rust 同名 action 当前同样返回 `Null`）。
  - `canOpenLocalFiles` / `canSelectFilePath`: `true`（Rust 平台桥已实现
    `selectFile/selectFiles/selectDirectory/selectDirectories/openExternalFile` 等原生对话框
    与本地文件打开能力）。
  - `pluginSandbox`: 由 `ui/shell/pluginSandbox.ts` 的 `PluginSandboxHost` 实现（见 §4）。
    构造时只创建对象、不连接 hub；入口在 React 挂载前调用 `startPluginUiPeer()`。
  - `microphone`: 已实现（G9），暴露 `ensureAccess` / `resetAccess` / `openSettings`，分别
    转发 `microphoneEnsureAccess` / `microphoneResetAccess` / `microphoneOpenSettings`；
    Windows 读取真实注册表授权状态，其他平台诚实返回 `failed`/`unsupported`（`openSettings`
    返回 `false`）。UI 在 `false` 时给出可见提示（见上）。
  - `cuaPermissionOnboardingSupported`: 显式 `false`。本桌面壳在所有平台都未实现 macOS CUA
    权限 onboarding：Rust `openCuaPermissionOnboarding` / `prepareCuaHelperPermissionDrag`
    返回 `{ success: false }`，`cancelCuaPermissionOnboarding` /
    `startCuaHelperPermissionDrag` 返回明确错误。`supportsLocalMacCuaPermissionOnboarding`
    仅在 macOS UA、存在 `openCuaPermissionOnboarding` 且标记不为 `false` 时为真；
    `isCuaPermissionOnboardingCapabilityAvailable` 只检查方法存在且标记不为 `false`；
    `supportsLocalMacCuaWorkspace` 在方法/标记不满足时一律返回 `false`（显式
    `isMacDesktop=true` 不能绕过）；Electron 等上游宿主未提供该标记时维持按方法存在判真。
  - `createLocalMediaPreviewUrl`: TS 侧显式 override 为 `undefined`（UI 按缺失隐藏相关入口）；
    注意 Rust `action.rs` / `files.rs` 已实现同名 action，只是 Tauri 平台当前未启用，不是
    “Rust 未实现”。
  - S5 浏览器方法/事件（以 `@witcode/shared` 的 `platform.ts` S5 类型与方法签名为准）：
    - `importChromeBrowserData(options?)`：无参调用传 `args: []`；带
      `{ allowElevatedChromeDecryption: true }` 时传对象参数。UI 仅在结果
      `error === "chrome_cookie_elevation_required"` 时弹出管理员授权确认框，勾选同意后才
      二次调用，授权不持久化；降级实现返回 `chrome_import_not_supported` 等失败结果时展示
      失败摘要，不伪造成功。
    - `clearEmbeddedBrowserData(mode)`：`mode` 为 `"cache" | "all"`；`success: false` 时 UI
      显示带原因（`error` 缺省回退通用提示）的失败反馈，成功才提示并清最近访问。
    - `openChromeExtensionDirectory()`：返回 `{ success, directory?, error? }`；失败或抛错
      均 toast 可见，不静默。缺该方法的平台保留步骤文本并明确提示无法自动打开目录。
    - `openBrowserExtensionsPage(browser)`：仅接受 `"chrome" | "edge"`，返回
      `{ result: "opened" | "copied", url }`；UI 按 opened / copied / 其他结果 / 异常分别
      给出可见反馈；缺该方法时扩展页地址保持纯文本。
    - `browserViewGoBack` / `browserViewGoForward` / `browserViewReload` /
      `browserViewStop({ webContentsId })`：返回 `void`；human/browser-use 的前进后退、刷新、
      停止优先走 main 对真实 guest 执行，`webContentsId` 不可用或方法缺失时才回退 Electron
      `<webview>` 原生方法；平台失败显示页面错误反馈并记录日志，不静默。
    - `browserViewGetViewState({ webContentsId })`：返回与 `onBrowserViewState` 同形状的权威
      状态；guest attach 完成且尚无实时事件时补读一次，用于冷恢复地址栏/标题/前进后退。
      请求期间若实时 `onBrowserViewState` 已到达，迟到结果必须丢弃，实时事件优先。
    - `browserViewScreenshotSurfaceReady(payload)`：同步 `void`（见下）。
    - 事件 `onBrowserViewScreenshotSurfacePrepare` /
      `onBrowserViewScreenshotSurfaceRelease` 走通用订阅通道；`onAppControlNavigation`
      仍未实现。
    - GUI 诚实化：扩展连接区块不再因查询/目录打开方法缺失而整块隐藏，而是显示不可用/
      读取失败/缺目录打开能力的明确说明；Windows 导入按钮始终渲染（数据管理能力缺失时
      禁用并提示）；忽略 HTTPS 证书校验开关保留，但开启必须经 `AlertDialog` 显式确认，已
      开启时持续显示 `role="alert"` 安全警告，关闭直接异步保存，保存失败保持弹窗并提示。
    - 本地 HTML 签名预览（FR-2，渲染进程不持签名密钥）：文件树点击 `.html`/`.htm` 仍先把
      源 `file://` URL 交给 `browserViewLoadUrl`，由 Rust main 校验工作区边界并签发
      `witcode-html://` 预览 URL（直接 `file:` 或越界地址必须 fail-closed 拒绝）；
      `tauriPlatform.browserViewLoadUrl` 若收到 Rust 返回的实际 URL（字符串或 `{ url }`）
      会回填占位导航 URL（供外链走 `resolveBrowserPreviewSource` 验签还原），无返回值时
      回退请求 URL；无内嵌浏览器时 UI 对 `file:`/`witcode-html:` 不调用 `window.open`
      （fail-closed，仅记录 warning），其他外链保持原行为。
- 同步 `void` 方法（共 19 个，与 `contracts/witcode-4.2/platform-methods.json` 中 19 个
  `returnType: void` 成员一致，如 `openExternal`、`syncWindowTabs`、`registerOAuthState`）：
  同步返回 `undefined`，通过 `witcode_platform_call` 异步转发；若失败用带方法名的
  `console.error` 明确记录并写入诊断（见上），不静默成功。19 个均已实现并暴露（含 B3 的
  `resolveEmbeddedBrowserPermissionPrompt` 与 S5 的 `browserViewScreenshotSurfaceReady`，
  后者在 `SYNC_VOID_PLATFORM_METHODS` 中，调用不同步等待并始终返回 `undefined`）。
- 订阅失败（`witcode_platform_subscribe` reject、返回无效 `subscriptionId`、
  `witcode_platform_unsubscribe` 失败）或事件 handler 抛错/返回 rejected Promise：
  均用 `console.error` 记录（前三种同时写入诊断/`onPlatformError`）；已实现事件的 `on*`
  仍返回可调用的 disposer。未实现事件（不在 `IMPLEMENTED_PLATFORM_EVENTS` 中）的 `on*`
  属性为 `undefined`，不会发起订阅。
- 与 Rust 的方法/事件覆盖（以 `src-tauri/src/platform/mod.rs`、`action.rs`、
  `browser/action.rs` 为唯一真源核对）：
  - `IPlatformService` 共 165 个顶层成员：114 个方法、46 个事件、5 个属性
    （`canOpenLocalFiles`、`canSelectFilePath`、`pluginSandbox`、`microphone`、
    `isLocalDevelopmentRuntime`）。
  - Rust `action.rs` 的 `parse_action` 可匹配 91 个普通方法名，`browser/action.rs` 的
    `BROWSER_METHODS` 匹配 27 个浏览器方法（共 118 个；S5 的 5 个浏览器方法与 W6 的
    5 个 guest 历史/刷新/停止/视图状态方法归入 `BROWSER_METHODS`）。其中 `openUpdateStatusWindow`
    解析后由 `execute_action` 调用 `update::open_update_status_window` 创建/聚焦独立
    `update-status` 窗口（见 §5；TS 已暴露并可用），`createLocalMediaPreviewUrl` 已由 Rust
    实现但 TS 显式 override 为 `undefined`。
  - TS 导出的 `IMPLEMENTED_PLATFORM_METHODS` 共 117 个代理可访问名（113 个 `IPlatformService`
    可调用契约方法 + 3 个 `microphone*` wire action + 1 个属性 `isLocalDevelopmentRuntime`）：
    包含除 `createLocalMediaPreviewUrl` 外的全部 117 个 Rust 可解析 action（含上述 27 个浏览器
    方法、G8 B2 的 `browserViewPromoteDraftTabs` / `browserViewSuspendReady` /
    `browserViewEnsureResident`，B3 的 `resolveEmbeddedBrowserPermissionPrompt` /
    `getEmbeddedBrowserSitePermissions` / `setEmbeddedBrowserSitePermission` /
    `resetEmbeddedBrowserSitePermission` / `clearEmbeddedBrowserSitePermissions` /
    `resolveBrowserPreviewSource`，S5 的 `browserViewScreenshotSurfaceReady` /
    `importChromeBrowserData` / `clearEmbeddedBrowserData` /
    `openChromeExtensionDirectory` / `openBrowserExtensionsPage`，3 个 `microphone*` action 与
    `isLocalDevelopmentRuntime`），与 Rust 目标契约同步。
    `isPlatformMethodImplemented(name)` / `isPlatformEventImplemented(event)` 可供测试或
    工具使用。114 个契约方法中 113 个可由 Proxy 调用；唯一未暴露的是
    `createLocalMediaPreviewUrl`（Rust 已实现，TS 显式禁用，Proxy 返回 `undefined`）。
    （并行 Rust S5 落地前，`platformContractSync.test.ts` 会因集合差异失败，属中间态，
    不得放宽断言。）
  - 进入 `IMPLEMENTED_PLATFORM_METHODS` 只表示 Proxy 会转发调用，不等价于各平台都成功。
    已实现但诚实失败的 action 包括：`executePreinstalledToolsCommand`（明确错误）、
    `downloadUpdate` / `quitAndInstallUpdate`（更新下载/安装未配置时明确错误）、
    `openCuaPermissionOnboarding` / `prepareCuaHelperPermissionDrag`（`{ success: false }`）
    与 `cancelCuaPermissionOnboarding` / `startCuaHelperPermissionDrag`（明确错误）；此外
    非 Windows 上 `printPageToPdf` 返回 `print_unsupported`，`microphoneEnsureAccess` /
    `microphoneResetAccess` 返回 `unsupported`/`failed`，`microphoneOpenSettings` 返回
    `false`。UI 必须按失败/不支持展示或隐藏入口，不能当作成功。
  - 预装工具能力探测（P0-5 / T2b）：`getPreinstalledToolsState` 是真实可用的能力信号，
    Rust `src-tauri/src/platform/preinstalled.rs` 在保留 `autoInstallEnabled` / `tools` 契约
    字段的同时新增 additive 字段 `runtimeAvailable` 与 `unavailableReason`（`false` 时为稳定
    短码，无本机路径）。真实 `witcode_preinstalled::Installer` 运行时初始化成功进入 Available 后
    返回 `runtimeAvailable: true`（读取 app `setting.json` 的 `preinstalledToolsAutoInstall` /
    `preinstalledToolsAgentDisabled`，并通过 `onPreinstalledToolsState` 转发状态事件）；未初始化
    或已释放时返回 `runtimeAvailable: false` + `unavailableReason: "installer-runtime-unavailable"`
    （不读取设置且不改写 `autoInstallEnabled`），初始化失败时返回
    `unavailableReason: "installer-init-failed"`。UI 的
    `ui/src/preinstalled-tools/presentation.ts` 仅在 `runtimeAvailable === true` 时启用自动预装
    与工具操作（缺失或 false 一律 fail-closed）：对话框显示不可用空态（文案由 UI locale 提供），
    禁用自动预装开关并展示稳定原因码；查询失败时显示 `loadFailed`。当前 UI 不会调用
    `executePreinstalledToolsCommand`；直接调用该 action 按运行时状态诚实失败（不可用时错误含
    “预装工具安装器当前不可用”，初始化中返回 not ready；命令类型经 bounded/sanitize 截断去
    控制字符，不泄露路径）。
  - Rust `SUPPORTED_PLATFORM_EVENTS` 为 45 个事件，与 TS `IMPLEMENTED_PLATFORM_EVENTS`
    同步；含 G8 B2 的 `onBrowserViewSuspend` / `onBrowserViewRestore` /
    `onBrowserViewReady` / `onBrowserViewOperation` / `onBrowserViewVisibility` /
    `onBrowserViewDownloadStarted`、B3 的 `onEmbeddedBrowserPermissionPrompt` 与 S5 的
    `onBrowserViewScreenshotSurfacePrepare` / `onBrowserViewScreenshotSurfaceRelease`。
    46 个契约事件中未实现的 1 个为 `onAppControlNavigation`（Proxy 返回 `undefined`，不会
    发起订阅）。
    其中 `onOpenBrowserUrl` 已注册，`deeplink.rs` 提供带参数校验的
    `trigger_open_browser_url` helper，但当前 Rust 生产路径尚无调用点；`onWebRemoteControl*`
    响应型事件已在 `web_remote_control.rs` 接线。
  - Rust 的 `getPathForFile` / `getWindowControlsOverlayMetrics` 当前返回 `Null`，与 TS 侧
    返回 `null` 一致。自动化守卫测试 `platformContractSync.test.ts` 直接读取上述 Rust 源
    文件（基于工作树，需与 Rust 同批提交），用注释/字符串感知的分词解析 `parse_action`
    顶层 match arm（支持 `|` 多模式与换行 arm）、`BROWSER_METHODS` /
    `SUPPORTED_PLATFORM_EVENTS` 常量（从声明长度自校验，不硬编码计数），断言 TS 两个清单
    与 Rust 集合一致（仅显式排除 `createLocalMediaPreviewUrl`），并断言
    `generate_handler!` 注册了 `witcode_platform_{call,subscribe,unsubscribe,respond}` /
    4 个 `witcode_hub_peer_*` 命令且 `capabilities/default.json` 授予对应权限（含
    `allow-witcode-platform-respond`）。Rust 新增/移除 action 或事件时必须同步更新
    `IMPLEMENTED_PLATFORM_METHODS` / `IMPLEMENTED_PLATFORM_EVENTS`、本节与对应测试。

## 3. HostChannelHub WebView peer 桥（`src-tauri/src/hub_peer.rs`、`ui/shell/hubPeer.ts`）

Rust 为三个 hub role 各维护一个 `HubPeerBridge`（`HubPeerManager` 持有）。WebView 通过
`witcode_hub_peer_connect` 订阅为对应 role 的唯一 peer；hub 发出的请求/通知用
`emit_to(window_label, ...)` 只投递到 peer 所属窗口。WebView 只能用
`witcode_hub_peer_respond` 回应，桥不提供 WebView 主动 request/notify 的命令。这些事件是
专用窗口事件，不经过 §2 的 `witcode_platform_subscribe`，也不在
`SUPPORTED_PLATFORM_EVENTS` 中。

| role | HostServices 访问器 | 请求事件 | 通知事件 |
| --- | --- | --- | --- |
| `plugin-ui` | `plugin_ui_hub()` | `witcode://plugin-ui-request` | `witcode://plugin-ui-notification` |
| `extension-host` | `extension_host_hub()` | `witcode://extension-host-request` | `witcode://extension-host-notification` |
| `session-agent` | `session_hub()` | `witcode://session-request` | `witcode://session-notification` |

| 方向 | 名称 | 参数 / payload | 返回 |
| --- | --- | --- | --- |
| JS → Rust | `invoke("witcode_hub_peer_connect")` | `{ role: string }` | `HubPeerStatus` |
| JS → Rust | `invoke("witcode_hub_peer_disconnect")` | `{ role: string }` | `HubPeerStatus` |
| JS → Rust | `invoke("witcode_hub_peer_respond")` | `{ role, requestId: number, outcome }` | `boolean` |
| JS → Rust | `invoke("witcode_hub_peer_status")` | `{ role: string }` | `HubPeerStatus` |
| Rust → JS | 请求事件 | `{ requestId: number, method: string, params: unknown }` | — |
| Rust → JS | 通知事件 | `{ method: string, params: unknown }` | — |

- `HubPeerStatus`：`{ role, connected, ownerLabel, generation, pendingCount,
  listenerCount }`。`generation` 每次成功 (re)connect 递增；`listenerCount` 是底层 hub 的
  监听者数量，可能包含非 WebView peer（例如未来的扩展宿主 supervisor）。
- `outcome`：`{ kind: "result", result }` 或 `{ kind: "error", code, message }`。`code` /
  `message` 不能为空，`code` ≤ 128 字符、`message` ≤ 8192 字符；成功后 `null` 结果与缺失
  结果因此可区分。`params` 为 hub 原始 JSON，桥层不改写。
- 建立顺序：先 `listen` 两个事件再 `connect`（`HubPeerClient` 保证）。connect 前 hub 的
  请求不缓存，按 hub 现有语义直接失败：code `unavailable`，message
  `no <role> peer is connected: cannot deliver \`<method>\``；30 秒超时同样由 hub 提供。
- connect 在注册新监听后释放旧订阅；被替换 peer 已投递但未回答的请求以 `unavailable`
  失败，旧页面不能继续应答。
- `respond` 只接受当前 owner 窗口与已投递过、未回答的 `requestId`；未知/已回答 id 返回
  `false` 且不会转发给 hub，其他窗口调用报错。事件投递失败时该请求立即以 `unavailable`
  失败并带明确原因，绝不伪造成功。
- `disconnect` 为 owner 专属、幂等（已断开时成功返回）；窗口 `Destroyed` 时自动断开该
  窗口的 peer（并清理该窗口的沙箱文档，见 §4），不会拆掉其他窗口的 peer。
- 页面重载：新页面重新 connect 会替换旧订阅；重载窗口期内 hub 没有监听者，按上述
  `unavailable` 语义失败。本壳对 `tauri.conf.json` 创建的窗口没有页面加载钩子，因此不做
  “页面重载即清空沙箱文档”的推断；文档由 owner/initId/TTL/上限约束。
- TS 侧 `HubPeerClient`：严格校验 payload（`requestId` 非负安全整数、`method` 非空），
  重复 `requestId` 只回答一次，带 epoch 丢弃被替换连接的迟到事件；handler 返回
  `undefined` 时回 `null`，抛 `HubPeerError` 时用其 `code`，其他异常用 `failed`。
  `connect` 在 `witcode_hub_peer_connect` 已成功返回后若因 status 形状非法、`dispose()` 或
  被新连接取代而失败，会先移除本次尝试的本地监听，再按以下规则 best-effort 清理 Rust 侧
  owner/listener（清理失败仅 `console.warn`，保留并抛出原始连接错误）：
  - 若存在更新的 connect 尝试仍在进行中，会先等待其结束再决策，避免旧连接失败误断正在
    安装的新连接；
  - `dispose()` 时总是调用 `witcode_hub_peer_disconnect` 清理；
  - 若已有更新的成功连接（另一 epoch 且 `connected`），不调用 disconnect；仅当该迟到尝试
    在 Rust 侧返回了更高的 `generation`（乱序安装覆盖了新连接）时，重新调用
    `witcode_hub_peer_connect` 重新安装当前连接并更新 status（重新安装失败则清除本地监听与
    连接状态，等待后续重连）；
  - 其余情况（disconnect 与在飞 connect 交错、新连接早期失败、被取代但无新成功连接等）
    调用 `witcode_hub_peer_disconnect`，避免遗留孤儿 Rust owner/listener。
  `disconnect` 的 Rust 调用失败时仍会释放本地监听并置为未连接，用 `console.error` 记录后
  抛出错误；后续 `connect()` / `disconnect()` 可再次向 Rust 发起清理（幂等）。
  连接丢失监听：`HubPeerClient.addConnectionLostListener(listener)`（或构造参数
  `onConnectionLost`）在已建立连接因 best-effort re-assert 失败被丢弃后回调
  `{ role, error }`；触发前本地状态与监听已清空，回调异常逐个捕获并记录 `console.error`
  而不影响其他监听，调用方可据此记录诊断并再次 `connect()` 重建连接。`dispose()` 会清空
  所有连接丢失监听。
  `dispose()` 清理本地监听后会把 `disconnect` 失败以 rejection 传播给上层
  （`PluginSandboxHost` / `SessionMentionPeer` / `TauriPlatformControl` 据此记录
  `dispose` 诊断）。
- 扩展宿主 supervisor：`extension-host` hub 的对端必须是独立扩展宿主进程
  （`extension.setDeclarations`、`extension.executeCommand` 等只能在 supervisor 内执行）。
  `ui/shell` 不实现该 supervisor，也不提供空桩；Rust 桥已就绪，由扩展宿主进程提供方接入。
  没有 supervisor 时 hub 请求按 `unavailable` 失败。

本任务落地的 peer：

- `plugin-ui`（`PluginSandboxHost`）：`registerSandbox` 与 `sandbox.register`（Gen UI /
  extension views 使用同一 payload 与 handle）、`recycleInstance`、`listSurfaces`。
  `callTool` / `subscribeResource` / `unsubscribeResource` 与 `cancelToolCall` 通知由宿主
  `src-tauri/src/hub_peer.rs` 在 hub 层直接拦截执行，不再转发给 WebView；WebView peer 对这三个
  请求仅保留防御性 `unavailable`，绝不代答（见下）。
- `plugin-ui` 宿主执行器（`HostPluginUiExecutor`，`src-tauri/src/hub_peer.rs`）：只在
  `plugin-ui` peer 已连接且安装了执行器时接管 `callTool` / `subscribeResource` /
  `unsubscribeResource` 请求与 `cancelToolCall` 通知；不 emit 给 WebView、不进 agent RPC /
  agent turn、不走 agent 审批流。执行器未安装时这些请求以 `unavailable`
  （"Plugin UI host executor is unavailable..."）fail-closed；连接建立/替换/断开/窗口关闭时
  `reset()` 清空实例账本、取消活跃调用、丢弃订阅并中止 watcher。
  - 参数严格校验（fail-closed，`mcp_ui_invalid_params`）：拒绝未知字段；`workspacePath`、
    `sessionId`、`pluginId`、`serverName`、`toolName`、`callId`、`scopeId`、`uri` 必填非空且
    有长度上限；`instance` 仅允许 `runtimeId`/`generation>0`/64 位小写 hex `appIdentity`/
    `token`；`arguments` 为可选 JSON 对象；`generation` 必须为非负整数。
  - 归属校验（依次执行，全部 fail-closed）：
    1. `serverName` 必须是 `plugin:<pluginId>:<非空 shortName>`；当前 workspace 插件目录中该
       `pluginId` 必须已安装、启用、无 `package_status` 异常，且 manifest 声明了该 shortName
       的 MCP server，否则 `mcp_ui_server_forbidden`（目录不可用为 `mcp_runtime_unavailable`）；
    2. hub 实例账本只在该 token 的 `registerSandbox` 成功响应（`instance` 完全一致、
       `sandboxId`/`shellUrl`/`partition` 非空、`initId>0`）且 workspace/identity/session/
       plugin/server/instance 全 scope 匹配后登记；不在账本或 scope 不符回
       `mcp_ui_instance_not_registered`；
    3. 调 `PluginUiBridgeService::validate_instance` 复验 agent 侧登记表（backend 直连，不经
       hub，无递归）；`mcp_ui_*` 错误码透传，其余归一为 `mcp_ui_instance_not_registered` 或
       `mcp_runtime_unavailable`；
    4. `HostMcpRuntime::ensure_workspace_with_identity` + `McpRuntime::call_tool` 执行工具
       （未知 server 回 `mcp_ui_server_unknown`），结果返回 `{ content, structuredContent?,
       isError?, _meta? }`；执行器 25s 超时（< hub 30s）回 `timeout`；取消回 `cancelled`；
       server 不可信/禁用回 `mcp_server_untrusted`/`mcp_server_disabled`；其他 MCP 错误回
       `mcp_error`。
  - `callTool`：`(sessionId, instance.token, callId)` 并发重复调用回 `invalid_params`；
    `cancelToolCall` 仅取消 scope 完全一致的活跃调用（幂等，忽略未知/非法参数）。
  - `subscribeResource` / `unsubscribeResource`：按 `(workspace_key, serverName, uri)` 维护
    订阅，按 `(scope, scopeId, generation, uri)` 去重订阅者；首个订阅者才调用
    `McpManager::subscribe_resource`，最后一个退订才 `unsubscribe_resource`。server 不支持
    订阅（含 JSON-RPC -32601）回 `mcp_ui_resource_subscribe_unsupported`；超时/取消/未知
    server/其他错误分别回 `timeout`/`cancelled`/`mcp_ui_server_unknown`/`mcp_error`。每个
    workspace 一个 `McpManager::subscribe()` watcher：收到 `ResourceUpdated` 后按
    `(sessionId, pluginId, serverName)` 分组读取 v4 会话快照，以
    `type: "plugin_ui_resource_updated"`、`payload: { pluginId, serverName, uri,
    subscribers: [{ scopeId, generation, instance }] }` 经 `v4_runtime.ingest_event` 产生
    `pluginUi.resourceUpdated` delta（`serverName` 取订阅 scope 的 namespaced 名，
    `scopeId`/`generation` 保留请求值）；会话不存在时丢弃。
  - `recycleInstance` 仍由 WebView 代答；响应为 `true` 且 scope 匹配 hub 账本时移除实例、
    取消其活跃 `callTool` 并清理其订阅。
  - `listPluginUiSurfaces`（`crates/witcode-agent-service/src/plugin_methods.rs`）返回的
    `surface.server` 已是 namespaced 名 `plugin:{pluginId}:{short_server}`，与
    `HostPluginUiExecutor` 的 `plugin:<pluginId>:<shortName>` 校验一致；UI 调用方应直接把
    `surface.server` 作为 `serverName` 透传，**不要**再拼接 `plugin:` 前缀（会双重前缀并
    得到 `mcp_ui_server_forbidden`）。
  - 已知契约缺口：`closeMcpUiInstance` 不经 hub，hub 账本观测不到关闭（由 agent 侧 validate
    兜底，直到连接 reset）。
- `session-agent`（`SessionMentionPeer`）：`mention.callTool` 明确返回 `unavailable`，
  其他方法返回 `unsupportedHubMethod`。原因：该 tool 必须在 session agent 的 MCP 审批链中
  执行；WebView peer 若调用 `getPluginMentionItems` 代答会自递归。host 会把该错误映射为
  `session-unavailable`。

## 4. 插件沙箱（`src-tauri/src/sandbox_host.rs`、`ui/shell/pluginSandbox.ts`、`ui/shell/sandboxWebview.ts`）

Rust 注册自定义协议 `witcode-sandbox`（Windows 为 `http://witcode-sandbox.localhost`，其他
平台为 `witcode-sandbox://localhost`）：

- `/sandbox/<id>/shell?init=<n>`：可信中继壳（inline 脚本），在宿主页与插件文档之间转发
  MessagePort/消息。
- `/sandbox/<id>/content?init=<n>`：返回注册的插件 HTML（Gen UI 文档在注册前已由 shell
  内联注入运行时/样式/inner kit，见下），带注册时计算的 CSP 与 Permissions-Policy。

注册表约束：最多 64 个文档、单文档 HTML ≤ 16 MiB、2 小时 TTL、sandbox id 匹配
`[A-Za-z0-9][A-Za-z0-9_.-]{0,127}`；文档按调用窗口的 owner id 隔离（窗口 label 的
FNV-1a 正值），读取与释放都校验 owner 与 initId。窗口 `Destroyed` 时清空该 owner 的文档。

| 方向 | 名称 | 参数 / payload | 返回 |
| --- | --- | --- | --- |
| JS → Rust | `invoke("witcode_sandbox_owner")` | 无 | `number`（owner webContents id） |
| JS → Rust | `invoke("witcode_sandbox_register_content")` | `{ sandboxId, html, csp?, cspRelaxations?, permissions? }` | `{ sandboxId, initId, shellUrl }` |
| JS → Rust | `invoke("witcode_sandbox_release_content")` | `{ sandboxId, initId? }` | `boolean` |

- `csp`：`{ connectDomains, resourceDomains, frameDomains, baseUriDomains }`；
  `cspRelaxations`：`{ unsafeEval?, wasmUnsafeEval? }`；`permissions` 只接受
  `camera | microphone | geolocation | clipboardWrite`（写入 iframe `allow` 时
  `clipboardWrite` 映射为 `clipboard-write`）。
- shell 的 CSP 固定为 inline 脚本 + 仅允许 frame 同源 content；content 的 CSP 包含注册
  域名与 relaxations，只有 `unsafeEval` 才追加 `'unsafe-eval'`。

`PluginSandboxHost`（`IPlatformService.pluginSandbox` 的真实实现，实现 vendor
`PluginSandboxPlatformPort`）：

- 构造只创建对象、不做 I/O；入口调用 `start({ listSurfaces? })` 才连接 plugin-ui hub peer。
  `start()` 并发调用共享同一在飞 connect（`startPromise` + `connecting`），连接丢失或失败后
  清空缓存以便再次 `start()` 重建连接；构造时通过 `HubPeerClient.addConnectionLostListener`
  监听连接丢失，清空连接状态并隔离转发可选 `onConnectionLost(failure)`。`dispose()` 开始
  即移除该监听。
- `registerSandbox` / `sandbox.register`：严格校验 `PluginSandboxRegisterInput`，且
  `ownerWebContentsId` 必须等于 `witcode_sandbox_owner` 的当前窗口值；随后调用
  `witcode_sandbox_register_content` 并返回 `PluginSandboxHandle`
  （`instance`、`sandboxId`、`initId`、`shellUrl`、`partition`、可选 `resourceMeta`）。
  `partition` 为 `persist:witcode-plugin-<segment>-<generation>`，其中 `<segment>` 取
  `serverName ?? pluginId ?? instance.runtimeId`，经 `sanitizePartitionSegment` 转小写、把
  `[^a-z0-9._-]` 替换为 `-`、去首尾 `-` 并截断到 48 字符（空值回退 `sandbox`），不含 window
  label；仅作标识：Tauri iframe 没有 Electron 式独立 session 分区/存储隔离。`resourceMeta` 只含 permissions /
  prefersBorder / heightHint / minFrameHeight / showInline / backgroundRetention，不透传 CSP。
  - `contentKind: "gen-ui"`：在调用 `witcode_sandbox_register_content` 前由
    `ui/shell/gen-ui/inject.ts` 的纯函数 `injectGenUiSandboxHtml` 把
    `ui/shell/gen-ui/assets.ts`（Vite `?raw` 内联）的运行时、`visualize.css`、inner kit
    （及片段含 `viz-calendar` 时的 `calendar.js`）替换进套壳 HTML 的
    `__WITCODE_GEN_UI_RUNTIME__` / `<!--__WITCODE_GEN_UI_STYLES__-->` /
    `<!--__WITCODE_GEN_UI_INNER_KIT__-->` 占位符。文档运行在无 `allow-same-origin` 的
    sandbox iframe（opaque origin），CSP `'self'` 不可用，因此必须内联；
    `'unsafe-inline'` 已由 `build_content_csp` 允许，CSP 与 Rust 侧均不改。
    无占位符的 gen-ui 文档原样注册；含占位符但模板畸形/资产缺失/超 16 MiB 时 fail-closed
    返回 `unavailable`，绝不注册原始占位符 HTML。
    `runtime/gen-ui-runtime.js` 同时内联实现 MCP Apps JSON-RPC 握手、`window.witcode`、
    测高、外链/presentation 以及 `globalThis.Tweak` + `witcode/gen-ui/tweak` 交互。
- `recycleInstance`：释放该 instance 登记的全部文档，返回是否命中。
- `listSurfaces`：调用入口绑定的 `witcodeAgentService.listPluginUiSurfaces`（该 RPC 直接读
  插件清单，不再经 plugin-ui hub，不会递归），返回 surface 数组；未绑定或结果非数组时
  fail closed。
- `disposeSandbox(sandboxId, initId?)`：调用 release；比当前 initId 旧的请求被忽略（与 Rust
  一致）。`dispose()` 幂等：释放全部文档、关闭排队端口并断开 hub peer。
- `consumeUserGesture`：元素内的 pointerdown/keydown/focus 记录 10 秒一次性手势。
- `onPorts(handler)`：监听者缺席时端口排队（最多 8 个、TTL 30 秒），监听后回放；
  sandboxId/initId 不匹配或过期端口立即关闭。

Fail-closed 缺口（明确 `unavailable`，不伪造成功）：

- `callTool` / `subscribeResource` / `unsubscribeResource`：已由 host
  `src-tauri/src/hub_peer.rs` 的 `HostPluginUiExecutor` 在 hub 层拦截执行（见 §3），不再由
  WebView peer 代答；按用户决定不走 agent 审批流。WebView 侧上述三项继续防御性返回
  `unavailable`。

`<witcode-webview>` 元素（`sandboxWebview.ts`）：Tauri 没有 guest webview；入口在 React 挂载前调用
`installSandboxWebviewElement(sandboxHost)` 注册 `SANDBOX_WEBVIEW_TAG = "witcode-webview"` 自定义元素。
HTML 自定义元素规范要求名称含连字符，Electron 原生的 `<webview>` 标签名在真实 WebView2 中
`customElements.define` 会抛 `SyntaxError`（曾导致启动整页失败），因此 Tauri 的 DOM 创建点统一使用
`<witcode-webview>`（`BrowserViewportSurface`、`RewardsWebview`、`CodingPlanEmbeddedWebviewDialog`、
`pluginUiPagePlane`）。`customElements.define` 失败时捕获异常、记录 `console.error` 并返回 `false`，
不向启动流程抛出；已注册同名元素或重复调用保持幂等返回 `true`。

- 只有匹配 `http://witcode-sandbox.localhost/sandbox/`（或
  `witcode-sandbox://localhost/sandbox/`）且已登记的 shellUrl 才渲染 iframe；其他 `src`
  （browser panes 等）保持惰性，不执行任何页面。
- iframe `sandbox="allow-scripts allow-forms allow-popups allow-modals
  allow-pointer-lock"`（无 `allow-same-origin`），`allow` 来自注册 permissions，
  `referrerpolicy="no-referrer"`，样式放在 shadow DOM。
- 事件映射：shell `ready` → `dom-ready`；`plugin-load` → `did-frame-finish-load`
  （`isMainFrame=false`）；`plugin-reload` → `did-start-navigation`
  （url `witcode-sandbox:plugin-reload`，`isMainFrame=true`）；`content-error` / iframe error /
  端口连接失败 → `render-process-gone`。
- 端口：元素创建 MessageChannel，把 port2 以 `{ channel: "witcode-sandbox", type: "connect" }`
  post 给 shell；收到 `port-connected` 后把适配后的 port1 交给
  `PluginSandboxHost.deliverSandboxPort`；未确认时每 2 秒重试、最多 3 次。
- 实现 `connectedMoveCallback` 并转发 `focus()`（`pluginUiPagePlane` 的保留移动/焦点路径
  需要）。占位方法保持诚实（`BROWSER_PLACEHOLDER_METHOD_NAMES`）：只提供能如实回答的
  `getWebContentsId`、`getURL`、`getTitle`、`canGoBack`（恒 `false`）、`canGoForward`
  （恒 `false`）与 `executeJavaScript`（明确 reject）；`goBack` / `goForward` / `reload` /
  `openDevTools` / `stop` / `setZoomFactor` 不再提供假成功占位，调用方按方法是否可调用
  做能力探测：浏览器视图缺 `printToPDF` 时隐藏 PDF 导出，缺 `openDevTools` 时提示不可用，
  刷新回退为经平台桥重新导航，历史前进/后退在 `canGoBack`/`canGoForward` 恒 false 时禁用。
  `send()` 对 `updateViewport` 返回值的 thenable 判定与 Promise 包装同样置于 `try/catch`
  内，异常转为发送失败重试而非逃逸。
- `tauri.conf.json` 的 `csp` / `devCsp` 已加入
  `frame-src http://witcode-sandbox.localhost witcode-sandbox://localhost`，否则宿主页无法嵌入
  沙箱壳。
- 已知限制：壳文档自身 reload（再次收到 `ready`）当前不会上报导航/崩溃事件，只有内层插件
  文档 reload（`plugin-reload`）会上报；端口仍会重建。

## 5. 入口编排（`ui/shell/main.tsx`）

- 入口 `ui/index.html` 加载 `/shell/main.tsx`。
- 顺序：创建 `feedback = createPlatformFeedbackStore({ diagnosticsProvider })` 与
  `platform = createTauriPlatform({ onPlatformError: feedback.report })` → 安装 `<witcode-webview>`
  沙箱元素（注册失败仅返回 `false`，不阻断启动）→ `TauriRpcProtocol.open()` → `ChannelClient(protocol)` →
  `RemoteServiceAccess(channelClient, desktopOptions)` →
  `await platformControl.primeDeviceId()`（失败回退，不阻塞启动）→
  `registerBaseWorkspaceServices(services)` →
  `await platformControl.startPluginUiPeer(listSurfaces)` →
  `await platformControl.startSessionPeer()` → `setStreamClientId(platform.getDeviceId())` →
  `setReactErrorArmsReporter(platform)` → 注册 `beforeunload`/`pagehide` 清理 →
  `createRoot(#root).render(AppErrorBoundary > WitCodeIntlProvider > Root + PlatformFeedbackOverlay)`。
  `listSurfaces` 取自 `services.witcodeAgentService.listPluginUiSurfaces`（不存在时不绑定，
  peer 对该方法返回明确的 `unavailable`）。两个 peer 的连接失败记录 `console.error`、
  写入 `TauriPlatformControl.getDiagnostics().peers[role].lastFailure` 并返回 `null`，不阻塞
  React 挂载；此后 hub 请求按 `unavailable` 语义报错。
  即 React 挂载前已完成 RPC `Initialize` 握手、plugin-ui / session-agent peer 连接，UI 调用
  `witcodeAgent` 等方法时连接已就绪；`window.__TAURI_INTERNALS__` 存在时仅创建一个 RPC 连接。
- 平台失败与诊断入口：`onPlatformError` 把同步 void 方法、订阅、peer 启动/dispose 失败写入
  feedback store；`PlatformFeedbackOverlay` 使用同一 store 展示告警 banner 与可复制的诊断
  面板，`diagnosticsProvider` 通过 `platformControl.getDiagnostics()` 读取完整 Rust/桥诊断
  （包含 peer 状态与最近失败列表），因此用户可在界面查看并复制诊断，而不是只留在控制台。
- 这里不做任何 `IServiceAccessor` 方法映射；所有业务调用经上游 `ChannelClient` 发往
  Rust `ChannelServer`。
- 启动失败（`witcode_rpc_open` 失败等）会释放已创建的 RPC 连接/平台订阅/peer 与沙箱文档，
  在 `#root` 显示 `WitCode 启动失败：<message>` 并 `console.error`，保证失败可见；页面卸载时
  同样幂等释放连接、peer、沙箱文档与事件监听。
- 独立更新状态窗口（`index.html?window=update-status`）：Rust `open_update_status_window`
  （`src-tauri/src/platform/update.rs`）创建或复用 label 为 `update-status` 的
  `WebviewWindow`（固定路由 `index.html?window=update-status`，520×680，最小 420×540，
  居中可缩放；已存在时 show+focus 并返回成功；创建失败返回截断、去控制字符的明确错误）。
  `ui/shell/main.tsx` 检测到该 query 后动态加载 `ui/shell/updateStatusWindow.tsx`：只调用
  `createTauriPlatform()`（不启动 RPC、plugin/session hub peer 或 `<witcode-webview>` 沙箱元素），
  初始 locale 依次取 localStorage `witcode-locale-preference` → Rust `getSystemLocale` →
  `navigator.language` → `en-US`，渲染 `AppErrorBoundary > UpdateStatusWindowRoot`
  （`onRequestClose` 先 `platformControl.dispose()` 退订，再
  `invoke("plugin:window|close", { label: "update-status" })`；失败记录日志不抛错）。
  capability `src-tauri/capabilities/update-status.json` 仅对该 label 授予 `core:default`、
  `core:window:allow-close` 与 `witcode_platform_{call,subscribe,unsubscribe}`，不扩大主窗口
  权限；无 query 的主窗口入口顺序保持不变。

## 6. 当前状态

- `ui/src` 已同步 v4.2.0（上游 commit `82a618d4`）；唯一本地补丁是 `ui/src/styles.css`
  的 Tailwind `@source` 路径。
- `ui/vendor/witcode` 已同步 v4.2.0（含新增 `client` 包）；无源码修改。
- `ui/app` 旧适配层与测试已删除。
- Rust 侧已提供 §1/§2 的 6 个 Tauri 命令和 2 个事件、§3 的 4 个 hub peer 命令与 6 个窗口
  事件、§4 的 3 个沙箱命令；未实现的平台方法统一 reject 上述规范错误消息，UI 会把错误
  展示给用户或在控制台明确报错。
- 自动化测试位于 `ui/shell/*.test.ts`（codec、protocol、platform、platform contract sync、
  platform feedback、hub peer、plugin sandbox、sandbox webview、RPC 集成、Tauri API 默认
  装配、main 启动编排）；G9 UI 侧修复另有 `ui/src/lib/cuaPlatform.test.ts`、
  `ui/src/components/ui/pptx-preview-viewer.test.ts`、
  `ui/src/voice-input/ui/useMicrophonePermissionGuide.test.ts` 等测试。浏览器设置诚实化、
  S5 接线与 peer 断连诊断另有 `ui/shell/tauriPlatform.peerWiring.test.ts`、
  `ui/shell/sandboxWebview.placeholder.test.ts`、
  `ui/src/settings/BrowserSettingsSection.s5.test.tsx`、
  `ui/src/settings/ChromeExtensionBridgeSetting.s5.test.tsx`、
  `ui/src/browser-use/{browserPageExport,useBrowserFileLiveReload,localHtmlPreview}.test.ts`
  与 `ui/src/workspace-file-tree/helpers.test.ts`。
- 仍待外部提供方补齐的运行时能力：extension-host supervisor 进程（§3），当前以明确的
  `unavailable` 失败。Gen UI 运行时/样式/inner kit 已由 shell 在注册前内联注入（§4）；
  vendor 库（floating-ui core/dom、lucide、片段精确引用的 d3 7.9.0）同样以本地
  `ui/shell/gen-ui/assets/vendor/*` 内联替换，`visualize.html` 不再引用 `unpkg.com`，
  离线可完整渲染；不在 vendor 清单内的任意 CDN 外链保持原样并在离线时降级。host 侧
  MCP 工具/资源执行已由 `hub_peer.rs` 的 `HostPluginUiExecutor` 承接（见 §3）。
