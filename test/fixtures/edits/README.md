# P7 golden edit fixtures

每个子目录是一个独立用例，由 `case.json` 描述。`crates/tools/tests/p7_fs.rs`
按目录名排序读取并驱动 `edit` 工具/编辑核心，不依赖当前工作目录。

## 文件

| 文件 | 含义 |
| --- | --- |
| `case.json` | 用例元数据（见下） |
| `input.txt` | 编辑前文件内容（逐字节，保留行尾空白） |
| `old.txt` | `old_string` 请求参数 |
| `new.txt` | `new_string` 请求参数 |
| `expected.txt` | 成功用例的期望文件内容（失败用例可省略） |

## case.json 字段

```json
{
  "mode": "ok",
  "corrected": false,
  "replace_all": false,
  "replacements": 1,
  "match_count": null,
  "closest_line_contains": null
}
```

- `mode`：`ok` | `not_found` | `ambiguous` | `new_string_exists`
- `corrected`：成功用例是否应标记为“归一匹配，要求模型复核”
- `replace_all`：是否启用全局替换
- `replacements`：成功时替换次数
- `match_count`：`ambiguous` 用例的候选出现次数
- `closest_line_contains`：`not_found` 用例期望的最近行内容片段

## 覆盖层次

| 用例 | 目的 |
| --- | --- |
| `exact-basic` | 单行精确匹配 |
| `exact-multiline` | 多行精确匹配 |
| `normalized-smart-quotes` | 智能引号归一 |
| `normalized-dash` | 破折号/连字符归一 |
| `trailing-whitespace` | 行尾空白归一（输入含尾随空格） |
| `ambiguous` | 非 `replace_all` 下 old_string 不唯一 |
| `new-string-exists` | new_string 已在文件中存在 |
| `closest-line` | 未命中时返回最近行提示 |
| `replace-all` | 全局替换 3 处 |

BOM/CRLF 保留、读前写、外部路径拒绝等场景在 `p7_fs.rs` 内用临时目录构造，
不落盘为静态 fixture（避免 Git 行尾转换干扰）。
