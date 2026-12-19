# echo-host（P17 可执行插件 fixture）

自写的可执行插件测试资产，不属于 `plugins/` 下的产品插件，也不会被宿主自动发现。
用途：驱动 `crates/core/src/plugin_host` 的协议、订阅、崩溃与迁移验收。

- `plugin.json`：`extension.main = "host.mjs"`（插件目录内相对路径），
  `extension.host.args = ["--fixture"]`，`grants = ["sessions.read", "notifications"]`。
  目录名与 `name` 都是 `echo-host`，符合 P3 规则。
- `host.mjs`：Node（无第三方依赖）JSON-RPC 2.0 行协议：
  - `initialize` -> `{protocolVersion: "1", capabilities: ["echo", "echo.events"]}`，
    随后发送 `ready` 通知；
  - `capability/call` + `capability = "echo"` -> 回显 payload；
  - `capability/subscribe` + `capability = "echo.events"` -> 按 `filter.intervalMs`
    （默认 50ms，限制 10..1000ms）发送 `event` 通知；
  - `shutdown` -> 清定时器、回 `{}`、退出 0；
  - `--crash` -> 在读取任何请求前以非零码退出；
  - 诊断只写 stderr，stdout 只写协议。

手工冒烟：

```bash
node test/plugins/echo-host/host.mjs --fixture
# 然后逐行输入：
# {"jsonrpc":"2.0","id":1,"method":"initialize","params":{"hostVersion":"0.1.0","pluginId":"echo-host","grants":["sessions.read"]}}
# {"jsonrpc":"2.0","id":2,"method":"capability/call","params":{"requestId":"r1","capability":"echo","payload":{"hello":"world"}}}
# {"jsonrpc":"2.0","id":3,"method":"capability/subscribe","params":{"requestId":"r2","capability":"echo.events","filter":{"intervalMs":100}}}
# {"jsonrpc":"2.0","id":4,"method":"shutdown","params":{}}
```

`data/acceptance/P17/check-echo-host.mjs` 会自动解析清单并跑完整的
initialize/call/subscribe/strict-schema/crash 冒烟。
