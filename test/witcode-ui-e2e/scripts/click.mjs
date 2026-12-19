// Real mouse click via CDP at element selector center (or coordinates).
import { connect } from './cdp-lib.mjs'

const target = process.argv[2]
const cdp = await connect()
let x, y
if (/^\d+,\d+$/.test(target)) {
  ;[x, y] = target.split(',').map(Number)
} else {
  const rect = await cdp.evaluate(`(() => {
    const el = document.querySelector(${JSON.stringify(target)});
    if (!el) return null;
    el.scrollIntoView({ block: 'center', inline: 'center' });
    const r = el.getBoundingClientRect();
    return { x: r.left + r.width / 2, y: r.top + r.height / 2, w: r.width, h: r.height };
  })()`)
  if (!rect) {
    console.error('element not found:', target)
    process.exit(1)
  }
  x = rect.x
  y = rect.y
}
const base = { x, y, button: 'left', clickCount: 1 }
await cdp.call('Input.dispatchMouseEvent', { type: 'mouseMoved', x, y })
await cdp.call('Input.dispatchMouseEvent', { type: 'mousePressed', ...base })
await cdp.call('Input.dispatchMouseEvent', { type: 'mouseReleased', ...base })
console.log('clicked', target, 'at', Math.round(x), Math.round(y))
cdp.ws.close()
process.exit(0)
