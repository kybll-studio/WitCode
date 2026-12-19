import { z } from "zod";

/**
 * WitCode agent 提供方的单一真源。
 *
 * 类型 WitCodeProvider、运行时 schema witcodeProviderSchema 都从这里派生,
 * 避免各处内联 z.enum([...]) 副本随新增/删除 provider 漂移。
 * 本模块只依赖 zod(叶子),可被 validation / witcode-protocol 等无环引用。
 */
export const WITCODE_PROVIDERS = ["glm"] as const;

export const witcodeProviderSchema = z.enum(WITCODE_PROVIDERS);

export type WitCodeProvider = (typeof WITCODE_PROVIDERS)[number];
