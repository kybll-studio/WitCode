// Reload the page via CDP and capture console/network diagnostics.
import { connect, sleep } from './cdp-lib.mjs'
import { appendFileSync } from 'node:fs'

const outFile = process.argv[2] || 'tmp/phase1/ui-e2e/logs/reload-console.log'
const waitMs = Number(process.argv[3] || 8000)
const c = await connect()
await c.call('Runtime.enable')
await c.call('Log.enable')
await c.call('Network.enable')
await c.call('Page.enable')
c.events.length = 0
await c.call('Page.reload', { ignoreCache: true })
await sleep(waitMs)
const lines = []
for (const ev of c.events) {
  if (ev.method === 'Runtime.consoleAPICalled') {
    const args = ev.params.args.map((a) => {
      if (a.value !== undefined) return typeof a.value === 'string' ? a.value : JSON.stringify(a.value)
      return a.description ?? a.type
    }).join(' ')
    lines.push(`[console.${ev.params.type}] ${args}`)
  } else if (ev.method === 'Runtime.exceptionThrown') {
    lines.push('[exception] ' + JSON.stringify(ev.params.exceptionDetails?.exception?.description ?? ev.params.exceptionDetails))
  } else if (ev.method === 'Log.entryAdded') {
    lines.push(`[log.${ev.params.entry.level}] ${ev.params.entry.text} ${ev.params.entry.url || ''}`)
  } else if (ev.method === 'Network.loadingFailed') {
    lines.push(`[net.fail] ${ev.params.errorText} requestId=${ev.params.requestId}`)
  } else if (ev.method === 'Network.responseReceived' && ev.params.response.status >= 400) {
    lines.push(`[net.http${ev.params.response.status}] ${ev.params.response.url}`)
  }
}
const summary = {
  totalEvents: c.events.length,
  counts: {},
}
for (const l of lines) {
  const key = l.split(']')[0] + ']'
  summary.counts[key] = (summary.counts[key] || 0) + 1
}
const text = lines.join('\n') + '\n'
appendFileSync(outFile, text)
console.log(JSON.stringify(summary, null, 2))
// Print unique error/warning messages (excluding repetitive verbose lines)
const errors = [...new Set(lines.filter((l) => /^\[(exception|console\.error|console\.warning|net\.|log\.error|log\.warning)/.test(l)))]
console.log('--- unique errors/warnings ---')
console.log(errors.slice(0, 80).join('\n'))
try { c.ws.close() } catch {}
process.exit(0)
