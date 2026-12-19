import { connect, sleep } from './cdp-lib.mjs'
import { writeFileSync } from 'node:fs'
const waitMs = Number(process.argv[2] || 6000)
const c = await connect()
await c.call('Runtime.enable')
await c.call('Log.enable')
await c.call('Page.enable')
c.events.length = 0
await c.call('Page.reload', { ignoreCache: true })
const deadline = Date.now() + waitMs
const out = []
while (Date.now() < deadline) {
  await sleep(200)
  for (const ev of c.events) {
    if (ev.method === 'Runtime.consoleAPICalled') {
      const txt = ev.params.args.map(a => a.value ?? a.description ?? '').join(' ')
      if (/draft-prewarm|发送失败|v4-composer|session|createSession/i.test(txt)) {
        const argVals = []
        for (const a of ev.params.args) {
          if (a.objectId) {
            try {
              const props = await c.call('Runtime.getProperties', { objectId: a.objectId, ownProperties: true, generatePreview: true })
              argVals.push({ type: a.type, desc: a.description, props: props.result.map(p => [p.name, p.value?.value ?? p.value?.description]) })
            } catch (e) { argVals.push({ desc: a.description, err: String(e) }) }
          } else argVals.push(a.value ?? a.description ?? a.type)
        }
        out.push({ type: ev.params.type, text: txt, args: argVals })
      }
    }
  }
  c.events.length = 0
}
writeFileSync('tmp/phase1/ui-e2e/logs/console-deep.json', JSON.stringify(out, null, 2))
console.log(JSON.stringify(out.slice(0, 12), null, 2))
c.ws.close(); process.exit(0)
