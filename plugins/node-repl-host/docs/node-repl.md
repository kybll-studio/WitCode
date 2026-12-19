# WitCode node_repl capability

WitCode's `node_repl` capability is the native `js` tool implemented by the
Rust host:

- Each `js` call runs in a fresh Node.js worker rather than sharing globals
  across calls.
- The worker exposes `nodeRepl.write`, `nodeRepl.emitImage`, standard Node
  builtins, `require` and `importModule` within the host's bounded worker
  contract.
- Proxy settings, output limits, timeouts and disposal are enforced by the
  host (`witcode-extension-supervisor` + `witcode-host`).
- The tool permission is `node_repl`; execution remains behind the normal
  approval pipeline.

This built-in plugin carries metadata only. The legacy upstream package shipped
a bundled `dist/mcp/server.js` MCP server that also provided browser and
computer-use bridges; WitCode replaces the runtime with the native `js` tool
and does not ship that bundle. Browser automation uses native `browser_*`
tools (`browser-use` plugin). Computer Use desktop control requires a
host-wired CUA bridge and remains fail-closed in this desktop build.
