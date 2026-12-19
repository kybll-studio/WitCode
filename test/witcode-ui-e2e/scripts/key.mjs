// Send a key (e.g. Escape, Enter) via CDP Input.dispatchKeyEvent.
import { connect } from './cdp-lib.mjs'
const key = process.argv[2]
const code = process.argv[3] || key
const vk = { Escape: 27, Enter: 13, Backspace: 8, Tab: 9, ArrowDown: 40, ArrowUp: 38 }[key] || 0
const cdp = await connect()
const base = { key, code, windowsVirtualKeyCode: vk, nativeVirtualKeyCode: vk }
await cdp.call('Input.dispatchKeyEvent', { type: 'keyDown', ...base, text: key === 'Enter' ? '\r' : undefined })
await cdp.call('Input.dispatchKeyEvent', { type: 'keyUp', ...base })
console.log('key', key)
cdp.ws.close()
process.exit(0)
