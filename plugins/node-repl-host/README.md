# node-repl-host (WitCode built-in)

Internal built-in plugin record for WitCode's native `node_repl` capability.
WitCode does not embed the legacy 5 MB upstream `dist/mcp/server.js` bundle:
the `js` tool is implemented in Rust (`witcode-extension-supervisor` +
`witcode-host` Node REPL port), with a fresh Node worker per call and bounded
stdout/stderr/image output.

This package exists so the official plugin inventory matches the capability
dependency model:

- `browser-use` and `computer-use` are separate built-in plugins contributing
  their own skills/docs/assets.
- `node-repl-host` is enabled by default, hidden from the user-facing plugin
  store, and contributes no skill.
- No runtime file from this package is executed; the native host owns the
  runtime. See `docs/node-repl.md` for the capability boundary.
