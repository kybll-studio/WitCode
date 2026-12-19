import type { WitCodeSessionFile, WitCodeTaskMeta } from "@witcode/shared";
import { witcodeSessionFileSchema, witcodeTaskMetaSchema, witcodeTaskModeSchema } from "@witcode/shared";

export type LegacyTaskSessionFile = Omit<WitCodeSessionFile, "meta"> & {
  meta: Omit<WitCodeTaskMeta, "mode"> & { mode?: WitCodeTaskMeta["mode"] };
};

const legacyTaskSessionFileSchema = witcodeSessionFileSchema.extend({
  // Claude 原生迁移会按清洗路径删除 meta.mode。
  // legacy snapshot 读取/写入仍要校验其它必需字段，但不能再强制把被过滤字段补回文件。
  meta: witcodeTaskMetaSchema.extend({
    mode: witcodeTaskModeSchema.optional(),
  }),
});

export function parseLegacyTaskSessionFile(input: unknown): LegacyTaskSessionFile {
  return legacyTaskSessionFileSchema.parse(input);
}

export function safeParseLegacyTaskSessionFile(input: unknown) {
  return legacyTaskSessionFileSchema.safeParse(input);
}
