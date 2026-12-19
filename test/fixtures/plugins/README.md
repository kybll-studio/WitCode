# P3 插件负例 fixture

每个子目录是一个独立插件目录（`plugin.json` + 一句 `README.md` 说明预期错误），由 `crates/core/tests/p3_negative.rs` 通过文件路径直接解析/加载，不参与 `plugins/` 发现与分发。

| 目录 | 预期结果 |
|---|---|
| `bad-json/` | `Invalid`（JSON 语法错误） |
| `missing-name/` | `Invalid`（缺必填 `name`） |
| `bad-engines/` | `Invalid`（`engines.witcode` 不是合法 semver 写法） |
| `incompatible/` | `Incompatible { required, host }`（主版本不兼容） |
| `unknown-activation/` | `Invalid`（`activationEvents` 非白名单） |
| `duplicate-tool/` | 清单合法；模型可见工具名 `hello_echo` 与 `plugins/hello` 冲突，触发 `DuplicateContribution` 并回卷 |
| `unknown-keys/` | 解析成功；三层未知键 roundtrip 保留 |
