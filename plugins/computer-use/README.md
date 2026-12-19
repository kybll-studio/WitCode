# Computer Use (WitCode built-in)

WitCode's built-in Computer Use plugin. It contributes the `computer-use` skill,
the API reference (`docs/computer-use.md`) and the CUA JavaScript SDK
(`scripts/computer-use-client.mjs`).

## Runtime layout

- Plugin root resolution: `WITCODE_CUA_PLUGIN_ROOT`, then `WITCODE_PLUGIN_ROOT`,
  then the plugin directory containing `scripts/`. Legacy `ZCODE_CUA_PLUGIN_ROOT`,
  `ZCODE_PLUGIN_ROOT` and `CLAUDE_PLUGIN_ROOT` are read as compatibility
  fallbacks by `scripts/computer-use-client.mjs` consumers.
- Runtime bridge: the SDK expects a host-provided bridge global under
  `Symbol.for("witcode.node-repl.computer-use-bridge")` (the legacy
  `zcode.node-repl.computer-use-bridge` key is also accepted). The bridge is
  injected by a WitCode host that connects the `js` Node REPL to the CUA
  broker/helper. If no bridge is present, setup fails closed with an explicit
  error instead of pretending desktop control is available.
- Component binaries (`minimax-computer-use.exe`, `cua_driver_sdk.dll`, ...)
  are intentionally not stored in git. `scripts/runtime-paths.mjs` resolves
  them from WitCode directories first and keeps read-only compatibility with an
  existing `~/.minimax/computer-use` component cache:
  1. `WITCODE_CUA_COMPONENT_ROOT`
  2. `<WITCODE_DATA_BASE_DIR>/.witcode/computer-use`
  3. `~/.witcode/computer-use`
  4. `~/.minimax/computer-use`

`resolveComputerUseComponent` validates `component.json` and the declared
executable SHA-256 before returning a path; missing components return `null`.

## Scope

Enabling this plugin in WitCode Settings controls plugin discovery, the
`computer-use` skill and the composer entry visibility. The CUA broker/helper
runtime itself is host infrastructure; this Tauri build keeps the permission
service fail-closed until that runtime is wired.
