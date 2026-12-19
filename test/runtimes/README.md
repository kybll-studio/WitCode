# test/runtimes —— P16 外部运行时 fixtures

这些文件是**测试资产**，不是内置运行时列表，也不会被正式构建自动加载。
描述符全部由本项目自行撰写，不复制 Claude Code / Codex 的提示词或私有配置。

## 目录

```
test/runtimes/
├─ claude-code/descriptor.json   # 示例：hook/osc 优先，screen 兜底
├─ codex/descriptor.json         # 示例：osc/screen，JSONL transcript
├─ generic/descriptor.json       # 指向 mock-agent 的可运行示例
├─ mock-agent.ps1                # 确定性 mock agent（Windows PowerShell）
└─ mock-agent.cmd                # 双击/直接调用的包装器
```

## 描述符

字段以 `data/SPEC-v2.md` §3.3 的 `AgentRuntimeDescriptor` 和
`data/decisions/0018-p16-external-runtime.md` §1 为准：

- `id`：`^[a-z0-9][a-z0-9-]*$`，全局唯一。
- `detect.process_names`：大小写不敏感的进程名候选；`env_hint` 只作为辅助提示。
- `launch.argv`：非空，`cwd` 必须是 `"workspace"`。
- `resume.argv_template`：可空；非空时必须包含 `{session_ref}`。
- `state_sources`：有序且不重复，取值 `hook|osc|screen|process`。
- `screen_manifest.rules[]`：`id` 唯一，`pattern` 为 Rust `regex` 语法，`status` 为
  `idle|working|blocked|unknown`；`signature` 仅作提示，不作安全机制。
- `transcript`：只读；`format` 固定 `jsonl`，`locate` 为 `session_path|derived`。
- `capabilities`：必须与 `resume` / `transcript` 一致（无 resume 不得声明
  `can_resume=true`，无 transcript 不得声明 `can_stream_transcript=true`）。

`generic/descriptor.json` 的 `launch.argv` 是 `mock-agent.cmd`。手工验收时把
`test/runtimes` 加入 `PATH`（或在仓库根执行 `test\runtimes\mock-agent.cmd`），
不会影响其他描述符。

## mock agent 协议

`mock-agent.ps1` 可被 PTY 宿主启动，也可在管道中直接测试：

1. 启动后打印 `[state] working`；
2. 每读到一行 stdin，打印 `[echo] <line>`；
3. 首行输入后打印 `[state] blocked`，约 350ms 后打印 `[state] idle`；
4. EOF / `exit` / `quit` 时打印 `[state] idle` 与 `[exit] mock-agent`；
5. `--resume <ref>`（别名 `-Resume`）启动时打印 `[resume] session_ref=<ref>`；
   ref 以 `invalid` 或 `forged` 开头时打印 `[resume] unavailable session_ref=...`。

示例（PowerShell）：

```powershell
"hello" | & .\test\runtimes\mock-agent.ps1 --resume abc-123
```

mock agent 不访问网络、不调用真实模型、不读写用户配置。
