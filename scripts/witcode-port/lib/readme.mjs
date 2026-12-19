// Generates contracts/witcode-4.2/README.md from the extracted data.

function mdTable(headers, rows) {
  const lines = [];
  lines.push(`| ${headers.join(" | ")} |`);
  lines.push(`| ${headers.map(() => "---").join(" | ")} |`);
  for (const row of rows) lines.push(`| ${row.join(" | ")} |`);
  return lines.join("\n");
}

function listInline(values, empty = "（无）") {
  if (!values || values.length === 0) return empty;
  return values.map((v) => `\`${v}\``).join("、");
}

export function buildReadme(ctx) {
  const {
    manifest,
    outputs,
    checks,
    service,
    platform,
    preload,
    v4,
    tools,
    provider,
    migrations,
    ui,
    warnings,
  } = ctx;

  const unregisteredTools = tools.tools
    .filter((t) => !t.registeredInBuiltInTools)
    .map((t) => t.metadataName ?? t.exportName)
    .sort();
  const unresolvedServiceDescriptors = service.channels
    .filter((c) => !c.resolved)
    .map((c) => c.channel);
  const providerGroups = Object.entries(provider.modelRuleGroups)
    .map(([k, v]) => `${k}=${v ?? "null"}`)
    .join("、");

  const outputRows = outputs.map((o) => [
    `\`${o.file}\``,
    o.kind,
    String(o.bytes),
    `\`${o.sha256.slice(0, 16)}…\``,
    o.description,
  ]);

  const numberRows = [
    [
      "ServiceChannels 常量数",
      String(service.summary.serviceChannelsConstants),
      "65（盘点）",
      service.summary.serviceChannelsConstants === 65 ? "一致" : "存在差异，见下",
    ],
    [
      "createServiceDescriptor 频道数",
      `${service.summary.descriptors}（唯一频道 ${service.summary.uniqueDescriptorChannels}；未解析接口 ${service.summary.descriptorsUnresolved}）`,
      "约 66（65 + `gen-ui`）",
      `不在 ServiceChannels 中的频道：${listInline(service.descriptorsOutsideServiceChannels.map((d) => d.channel))}；无 descriptor 的常量：${listInline(service.serviceChannelsWithoutDescriptor.map((d) => d.channel))}`,
    ],
    [
      "频道接口展开成员（按频道去重声明列表）",
      `方法 ${service.summary.descriptorMethods} / 事件 ${service.summary.descriptorEvents} / 属性 ${service.summary.descriptorProperties}`,
      "盘点未给频道口径总数",
      "按 channel 条目统计（共享接口会在多个频道各计一次）",
    ],
    [
      "IServiceAccessor 属性 / 展开成员",
      `${service.summary.accessorProperties} 属性；展开后 方法 ${service.summary.accessorMethods} / 事件 ${service.summary.accessorEvents} / 属性成员 ${service.summary.accessorPropertiesMembers}（含嵌套目录服务 ${service.summary.accessorServicesExpanded} 项）`,
      "62 属性；692 方法 + 65 事件 = 757（盘点）",
      "本脚本 JSON 记录含继承展开与嵌套 `windowProjectDirectory.*`；与盘点人工口径可能相差少量成员归属",
    ],
    [
      "IPlatformService 成员",
      `${platform.summary.members}（required ${platform.summary.required} / optional ${platform.summary.optional}；函数 ${platform.summary.functions} / 属性 ${platform.summary.properties}）`,
      "160（50 required + 110 optional；155 方法 + 5 属性）",
      platform.summary.members === 160 ? "一致" : "存在差异，需核对",
    ],
    [
      "preload `window.witcode` 顶层 API",
      `${preload.summary.topLevelApi}（方法 ${preload.summary.methods} / 事件 ${preload.summary.events} / 属性 ${preload.summary.properties}）`,
      "157（盘点）",
      preload.summary.topLevelApi === 157 ? "一致" : "存在差异，需核对",
    ],
    [
      "V4_METHODS / V4_NOTIFICATIONS",
      `${v4.summary.methods} / ${v4.summary.notifications}`,
      "40 / 10（盘点）",
      v4.summary.methods === 40 && v4.summary.notifications === 10 ? "一致" : "存在差异",
    ],
    [
      "V4 commandPayloadSchemas 命令键",
      `${v4.summary.commandPayloadSchemas}`,
      "31（盘点写明） / 任务约 39–40",
      "以 AST 实测为准（39）；`commandTypeSchema = z.enum(Object.keys(commandPayloadSchemas))`",
    ],
    [
      "V4 schema 导出（`export const *Schema`）",
      `${v4.summary.schemaExports}`,
      "盘点多计 31 command schema，未给 schema 导出总数",
      `源文件 ${v4.sourceFiles.length} 个；完整清单见 v4-protocol.json.schemaExports`,
    ],
    [
      "V4 topic 静态名 / 动态模式",
      `${v4.summary.staticTopics} / ${v4.summary.topicPatterns}`,
      "盘点列 3 个 topic 前缀（conversation / sessions-index / workspace-config）",
      `静态：${listInline(v4.topics.static.map((t) => `${t.topic} (${t.name})`))}；模式：${listInline(v4.topics.patterns.map((p) => p.pattern))}`,
    ],
    [
      "内置工具 ToolEntry 声明",
      `${tools.summary.toolEntryDeclarations}（name 已解析 ${tools.summary.namesResolved}；description 已解析 ${tools.summary.descriptionsResolved} / 未解析 ${tools.summary.descriptionsUnresolved}）`,
      "约 50（handler 定义口径）",
      `注册进 builtInTools 的 ${tools.summary.registeredInBuiltInTools} 个；未直接注册：${listInline(unregisteredTools)}；另有 session-control 动态工具 ${tools.summary.sessionControlTools} 个（CLI ${tools.summary.sessionControlCliTools} / App ${tools.summary.sessionControlAppOnlyTools}）`,
    ],
    [
      "Provider 内置配置",
      `templates=${provider.counts.templateRules}、account providers=${provider.counts.accountProviderRules}、总规则=${provider.counts.totalRules}（${providerGroups}）`,
      "37 模板 / 10 账户 provider / modelRules 88、modelApiRules 78、providerSiteRules 59、templateModelRules 351、builtinProviderModelRules 36",
      `revision=${provider.witcodeConfig.revision}，schemaVersion=${provider.witcodeConfig.schemaVersion}`,
    ],
    [
      "SQLite 迁移版本",
      `tasks-index：base ${migrations.summary.tasksDatabaseBaseVersions} + scoped ${migrations.summary.tasksDatabaseScopedVersions}；CLI session store：${migrations.summary.sessionStoreVersions}（缺号：${listInline(migrations.summary.sessionStoreMissingNumbers)}）`,
      "盘点：tasks migrations 0001–0006（另有 v4/v5 schema）；CLI db.sqlite 不透明",
      `JSON 记录每个迁移文件与 schema 的 sha256；SQL 文件 ${migrations.summary.sqlFiles} 个；合计哈希文件 ${migrations.summary.filesHashed} 个`,
    ],
    [
      "UI 实际调用的服务成员",
      `方法 ${ui.summary.serviceMembersCalled.methods} / 事件 ${ui.summary.serviceMembersCalled.events} / 属性 ${ui.summary.serviceMembersCalled.properties}（共 ${ui.summary.serviceMembersCalled.total} 项，${ui.summary.serviceCallOccurrences} 次出现）；使用 ${ui.summary.accessorServicesUsed}/${ui.summary.accessorProperties} 个 accessor 服务`,
      "盘点：406 方法 + 44 事件 = 450 条（人工补录包装层/transport）",
      `未使用：${listInline(ui.summary.accessorServicesUnused)}；AST 启发式下界，口径见 §4`,
    ],
    [
      "UI 直接访问的平台成员",
      `${ui.summary.platformMembersUsed}（方法 ${ui.summary.platformMethodsUsed} / 属性 ${ui.summary.platformPropertiesUsed}，${ui.summary.platformCallOccurrences} 次出现）`,
      "144（盘点）",
      "按 `platform.<member>` 与 `window.witcode.<member>` 字面匹配 `IPlatformService` 成员",
    ],
  ];

  const warningsBlock =
    warnings.length === 0
      ? "本次运行没有提取警告。"
      : [
          "本次运行产生以下警告：",
          "",
          ...warnings.map((w) => `- ${w}`),
        ].join("\n");

  const text = `# WitCode 4.2 契约提取产物

> 生成脚本：\`scripts/witcode-port/extract-contracts.mjs\`（v${manifest.scriptVersion}）
> 参考版本：${manifest.referenceVersion}（commit \`${manifest.referenceCommit ?? "unknown"}\`）
> TypeScript 编译器版本：${manifest.typescriptVersion}
> 本文件由脚本自动生成，数据以同目录 JSON 为准；请勿手工编辑。

## 1. 生成命令

\`\`\`bash
# 在 WitCode 仓库根目录执行（参考仓库只读）
node scripts/witcode-port/extract-contracts.mjs --ref <参考仓库根路径>

# 或使用环境变量
WITCODE_REF=<参考仓库根路径> node scripts/witcode-port/extract-contracts.mjs

# 可选：自定义输出目录
node scripts/witcode-port/extract-contracts.mjs --ref <path> --out contracts/witcode-4.2
\`\`\`

环境要求：

- Node.js 22 ESM。
- 使用 \`ui/node_modules/typescript\`（本机实测 v${manifest.typescriptVersion}）做 TypeScript AST 解析；可通过 \`WITCODE_TS_PATH\` 指向其他 \`typescript.js\`。找不到 TypeScript 或关键源文件缺失时脚本以非零退出，不输出空结果。
- 脚本不修改参考仓库；输出无时间戳、数组/文件列表确定性排序，可重复生成并逐字节比对。

## 2. 生成物清单

${mdTable(["文件", "类型", "字节", "sha256（前16位）", "说明"], outputRows)}

\`manifest.json\` 汇总版本、参考 commit、检查项数字、源文件清单（上表各生成物与 \`README.md\` 的大小与 sha256）与警告；它本身不列入产物哈希以避免自引用。

## 3. 关键数字（与盘点核对）

${mdTable(["指标", "提取结果", "对照（前期盘点）", "说明"], numberRows)}

补充：\`service-channels.json\` 中逐频道记录 \`methods\`、\`events\`、\`properties\`、\`members\`（含可选性、参数数量、声明文件与是否继承），并附带 \`IServiceAccessor\` 的 62 个属性及嵌套目录服务映射。

## 4. 解析口径与差异说明

1. **ServiceChannels / descriptor**：\`ServiceChannels\` 取自 \`packages/shared/src/channels.ts\` 对象字面量；descriptor 取自 \`packages/services/src\` 全部 \`createServiceDescriptor<T>(channel)\` 调用。接口按 TypeScript AST 解析，支持 \`interface extends\`、\`type X = Y<T>\`、\`import { A as B }\` 别名与相对路径/\`#src/\`/CUA 相关模块解析（CUA 接口来自上游 CUA broker 类型声明）。\`on*\` 成员与 \`Event<T>\`/返回 \`Event\` 的属性归类为事件，其余函数成员为方法，非函数属性单列 \`properties\`。未解析项：${listInline(unresolvedServiceDescriptors)}。盘点表内部分方法计数与源码 AST 实测不同（例如 agent 服务实测 169 个方法签名 + 2 个函数型事件属性共 171、盘点写 156；task 服务 72 vs 71；session 服务 16 vs 21；bots 34 vs 36），本产物以 AST 原始成员为准，\`service-channels.json\` 附逐项 \`members\` 便于复核。
2. **V4 命令数**：盘点写的 \`commandPayloadSchemas\` 31 与源码不符；脚本按 \`command.ts\` 对象字面量实测为 ${v4.summary.commandPayloadSchemas} 个键，与任务描述“约 39/40”一致。\`V4_METHODS\`=${v4.summary.methods}、\`V4_NOTIFICATIONS\`=${v4.summary.notifications}、\`V4_WIRE_PROTOCOL_VERSION\`=${v4.wireProtocolVersion}。topic 静态名来自 \`*_TOPIC\`/\`controller/*\` 常量，动态模式由 \`*Topic\` 构造函数模板字符串与 \`parse*Topic\` 的 \`startsWith\` 前缀配对得到。
3. **工具口径**：脚本枚举上游 CLI 应用的 \`packages/core/src/tool/handlers\` 中类型注解为 \`ToolEntry\` 的顶层变量声明（不含 \`ToolEntry[]\` 数组本身），共 ${tools.summary.toolEntryDeclarations} 个；其中 ${tools.summary.registeredInBuiltInTools} 个直接出现在 \`builtInTools\` 数组，其余（${listInline(unregisteredTools)}）为别名、未默认注册、legacy 或需条件/工厂注册。\`session-control\` 动态工具 ${tools.summary.sessionControlTools} 个（CLI ${tools.summary.sessionControlCliTools} / App ${tools.summary.sessionControlAppOnlyTools}）来自 \`session-control/index.ts\`。工具名/描述/风险/权限字段均从 AST 静态解析；解析不到的字段为 \`null\` 并列入 \`unresolvedFields\`，统计见 \`tools.json.unresolvedFieldCounts\`（${Object.entries(tools.unresolvedFieldCounts).map(([k, v]) => `${k}:${v}`).join("、") || "无"}）。
4. **UI 调用扫描**：扫描 \`packages/ui/src\` 运行时 \`*.ts/*.tsx\`（排除 test/spec/example/d.ts），用 AST 识别属性访问链：\`services.X.member\`、解构后的 \`X.member\`、嵌套 \`windowProjectDirectory.*\` 与 \`platform.member\`/\`window.witcode.member\`；并做保守的局部别名解析（唯一确定含义的变量别名、返回类型或参数类型标注为服务接口的函数、跨文件 hook 返回服务类型映射、对象类型字面量属性如 \`deps.bridge\`）。同名绑定在同一文件出现冲突（例如 \`inventory\` 同时指向服务与普通状态对象）时放弃别名而非猜测。不做完整 TypeScript 类型推断（如 \`category.getService()\` 返回联合类型后按 category 分发到 \`skillSyncService\` 的间接调用无法归属）、动态下标（\`services[name][method]\`）与反射；因此结果是**可审计下界**：本次使用 ${ui.summary.accessorServicesUsed}/${ui.summary.accessorProperties} 个 accessor 服务、${ui.summary.serviceMembersCalled.total} 个成员（${ui.summary.serviceMembersCalled.methods} 方法 + ${ui.summary.serviceMembersCalled.events} 事件，${ui.summary.serviceCallOccurrences} 次出现），与盘点人工补录包装层/transport 后的 450 条（406 方法 / 44 事件）存在差异。平台侧提取 ${ui.summary.platformMembersUsed} 个成员（${ui.summary.platformMethodsUsed} 方法 + ${ui.summary.platformPropertiesUsed} 属性），盘点记 144 应为方法口径或未计 5 个属性成员。未在接口中声明但命中 accessor 键的成员列入 \`unknownServiceMembers\`（本次 ${ui.summary.unknownServiceMemberDistinct} 条）。
5. **Provider 配置**：\`provider-builtin.json\` 是参考仓库内置 provider 配置的逐字节拷贝，sha256=\`${provider.sourceSha256}\`；\`provider-summary.json\` 给出 revision、模板/账户 provider/各规则组计数与 id 列表。
6. **存储迁移**：迁移以 TypeScript 模块内嵌 SQL/函数存在，没有独立编号 .sql 迁移序列。\`storage-migrations.json\` 拆分 \`tasks-index.sqlite\`（\`packages/services/src/session/tasksDatabase/migrations.ts\`，base ${migrations.summary.tasksDatabaseBaseVersions} + scoped ${migrations.summary.tasksDatabaseScopedVersions}）、CLI session store（上游 CLI 应用的 \`packages/adapters/src/storage/session-store/migrations.ts\`，${migrations.summary.sessionStoreVersions} 个版本，源码缺号 ${listInline(migrations.summary.sessionStoreMissingNumbers)}）、共享 \`sqlite-migrations\` 工具文件、\`project-storage\` schema/迁移辅助文件，以及所有相关 \`.sql\` 文件（${migrations.summary.sqlFiles} 个）的路径与 sha256。tasks base 无 0005（0005 属 source-server scope），以源码为准。
7. **平台接口**：\`platform-methods.json\` 直接从 \`packages/shared/src/platform.ts\` 的 \`IPlatformService\` AST 成员提取，包括可选标记、是否函数、参数总数/必填数/rest 标记与归一化返回类型文本。

## 5. 与 Rust 实现 / 验收清单的对应关系

${mdTable(
  ["产物", "Rust 侧用途", "验收核对点"],
  [
    [
      "`service-channels.json`",
      "生成/校对共享频道常量与 RPC service 契约骨架（频道名、方法/事件签名清单）",
      `${service.summary.serviceChannelsConstants} 个 ServiceChannels 常量、${service.summary.descriptors} 个 descriptor 频道逐一对齐；方法/事件名不得缺失或错拼`,
    ],
    [
      "`platform-methods.json`",
      "Tauri 命令/平台适配层接口清单与能力矩阵；标记 optional/缺失实现",
      `${platform.summary.members} 个成员（${platform.summary.required} 必选 + ${platform.summary.optional} 可选；${platform.summary.functions} 函数 + ${platform.summary.properties} 属性）`,
    ],
    [
      "`preload-api.json`",
      "Renderer/WebView 侧 `window.witcode` 兼容桥与 `PlatformChannels` 映射",
      `${preload.summary.topLevelApi} 个顶层 API 全部可达；事件订阅返回 disposer；IPC channel 与主进程 handler 配对`,
    ],
    [
      "`v4-protocol.json`",
      "Rust V4 协议常量、命令 payload 校验、topic 订阅/解析与通知编解码",
      `${v4.summary.methods} methods、${v4.summary.notifications} notifications、${v4.summary.commandPayloadSchemas} 命令键、${v4.summary.topicPatterns} topic 模式`,
    ],
    [
      "`tools.json`",
      "Agent runtime 工具注册表、工具元数据、权限/审批风险（尤其是 `alwaysAsk`、`needsApproval`、`riskLevel`）",
      `静态 ToolEntry ${tools.summary.toolEntryDeclarations} 个 + session-control ${tools.summary.sessionControlTools} 个；审批闭集与 fail-closed 字段与 JSON 一致`,
    ],
    [
      "`provider-builtin.json` / `provider-summary.json`",
      "内置 Provider 模板/账户规则与模型规则兼容层；校验内置配置 revision 与规则合并",
      `revision ${provider.witcodeConfig.revision}；模板 ${provider.counts.templateRules}、账户 provider ${provider.counts.accountProviderRules}、规则合计 ${provider.counts.totalRules}`,
    ],
    [
      "`storage-migrations.json`",
      "SQLite schema 与迁移顺序/checksum 基线，兼容 4.2 数据文件",
      `tasks-index base ${migrations.summary.tasksDatabaseBaseVersions} 个 + scoped ${migrations.summary.tasksDatabaseScopedVersions} 个；CLI session store ${migrations.summary.sessionStoreVersions} 个版本；文件 sha256 可比对`,
    ],
    [
      "`ui-service-calls.json`",
      "前台页面/交互验收清单与适配层优先级；对照 UI 调用覆盖与缺失项",
      `当前扫描到 ${ui.summary.serviceMembersCalled.total} 个被调用服务成员（${ui.summary.serviceCallOccurrences} 次出现）、${ui.summary.platformMembersUsed} 个平台成员；逐项标注 R/P/S/T/M 状态`,
    ],
    [
      "`manifest.json`",
      "CI/验收脚本校验基准：版本、commit、关键计数与产物哈希",
      "对同版本重新生成后校验 sha256 与 checks 数字",
    ],
  ],
)}

## 6. 自检与确定性

- 脚本会对关键输入（\`package.json\`、\`channels.ts\`、\`platform.ts\`、\`preload/index.ts\`、V4 协议目录、工具 handlers、内置 provider 配置、迁移文件）做存在性检查与解析断言；缺失或 0 结果时非零退出。
- 输出 JSON 均为 2 空格缩进、UTF-8、LF 换行；数组与对象列表按确定顺序排序；不写入时间戳（\`manifest.generatedAt\` 固定为 \`null\`）。相同参考 commit + 相同 TypeScript 版本下，重复生成应得到逐字节一致的文件。
- 脚本运行警告：${warnings.length === 0 ? "无" : `${warnings.length} 条（见 manifest.warnings）`}。

${warningsBlock}
`;
  return text;
}
