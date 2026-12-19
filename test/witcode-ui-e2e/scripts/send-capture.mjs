// Type a message into the composer, click send, and capture console/exceptions/network during the turn.
import { connect } from './cdp-lib.mjs'

const text = process.argv[2] || '你好，请用一句话介绍你自己'
const waitMs = Number(process.argv[3] || 6000)
const cdp = await connect()
await cdp.call('Runtime.enable')
await cdp.call('Log.enable')
await cdp.call('Network.enable')

const events = []
cdp.ws.addEventListener('message', (ev) => {
  const msg = JSON.parse(ev.data)
  if (msg.method === 'Runtime.consoleAPICalled') {
    const args = (msg.params.args || []).map((a) => a.value ?? a.description ?? a.type).join(' ')
    events.push(`[console.${msg.params.type}] ${args}`)
  } else if (msg.method === 'Runtime.exceptionThrown') {
    const d = msg.params.exceptionDetails
    events.push(`[exception] ${d.text} ${(d.exception && d.exception.description) || ''}`)
  } else if (msg.method === 'Log.entryAdded') {
    const e = msg.params.entry
    events.push(`[log.${e.level}] ${e.text}`)
  } else if (msg.method === 'Network.requestWillBeSent') {
    if (/18080|chat\/completions/.test(msg.params.request.url)) events.push(`[net] ${msg.params.request.method} ${msg.params.request.url}`)
  } else if (msg.method === 'Network.responseReceived') {
    if (/18080/.test(msg.params.response.url)) events.push(`[net.resp] ${msg.params.response.status} ${msg.params.response.url}`)
  }
})

// focus composer + type
const rect = await cdp.evaluate(`(() => {
  const el = document.querySelector('[data-testid="v4-composer-input"]');
  if (!el) return null;
  const r = el.getBoundingClientRect();
  return { x: r.left + r.width / 2, y: r.top + r.height / 2 };
})()`)
if (!rect) { console.error('no composer input'); process.exit(1) }
await cdp.call('Input.dispatchMouseEvent', { type: 'mousePressed', x: rect.x, y: rect.y, button: 'left', clickCount: 1 })
await cdp.call('Input.dispatchMouseEvent', { type: 'mouseReleased', x: rect.x, y: rect.y, button: 'left', clickCount: 1 })
await cdp.call('Input.insertText', { text })
await new Promise((r) => setTimeout(r, 300))

const btn = await cdp.evaluate(`(() => {
  const el = document.querySelector('[data-testid="v4-composer-send"]');
  if (!el) return null;
  const r = el.getBoundingClientRect();
  return { x: r.left + r.width / 2, y: r.top + r.height / 2, disabled: el.disabled };
})()`)
if (!btn) { console.error('no send button'); process.exit(1) }
await cdp.call('Input.dispatchMouseEvent', { type: 'mousePressed', x: btn.x, y: btn.y, button: 'left', clickCount: 1 })
await cdp.call('Input.dispatchMouseEvent', { type: 'mouseReleased', x: btn.x, y: btn.y, button: 'left', clickCount: 1 })
console.log('clicked send at', btn)

const samples = []
const start = Date.now()
while (Date.now() - start < waitMs) {
  await new Promise((r) => setTimeout(r, 500))
  const snap = await cdp.evaluate(`(() => {
    const b = document.body.innerText;
    const main = document.querySelector('[data-testid="v4-session-pane"], main')?.innerText || b;
    return { t: ${Date.now()} - ${start}, hasAssistant: b.includes('流式回复测试'), len: b.length, text: b.slice(-300) };
  })()`)
  samples.push(snap)
}
console.log('--- events ---')
for (const e of events) console.log(e)
console.log('--- samples ---')
for (const s of samples) console.log(JSON.stringify(s).slice(0, 400))
cdp.ws.close()
process.exit(0)
