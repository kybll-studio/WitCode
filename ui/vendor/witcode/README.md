# Vendored WitCode workspace packages

Source: WitCode v4.2.0, git commit `82a618d43999f50b22115cfba5d602ec2c6b9e8b`
(`chore: sync WitCode source v4.2.0`), path
`packages/{shared,services,rpc,provider,provider-node,design-runtime,session-control,zcode-cua,model-option-map,client}`.
The upstream package `zcode-cua` is vendored locally as directory `cua/` (package name
`@witcode/cua`), so upstream `packages/zcode-cua` maps to `ui/vendor/witcode/cua/`.

`packages/client` (`@witcode/client`) was added in v4.2.0 and is vendored alongside the
nine packages that already shipped in the v4.0.0 snapshot.

License: Apache-2.0 (see `LICENSE` and `NOTICE.md` in this directory, copied verbatim from the WitCode repository root).

## Modifications relative to upstream

This directory is a build-support subset for the WitCode UI baseline:

- Only `src/` (or, for upstream `zcode-cua`, the prebuilt `.js`/`.d.ts` files stored in the
  local `cua/` directory) is copied. Tests, test
  fixtures, `tsconfig*.json`, vitest configs, `CONTRACT.md` docs and contract example files
  were removed. `contract.example.ts` / `contract.test.ts` / `*.example.*` / `*.md` files
  under the vendored `vendor/witcode/*/src/` directories were therefore not copied.
- `package.json` files were slimmed to `name`, `version`, `private`, `type`, `imports`,
  `exports` (plus `dependencies` for browser-safe packages). Upstream `scripts` and
  `devDependencies` were dropped. Slim manifests for the existing packages were aligned to
  upstream v4.2.0 (`@witcode/rpc` keeps 1.0.0 and `@witcode/cua` keeps 0.6.6, matching
  upstream `packages/rpc` and `packages/zcode-cua`; the latter is the local `cua/` directory). The new `@witcode/client` manifest keeps only the
  `@witcode/rpc`, `@witcode/services` and `@witcode/shared` workspace dependencies.
- Node-only / native heavy dependencies were stripped:
  - `@witcode/shared`: removed `@napi-rs/keyring` (only dynamically imported by the node-only
    `credential-security/systemCredentialCipher.ts`).
  - `@witcode/services`: removed `node-pty`, `@larksuiteoapi/node-sdk`,
    `@agentclientprotocol/sdk`, `chokidar`, `node-forge`, `undici`, `yauzl`, `yazl`
    (node-only host paths). Pure-JS helpers used by browser-safe services (`croner`, `ignore`,
    `smol-toml`, `yaml`, `zod`) are kept.
  - `@witcode/cua`: removed `@modelcontextprotocol/sdk` (its shipped JS does not import it).
- Vendored source files are **not** byte-identical to upstream. WitCode-controlled
  exceptions (keep these when re-vendoring):
  - `services/src/conversation-share/conversationSharePublicProjection.ts` — the
    `turnHeader` allow-list additionally carries `historyRoundCount` and `resultType`.
    Upstream drops them, so shared/exported conversations lose the authoritative turn
    termination reason (`error_max_turns` / `error_max_budget` / `error_max_tool_calls` /
    `error_during_execution` …) and receivers only see a coarse `failed` state.
  - `shared/src/witcode-protocol-v4/rows.ts` — `turnHeaderRowSchema` adds optional
    `resultType: z.string().optional()` (WitCode commit `6677aeb`). Upstream already had
    `historyRoundCount`, but not `resultType`; the optional field keeps old snapshots
    parsing while carrying the authoritative termination reason (`error_max_turns` /
    `error_max_budget` / `error_max_tool_calls` / `error_during_execution` …) to the UI.
  - `services/src/conversation-share/conversationSharePublicProjection.test.ts` — a
    WitCode-owned regression test (upstream tests are not vendored) asserting the public
    projection preserves the termination reason.
  - `shared/src/usage-stats.ts` — `APP_USAGE_RANGES` adds `"today"` and
    `appUsageSnapshotSchema` adds optional `hourlyByModel` / `sessions` fields (WitCode
    Phase 2 Daily-Use data layer; upstream only has `all` / `7d` / `30d`).
  - `shared/src/protocol.ts`, `shared/src/validationAppSettings.ts` and
  `shared/src/witcode-protocol/index.ts` — WitCode-owned `webSearchAggregate*`
    AppSettings fields, engine id/proxy mode constants and zod schemas for the native
    built-in search aggregation plugin (decision `0035-native-builtin-plugins.md`).
    Defaults and fallback rules mirror `crates/witcode-settings/src/setting/schema.rs`
    (timeout 1000–60000ms with 15000 fallback; empty engine list falls back to
    baidu/bing/so/sogou/github; `webSearchAggregateProxyUrl` must be an http/https URL
    without credentials, ≤2048 chars, and an empty string clears it).
- The only edited WitCode UI source file in `ui/` is `ui/src/styles.css` (Tailwind `@source`
  path for `streamdown` fixed to the `ui/node_modules` location).
- `ui/patches/` keeps upstream WitCode patches for `@aiden0z/pptx-renderer@1.2.4` and
  `@extend-ai/react-xlsx@0.16.0` (applied via `pnpm-workspace.yaml` `patchedDependencies`).
  `ui/package.json` keeps the currently locked releases (exact pins for `@pierre/diffs@1.1.22`,
  `@extend-ai/react-xlsx@0.16.0`, `@extend-ai/react-docx@0.8.1`, `typescript@6.0.2`); React/React DOM
  are pinned to `19.2.7` via the workspace override, matching the reference repository.

## Re-vendoring steps

1. Copy the upstream `packages/{shared,services,rpc,provider,provider-node,design-runtime,
   session-control,zcode-cua,model-option-map,client}` `src/` trees into
   `ui/vendor/witcode/<package>/src/`. For upstream `zcode-cua`, copy its prebuilt
   `.js`/`.d.ts` files into the local directory `ui/vendor/witcode/cua/` (upstream
   `zcode-cua` → local `cua`; do not create a `zcode-cua/` directory). Do not copy upstream tests,
   `tsconfig*.json`, vitest configs or `*.md` contract files.
2. Re-apply the slim `package.json` manifests and the dependency stripping listed above.
3. Re-apply this directory's controlled exceptions: re-add optional
   `resultType: z.string().optional()` to `turnHeaderRowSchema` in
   `shared/src/witcode-protocol-v4/rows.ts`; re-add `historyRoundCount` / `resultType` to
   the `turnHeader` case of
   `services/src/conversation-share/conversationSharePublicProjection.ts`; and keep
   (or re-create) `conversationSharePublicProjection.test.ts`.
4. Re-run `pnpm --dir ui run typecheck`, `pnpm --dir ui run test` and
   `pnpm --dir ui run build`; `scripts/typecheck.mjs` lists the only tolerated upstream
   type errors.
