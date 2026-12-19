import { connect } from './cdp-lib.mjs'
import { writeFileSync } from 'node:fs'
import path from 'node:path'
const cdp = await connect()
const ws = process.env.WITCODE_E2E_WORKSPACE || path.resolve('tmp/phase1/ui-e2e/workspace')
const expr = `(async () => {
  const proto = await import("/shell/tauriRpcProtocol.ts");
  const rpc = await import("/vendor/witcode/rpc/src/index.ts");
  const p = await proto.TauriRpcProtocol.open();
  const client = new rpc.ChannelClient(p);
  const ws = ${JSON.stringify(ws)};
  const out = {};
  async function attempt(name, payload) {
    const env = { commandId: crypto.randomUUID(), clientId: "diag-client", sessionId: null, type: "createSession", issuedAt: Date.now(), payload };
    try {
      const r = await client.getChannel("witcode-agent").call("sendConversationCommandV4", [{ workspacePath: ws, envelope: env }]);
      out[name] = r;
    } catch (e) { out[name] = { error: String(e && e.stack || e), message: e && e.message }; }
  }
  await attempt("uiLike", { workspaceId: ws, sessionId: "sess_" + crypto.randomUUID(), config: { mode: "build", planEnabled: false, modelSelection: { providerId: "new-provider", modelId: "mock-model", options: { reasoningLevel: "medium" } }, thought: "medium" } });
  await attempt("minimal", { workspaceId: ws, sessionId: "sess_" + crypto.randomUUID() });
  try { await p.close(); } catch {}
  return out;
})()`
const out = await cdp.evaluate(expr)
writeFileSync('tmp/phase1/ui-e2e/logs/diag-v4-create.json', JSON.stringify(out, null, 2))
console.log(JSON.stringify(out, null, 2))
cdp.ws.close(); process.exit(0)
