# P2 事件 fixture（确定性）

本目录的数据文件由 `generate.mjs` 生成；`generate.mjs` 与 `validate.mjs` 只使用
Node 内置模块，不联网、不安装依赖。Node 仅用于人工复现与自测，
**Rust 测试不得依赖 Node 运行时**；`crates/core/tests/p2_replay.rs` 内置了
固定种子的 10k 事件生成器。

## 生成与自测

在仓库根目录执行：

```bash
node test/fixtures/generate.mjs
node test/fixtures/validate.mjs
```

`validate.mjs` 通过时退出码为 0；任何校验失败会打印错误并以非零退出。

`generate.mjs` 会在本目录生成本表中的全部文件。其中 `events-10k.jsonl`
约 4.3 MB，**不入库**（见同目录 `.gitignore`），只在人工复现/校验时生成；
`validate.mjs` 需要该文件存在。干净克隆后如需运行 Node 校验，先生成再校验。

## 文件

| 文件 | 行数 | 字节 | sha256 | 用途 |
| --- | ---: | ---: | --- | --- |
| `events-corrupt.jsonl` | 100 | 41733 | `d98a7db6b14e68ff6ac1dfdeddd7a71abe4c76684874e4a78085d45e8aab0bec` | 损坏事件占位测试；第 42 行 JSON 非法 |
| `events-golden.jsonl` | 31 | 12299 | `e01bbb026ae2ef6022000c729cc6890392a2e8313b7b9c9fb017508b2a5c437a` | deriveMessages 黄金用例输入 |
| `golden-expected.json` | 204 | 4290 | `99d2ddae8fe2a6772cf52574dcfe2d42519b015ea13b905a193a86a1d8e822eb` | 黄金用例期望投影（机器可读） |
| `golden.md` | 110 | 5129 | `5ca6aae4bf231657d80d23920e407ba4e27e24e21b04c073a39ebe164e05c5be` | 黄金用例文字说明 |
| `events-10k.jsonl` | 10000 | 约 4.3 MB | 运行 `generate.mjs` 生成 | 10k 事件重放/写入/投影测试；不入库，由 Rust 测试在 `tempfile::TempDir` 内确定性重建 |

`events-10k.jsonl` 的场景包含：会话创建、多轮 turn/step、用户消息、带 `tool_calls`
的 assistant 消息、`tool/intent` + `tool/call` + `message/tool` + `tool/result` 完整工具批次、
故意缺失结果的批次（unmatched 投影）、重复 observation、审批、profile 切换、
会话恢复与中断 turn；kind/domain 全部来自 decision 0002 的 session 域闭集。

`events-corrupt.jsonl` 是 `events-10k.jsonl` 的前 100 个事件，仅把第 42 行替换为
截断的非法 JSON，用于验证“损坏事件产生内存占位且后续事件仍可读”。

`events-10k.jsonl` 固定在第 10000 个事件位置放 `session/closed`，生成过程中可能
停在某个工具批次中途；这正好覆盖“流结束时仍有未完成批次”的投影路径。

`events-golden.jsonl` 是手工构造的 31 行序列，期望结果见 `golden.md` 与
`golden-expected.json`。

## 确定性

- 所有场景选择使用固定种子 PRNG（mulberry32, seed `0x5eed1234`），不使用 `Math.random()`。
- 时间戳从固定 UTC 基准（10k：`2026-12-06T20:00:00.000Z`；golden：
  `2026-12-06T18:00:00.000Z`）按固定 PRNG 间隔递增（gap seed `0x0badf00d`），
  不使用 `Date.now()`。
- `id` 为 UUID v7 形态，时间戳部分来自事件时间，随机部分来自事件 `seq`，因此唯一且可复现。
- 输出使用 `JSON.stringify` 的稳定属性插入顺序与 `\n` 行尾，无 locale 相关格式化。
- 重复运行生成器，所有文件的字节与 sha256 完全一致。

## 安全约定

- 不包含真实密钥、token、用户数据。
- `workspace_path` 等路径均为虚构的 `/fixtures/...`，不是本机绝对路径。
