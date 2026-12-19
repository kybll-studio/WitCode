# WitCode 4.2 契约提取产物

> 生成脚本：`scripts/witcode-port/extract-contracts.mjs`（v1.0.0）
> 参考版本：4.2.0（commit `82a618d43999f50b22115cfba5d602ec2c6b9e8b`）
> TypeScript 编译器版本：6.0.2
> 本文件由脚本自动生成，数据以同目录 JSON 为准；请勿手工编辑。

## 1. 生成命令

```bash
# 在 WitCode 仓库根目录执行（参考仓库只读）
node scripts/witcode-port/extract-contracts.mjs --ref <参考仓库根路径>

# 或使用环境变量
WITCODE_REF=<参考仓库根路径> node scripts/witcode-port/extract-contracts.mjs

# 可选：自定义输出目录
node scripts/witcode-port/extract-contracts.mjs --ref <path> --out contracts/witcode-4.2
```

环境要求：

- Node.js 22 ESM。
- 使用 `ui/node_modules/typescript`（本机实测 v6.0.2）做 TypeScript AST 解析；可通过 `WITCODE_TS_PATH` 指向其他 `typescript.js`。找不到 TypeScript 或关键源文件缺失时脚本以非零退出，不输出空结果。
- 脚本不修改参考仓库；输出无时间戳、数组/文件列表确定性排序，可重复生成并逐字节比对。

## 2. 生成物清单

| 文件 | 类型 | 字节 | sha256（前16位） | 说明 |
| --- | --- | --- | --- | --- |
| `platform-methods.json` | json | 42667 | `43f4468aedaf283b…` | IPlatformService 全部成员（可选性/函数/参数数量/返回类型） |
| `preload-api.json` | json | 49503 | `8b5402eaf63b6cb6…` | desktop preload window.witcode 顶层 API 与 PlatformChannels 引用 |
| `provider-builtin.json` | verbatim-copy | 304989 | `dbceb694b2059937…` | 参考仓库内置 provider 配置原样拷贝 |
| `provider-summary.json` | json | 1979 | `a4c65d4564b81495…` | 内置 provider 配置模板/账户 provider/规则计数 |
| `service-channels.json` | json | 360356 | `f7b0cfeade5522c8…` | ServiceChannels 常量、descriptor 频道、继承展开后的接口方法/事件、IServiceAccessor |
| `storage-migrations.json` | json | 15746 | `c291254500c1bc19…` | services/CLI SQLite 迁移文件路径、版本、sha256 |
| `tools.json` | json | 166792 | `eec9d325ff539845…` | 内置工具 ToolEntry 元数据、权限/风险字段与 session-control 工具 |
| `ui-service-calls.json` | json | 309525 | `731f6d73c83adbc4…` | packages/ui/src 运行时服务调用与平台成员静态扫描 |
| `v4-protocol.json` | json | 54887 | `69d95495f3729056…` | V4 协议方法/通知/命令 payload schema/topic/schema 导出 |

`manifest.json` 汇总版本、参考 commit、检查项数字、源文件清单（上表各生成物与 `README.md` 的大小与 sha256）与警告；它本身不列入产物哈希以避免自引用。

## 3. 关键数字（与盘点核对）

| 指标 | 提取结果 | 对照（前期盘点） | 说明 |
| --- | --- | --- | --- |
| ServiceChannels 常量数 | 65 | 65（盘点） | 一致 |
| createServiceDescriptor 频道数 | 66（唯一频道 66；未解析接口 0） | 约 66（65 + `gen-ui`） | 不在 ServiceChannels 中的频道：`gen-ui`；无 descriptor 的常量：（无） |
| 频道接口展开成员（按频道去重声明列表） | 方法 715 / 事件 66 / 属性 0 | 盘点未给频道口径总数 | 按 channel 条目统计（共享接口会在多个频道各计一次） |
| IServiceAccessor 属性 / 展开成员 | 62 属性；展开后 方法 711 / 事件 66 / 属性成员 0（含嵌套目录服务 64 项） | 62 属性；692 方法 + 65 事件 = 757（盘点） | 本脚本 JSON 记录含继承展开与嵌套 `windowProjectDirectory.*`；与盘点人工口径可能相差少量成员归属 |
| IPlatformService 成员 | 160（required 50 / optional 110；函数 155 / 属性 5） | 160（50 required + 110 optional；155 方法 + 5 属性） | 一致 |
| preload `window.witcode` 顶层 API | 157（方法 111 / 事件 46 / 属性 0） | 157（盘点） | 一致 |
| V4_METHODS / V4_NOTIFICATIONS | 40 / 10 | 40 / 10（盘点） | 一致 |
| V4 commandPayloadSchemas 命令键 | 39 | 31（盘点写明） / 任务约 39–40 | 以 AST 实测为准（39）；`commandTypeSchema = z.enum(Object.keys(commandPayloadSchemas))` |
| V4 schema 导出（`export const *Schema`） | 280 | 盘点多计 31 command schema，未给 schema 导出总数 | 源文件 67 个；完整清单见 v4-protocol.json.schemaExports |
| V4 topic 静态名 / 动态模式 | 2 / 3 | 盘点列 3 个 topic 前缀（conversation / sessions-index / workspace-config） | 静态：`controller/tasks-index (CONTROLLER_TASKS_INDEX_TOPIC)`、`controller/workspaces (CONTROLLER_WORKSPACES_TOPIC)`；模式：`conversation/<sessionId>`、`sessions-index/<workspaceId>`、`workspace-config/<workspaceId>` |
| 内置工具 ToolEntry 声明 | 51（name 已解析 51；description 已解析 36 / 未解析 15） | 约 50（handler 定义口径） | 注册进 builtInTools 的 47 个；未直接注册：`ApplyPatch`、`GoalRead`、`ReplyToChannel`、`Workflow`；另有 session-control 动态工具 12 个（CLI 8 / App 4） |
| Provider 内置配置 | templates=37、account providers=10、总规则=659（modelRules=88、modelApiRules=78、providerSiteRules=59、templateModelRules=351、builtinProviderModelRules=36） | 37 模板 / 10 账户 provider / modelRules 88、modelApiRules 78、providerSiteRules 59、templateModelRules 351、builtinProviderModelRules 36 | revision=53，schemaVersion=1 |
| SQLite 迁移版本 | tasks-index：base 6 + scoped 2；CLI session store：26（缺号：`0024`） | 盘点：tasks migrations 0001–0006（另有 v4/v5 schema）；CLI db.sqlite 不透明 | JSON 记录每个迁移文件与 schema 的 sha256；SQL 文件 2 个；合计哈希文件 35 个 |
| UI 实际调用的服务成员 | 方法 363 / 事件 38 / 属性 0（共 401 项，797 次出现）；使用 59/62 个 accessor 服务 | 盘点：406 方法 + 44 事件 = 450 条（人工补录包装层/transport） | 未使用：`gitCheckpointService`、`outputStyleService`、`skillSyncService`；AST 启发式下界，口径见 §4 |
| UI 直接访问的平台成员 | 149（方法 144 / 属性 5，392 次出现） | 144（盘点） | 按 `platform.<member>` 与 `window.witcode.<member>` 字面匹配 `IPlatformService` 成员 |

补充：`service-channels.json` 中逐频道记录 `methods`、`events`、`properties`、`members`（含可选性、参数数量、声明文件与是否继承），并附带 `IServiceAccessor` 的 62 个属性及嵌套目录服务映射。

## 4. 解析口径与差异说明

1. **ServiceChannels / descriptor**：`ServiceChannels` 取自 `packages/shared/src/channels.ts` 对象字面量；descriptor 取自 `packages/services/src` 全部 `createServiceDescriptor<T>(channel)` 调用。接口按 TypeScript AST 解析，支持 `interface extends`、`type X = Y<T>`、`import { A as B }` 别名与相对路径/`#src/`/CUA 相关模块解析（CUA 接口来自上游 CUA broker 类型声明）。`on*` 成员与 `Event<T>`/返回 `Event` 的属性归类为事件，其余函数成员为方法，非函数属性单列 `properties`。未解析项：（无）。盘点表内部分方法计数与源码 AST 实测不同（例如 agent 服务实测 169 个方法签名 + 2 个函数型事件属性共 171、盘点写 156；task 服务 72 vs 71；session 服务 16 vs 21；bots 34 vs 36），本产物以 AST 原始成员为准，`service-channels.json` 附逐项 `members` 便于复核。
2. **V4 命令数**：盘点写的 `commandPayloadSchemas` 31 与源码不符；脚本按 `command.ts` 对象字面量实测为 39 个键，与任务描述“约 39/40”一致。`V4_METHODS`=40、`V4_NOTIFICATIONS`=10、`V4_WIRE_PROTOCOL_VERSION`=3。topic 静态名来自 `*_TOPIC`/`controller/*` 常量，动态模式由 `*Topic` 构造函数模板字符串与 `parse*Topic` 的 `startsWith` 前缀配对得到。
3. **工具口径**：脚本枚举上游 CLI 应用的 `packages/core/src/tool/handlers` 中类型注解为 `ToolEntry` 的顶层变量声明（不含 `ToolEntry[]` 数组本身），共 51 个；其中 47 个直接出现在 `builtInTools` 数组，其余（`ApplyPatch`、`GoalRead`、`ReplyToChannel`、`Workflow`）为别名、未默认注册、legacy 或需条件/工厂注册。`session-control` 动态工具 12 个（CLI 8 / App 4）来自 `session-control/index.ts`。工具名/描述/风险/权限字段均从 AST 静态解析；解析不到的字段为 `null` 并列入 `unresolvedFields`，统计见 `tools.json.unresolvedFieldCounts`（aliases:1、description:15、maxOutputBytes:3、timeoutMs:1）。
4. **UI 调用扫描**：扫描 `packages/ui/src` 运行时 `*.ts/*.tsx`（排除 test/spec/example/d.ts），用 AST 识别属性访问链：`services.X.member`、解构后的 `X.member`、嵌套 `windowProjectDirectory.*` 与 `platform.member`/`window.witcode.member`；并做保守的局部别名解析（唯一确定含义的变量别名、返回类型或参数类型标注为服务接口的函数、跨文件 hook 返回服务类型映射、对象类型字面量属性如 `deps.bridge`）。同名绑定在同一文件出现冲突（例如 `inventory` 同时指向服务与普通状态对象）时放弃别名而非猜测。不做完整 TypeScript 类型推断（如 `category.getService()` 返回联合类型后按 category 分发到 `skillSyncService` 的间接调用无法归属）、动态下标（`services[name][method]`）与反射；因此结果是**可审计下界**：本次使用 59/62 个 accessor 服务、401 个成员（363 方法 + 38 事件，797 次出现），与盘点人工补录包装层/transport 后的 450 条（406 方法 / 44 事件）存在差异。平台侧提取 149 个成员（144 方法 + 5 属性），盘点记 144 应为方法口径或未计 5 个属性成员。未在接口中声明但命中 accessor 键的成员列入 `unknownServiceMembers`（本次 0 条）。
5. **Provider 配置**：`provider-builtin.json` 是参考仓库内置 provider 配置的逐字节拷贝，sha256=`dbceb694b2059937dc558e94e6e1cefb76d7e19e248e710e794854cd8b4ece55`；`provider-summary.json` 给出 revision、模板/账户 provider/各规则组计数与 id 列表。
6. **存储迁移**：迁移以 TypeScript 模块内嵌 SQL/函数存在，没有独立编号 .sql 迁移序列。`storage-migrations.json` 拆分 `tasks-index.sqlite`（`packages/services/src/session/tasksDatabase/migrations.ts`，base 6 + scoped 2）、CLI session store（上游 CLI 应用的 `packages/adapters/src/storage/session-store/migrations.ts`，26 个版本，源码缺号 `0024`）、共享 `sqlite-migrations` 工具文件、`project-storage` schema/迁移辅助文件，以及所有相关 `.sql` 文件（2 个）的路径与 sha256。tasks base 无 0005（0005 属 source-server scope），以源码为准。
7. **平台接口**：`platform-methods.json` 直接从 `packages/shared/src/platform.ts` 的 `IPlatformService` AST 成员提取，包括可选标记、是否函数、参数总数/必填数/rest 标记与归一化返回类型文本。

## 5. 与 Rust 实现 / 验收清单的对应关系

| 产物 | Rust 侧用途 | 验收核对点 |
| --- | --- | --- |
| `service-channels.json` | 生成/校对共享频道常量与 RPC service 契约骨架（频道名、方法/事件签名清单） | 65 个 ServiceChannels 常量、66 个 descriptor 频道逐一对齐；方法/事件名不得缺失或错拼 |
| `platform-methods.json` | Tauri 命令/平台适配层接口清单与能力矩阵；标记 optional/缺失实现 | 160 个成员（50 必选 + 110 可选；155 函数 + 5 属性） |
| `preload-api.json` | Renderer/WebView 侧 `window.witcode` 兼容桥与 `PlatformChannels` 映射 | 157 个顶层 API 全部可达；事件订阅返回 disposer；IPC channel 与主进程 handler 配对 |
| `v4-protocol.json` | Rust V4 协议常量、命令 payload 校验、topic 订阅/解析与通知编解码 | 40 methods、10 notifications、39 命令键、3 topic 模式 |
| `tools.json` | Agent runtime 工具注册表、工具元数据、权限/审批风险（尤其是 `alwaysAsk`、`needsApproval`、`riskLevel`） | 静态 ToolEntry 51 个 + session-control 12 个；审批闭集与 fail-closed 字段与 JSON 一致 |
| `provider-builtin.json` / `provider-summary.json` | 内置 Provider 模板/账户规则与模型规则兼容层；校验内置配置 revision 与规则合并 | revision 53；模板 37、账户 provider 10、规则合计 659 |
| `storage-migrations.json` | SQLite schema 与迁移顺序/checksum 基线，兼容 4.2 数据文件 | tasks-index base 6 个 + scoped 2 个；CLI session store 26 个版本；文件 sha256 可比对 |
| `ui-service-calls.json` | 前台页面/交互验收清单与适配层优先级；对照 UI 调用覆盖与缺失项 | 当前扫描到 401 个被调用服务成员（797 次出现）、149 个平台成员；逐项标注 R/P/S/T/M 状态 |
| `manifest.json` | CI/验收脚本校验基准：版本、commit、关键计数与产物哈希 | 对同版本重新生成后校验 sha256 与 checks 数字 |

## 6. 自检与确定性

- 脚本会对关键输入（`package.json`、`channels.ts`、`platform.ts`、`preload/index.ts`、V4 协议目录、工具 handlers、内置 provider 配置、迁移文件）做存在性检查与解析断言；缺失或 0 结果时非零退出。
- 输出 JSON 均为 2 空格缩进、UTF-8、LF 换行；数组与对象列表按确定顺序排序；不写入时间戳（`manifest.generatedAt` 固定为 `null`）。相同参考 commit + 相同 TypeScript 版本下，重复生成应得到逐字节一致的文件。
- **已知限制（2026-12-19 品牌迁移）**：本轮对冻结产物做了全局品牌替换，`manifest.json.sourceFiles`、`v4-protocol.json` 等中的**上游源文件路径**也随之为 witcode 命名；生成器仍按上游真实目录（`apps/zcode-cli`、`packages/shared/src/zcode-protocol-v4`、`config/provider/zcode-builtin.json`）定位。重新生成前需在脚本中补「上游路径 → 本地命名」映射，否则这些路径字段会与当前冻结产物不一致；方法/事件/计数/哈希等数据不受影响。
- 脚本运行警告：无。

本次运行没有提取警告。
