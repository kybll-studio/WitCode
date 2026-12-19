// Local mock OpenAI-compatible provider for P20/S1 manual e2e.
// Scenario selected by keywords in the last user message:
//   - "工具" | "TOOL"  -> tool_call(Read <workspace>/README.md) then final text
//   - "长文" | "LONG"  -> long slow stream (~8s) to exercise streaming + cancel
//   - default          -> medium slow stream (~1.8s)
// Non-stream requests (stream=false) wait then return a full JSON reply.
import http from 'node:http'
import { appendFileSync } from 'node:fs'
import path from 'node:path'

const PORT = Number(process.env.MOCK_PORT || 18080)
const WORKSPACE = process.env.MOCK_WORKSPACE || path.resolve('tmp/phase1/ui-e2e/workspace')
const LOG = new URL('./mock-requests.jsonl', import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, '$1')
let seq = 0

const LONG_TEXT =
  '这是一段用于验证流式输出的长回复。' +
  '逐词出现的文本应当保持顺序，光标跟在最新文字之后，等待期间不重复渲染。' +
  '模型在生成时会持续发送增量分片，桌面端把它们累积成一条助手消息，直到最终事件落地后才由投影真值替换。'.repeat(6)
const MEDIUM_TEXT = '你好，这是流式回复测试：文字会逐词出现，最后替换为投影中的完整消息。'
const TOOL_PRELUDE = '我先读取 README 再回答。'
const TOOL_FINAL = 'README 要点：WitCode 是本地会话工作台，事件日志为唯一真源，界面只读投影并提交意图。'
const APPROVAL_PRELUDE = '这一步需要写入文件，等待你的审批。'
const APPROVAL_FINAL = '已写入 approval-test.txt。'

function chunk(delta, finish = null) {
  return {
    id: 'chatcmpl-mock',
    object: 'chat.completion.chunk',
    created: 1700000000,
    model: 'mock-model',
    choices: [{ index: 0, delta, finish_reason: finish }],
  }
}

function usageChunk() {
  return {
    id: 'chatcmpl-mock',
    object: 'chat.completion.chunk',
    created: 1700000000,
    model: 'mock-model',
    choices: [],
    usage: { prompt_tokens: 18, completion_tokens: 24, total_tokens: 42 },
  }
}

function split(str, n) {
  const out = []
  for (let i = 0; i < str.length; i += n) out.push(str.slice(i, i + n))
  return out
}

function record(entry) {
  try {
    appendFileSync(LOG, JSON.stringify(entry) + '\n', 'utf8')
  } catch {
    // best-effort logging only
  }
}

const server = http.createServer((req, res) => {
  let raw = ''
  req.on('data', (c) => (raw += c))
  req.on('end', () => {
    if (req.method !== 'POST' || !req.url.includes('/chat/completions')) {
      res.writeHead(404, { 'Content-Type': 'application/json' })
      res.end(JSON.stringify({ error: { message: 'not found' } }))
      return
    }
    let body = {}
    try {
      body = JSON.parse(raw)
    } catch {
      body = {}
    }
    seq += 1
    // Unique per request: duplicate assistant tool_call ids are ignored by the
    // fail-safe derive rule, which would break the tool follow-up turn.
    const callId = `call_mock_${seq}`
    const messages = Array.isArray(body.messages) ? body.messages : []
    const last = messages[messages.length - 1] || {}
    const lastUser = [...messages].reverse().find((m) => m.role === 'user')
    const userText = typeof lastUser?.content === 'string' ? lastUser.content : JSON.stringify(lastUser?.content ?? '')
    const lastUserIndex = messages.map((m) => m.role).lastIndexOf('user')
    const turnMessages = lastUserIndex >= 0 ? messages.slice(lastUserIndex + 1) : messages
    const hasToolInTurn =
      last.role === 'tool' ||
      turnMessages.some((m) => m.role === 'tool') ||
      turnMessages.some(
        (m) => m.role === 'assistant' && Array.isArray(m.tool_calls) && m.tool_calls.length > 0,
      )
    const isToolFollowup = hasToolInTurn
    const wantsApproval = !isToolFollowup && /审批|APPROVAL/.test(userText)
    const wantsTool = !isToolFollowup && (/工具|TOOL/.test(userText) || wantsApproval)
    record({
      seq,
      stream: body.stream === true,
      model: body.model,
      stream_options: body.stream_options ?? null,
      lastRole: last.role,
      userText: userText.slice(0, 120),
      hasAuth: Boolean(req.headers.authorization),
    })

    const isLong = /长文|LONG|取消/.test(userText)
    const reply = isToolFollowup
      ? TOOL_FINAL
      : isLong
        ? LONG_TEXT
        : MEDIUM_TEXT
    const toolName = wantsApproval ? 'Write' : 'Read'
    const toolArgs = wantsApproval
      ? { file_path: path.join(WORKSPACE, 'approval-test.txt'), content: 'approved by mock\n' }
      : { file_path: path.join(WORKSPACE, 'README.md') }

    if (body.stream !== true) {
      setTimeout(() => {
        const message = wantsTool
          ? {
              role: 'assistant',
              content: '',
              tool_calls: [
                {
                  id: callId,
                  type: 'function',
                  function: { name: toolName, arguments: JSON.stringify(toolArgs) },
                },
              ],
            }
          : { role: 'assistant', content: reply }
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(
          JSON.stringify({
            id: 'chatcmpl-mock',
            object: 'chat.completion',
            created: 1700000000,
            model: 'mock-model',
            choices: [{ index: 0, message, finish_reason: wantsTool ? 'tool_calls' : 'stop' }],
            usage: { prompt_tokens: 9, completion_tokens: 4, total_tokens: 13 },
          }),
        )
      }, 500)
      return
    }

    res.writeHead(200, {
      'Content-Type': 'text/event-stream',
      'Cache-Control': 'no-cache',
      Connection: 'keep-alive',
    })
    res.flushHeaders?.()

    const frames = []
    const push = (obj) => frames.push(obj)
    if (wantsTool) {
      push(chunk({ role: 'assistant' }))
      for (const piece of split(wantsApproval ? APPROVAL_PRELUDE : TOOL_PRELUDE, 5))
        push(chunk({ content: piece }))
      // Tool call fragments streamed (id/name first, then arguments in pieces)
      push({
        ...chunk({
          tool_calls: [
            {
              index: 0,
              id: callId,
              type: 'function',
              function: { name: toolName, arguments: '' },
            },
          ],
        }),
      })
      for (const piece of split(JSON.stringify(toolArgs), 4)) {
        push(chunk({ tool_calls: [{ index: 0, function: { arguments: piece } }] }))
      }
      push(chunk({}, 'tool_calls'))
      push(usageChunk())
    } else {
      push(chunk({ role: 'assistant' }))
      const pieces = isLong
        ? split(reply, 6)
        : split(reply, 4)
      for (const piece of pieces) push(chunk({ content: piece }))
      push(chunk({}, 'stop'))
      push(usageChunk())
    }

    const delayMs = wantsTool ? 90 : isLong ? 55 : 60
    let index = 0
    let closed = false
    res.on('close', () => {
      closed = true
      record({ seq, closedEarly: true, sent: index, total: frames.length })
    })

    const timer = setInterval(() => {
      if (closed) {
        clearInterval(timer)
        return
      }
      if (index >= frames.length) {
        clearInterval(timer)
        res.write('data: [DONE]\n\n')
        res.end()
        return
      }
      res.write(`data: ${JSON.stringify(frames[index])}\n\n`)
      index += 1
    }, delayMs)
  })
})

server.listen(PORT, '127.0.0.1', () => {
  console.log(`mock provider listening on http://127.0.0.1:${PORT}`)
})
