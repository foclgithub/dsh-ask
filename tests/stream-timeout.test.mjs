/**
 * Regression tests for:
 * 1. `/local-cli/stream` never swallowing frames or false-timing out across 1s ticks.
 * 2. Idle timeout mode (`timeoutMode: 'idle'`) + wall timeout cleanup (no `done` after `timeout`, aborts `follow` signal).
 * 3. `/local-cli/health` stream capability advertisement.
 * 4. `dsh-tui.mjs` idle timeout defaults, timeout -> `startRemoteWatch` recovery, and `/copy` + `Ctrl+O`.
 */

import assert from 'node:assert/strict'
import { mkdtemp, readFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { test } from 'node:test'

import { apply } from '../index.js'
import { runTui } from '../dsh-tui.mjs'
import { TUI_CATALOG } from '../dsh-tui-messages.mjs'
import { createTranslator } from '../dsh-i18n.mjs'

const DSH_HOME = await mkdtemp(join(tmpdir(), 'dsh-local-cli-stream-'))
process.env.DSH_HOME = DSH_HOME

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))

async function until(predicate, { label = 'condition', timeoutMs = 4000 } = {}) {
  const deadline = Date.now() + timeoutMs
  for (;;) {
    const value = predicate()
    if (value !== undefined && value !== null && value !== false) return value
    if (Date.now() >= deadline) throw new Error(`timed out after ${timeoutMs}ms waiting for ${label}`)
    await sleep(5)
  }
}

async function waitForToken() {
  const file = join(DSH_HOME, 'local-cli', 'token')
  for (let attempt = 0; attempt < 300; attempt += 1) {
    try {
      const token = (await readFile(file, 'utf8')).trim()
      if (token !== '') return token
    } catch {
      // Token creation runs asynchronously inside apply().
    }
    await sleep(10)
  }
  throw new Error('local-cli token was not created')
}

function makeResponse() {
  const res = {
    status: 0,
    headers: {},
    chunks: [],
    ended: false,
    writeHead(status, headers) {
      this.status = status
      this.headers = headers ?? {}
      return this
    },
    write(chunk) {
      this.chunks.push(String(chunk))
      return true
    },
    end(chunk) {
      if (chunk !== undefined) this.chunks.push(String(chunk))
      this.ended = true
    },
  }
  Object.defineProperty(res, 'text', {
    get() {
      return this.chunks.join('')
    },
  })
  return res
}

function makeRequest({ method, token, body }) {
  const text = body === undefined ? '' : JSON.stringify(body)
  const chunks = text === '' ? [] : [Buffer.from(text)]
  const headers = { 'x-local-cli-token': token }
  if (method === 'POST') headers['content-type'] = 'application/json'
  const listeners = new Map()
  return {
    method,
    url: '/',
    headers,
    socket: { remoteAddress: '127.0.0.1' },
    on(event, fn) {
      if (!listeners.has(event)) listeners.set(event, [])
      listeners.get(event).push(fn)
      return this
    },
    off(event, fn) {
      const list = listeners.get(event)
      if (!list) return this
      listeners.set(event, list.filter((item) => item !== fn))
      return this
    },
    async *[Symbol.asyncIterator]() {
      for (const chunk of chunks) yield chunk
    },
  }
}

async function createStreamEnv({ followImpl }) {
  const routes = new Map()
  const calls = { prompt: [], follow: 0, followSignals: [] }
  const disposers = []
  let resolvePrompt
  const promptCalled = new Promise((resolve) => {
    resolvePrompt = resolve
  })

  const ctx = {
    effect(fn) {
      const disposer = fn()
      if (typeof disposer === 'function') disposers.push(disposer)
      return disposer ?? (() => {})
    },
    logger() {
      return { warn() {} }
    },
    webServer: {
      register(route) {
        routes.set(route.path, route.handler)
        return () => routes.delete(route.path)
      },
      getOrigin() {
        return 'http://127.0.0.1:49199'
      },
    },
    workspaceRegistry: {
      list() {
        return [{ id: 'ws-1', title: 'test', path: '/tmp/test', sessionIds: ['session-1'] }]
      },
    },
    sessionController: {
      async list() {
        return {
          items: [
            {
              sessionId: 'session-1',
              title: 'test',
              updatedAt: Date.now(),
              cwd: '/tmp/test',
            },
          ],
        }
      },
      async projections() {
        return { values: {} }
      },
      async events() {
        return { records: [], hasMore: false }
      },
      async create() {
        return { sessionId: 'session-1' }
      },
      async state() {
        return { running: true, pendingInput: [], cursor: 0, queue: [] }
      },
      async prompt(request) {
        calls.prompt.push(request)
        resolvePrompt(request)
      },
      async wait() {
        return { reason: 'settled', output: { records: [] } }
      },
      follow(request, signal) {
        calls.follow += 1
        calls.followSignals.push(signal)
        return followImpl({ request, signal, promptCalled, calls })
      },
      async updateQueue() {},
    },
  }

  apply(ctx)
  const token = await waitForToken()
  return {
    routes,
    calls,
    token,
    async call(path, { method = 'POST', body } = {}) {
      const handler = routes.get(path)
      assert.equal(typeof handler, 'function', `route ${path} must exist`)
      const res = makeResponse()
      await handler(makeRequest({ method, token, body }), res)
      return res
    },
    dispose() {
      for (const disposer of disposers.reverse()) {
        try {
          disposer()
        } catch {
          // ignore
        }
      }
    },
  }
}

function parseFrames(res) {
  return res.text
    .split('\n')
    .filter((line) => line.trim() !== '')
    .map((line) => JSON.parse(line))
}

test('health advertises stream capabilities without breaking existing capabilities', async (t) => {
  const env = await createStreamEnv({
    async *followImpl() {
      yield { type: 'snapshot' }
    },
  })
  t.after(() => env.dispose())

  const res = await env.call('/local-cli/health', { method: 'GET' })
  assert.equal(res.status, 200)
  const payload = JSON.parse(res.text)
  assert.equal(payload.ok, true)
  assert.equal(payload.capabilities.images.supported, true)
  assert.equal(payload.capabilities.approvalChannel.feature, 'approval-channel')
  assert.deepEqual(payload.capabilities.stream, {
    idleTimeout: true,
    ping: true,
    maxTimeoutMs: 3_600_000,
  })
})

test('/local-cli/stream does not swallow tool/result or turn/end across a >1s tool pause', async (t) => {
  const env = await createStreamEnv({
    async *followImpl({ promptCalled, calls, signal }) {
      yield { type: 'snapshot' }
      await promptCalled
      const requestId = String(calls.prompt.at(-1)?.requestId ?? '')
      yield { type: 'event', event: { type: 'user/message', data: { source: { rpcId: requestId } }, seq: 1 } }
      yield { type: 'event', event: { type: 'tool/call', data: { name: 'bash', arguments: '{"command":"sleep"}' }, seq: 2 } }
      // Pause well past the 1s tick interval (would stack 2 abandoned iterator.next() calls in the old bug).
      await sleep(1_550)
      yield {
        type: 'event',
        event: { type: 'tool/result', data: { message: { isError: false, content: [{ type: 'text', text: 'tool-ok' }] } }, seq: 3 },
      }
      yield { type: 'assistant-stream', frame: { type: 'chunk', chunk: { type: 'text-delta', text: 'final answer' } } }
      yield { type: 'event', event: { type: 'turn/end', data: { reason: { kind: 'completed' } }, seq: 4 } }
      await new Promise((resolve) => signal.addEventListener('abort', resolve, { once: true }))
    },
  })
  t.after(() => env.dispose())

  const res = await env.call('/local-cli/stream', {
    body: { sessionId: 'session-1', text: 'run long tool', timeoutMs: 4_000 },
  })
  const frames = parseFrames(res)
  assert.equal(frames.some((f) => f.t === 'timeout'), false, `unexpected timeout: ${JSON.stringify(frames)}`)
  assert.equal(frames.some((f) => f.t === 'tool' && f.name === 'bash'), true)
  assert.equal(frames.some((f) => f.t === 'tool-result' && f.text === 'tool-ok'), true)
  assert.equal(frames.some((f) => f.t === 'turn-end' && f.reason === 'completed'), true)
  const done = frames.find((f) => f.t === 'done')
  assert.ok(done, 'done frame emitted')
  assert.equal(done.ok, true)
  assert.equal(done.text, 'final answer')
})

test('/local-cli/stream does not swallow queued user/message when waiting >1s before turn starts', async (t) => {
  const env = await createStreamEnv({
    async *followImpl({ promptCalled, calls, signal }) {
      yield { type: 'snapshot' }
      await promptCalled
      const requestId = String(calls.prompt.at(-1)?.requestId ?? '')
      // Simulate previous turn occupying the queue for >1.5s before our user/message is admitted.
      await sleep(1_550)
      yield { type: 'event', event: { type: 'user/message', data: { source: { rpcId: requestId } }, seq: 1 } }
      yield { type: 'assistant-stream', frame: { type: 'chunk', chunk: { type: 'text-delta', text: 'queued ok' } } }
      yield { type: 'event', event: { type: 'turn/end', data: { reason: { kind: 'completed' } }, seq: 2 } }
      await new Promise((resolve) => signal.addEventListener('abort', resolve, { once: true }))
    },
  })
  t.after(() => env.dispose())

  const res = await env.call('/local-cli/stream', {
    body: { sessionId: 'session-1', text: 'queued turn', timeoutMs: 4_000 },
  })
  const frames = parseFrames(res)
  assert.equal(frames.some((f) => f.t === 'timeout'), false)
  const done = frames.find((f) => f.t === 'done')
  assert.ok(done, 'done frame emitted')
  assert.equal(done.ok, true)
  assert.equal(done.text, 'queued ok')
})

test('/local-cli/stream idle timeout mode stays alive across active events beyond timeoutMs', async (t) => {
  const env = await createStreamEnv({
    async *followImpl({ promptCalled, calls, signal }) {
      yield { type: 'snapshot' }
      await promptCalled
      const requestId = String(calls.prompt.at(-1)?.requestId ?? '')
      yield { type: 'event', event: { type: 'user/message', data: { source: { rpcId: requestId } }, seq: 1 } }
      // Total wall time ~2.4s > timeoutMs (1.3s), but each gap (~600ms) < 1.3s.
      for (const part of ['a', 'b', 'c', 'd']) {
        await sleep(600)
        yield { type: 'assistant-stream', frame: { type: 'chunk', chunk: { type: 'text-delta', text: part } } }
      }
      yield { type: 'event', event: { type: 'turn/end', data: { reason: { kind: 'completed' } }, seq: 2 } }
      await new Promise((resolve) => signal.addEventListener('abort', resolve, { once: true }))
    },
  })
  t.after(() => env.dispose())

  const res = await env.call('/local-cli/stream', {
    body: { sessionId: 'session-1', text: 'active stream', timeoutMs: 1_300, timeoutMode: 'idle' },
  })
  const frames = parseFrames(res)
  assert.equal(frames.some((f) => f.t === 'timeout'), false)
  const done = frames.find((f) => f.t === 'done')
  assert.ok(done)
  assert.equal(done.ok, true)
  assert.equal(done.text, 'abcd')
})

test('explicit stream deadline also applies while frames arrive continuously', async (t) => {
  const env = await createStreamEnv({
    async *followImpl({ promptCalled, calls }) {
      yield { type: 'snapshot' }
      await promptCalled
      const rpcId = calls.prompt.at(-1).requestId
      yield { type: 'event', event: { type: 'user/message', data: { source: { rpcId } } } }
      for (let i = 0; i < 6; i++) {
        await sleep(220)
        yield { type: 'assistant-stream', frame: { type: 'chunk', chunk: { type: 'text-delta', text: 'a' } } }
      }
      yield { type: 'event', event: { type: 'turn/end', data: { reason: { kind: 'completed' } } } }
    },
  })
  t.after(() => env.dispose())
  const frames = parseFrames(await env.call('/local-cli/stream', {
    body: { sessionId: 'session-1', text: 'active', timeoutMs: 1000 },
  }))
  assert.equal(frames.at(-1).t, 'timeout')
  assert.equal(env.calls.followSignals[0].aborted, true)
})

test('/local-cli/stream wall timeout emits timeout without contradictory done frame and aborts follow', async (t) => {
  const env = await createStreamEnv({
    async *followImpl({ promptCalled, calls, signal }) {
      yield { type: 'snapshot' }
      await promptCalled
      const requestId = String(calls.prompt.at(-1)?.requestId ?? '')
      yield { type: 'event', event: { type: 'user/message', data: { source: { rpcId: requestId } }, seq: 1 } }
      // Never yields turn/end; stays idle until signal aborts.
      await new Promise((resolve) => signal.addEventListener('abort', resolve, { once: true }))
    },
  })
  t.after(() => env.dispose())

  const res = await env.call('/local-cli/stream', {
    body: { sessionId: 'session-1', text: 'stall', timeoutMs: 1_100 },
  })
  const frames = parseFrames(res)
  assert.equal(frames.some((f) => f.t === 'timeout'), true, `expected timeout in ${JSON.stringify(frames)}`)
  assert.equal(frames.some((f) => f.t === 'done'), false, 'must NOT emit done after timeout')
  assert.equal(env.calls.followSignals[0]?.aborted, true, 'follow AbortSignal must be aborted on exit')
  assert.equal(res.ended, true)
})

function bootTui(options = {}, adapterOverrides = {}) {
  const requests = { ask: [], copyClipboard: [] }
  let statusCalls = 0
  const adapter = {
    endpoint: 'http://127.0.0.1:65535',
    pid: 4242,
    images: { supported: true, maxImages: 4 },
    async listSessions() {
      return []
    },
    async fetchTranscript(sessionId) {
      if (typeof adapterOverrides.fetchTranscript === 'function') {
        return adapterOverrides.fetchTranscript(sessionId)
      }
      return { ok: true, sessionId, running: false, more: false, items: [] }
    },
    async newConversationForDirectory() {
      return { sessionId: 'sess-test' }
    },
    async newConversationWithOptions() {
      return { sessionId: 'sess-test' }
    },
    async ask(body, extra) {
      requests.ask.push(body)
      if (typeof adapterOverrides.ask === 'function') return adapterOverrides.ask(body, extra)
      return { ok: true, sessionId: body.sessionId, text: 'ok', elapsedMs: 1, tools: 0 }
    },
    async askBlocking(body, extra) {
      return this.ask(body, extra)
    },
    async fetchQueue() {
      return { running: false, items: [] }
    },
    async fetchStatus(sessionId) {
      statusCalls += 1
      if (typeof adapterOverrides.fetchStatus === 'function') {
        return adapterOverrides.fetchStatus(sessionId, statusCalls)
      }
      return { ok: true, sessionId, status: { running: false, pendingInput: [] } }
    },
    async fetchAwaiting(sessionId) {
      return {
        ok: true,
        sessionId,
        running: false,
        pendingInput: [],
        questions: { active: [], settledCount: 0 },
        approvals: { supported: false, present: false, reason: '' },
        answerable: false,
      }
    },
    async listWorkspaces() {
      return []
    },
    async loadPaths() {
      return []
    },
    async copyClipboard(text) {
      requests.copyClipboard.push(text)
      if (typeof adapterOverrides.copyClipboard === 'function') {
        return adapterOverrides.copyClipboard(text)
      }
      return { ok: true, chars: [...text].length, bytes: Buffer.byteLength(text, 'utf8'), method: 'pbcopy' }
    },
    validateBatch(images) {
      return images.slice()
    },
  }

  const views = []
  let onKey
  const createScreen = async ({ onKey: handler }) => {
    onKey = handler
    return {
      start() {},
      render(view) {
        views.push(view)
      },
      stop() {},
    }
  }
  const running = runTui({
    adapter,
    createScreen,
    options: { cwd: '/tmp/dsh-stream-tui', renderDelayMs: 0, initialPicker: false, lang: 'zh', ...options },
  })
  running.catch(() => {})
  const last = () => views[views.length - 1]
  const press = (str = '', key) => onKey(str, key)
  const type = (text) => press(text, 'text')
  const untilView = (predicate, label, timeoutMs = 4000) =>
    until(() => {
      const view = last()
      return view !== undefined && predicate(view) === true ? view : undefined
    }, { label, timeoutMs })
  return { adapter, requests, views, running, last, press, type, untilView }
}

async function stopTui(tui) {
  const settled = tui.running.then(
    (code) => ({ code }),
    (error) => ({ error }),
  )
  for (;;) {
    const raced = await Promise.race([settled, sleep(15).then(() => null)])
    if (raced !== null) {
      if ('error' in raced) throw raced.error
      return raced.code
    }
    await tui.press('', 'ctrl-q')
  }
}

test('TUI uses idle timeoutMode by default and starts remote watch on timeout', async () => {
  const tw = createTranslator('zh', TUI_CATALOG)
  let remoteDone = false
  const tui = bootTui(
    { watchIntervalMs: 25, watchTimeoutMs: 2000 },
    {
      async ask(body) {
        remoteDone = false
        return {
          ok: false,
          code: 'timeout',
          error: 'no settled turn within 600000 ms',
          sessionId: body.sessionId,
          text: '',
          accepted: true,
        }
      },
      async fetchStatus(sessionId, callCount) {
        if (callCount >= 2) remoteDone = true
        return { ok: true, sessionId, status: { running: !remoteDone, pendingInput: [] } }
      },
      async fetchTranscript(sessionId) {
        if (!remoteDone) {
          return { ok: true, sessionId, running: true, more: false, items: [{ kind: 'user', text: 'hi' }] }
        }
        return {
          ok: true,
          sessionId,
          running: false,
          more: false,
          items: [
            { kind: 'user', text: 'hi' },
            { kind: 'assistant', text: 'background completed answer' },
          ],
        }
      },
    },
  )
  try {
    await tui.untilView((v) => v.status === 'draft' && v.hint === tw('hint.draft'), 'draft ready')
    await tui.type('hi')
    await tui.press('', 'enter')
    assert.equal(tui.requests.ask.length, 1)
    assert.equal(tui.requests.ask[0].timeoutMs, 600_000)
    assert.equal(tui.requests.ask[0].timeoutMode, 'idle')

    const completed = await tui.untilView(
      (v) =>
        v.messages.some((m) => m.role === 'assistant' && m.text === 'background completed answer') &&
        v.messages.some((m) => m.text === tw('misc.the-remote-turn-completed-the-real-remote')),
      'remote watch picks up final answer',
    )
    assert.equal(completed.status, 'ready')
  } finally {
    await stopTui(tui)
  }
})

test('TUI explicit timeoutMs disables idle mode', async () => {
  const tui = bootTui({ timeoutMs: 45_000 })
  try {
    await tui.untilView((v) => v.status === 'draft', 'draft ready')
    await tui.type('ping')
    await tui.press('', 'enter')
    await tui.untilView((v) => v.messages.some((m) => m.role === 'assistant'), 'answer received')
    assert.equal(tui.requests.ask[0].timeoutMs, 45_000)
    assert.equal('timeoutMode' in tui.requests.ask[0], false)
  } finally {
    await stopTui(tui)
  }
})

test('TUI /copy variants and Ctrl+O copy cleanly in zh and en without touching the draft', async () => {
  for (const lang of ['zh', 'en']) {
    const tw = createTranslator(lang, TUI_CATALOG)
    let replyIndex = 0
    const replies = [
      'First answer\n```js\nconst a = 1\n```',
      'Second answer\n```python\nprint("hi")\n```\n\n```sh\necho ok\n```',
    ]
    const tui = bootTui(
      { lang },
      {
        async ask(body) {
          const text = replies[replyIndex++]
          return { ok: true, sessionId: body.sessionId, text, elapsedMs: 5, tools: 0 }
        },
      },
    )
    try {
      await tui.untilView((v) => v.status === 'draft' && v.hint === tw('hint.draft'), `${lang} draft`)
      await tui.type('q1')
      await tui.press('', 'enter')
      await tui.untilView((v) => v.messages.some((m) => m.text.includes('First answer')), `${lang} reply 1`)

      await tui.type('q2')
      await tui.press('', 'enter')
      await tui.untilView((v) => v.messages.some((m) => m.text.includes('Second answer')), `${lang} reply 2`)

      // Keep a draft before pressing Ctrl+O so we verify Ctrl+O preserves composer text.
      await tui.type('unsent draft')
      await tui.press('', 'ctrl-o')
      await until(() => tui.requests.copyClipboard.length === 1, { label: 'Ctrl+O copy' })
      assert.equal(tui.requests.copyClipboard[0], replies[1])
      assert.equal(tui.last().input, 'unsent draft', 'Ctrl+O must not clear the draft')

      // Clear draft then test /copy subcommands.
      await tui.press('', 'ctrl-u')

      await tui.type('/copy code')
      await tui.press('', 'enter')
      await until(() => tui.requests.copyClipboard.length === 2, { label: '/copy code' })
      assert.equal(tui.requests.copyClipboard[1], 'echo ok')

      await tui.type('/copy code 2')
      await tui.press('', 'enter')
      await until(() => tui.requests.copyClipboard.length === 3, { label: '/copy code 2' })
      assert.equal(tui.requests.copyClipboard[2], 'print("hi")')

      await tui.type('/copy 2')
      await tui.press('', 'enter')
      await until(() => tui.requests.copyClipboard.length === 4, { label: '/copy 2' })
      assert.equal(tui.requests.copyClipboard[3], replies[0])

      await tui.type('/copy id')
      await tui.press('', 'enter')
      await until(() => tui.requests.copyClipboard.length === 5, { label: '/copy id' })
      assert.equal(tui.requests.copyClipboard[4], 'sess-test')

      await tui.type('/copy all')
      await tui.press('', 'enter')
      await until(() => tui.requests.copyClipboard.length === 6, { label: '/copy all' })
      assert.match(tui.requests.copyClipboard[5], /› q1[\s\S]*• First answer[\s\S]*› q2[\s\S]*• Second answer/)
    } finally {
      await stopTui(tui)
    }
  }
})
