// Click first visible button/menuitem/role=option whose text includes argv[2].
import { connect } from './cdp-lib.mjs'

const text = process.argv[2]
const tagFilter = process.argv[3] || 'button,[role=menuitem],[role=option],[role=menuitemcheckbox],[role=tab]'
const cdp = await connect()
const res = await cdp.evaluate(`(() => {
  const els = [...document.querySelectorAll(${JSON.stringify(tagFilter)})];
  const el = els.find((e) => {
    const r = e.getBoundingClientRect();
    return r.width > 0 && r.height > 0 && (e.innerText || e.getAttribute('aria-label') || '').includes(${JSON.stringify(text)});
  });
  if (!el) return null;
  el.scrollIntoView({ block: 'center', inline: 'center' });
  const r = el.getBoundingClientRect();
  return { x: r.left + r.width / 2, y: r.top + r.height / 2, label: (el.innerText || el.getAttribute('aria-label') || '').slice(0, 60), testid: el.getAttribute('data-testid') };
})()`)
if (!res) {
  console.error('not found:', text)
  cdp.ws.close()
  process.exit(1)
}
const base = { x: res.x, y: res.y, button: 'left', clickCount: 1 }
await cdp.call('Input.dispatchMouseEvent', { type: 'mouseMoved', x: res.x, y: res.y })
await cdp.call('Input.dispatchMouseEvent', { type: 'mousePressed', ...base })
await cdp.call('Input.dispatchMouseEvent', { type: 'mouseReleased', ...base })
console.log('clicked', JSON.stringify(res))
cdp.ws.close()
process.exit(0)
