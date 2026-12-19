# unknown-keys

预期行为：解析成功；未知顶层键、未知 `extension` 键、未知 `contributes` 键保存在 `extra` 中，重新序列化后原样保留（roundtrip）。
