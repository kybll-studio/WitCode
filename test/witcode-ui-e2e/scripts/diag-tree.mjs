import { connect } from './cdp-lib.mjs'
import { writeFileSync } from 'node:fs'
const cdp = await connect()
const expr = `(async () => {
  const proto = await import("/shell/tauriRpcProtocol.ts");
  const rpc = await import("/vendor/witcode/rpc/src/index.ts");
  const p = await proto.TauriRpcProtocol.open();
  const client = new rpc.ChannelClient(p);
  const out = {};
  try { out.projects = await client.getChannel("project").call("readProjects", []); } catch (e) { out.projectsError = String(e); }
  try { out.tree = await client.getChannel("project").call("readTree", []); } catch (e) { out.treeError = String(e); }
  try { out.listTaskList = await client.getChannel("window-controller").call("listTaskList", []); } catch (e) { out.listTaskListError = String(e && e.message || e); }
  try { out.listTasks = await client.getChannel("witcode-task").call("listTasks", [{}]); } catch (e) { out.listTasksError = String(e && e.message || e); }
  try { await p.close(); } catch {}
  return out;
})()`
const out = await cdp.evaluate(expr)
writeFileSync('tmp/phase1/ui-e2e/logs/diag-tree.json', JSON.stringify(out, null, 2))
console.log(JSON.stringify(out, null, 2).slice(0, 8000))
cdp.ws.close(); process.exit(0)
