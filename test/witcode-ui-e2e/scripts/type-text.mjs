// Insert text into the currently focused element via CDP Input.insertText.
import { connect } from './cdp-lib.mjs'
const text = process.argv[2]
const cdp = await connect()
await cdp.call('Input.insertText', { text })
console.log('typed', text.length, 'chars')
cdp.ws.close()
process.exit(0)
