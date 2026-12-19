# hello 样例插件

P3 的最小声明式插件，用来验证清单解析、两步校验、贡献点注册与 effect 回卷。
**它不包含任何可执行代码**：`plugin.json` 只声明一个工具、一个 UI slot、一个 hook，
宿主加载时仅把这些声明登记到贡献点注册表；卸载时逆序回卷。

## 清单内容

| 贡献点 | id | 关键字段 |
| --- | --- | --- |
| tool | `hello.echo` | `name = hello_echo`，`output_safety = exact`，`risk_level = low`，`side_effect_scope = none` |
| ui_slot | `hello.sidebar` | `slot = main.sidebar`，`cardinality = many`，`scope = session` |
| hook | `hello.audit` | `event = session/created` |

- `extension.engines.witcode = "^0.1.0"`：只与宿主 0.1.x 兼容。
- `activationEvents = ["onStartup"]`：v0 唯一受支持的激活事件。
- `grants = []`：v0 只解析保留，P15 才执行授权。

## 声明式边界

- 没有可执行入口，`main` 未声明；加载器不会执行任何插件代码。
- hook 在 v0 只是一个 no-op 观察者订阅，用于验证订阅/退订的可逆性，不包含业务逻辑。
- `hello_echo` 是声明出来的工具 schema，不是本插件提供的实现；真实执行仍走核心的
  执行流水线、审批与沙箱（见 `data/SPEC-v2.md` §3.2/§3.4）。

## 验证

```bash
cargo test -p witcode-core --test p3_plugin
```

测试从仓库根加载本目录，连续执行 10 次加载/卸载，并检查 registry 计数与
EventBus 订阅数回到基线。
