# Browser Use (WitCode built-in)

WitCode's built-in Browser Use plugin. It contributes the `control-browser` and
`web-gui-tester` skills on top of WitCode's native, permission-gated browser
tools (`browser_open`, `browser_tabs`, `browser_navigate`, `browser_back`,
`browser_forward`, `browser_reload`, `browser_snapshot`, `browser_screenshot`
and `browser_close`).

## What it provides

- `control-browser` skill — how to open, navigate, inspect and verify pages
  with WitCode's native browser tools, including tab selection, structured
  snapshots and screenshot evidence rules.
- `web-gui-tester` skill — a pure-GUI black-box testing workflow that layers on
  top of `control-browser` and requires visual evidence for test conclusions.

## Runtime boundary

Browser tabs are embedded in the WitCode desktop host and owned by the current
session. The tools are fail-closed: URL policy, approvals and per-session tab
ownership are enforced by the host. This plugin carries guidance only; it does
not ship a Node.js browser runtime and does not require any external plugin
host or browser bridge. Some automation actions (clicking, typing, arbitrary
page JavaScript) are not exposed by the current tool surface; the skill says
so explicitly instead of inventing unavailable tools.
