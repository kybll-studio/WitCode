// 由各 bundler 通过 define 注入，避免运行时 JSON import 的跨 bundler 兼容问题。
// 非构建环境（如 e2e 测试的 mocha）下 define 不存在，
// 用 typeof 检查 + fallback 避免 ReferenceError。
declare const __WITCODE_VERSION__: string;
declare const __WITCODE_COMMIT__: string;
declare const __WITCODE_BUILD_TIME__: string;

export const WITCODE_VERSION: string =
  typeof __WITCODE_VERSION__ !== "undefined" ? __WITCODE_VERSION__ : "0.0.0-dev";
export const WITCODE_COMMIT: string =
  typeof __WITCODE_COMMIT__ !== "undefined" ? __WITCODE_COMMIT__ : "unknown";
export const WITCODE_BUILD_TIME: string =
  typeof __WITCODE_BUILD_TIME__ !== "undefined" ? __WITCODE_BUILD_TIME__ : "unknown";
