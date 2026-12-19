// CLI: node cdp.mjs <eval|shot|text|wait|console> [...args]
import { connect, sleep } from './cdp-lib.mjs'

const cmd = process.argv[2]
const c = await connect()
try {
  if (cmd === 'eval') {
    const val = await c.evaluate(process.argv[3])
    console.log(typeof val === 'string' ? val : JSON.stringify(val, null, 2))
  } else if (cmd === 'shot') {
    console.log(await c.screenshot(process.argv[3] || 'shot'))
  } else if (cmd === 'text') {
    const t = await c.evaluate(`(() => document.body.innerText)()`)
    console.log(t)
  } else if (cmd === 'html') {
    const t = await c.evaluate(`(() => document.body.innerHTML.slice(0, ${Number(process.argv[3] || 20000)}))()`)
    console.log(t)
  } else if (cmd === 'console') {
    await c.call('Runtime.enable')
    await c.call('Log.enable')
    await sleep(Number(process.argv[3] || 1500))
    for (const ev of c.events) {
      if (ev.method === 'Runtime.consoleAPICalled') {
        const args = ev.params.args.map((a) => a.value ?? a.description ?? a.type).join(' ')
        console.log(`[console.${ev.params.type}] ${args}`)
      } else if (ev.method === 'Runtime.exceptionThrown') {
        console.log('[exception]', JSON.stringify(ev.params.exceptionDetails?.exception?.description ?? ev.params.exceptionDetails))
      } else if (ev.method === 'Log.entryAdded') {
        console.log(`[log.${ev.params.entry.level}] ${ev.params.entry.text} ${ev.params.entry.url || ''}`)
      }
    }
  } else {
    console.error('unknown command')
    process.exitCode = 2
  }
} finally {
  try { c.ws.close() } catch {}
  process.exit(process.exitCode ?? 0)
}
