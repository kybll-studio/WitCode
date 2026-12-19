# P7 真实仓库 read-edit-test demo

在临时 git 仓库里复现“读 → 改 → 运行检查失败 → 修复 → 检查通过”的最小闭环。
样例项目只有 `sample/greeting.txt` 和自检脚本，不联网、不编译、不安装依赖。

## 运行

Git Bash / Linux / macOS：

```bash
bash test/demos/read-edit-test/run.sh
```

Windows PowerShell：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File test/demos/read-edit-test/run.ps1
```

成功时最后一行分别为 `read-edit-test demo PASSED`。临时仓库默认在结束时删除；
设置 `P7_DEMO_KEEP=1` 可保留 `tmp/p7/demo/run.*` 现场。

## 步骤

1. 把 `sample/` 复制到 `tmp/p7/demo/run.XXXXXX/`，`git init` 并提交初始版本。
2. 读 `greeting.txt`，确认 `Status: draft`、`Owner: unassigned`。
3. 第一次编辑：`Owner: unassigned → Owner: p7-demo`，`Status: draft → Status: done`。
4. 运行 `check.sh` / `check.ps1`，断言失败（`Status` 还不是 `ready`）。
5. 修复：`Status: done → Status: ready`。
6. 再次运行检查，断言通过；确认只有 `greeting.txt` 被修改。
7. 打印最终 `git diff`。

## 文件

| 路径 | 用途 |
| --- | --- |
| `sample/greeting.txt` | 样例项目数据文件 |
| `sample/check.sh` | Git Bash 自检脚本 |
| `sample/check.ps1` | PowerShell 自检脚本 |
| `run.sh` / `run.ps1` | demo 驱动脚本 |
