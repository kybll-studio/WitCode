# duplicate-tool

预期行为：清单本身合法（tool id `duplicate-tool.echo` 前缀正确）；模型可见工具名 `hello_echo` 与 `plugins/hello` 冲突，先加载 hello 再加载本目录时应返回 `PluginError::DuplicateContribution { kind: "tool_name", id: "hello.echo" }`，且 activation 回卷、hello 保持加载。
