// Diagnostic: query provider-settings.getView and model-selection.getView through the real page RPC stack.
import { writeFileSync } from 'node:fs'
import { connect } from './cdp-lib.mjs'

const cdp = await connect()
const expr = `(async () => {
  const proto = await import("/shell/tauriRpcProtocol.ts");
  const rpc = await import("/vendor/witcode/rpc/src/index.ts");
  const p = await proto.TauriRpcProtocol.open();
  const client = new rpc.ChannelClient(p);
  const out = {};
  try {
    out.providerSettings = await client.getChannel("provider-settings").call("getView", []);
  } catch (e) { out.providerSettingsError = String(e && e.stack || e); }
  try {
    out.modelSelection = await client.getChannel("model-selection").call("getView", []);
  } catch (e) { out.modelSelectionError = String(e && e.stack || e); }
  try {
    out.setting = await client.getChannel("setting").call("get", []);
  } catch (e) { out.settingError = String(e && e.message || e); }
  try { await p.close(); } catch {}
  return out;
})()`
const out = await cdp.evaluate(expr)
writeFileSync('tmp/phase1/ui-e2e/logs/diag-model-view.json', JSON.stringify(out, null, 2))
const ps = out.providerSettings
const ms = out.modelSelection
console.log('providerSettingsError:', out.providerSettingsError)
console.log('modelSelectionError:', out.modelSelectionError)
if (ps?.providers) {
  for (const p of ps.providers) {
    console.log('PS provider', p.id, 'enabled=', p.enabled, 'issues=', JSON.stringify(p.issues), 'access=', p.access?.type)
    for (const m of p.models || []) {
      console.log('   model', m.id, 'enabled=', m.enabled, 'executable=', m.executable, 'selectable=', m.selectable, 'issues=', JSON.stringify(m.issues))
    }
    console.log('   raw keys:', Object.keys(p).join(','))
  }
}
if (ms?.providers) {
  console.log('MS providers:', ms.providers.map((p) => p.id).join(', '))
} else {
  console.log('MS raw keys:', ms && Object.keys(ms).join(','))
}
console.log('setting keys:', out.setting && Object.keys(out.setting).join(','))
if (out.setting) console.log('setting.providerFamilyDomain=', out.setting.providerFamilyDomain, 'migrated=', out.setting.providerFamilyDomainMigrated)
cdp.ws.close()
process.exit(0)
