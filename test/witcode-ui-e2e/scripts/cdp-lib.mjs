// CDP client helpers for WitCode desktop E2E.
import { writeFileSync, appendFileSync } from 'node:fs'

export async function connect() {
  const list = await (await fetch('http://127.0.0.1:9222/json')).json()
  const pages = list.filter((t) => t.type === 'page')
  const page = pages.find((t) => /localhost:5173|tauri|index\.html/.test(t.url)) || pages[0]
  if (!page) throw new Error('no CDP page: ' + JSON.stringify(list))
  const ws = new WebSocket(page.webSocketDebuggerUrl)
  let id = 0
  const pending = new Map()
  const events = []
  ws.addEventListener('message', (ev) => {
    const msg = JSON.parse(ev.data)
    if (msg.id && pending.has(msg.id)) {
      pending.get(msg.id)(msg)
      pending.delete(msg.id)
    } else if (msg.method) {
      events.push(msg)
    }
  })
  await new Promise((res, rej) => {
    ws.addEventListener('open', res)
    ws.addEventListener('error', rej)
  })
  function call(method, params = {}) {
    const myId = ++id
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        if (pending.has(myId)) {
          pending.delete(myId)
          reject(new Error('CDP timeout: ' + method))
        }
      }, 30000)
      pending.set(myId, (msg) => {
        clearTimeout(timer)
        resolve(msg)
      })
      ws.send(JSON.stringify({ id: myId, method, params }))
    })
  }
  async function evaluate(expression) {
    const out = await call('Runtime.evaluate', {
      expression,
      awaitPromise: true,
      returnByValue: true,
      userGesture: true,
    })
    if (out.result?.exceptionDetails) {
      throw new Error(JSON.stringify(out.result.exceptionDetails))
    }
    return out.result?.result?.value
  }
  async function screenshot(name, dir = 'tmp/phase1/ui-e2e/shots') {
    const s = await call('Page.captureScreenshot', { format: 'png' })
    if (!s.result?.data) throw new Error('screenshot failed: ' + JSON.stringify(s))
    const path = `${dir}/${name}.png`
    writeFileSync(path, Buffer.from(s.result.data, 'base64'))
    return path
  }
  return { ws, call, evaluate, screenshot, events, page }
}

export const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
