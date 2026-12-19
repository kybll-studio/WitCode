# test/ 说明

本目录放**测试资产**：被 cargo 测试、验收脚本或 CI 使用的固定数据与示例配置。
不放临时输出、不放插件源码、不放外部项目 clone。

根 `test/` 只放跨 crate 共享的测试资产；各 crate 自己的单元/集成测试仍在 `crates/*/tests/`。

结构：

```
test/
├─ fixtures/         # P2/P6：事件流、golden、损坏日志、mock LLM 响应
├─ demos/            # P7：read-edit-test 等可运行场景
├─ profiles/         # P8/P15：Engine Profile 示例（codex/witcode/dsh 风格）
├─ runtimes/         # P16：外部 agent 运行时描述符
└─ witcode-ui-e2e/   # P20/S1：桌面端 CDP 手工 E2E 脚本（mock provider + 诊断）
```

约定：

- 必须能被干净克隆和 CI 复现；小体积固定数据直接入库。
- 大体积数据（如 10k 事件）提交**确定性生成器**，测试运行时生成到 `../tmp/<phase>/<task>/`。
- 不得包含真实密钥、私有路径、用户数据。
- 插件源码一律放 `../plugins/<plugin-id>/`，不要放进本目录。
- 外部调研 clone 在 `../tmp/reference/`，已被 Git 忽略，只读参考，不属于测试资产。
