# Golden fixture：deriveMessages v0 对照

本文件是 `events-golden.jsonl` 的人工说明，供 P2 Rust 测试对照。
`events-golden.jsonl` 共 31 行，seq 1..31；只有 `message/user`、`message/assistant`、
`message/tool` 参与投影，`tool/*`、`approval/*`、`profile/*`、`step/*`、`turn/*`
和 `session/*` 全部忽略。

## 事件序列与测试意图

| seq | kind | 说明 |
| ---: | --- | --- |
| 1 | session/created | 会话元数据，deriveMessages 忽略 |
| 2 | turn/started | 忽略 |
| 3 | step/started | 忽略 |
| 4 | approval/asked | 忽略 |
| 5 | approval/decided | 忽略 |
| 6 | message/user | 用户消息 1 |
| 7 | message/assistant | tool_calls=[call_0001]，正常单调用批次 |
| 8 | tool/intent | 忽略 |
| 9 | tool/call | 忽略 |
| 10 | message/tool | call_0001 结果，正常配对 |
| 11 | tool/result | 忽略 |
| 12 | profile/switching | 忽略 |
| 13 | profile/switched | 忽略 |
| 14 | message/assistant | tool_calls=[call_0002, call_0003]，双调用批次 |
| 15 | message/tool | call_0002 结果 |
| 16 | message/tool | call_0003 结果，批次完整 |
| 17 | message/assistant | tool_calls=[call_0004, call_0005] |
| 18 | message/tool | call_0004 首条结果，保留 |
| 19 | message/tool | call_0004 重复结果，丢弃并告警 |
| 20 | message/tool | call_0005 结果，批次完整 |
| 21 | message/assistant | tool_calls=[call_0006, call_0007] |
| 22 | message/tool | call_0006 结果 |
| 23 | message/assistant | 无 tool_calls；打断 call_0007 的待定批次 |
| 24 | message/user | 用户消息 2；此时无待定批次 |
| 25 | message/assistant | tool_calls=[call_0008] |
| 26 | message/user | 用户消息 3；打断 call_0008 的待定批次 |
| 27 | message/assistant | 无 tool_calls |
| 28 | message/assistant | tool_calls=[call_0009]，末尾未完成批次 |
| 29 | step/completed | 忽略 |
| 30 | turn/completed | 忽略 |
| 31 | session/closed | 忽略；流结束时结算 call_0009 |

## 期望结果（deriveMessages v0）

- messages：**20** 条
- 成功配对：**6** 个（call_0001, call_0002, call_0003, call_0004, call_0005, call_0006）
- unmatched_calls：**[`call_0007`, `call_0008`, `call_0009`]**（按首次缺失顺序）
- 丢弃的重复 observation：**[`call_0004`]**（seq 19 的第二条 call_0004 结果）
- warnings：**4** 条
- `duplicate_observation` / `call_0004`
- `batch_interrupted` / `call_0007`
- `batch_interrupted` / `call_0008`
- `batch_unterminated` / `call_0009`

解释：

- `call_0007`：seq 23 的新 assistant 消息在结果到达前出现，按批次原子性规则立即补 `status=error`
  的合成 tool 消息（正文固定为 `tool result missing (interrupted)`），并告警。
- `call_0008`：seq 26 的 user 消息在结果到达前出现，同样补合成结果并告警。
- `call_0009`：流结束时批次仍未完成，补合成结果并告警 `batch_unterminated`。
- `call_0004`：seq 19 是同一 `call_id` 的重复 observation；只保留 seq 18 的第一条，
  重复条目丢弃并告警，不进入 messages。
- 批次原子性：每个 assistant 消息之后的 tool 消息必须连续输出；新 user/assistant 消息
  会先结算上一批次的缺失结果，再输出新消息。

## 期望角色序列

```
user, assistant, tool, assistant, tool, tool, assistant, tool, tool, assistant, tool, tool, assistant, user, assistant, tool, user, assistant, assistant, tool
```

## 期望消息明细

```text
1. user: "Inspect the workspace, then make a small note."
2. assistant tool_calls=[call_0001]: "I will list the workspace."
3. tool call_0001: "/fixtures/workspace:\nREADME.md\nCargo.toml"
4. assistant tool_calls=[call_0002, call_0003]: "Two checks in parallel."
5. tool call_0002: "README.md 1.2 KiB"
6. tool call_0003: "[package]\nname = \"fixture\""
7. assistant tool_calls=[call_0004, call_0005]: "Writing and reading back."
8. tool call_0004: "wrote 6 bytes"
9. tool call_0005: "hello\n"
10. assistant tool_calls=[call_0006, call_0007]: "One more check and a long command."
11. tool call_0006: "1 match: line 12"
12. tool call_0007: "tool result missing (interrupted)"
13. assistant tool_calls=[]: "Interrupted by a new assistant message."
14. user: "Please summarize instead."
15. assistant tool_calls=[call_0008]: "Reading the summary."
16. tool call_0008: "tool result missing (interrupted)"
17. user: "Stop."
18. assistant tool_calls=[]: "Okay, stopping."
19. assistant tool_calls=[call_0009]: "One last command before closing."
20. tool call_0009: "tool result missing (interrupted)"
```

## 机器可读对照

`golden-expected.json` 提供同目录下的精确对照，顶层字段：

- `messages`：参考投影结果（role/content/tool_call_id/tool_calls）
- `paired_calls`：拿到真实结果的 call_id，按事件顺序
- `unmatched_calls`：缺失结果并被合成 error tool 消息的 call_id
- `discarded_duplicates`：被丢弃的重复 observation call_id
- `warnings`：`{kind, call_id}` 列表

这是测试参考形状，不是 Rust 结构体的序列化契约；P2 实现可保持字段语义一致、
类型名不同。

