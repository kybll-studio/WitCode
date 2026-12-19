# plugins/ 说明

第一方插件源码目录。每个插件一个子目录，**目录名 = plugin id**。

```
plugins/
├─ browser-use/     # 内置官方插件：原生 browser_* 工具技能与说明
├─ computer-use/    # 内置官方插件：CUA 技能、文档与 SDK/运行组件路径解析
├─ node-repl-host/  # 内置官方插件：原生 js（node_repl）能力元数据
├─ hello/           # P3：最小样例插件（历史格式，保留原样）
└─ web-endpoint/    # P15/4.2：只读 Web 审阅 + 会话分享插件（声明式，无入口）
```

约定：

- 每个插件是独立可分发单元：清单 + 入口 + 资源，不依赖仓库内其他插件。
- 4.2 插件加载器按以下顺序查找清单：`.witcode-plugin/plugin.json` → `.claude-plugin/plugin.json` → `.codex-plugin/plugin.json` → `.zcode-plugin/plugin.json`（旧格式兼容回退）；不会查找插件根目录的 `plugin.json`。因此 4.2 插件把清单放在 `.witcode-plugin/plugin.json`（例如 `plugins/web-endpoint/.witcode-plugin/plugin.json`）。
- `browser-use`、`computer-use`、`node-repl-host` 在应用启动时由宿主 seed 到 `~/.witcode/cli/plugins/cache/zcode-plugins-official/<name>/<version>/`，无需 `installed_plugins.json` 记录；CUA 组件二进制不提交进仓库，由 `plugins/computer-use/scripts/runtime-paths.mjs` 按目录优先级与 SHA-256 解析。
- 扩展层清单（`extension` 键）使用 `engines.witcode`（当前宿主扩展 API `^1.4.0`），不接受旧品牌的 engines 键。
- 本目录不放示例 Profile（在 `test/profiles/`）、演示脚本或验收 fixture。
- 第三方插件安装到用户数据目录，不进本仓库；本目录只放随 WitCode 分发的一方插件。
- 插件获得的能力只由清单、授权和宿主决定；目录位置不带来任何额外权限，可执行动作仍走核心执行流水线、审批与沙箱。

## web-endpoint（只读 Web 分享）

- 清单位于 `plugins/web-endpoint/.witcode-plugin/plugin.json`，只有声明、**没有 `main` 可执行入口**。
- `extension.contributes.web_endpoint` 字段固定为 `id`、`slot`、`endpoint`、`cardinality`、`scope`、`readOnly`：
  - 缺字段、未知字段或类型非法一律拒绝（fail-closed）；
  - `readOnly` 必须为 `true`（`false` 直接拒绝）；
  - `endpoint` 必须以 `/` 开头；
  - 存在 `web_endpoint` 时拒绝 `main`，且 `grants` 只允许 `sessions.read`（拒绝 `sessions.write` / `sessions.fullAccess` / `notifications` 等）。
- 只读边界：Web 端只做只读审阅与会话分享，不拥有会话逻辑、不发起执行，也不声明任何写操作/执行端点；实际只读分享服务由宿主核心提供。

## hello（P3 历史样例）

- `plugins/hello/` 保留 P3 的旧清单格式（根目录 `plugin.json` + `engines.witcode`），不是 4.2 扩展清单校验的输入；不要把它当作 4.2 插件清单示例。
