# Windows Browser Import Helper

提权辅助程序，用于 Chrome App-Bound (v20) cookie 解密。仅在用户显式点击“以管理员权限导入”且 helper 已随应用打包、签名校验通过时由主进程启动。

## 协议（v1，stdio）

- 主进程启动 `witcode-browser-import-helper.exe --broker --parent-pid <pid>`。
- 主进程向 stdin 写入一行请求：
  `WITCODE_BROWSER_IMPORT_V1\t<base64(app_bound_encrypted_key)>\t<base64(chrome_exe_path_utf8)>`
- helper 成功输出：`WITCODE_BROWSER_IMPORT_V1\tOK\t<base64(32-byte-master-key)>`。
- helper 失败输出：`WITCODE_BROWSER_IMPORT_V1\tERR\t<稳定错误码>`；错误码集合固定，不含路径/异常文本/密钥。
- helper 内部链路：broker（普通权限）→ UAC 提权 controller → 临时 SYSTEM 服务 → 双层 DPAPI → CNG → App-Bound 主密钥派生；一次性 token + 命名管道 PID/映像路径双向校验 + host PID 看门狗 + 生命周期超时。
- 主进程必须将返回的 master key 仅在内存中保存，解密 cookie 后立刻清零；不得写日志、盘面或 IPC 响应。

## 构建

 prerequisite：Windows SDK 自带 `C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe`。

```powershell
& script/build.ps1
```

输出 `dist/witcode-browser-import-helper.exe`。发布前需对 exe 做 Authenticode 签名（与 NSIS 安装包同一证书）。未签名的 helper 不随正式包发布；开发环境可用 `WITCODE_BROWSER_IMPORT_HELPER_PATH` 指向本地已签名或测试用副本。

## 安全边界

- 不自动提权，用户拒绝 UAC 时返回 `elevation_cancelled`，不重试、不降级。
- 退出码/输出不含敏感信息；`--version` 仅输出协议版本、架构、构建标识。
- 所有管道端点校验 PID + 映像路径 + 随机 token；SYSTEM 服务仅向原始 broker 暴露一次性管道，用完即删。
