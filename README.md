<p align="center">
  <img src="docs/assets/logo/witcode-logo.png" width="112" alt="WitCode logo" />
</p>

<h1 align="center">WitCode</h1>

<p align="center">
  <strong>本地优先的桌面 AI 编程 Agent 工作台</strong><br />
  Tauri 2 · Rust 核心 · React / TypeScript 界面 · Windows 桌面
</p>

<p align="center">
  <img src="https://img.shields.io/badge/version-1.0.0-2ea44f.svg" alt="Version 1.0.0" />
  <img src="https://img.shields.io/badge/license-Apache--2.0-blue.svg" alt="License Apache-2.0" />
  <img src="https://img.shields.io/badge/platform-Windows%2010%2F11%20x64-0078D6.svg" alt="Platform Windows 10/11 x64" />
  <img src="https://img.shields.io/badge/Tauri-2-24C8DB.svg" alt="Tauri 2" />
  <img src="https://img.shields.io/badge/Rust-1.88%2B-DEA584.svg" alt="Rust 1.88+" />
  <img src="https://img.shields.io/badge/React-19-61DAFB.svg" alt="React 19" />
</p>

WitCode 是一个本地优先的桌面 AI 编程 Agent 工作台：以 **Rust** 为业务内核、**Tauri 2 + WebView2** 为桌面外壳、**React + TypeScript** 为界面，让模型在一个可审阅、可审批、可中断的执行流水线里读代码、改文件、跑命令、查资料、控制浏览器，并把会话、用量统计与偏好保存在本机。

> **WitCode 是 ZCode 的 Rust 产物**——我们站在巨人的肩膀上，特别感谢 **[Z.AI](https://z.ai/)**、**[Bigmodel](https://bigmodel.cn/)**、**[智谱清言](https://chatglm.cn/)** 与 **[ZCode](https://github.com/zai-org/ZCode)**。WitCode 的界面基线取自 ZCode v4.0.0 开源代码（Apache-2.0），内核与桌面外壳由 Rust + Tauri 2 承载。

它不是聊天套壳，而是一个完整的 Agent 宿主：

- **模型可替换** —— 自由添加兼容协议的模型供应商，按模型选择思考强度；
- **执行可审计** —— 所有工具调用只走唯一执行流水线，审批与权限策略 fail-closed；
- **插件可扩展** —— 内置 Browser Use、Computer Use、Node REPL Host 等第一方插件，能力由清单、授权与宿主共同裁决；
- **体验为桌面打磨** —— 流式代码块、思考摘要、底部用量状态栏、可调的对话内容宽度、多语言界面与回复语言锁定。

> 本项目全程由 Claude Desktop 使用 Magpie 连接 DeepSeek V4.1 Flash 1017/1214、Hy4flash 完成。由 KYBLL 倾心打造。
>
> - **v1 阶段**：主要修复 Bug 与新功能、特色功能试点
> - **v2 阶段**：将作为全新的开始：全新的外观、全新的设计、更加聪明的提示词。
> - 让创意从思考到实现是我们与之贯彻的目标。
>
> （本项目不与 ZCode 同步开发，但会参照 ZCode 更新的内容）

---

## 目录

- [安装（Windows）](#安装windows)
- [核心特性](#核心特性)
- [界面预览](#界面预览)
- [权限模式与安全模型](#权限模式与安全模型)
- [内置插件](#内置插件)
- [架构](#架构)
- [仓库结构](#仓库结构)
- [开发与构建](#开发与构建)
- [数据与配置位置](#数据与配置位置)
- [已知限制（1.0.0）](#已知限制100)
- [反馈与贡献](#反馈与贡献)
- [许可证与第三方声明](#许可证与第三方声明)
- [致谢](#致谢)

---

## 安装（Windows）

### 系统要求

| 项目 | 要求 |
| --- | --- |
| 操作系统 | Windows 10 / 11 x64 |
| 运行时 | Microsoft Edge WebView2 Runtime（Windows 11 内置；Windows 10 如缺失请先安装） |
| 磁盘 | 安装包约 46 MB（安装后主程序约 113 MB）；运行数据随会话历史增长 |
| 网络 | 仅访问你配置的模型供应商、你主动启用的网络工具，以及自动更新检查（GitHub Releases） |

### 下载安装程序

从 v1.0.0 起，WitCode 使用 [Velopack](https://github.com/velopack/velopack) 生成安装布局与更新包，并提供原生 Win32 安装向导管理安装：

**Release 仅提供 `WitCode-win-Setup.exe` 一个文件**（48,351,064 字节）：原生 Win32 安装向导，已内嵌 `WitCode-win.msi` 与 `uninstall.exe`。运行后可在向导中选择「为所有用户安装（需要管理员权限）」或「仅为我安装」，并自定义安装位置；安装后在安装目录生成 `uninstall.exe`，自动创建桌面与开始菜单快捷方式。

> `WitCode-win.msi`、`WitCode-win-Portable.zip`、`WitCode-1.0.0-full.nupkg`、更新索引（`releases.win.json` / `assets.win.json` / `RELEASES`）与 `SHA256SUMS.txt` 仍由 `node scripts/build-installers.mjs` 在本地 `dist/1.0.0/` 生成，不随 Release 分发。

- **安装范围与安装位置**：运行 `WitCode-win-Setup.exe`，在向导中选择「为所有用户安装（需要管理员权限）」或「仅为我安装」；默认安装位置分别为 `C:\Program Files\WitCode` 与 `%LocalAppData%\WitCode`（`current\` 为当前版本、`packages\` 为更新包缓存），也可直接编辑路径或点击「浏览...」选择自定义目录（支持含空格与中文的路径）；
- **卸载**：安装目录下的 `uninstall.exe` 即卸载程序（图形向导，支持 `--silent`）；Windows「设置 → 应用」/ 控制面板中的卸载入口同样指向它；
- **安装与升级**：检测到已有安装时，向导会自动选中原安装范围并预填原安装目录；已安装更高版本时会拒绝降级并提示先卸载；安装、升级、卸载都不会删除用户配置、会话数据库或工作区文件；
- **静默安装**（批量部署）：`WitCode-win-Setup.exe --silent --scope all|current [--dir "<目录>"] [--log <日志>] [--result <结果文件>]`，退出码 `0` 成功、`1` 失败、`2` 参数错误；`WitCode-win-Setup.exe --help` 查看完整用法；静默卸载为 `<安装目录>\uninstall.exe --silent`；
- **自动判断更新**：应用启动后在后台检查新版本（不阻塞窗口、不打断当前任务），发现新版本即静默下载完整更新包，并在下一次启动时由 Velopack 自动应用；更新后卸载项版本号随之更新，卸载入口仍为 `<安装目录>\uninstall.exe`。更新源不内嵌任何访问令牌；可用环境变量 `WITCODE_UPDATE_SOURCE` 指向自建 HTTP(S) feed 或本地目录，`WITCODE_DISABLE_UPDATE_CHECK=1` 临时关闭检查。**注意**：v1.0.0 的 Release 只保留安装程序，不含 `releases.win.json` 与 `.nupkg` 更新 feed，因此默认配置下内置更新检查不会获取到新版本（只记录日志，不影响使用）；配置 `WITCODE_UPDATE_SOURCE` 或后续发布更新 feed 后才会实际下载更新。

校验示例（PowerShell）：

```powershell
Get-FileHash .\WitCode-win-Setup.exe -Algorithm SHA256
# 1.0.0 应为 26ca2eefa4077e4130c0f9f1d22fbcc0af39b5a8805b939e20a82391b64cc4ed
```

### 首次启动

1. 运行 `WitCode-win-Setup.exe` 完成安装；
2. 按首次引导完成初始化（语言、主题等基础偏好）；
3. 打开 **设置 → 模型设置**，添加一个模型供应商：填写 Base URL、API Key 与模型 ID（Anthropic / OpenAI 兼容协议，以设置页模板与字段提示为准）；
4. 回到对话输入区，在模型选择器里选中模型即可开始对话。

> 代码签名：1.0.0 的 `WitCode-win-Setup.exe`（及其内嵌的 `WitCode-win.msi`、`uninstall.exe`）与主程序 `witcode-desktop.exe` 使用工作室自签名证书（签发者 `杭州空雨不流泪个人工作室 KYBLL .Inc`），证书尚未加入 Windows 根信任，首次运行可能出现 SmartScreen 提示，请核对文件哈希后放行。

---

## 核心特性

### 对话式编程 Agent

- 多轮流式回复，Markdown 渲染、KaTeX 公式、Mermaid 图表、多语言语法高亮；
- 代码块支持横向/纵向滚动与完整复制，长代码、流式代码块均从首行完整显示；
- 内置工具集（`crates/witcode-tools`）：文件读取 / 写入 / 编辑 / `apply_patch`、Bash（POSIX / Git Bash / PowerShell / cmd）、`grep`、`glob`、网页抓取与搜索、待办清单、向用户提问、技能加载、计划模式、子代理、后台任务与工作流等；
- 思考行（reasoning）单行摘要稳定贴尾，不再出现不足一行时前端空白与回弹；流式摘要采用静态单层文本更新，不产生残影或重叠；
- 会话与消息持久化到本地 SQLite 会话数据库，重启可恢复。

### 桌面集成

- **本地 HTML 预览**：在内嵌浏览器中打开工作区本地 HTML 时，先由宿主签发 `witcode-html://` 工作区预览地址再加载；非工作区或远程工作区文件会给出明确提示，不直接放行原始 `file://`（URL 策略保持 fail-closed）；
- **文件定位**：「在资源管理器中打开」会将路径归一化后以 `explorer.exe /select,"…"` 打开所在目录并选中目标文件；
- **WebView2 右键菜单**：在输入框、可编辑区域或选中文本上保留系统编辑菜单（剪切 / 复制 / 粘贴 / 全选 / 撤销 / 重做），只移除后退 / 刷新 / 另存为 / 打印 / 分享等浏览器级菜单项；页面空白与链接、媒体等非编辑区域不弹出浏览器菜单。

### 权限模式

| 模式 | 入口文案 | 行为 |
| --- | --- | --- |
| `build` | 变更前确认 | 默认模式；每次修改文件或执行高风险操作前请求确认 |
| `plan` | 计划模式 | 先检查代码并给出计划，不直接改动 |
| `yolo` | 完全访问 | 写文件、改文件、运行命令时不再逐项弹确认；硬约束仍然生效 |
| `guarded` | 自主模式 | **1.0.0 入口隐藏**；后端策略与审批逻辑保留，待后续版本开放 |

- 模式切换在输入区底部完成，标签静态切换，不再闪烁；
- 提交时以当前会话实际选择的模式为准（不再被旧快照覆盖）；
- 历史别名（`full-access`、`bypassPermissions`、`read-only`、`acceptEdits` 等）会被规范化到对应模式。

### 模型供应商与思考强度

- 在设置中添加、编辑、切换模型供应商与模型；
- 每个模型可配置可选的思考强度档位，输入区一键切换；
- 模型名称、思考强度、模式标签切换稳定，无残影或回弹。

### 底部用量状态栏

对话输入区底部内置五项胶囊统计，数据来源于本地会话库的真实用量记录：

| 胶囊 | 内容 |
| --- | --- |
| 速度 · 首字 · 缓存 | 生成速度（tokens/s）、首字延迟（TTFT）、提示缓存命中率 |
| 上下文 | 当前上下文占用 / 上下文窗口，超过阈值时高亮提示 |
| 会话累计 | 本会话累计输入 / 输出 tokens |
| 会话错误 | 本会话错误与重试次数 |
| 今日合计 | 今日累计 tokens、请求数、重试数 |

- **设置 → 外观 → 底部统计栏设置**：总开关、五项显示开关、上下文窗口手动值、语言（跟随界面 / 简体中文 / English）；
- 悬停或聚焦胶囊可查看分项明细提示；过期/停滞数据以相对时间显示；
- 偏好保存在本地，并通过跨窗口广播保持同步。

### 外观与布局

- 浅色 / 深色主题、界面字号与代码显示设置；
- **代码预览**：设置 → 外观 → 代码预览卡片展示 Python Hello World 示例（`min-h-44` 完整高度、语法高亮、浅色/深色主题各自正常）；修复了 Tauri CSP nonce 导致 Shadow DOM 内联样式被拦截、代码块塌缩只剩最后一行的渲染问题；
- **对话内容宽度**：设置 → 外观 → 对话内容宽度提供滑块（600–1280 px，步进 20，默认 880 px），可实时调整主对话左右留白；首条消息、后续消息、草稿态与输入区停靠栏使用同一宽度规则，不再“第一条顶满、第二条缩窄”；
- 空状态品牌水印与「工作中 / 正在生成」加载点阵动画均为对称 **W** 标识；草稿空状态的水印与问候语和输入框内容列水平居中。

### 用户区与多语言

- 未接入登录体系时，左下角用户区显示当前 **计算机用户名**（如 `Admin`），头像取用户名首字母，并按名称稳定映射到 10 组高对比配色之一（`A`–`J` 与其余名称采用同一确定性规则）；
- 手机连接（远端控制）入口在用户区隐藏；
- 界面提供 10 种语言：简体中文、English、日本語、한국어、Español、Português (Brasil)、Русский、हिन्दी、Bahasa Indonesia、Türkçe；
- **回复语言**：在 设置 → 通用 → 回复语言 选择简体中文后，宿主在系统提示与每轮请求末尾注入语言约束，要求面向用户的说明（含工具调用前/间/后）从头到尾保持同一语言；代码、命令、路径、技术术语保持原文。切换设置后下一轮立即生效，清除后规则消失。

### 设置中心

左侧一级分类覆盖：通用、外观、模型设置、浏览器、电脑控制、插件、技能、MCP、命令、钩子、子代理、自动化、记忆、快捷键等；支持设置搜索与分区记忆。

- 一级分类切换时不再闪现“用户级技能 / 远端工作区”等加载占位文案；
- 插件、钩子、技能、命令等分区在数据投影就绪前保持稳定加载态，避免“闪现后消失”；
- 模型、思考强度、模式/权限切换均为静态原子替换，去除滚动动画引起的闪烁与宽度塌陷。

---

## 界面预览

> 截图由 1.0.0 真机构建（Velopack 安装版）在隔离数据目录下实际运行采集。

![WitCode 主界面](docs/assets/screenshots/main.png)

| 设置 · 外观（代码预览与对话宽度） | 设置 · 底部统计栏 |
| --- | --- |
| ![外观设置](docs/assets/screenshots/appearance.png) | ![统计栏设置](docs/assets/screenshots/status-bar-settings.png) |

![浏览器控制设置](docs/assets/screenshots/browser-settings.png)

> 主界面截图展示草稿空状态：W 背景水印与问候语和输入框内容列水平居中对齐。

---

## 权限模式与安全模型

WitCode 的执行安全遵循 **fail-closed（默认拒绝）** 原则，这些约束不因切换模式或插件而削弱：

- **审批闭集**：权限请求结果只接受明确的闭合集合，未知或缺失一律按拒绝处理；
- **唯一执行路径**：所有工具调用必须经过核心执行流水线，不允许绕过流水线直达文件系统、Shell 或网络；
- **`always_ask` 不可豁免**：被策略标记为必须询问的操作，即使处于「完全访问」模式仍会请求用户确认；
- **受保护路径拒绝**：系统目录、凭据目录与宿主保护路径的写入直接拒绝；
- **沙箱不可用即拒绝**：需要沙箱隔离的执行环境不可用时返回拒绝，而不是降级为无隔离运行；
- **插件能力最小化**：插件能做什么只由清单声明、用户授权和宿主裁决决定；目录位置不带来任何额外权限；
- **本地优先**：会话、用量、偏好与插件配置保存在本机；模型请求只发送到你配置的模型供应商。

> 提示：第三方插件与外部 MCP 服务器应仅从可信来源安装；它们不是操作系统级沙箱。

---

## 内置插件

`plugins/` 目录存放随应用分发的第一方插件源码。应用首次启动时会把内置插件种子到用户插件缓存 `~/.witcode/cli/plugins/cache/zcode-plugins-official/<name>/<version>/`，无需联网下载或手工安装。

| 插件 | 版本 | 说明 | 默认状态 |
| --- | --- | --- | --- |
| `browser-use` | 0.5.3 | Browser Use 官方插件：浏览器控制技能、`web-gui-tester` 技能与文档，配合宿主原生 `browser_*` 工具（WebView2）使用 | 启用 |
| `computer-use` | 0.6.6 | Computer Use 插件：桌面控制技能、文档与运行组件路径解析（`scripts/computer-use-client.mjs`、`scripts/runtime-paths.mjs`，组件二进制不随仓库提交） | 禁用（需在“设置 → 电脑控制”手动启用） |
| `node-repl-host` | 0.7.2 | Node REPL Host：为原生 JS（`node_repl`）能力提供宿主元数据与说明 | 启用 |
| `hello` | 0.1.0 | P3 历史最小示例插件（根 `plugin.json` 旧格式，仅作样例保留） | — |

- **浏览器控制**：在 **设置 → 浏览器** 中打开“启用浏览器控制”开关即可启用 Browser Use 插件，开关状态持久化到 `~/.witcode/cli/config.json` 的 `plugins.enabledPlugins`，重启保持；
- **电脑控制**：插件已被识别并可在 **设置 → 电脑控制** 中启用/停用，不再出现 `Plugin not found` 提示；但 **原生桌面控制运行时桥接尚未在 1.0.0 完成**，实际桌面控制调用会按 fail-closed 返回不可用（见 [已知限制](#已知限制100)）；
- 扩展清单格式（`extension` 键）使用 `engines.witcode`；插件清单查找顺序为 `.witcode-plugin/plugin.json` → `.claude-plugin/plugin.json` → `.codex-plugin/plugin.json` → `.zcode-plugin/plugin.json`（兼容回退）。

---

## 架构

```mermaid
flowchart LR
  subgraph Desktop["WitCode Desktop（Tauri 2）"]
    UI["React 19 + TypeScript + Vite<br/>对话 / 设置 / 预览 / 状态栏"]
    Bridge["Tauri 传输壳<br/>witcode_rpc_* · ChannelServer · Platform Bridge"]
    subgraph Host["Rust Host 内核"]
      Agent["witcode-agent · witcode-agent-service<br/>Agent 循环 · 上下文 · 工具调度"]
      Task["witcode-task-service · witcode-v4<br/>会话 · 投影 · 模式"]
      Tools["witcode-tools · witcode-mcp<br/>工具执行 · 审批 · 沙箱守卫"]
      Prov["witcode-provider<br/>模型供应商"]
      Store[("witcode-storage<br/>SQLite 会话库")]
      Ext["witcode-extensions · witcode-assets<br/>内置插件 · 技能 · 命令 · 钩子"]
      Browser["witcode-browser · witcode-browser-webview2<br/>浏览器控制"]
    end
  end

  UI --> Bridge --> Host
  Agent --> Tools
  Agent --> Prov
  Task --> Store
  Agent --> Store
  Tools --> Ext
  Tools --> Browser
  Prov -->|HTTPS| LLM["用户配置的模型服务"]
  Browser -->|WebView2| Web["网页 / 本地预览"]
```

- **前端**：`ui/` 中的界面只负责展示与交互；通过 `ui/shell/` 的极薄 Tauri 传输壳（`witcode_rpc_open/send/close` + `witcode://rpc-frame` 事件）调用 Rust `ChannelServer`，不复制业务映射；
- **内核**：`crates/` 下 36 个 crate 承载 Agent 循环、上下文与压缩、任务服务、工具与权限、供应商、存储、插件与扩展、浏览器等业务逻辑；其中 `witcode-installer` 为 Windows 原生安装向导与卸载器；
- **桌面壳**：`src-tauri/` 提供窗口、托盘、系统平台能力（`platform/*`）、权限 capability、Velopack 自动更新（`update.rs`）与打包资源映射。

---

## 仓库结构

```text
.
├─ crates/                  # Rust workspace：36 个 crate（业务内核 + witcode-installer 原生安装/卸载器）
├─ src-tauri/               # Tauri 2 桌面壳、平台适配、权限 capability、打包资源
├─ ui/                      # React + TypeScript + Vite 前端（src/ + shell/ + vendor/）
├─ plugins/                 # 随应用分发的内置插件源码
├─ contracts/               # 前后端/协议契约快照（契约测试引用）
├─ test/                    # 测试资产：fixtures、演示场景、示例 Profile
├─ scripts/                 # 构建/发版脚本（安装包、版本号、契约提取）
├─ docs/assets/             # README 使用的公开图片资源
├─ Cargo.toml · Cargo.lock  # Rust workspace 清单
├─ package.json             # Tauri CLI 入口（npm）
├─ justfile                 # 可选任务入口（just check / dev / build）
├─ README.md · LICENSE · NOTICE
```

---

## 开发与构建

### 环境要求

- Windows 10 / 11 x64，MSVC Build Tools（C++ 生成工具）与 WebView2 Runtime；
- Rust stable（`rust-toolchain.toml` 指定 stable，最低 1.88），组件 `rustfmt`、`clippy`；
- Node.js ≥ 20.19 与 npm；前端依赖使用 pnpm；
- [Velopack](https://github.com/velopack/velopack) CLI `vpk` 1.x（打包安装器/更新包，`dotnet tool install -g vpk`，或下载后设置 `VPK_BIN`；需要 .NET 运行时，可用 `DOTNET_ROOT`/`PATH` 指定）；
- [just](https://github.com/casey/just)（可选，用于快捷任务）。

### 克隆与启动

```bash
git clone <repo-url> WitCode
cd WitCode
npm install                 # 根目录：安装 Tauri CLI
pnpm --dir ui install       # 前端：安装 UI 依赖
npm run tauri dev           # 启动开发窗口（Vite 5173 + Tauri）
```

### 常用检查

```bash
# Rust 工作区
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# 前端
pnpm --dir ui test
pnpm --dir ui run typecheck
pnpm --dir ui run build

# Tauri 桌面壳
cargo fmt --manifest-path src-tauri/Cargo.toml -- --check
cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path src-tauri/Cargo.toml

# 一键组合（just）
just check
```

### 构建安装包

```bash
# 需要先安装 Velopack CLI（vpk）；若 vpk 不在 PATH，可设置 VPK_BIN 指向 vpk 可执行文件
# 可选：DOTNET_ROOT / PATH 指定 vpk 所需的 .NET 运行时
node scripts/build-installers.mjs
```

脚本执行以下流程：

1. `pnpm tauri build --no-bundle` 构建 `src-tauri/target/release/witcode-desktop.exe`（已单独构建过可加 `--skip-build` 复用）；
2. 组装 staging：主程序 + `tauri.conf.json` 声明的内置插件（`plugins/{browser-use,computer-use,node-repl-host}`）+ 浏览器导入 helper（同时在主程序同目录放一份，供运行时查找）；
3. 清理输出目录顶层的旧安装包/旧校验文件后执行 `vpk pack --msi --instLocation Either`（`packId=WitCode`、`runtime=win-x64`、`channel=win`、图标 `src-tauri/icons/icon.ico`，更新说明取 `data/qa/v<version>/RELEASE-NOTES.md` 并内嵌进 `releases.win.json` 的 `NotesMarkdown`/`NotesHTML`），生成 `WitCode-win.msi`、`WitCode-win-Setup.exe`（随后被替换）、`WitCode-win-Portable.zip`、`WitCode-<version>-full.nupkg`、`releases.win.json`、`assets.win.json` 与 `RELEASES`；
4. 构建安装向导与卸载器（`crates/witcode-installer`）：先构建 `witcode-uninstaller` 并复制到 `tmp/velopack/installer-<version>/uninstall.exe`，再以环境变量 `WITCODE_SETUP_MSI_PATH` / `WITCODE_SETUP_UNINSTALLER_PATH` / `WITCODE_SETUP_VERSION` + `--features embedded-payload` 构建 `witcode-setup`，把 MSI 与已签 `uninstall.exe` 静态内嵌后覆盖 `WitCode-win-Setup.exe`；
5. 如传入 `--sign-sha1 <指纹>`（或 `WITCODE_SIGN_SHA1`），依次用 `signtool` 签名主程序、`WitCode-win.msi`、`uninstall.exe` 与最终 `WitCode-win-Setup.exe`（先签内嵌载荷再组装安装向导）；
6. 为输出目录内全部产物生成 `dist/<version>/SHA256SUMS.txt`。

常用参数：`--skip-build`、`--version <semver>`、`--out <dir>`、`--stage-dir <dir>`、`--release-notes <md>`、`--sign-sha1 <thumbprint>`、`--help`。签名示例：`node scripts/build-installers.mjs --skip-build --sign-sha1 <40 位证书 SHA-1 指纹>`。

**发布更新 feed（可选）**：内置自动更新需要更新源提供 Velopack 产物（至少 `releases.win.json` 与 `WitCode-<version>-full.nupkg`）。默认更新源为 GitHub Releases（`https://github.com/kybll-studio/WitCode`），备用源为 `https://git.kybll.cn/ZMCNET/WitCode`（不携带令牌）；如需启用内置自动更新，可将这些文件上传到更新源（如 `vpk upload github --outputDir dist/<version> --channel win --repoUrl <url> --token <token> --publish`，令牌仅通过环境变量注入），或通过 `WITCODE_UPDATE_SOURCE` 指向自建 HTTP(S) feed / 本地目录。当前 v1.0.0 的 Release 仅保留 `WitCode-win-Setup.exe`，未上传更新 feed，因此默认配置下内置自动更新不会获取新版本。

> 调试自动更新：设置 `WITCODE_UPDATE_SOURCE` 为本地目录或 HTTP(S) feed 地址即可覆盖默认源；设置 `WITCODE_DISABLE_UPDATE_CHECK=1` 可临时跳过启动检查。若网络受限，可在打包环境变量中设置 `HTTPS_PROXY` / `HTTP_PROXY` / `ALL_PROXY`（不要把代理地址或凭据写入仓库）。

### 版本号

```bash
node scripts/bump-version.mjs 1.0.1
```

一次性更新 workspace、各 crate、`src-tauri`、`tauri.conf.json` 与前端版本号（纯 semver，如 `1.0.0`、`1.0.1`）。

---

## 数据与配置位置

| 内容 | 默认位置 | 环境变量覆盖 |
| --- | --- | --- |
| 应用设置 | `%USERPROFILE%\.witcode\v2\setting.json` | `WITCODE_DESKTOP_HOME_DIR`、`WITCODE_DATA_BASE_DIR` |
| 会话数据库 | `<数据根>\data\session-db\db.sqlite` | `WITCODE_DATA_BASE_DIR`、`WITCODE_SESSION_DB_PATH` |
| 插件与配置 | `%USERPROFILE%\.witcode\cli\`（`config.json`、`plugins/cache/…`） | `WITCODE_DATA_BASE_DIR` |
| 项目级配置 | `<workspace>\.witcode\`（技能、命令、钩子等） | — |
| 安装目录（所有用户） | `C:\Program Files\WitCode\`（安装时可选自定义目录） | 安装向导「安装位置」或 `--silent --scope all --dir` |
| 安装目录（仅当前用户） | `%LocalAppData%\WitCode\`（`current\` 当前版本、`packages\` 更新包缓存、`uninstall.exe` 卸载器） | 安装向导「安装位置」或 `--silent --scope current --dir` |
| 更新包缓存 | `<安装目录>\packages\` | — |
| WebView2 数据 | 由 `WEBVIEW2_USER_DATA_FOLDER` 控制 | `WEBVIEW2_USER_DATA_FOLDER` |

- 安装与升级不会清除以上数据；
- 应用内置“清除数据”入口（带原生确认与安全目标校验），删除前请确认工作区文件已另行备份。

---

## 已知限制（1.0.0）

- **平台**：仅交付 Windows x64 桌面安装程序，Release 仅提供 `WitCode-win-Setup.exe`（内嵌 `WitCode-win.msi` 与 `uninstall.exe`）；`WitCode-win.msi`、便携版与更新包等仅作为本地构建产物生成，不随 Release 分发。其他平台不在 1.0.0 验收范围内。
- **WebView2**：Windows 11 已内置；Windows 10 如缺失需先安装 Microsoft Edge WebView2 Runtime（Setup 不带 WebView2 引导安装器）。
- **自签名证书**：`WitCode-win-Setup.exe`、`WitCode-win.msi`、`uninstall.exe` 与主程序 `witcode-desktop.exe` 为工作室自签名，未加入根信任，SmartScreen 会提示未知发布者。
- **管理员权限**：安装向导默认「为所有用户安装」，需要管理员权限并通过 UAC 提权；无管理员权限的账户请选择「仅为我安装」。
- **自动更新**：应用启动后在后台检查更新源（默认 GitHub Releases，备用 Gitea 源不携带令牌，私有仓库时会静默回退）；当前 v1.0.0 Release 仅保留 `WitCode-win-Setup.exe`，未附带 `releases.win.json` / `.nupkg` 更新 feed，因此默认配置下不会获取到更新，检查失败只记录日志、不影响使用。无「立即重启更新」按钮，配置 `WITCODE_UPDATE_SOURCE` 并发布更新 feed 后下载的更新在下次启动时自动应用。
- **电脑控制**：`computer-use` 插件已内置、可发现、可开关并持久化，但原生桌面控制运行时（CUA 桥接与受控执行进程）尚未接线；1.0.0 中实际 CUA 调用按 fail-closed 返回不可用，不执行任何桌面控制。
- **自主模式**：`guarded` 入口在 1.0.0 默认隐藏（`WITCODE_AUTONOMOUS_MODE_ENABLED = false`）；后端解析与权限策略保留，入口将在后续版本开放。
- **远端与移动端**：远端设备、移动端日志拉取等协作入口未完整接入，1.0.0 以本机工作区为主。
- **完全访问的边界**：`yolo` 会跳过常规交互确认，但无法越过受保护路径、`always_ask`、审批闭集与沙箱守卫等硬约束。
- 首次打开设置某些分区时如遇数据投影尚未就绪，会显示稳定的加载占位；不会闪现无关文案。

---

## 反馈与贡献

- 欢迎在代码托管平台提交 Issue 反馈缺陷与建议，附上复现步骤、系统版本与截图/录屏更佳；
- 提交代码请遵循 Conventional Commits（`feat(ui): …`、`fix(agent): …`、`test(tools): …`、`docs: …`）；
- 提交前请确保 `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`、`pnpm --dir ui test`、`pnpm --dir ui run typecheck`、`pnpm --dir ui run build` 通过；
- 修复缺陷时请补充能覆盖验收点的真实测试，不要仅凭“单测通过”跳过界面/真机确认；
- 请勿在 Issue、日志或截图中泄露 API Key、令牌、个人路径等敏感信息。

代码托管镜像（同一 `main` 分支与发布）：

- GitHub：<https://github.com/kybll-studio/WitCode>
- Gitee：<https://gitee.com/kybll-studio/WitCode>
- GitCode：<https://gitcode.com/kybll-studio/WitCode>
- CNB：<https://cnb.cool/kybll/WitCode>

---

## 许可证与第三方声明

本项目以 **Apache License 2.0** 发布，全文见 [LICENSE](LICENSE)。

- Copyright 2026 杭州空雨不流泪个人工作室 KYBLL .Inc
- 前端界面基线取自 [ZCode](https://github.com/zai-org/ZCode) v4.0.0（Apache-2.0）；`ui/vendor/witcode/` 下的只读依赖包来自上游开源项目（Apache-2.0），其许可证与第三方声明保留在 `ui/vendor/witcode/LICENSE` 与 `ui/vendor/witcode/NOTICE.md`，请一并遵守；
- 其余第三方依赖（Rust crates、npm 包）适用各自仓库中的许可证；完整的第三方组件与使用风险说明见根目录 [NOTICE](NOTICE)；
- WitCode 为独立开源项目，与 Z.AI、Bigmodel、智谱清言及 ZCode 官方无隶属或背书关系；相关名称与商标归其各自权利人所有。

---

## 致谢

WitCode 站在巨人的肩膀上。**特别感谢 [Z.AI](https://z.ai/)、[Bigmodel](https://bigmodel.cn/)、[智谱清言](https://chatglm.cn/) 与 [ZCode](https://github.com/zai-org/ZCode)** —— WitCode 是 ZCode 的 Rust 产物：界面基线直接取自 ZCode v4.0.0 开源代码（Apache-2.0），后端内核与桌面外壳由 Rust + Tauri 2 + WebView2 承载。感谢 ZCode 提供的开源基础、产品理念与交互设计，也感谢 Z.AI、Bigmodel 与智谱清言在模型与 AI 产品上的持续投入。

此外，WitCode 也受益于许多优秀开源项目：

- [Tauri](https://tauri.app/) 与 [WebView2](https://learn.microsoft.com/microsoft-edge/webview2/) —— 桌面外壳与浏览器内核；
- [Velopack](https://github.com/velopack/velopack) —— Windows 安装器与自动更新框架；
- [Rust](https://www.rust-lang.org/)、[Tokio](https://tokio.rs/)、[SQLx / SQLite](https://www.sqlite.org/) —— 内核运行时与本地存储；
- [React](https://react.dev/)、[Vite](https://vite.dev/)、[Tailwind CSS](https://tailwindcss.com/)、[Radix UI](https://www.radix-ui.com/)、[shadcn/ui](https://ui.shadcn.com/) —— 界面与组件基础；
- [Streamdown](https://github.com/vercel/streamdown)、[Shiki](https://shiki.style/)、[@pierre/diffs](https://github.com/pierrecomputer/diffs) —— 流式 Markdown 与代码高亮/差异渲染；
- 以及 [pi](https://github.com/badlogic/pi-mono)、[opencode](https://github.com/anomalyco/opencode)、[Cline](https://github.com/cline/cline) 等开源 Agent 项目在文档与交互上的启发。
