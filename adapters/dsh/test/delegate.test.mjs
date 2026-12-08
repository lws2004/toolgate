import test from 'node:test'
import assert from 'node:assert/strict'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

import {
  collectImages,
  contentBlocksFor,
  buildGovernRequest,
  applyGovernResponse,
  handleDelegatePayload,
  createPostHandler,
  createDelegateServer,
  callDaemon,
  warmupDelegate,
} from '../index.js'

const baseCfg = {
  socketPath: '/tmp/none.sock',
  govern: true,
  pre: true,
  failOpen: true,
  timeoutMs: 100,
  intent: 'raw',
  isolation: 'summary',
  preTools: ['write', 'edit'],
  delegate: true,
}

const hexId = 'a'.repeat(64)
function imageBlock(extra = {}) {
  return { type: 'image', attachment: { attachmentId: hexId, mediaType: 'image/png', bytes: 42, width: 8, height: 6, ...extra } }
}
function fakeLlm() {
  const seen = []
  return {
    seen,
    stream: async function* (opts) {
      seen.push(opts)
      yield { type: 'text-delta', text: 'A' }
      yield { type: 'text-delta', text: 'B' }
    },
  }
}

test('contentBlocksFor：图片只传引用与元信息，不传字节', () => {
  const blocks = [
    { type: 'text', text: 'hi' },
    imageBlock(),
    { type: 'image' },
    { type: 'reasoning', text: 'x' },
  ]
  const out = contentBlocksFor(blocks)
  assert.deepEqual(out[0], { type: 'text', text: 'hi' })
  assert.deepEqual(out[1], {
    type: 'image',
    attachmentId: hexId,
    mimeType: 'image/png',
    bytes: 42,
    width: 8,
    height: 6,
    sha256: hexId,
  })
  assert.equal('dataBase64' in out[1], false)
  assert.equal(out.length, 2)
})

test('collectImages 只收带附件引用的图片块', () => {
  const blocks = [imageBlock(), { type: 'text', text: 'x' }, { type: 'image' }]
  assert.equal(collectImages(blocks).length, 1)
})

test('buildGovernRequest 透传 policy.delegate', () => {
  const ref = { endpoint: 'unix:/tmp/d.sock', token: 't1' }
  const req = buildGovernRequest({ name: 'read_image' }, [imageBlock()], baseCfg, ref)
  assert.deepEqual(req.policy.delegate, ref)
  assert.equal(req.content[0].attachmentId, hexId)
})

test('applyGovernResponse：视觉委派成功后丢弃原图块', () => {
  const original = [imageBlock()]
  const resp = {
    content: [{ type: 'text', text: 'OCR 文本' }],
    structuredContent: { shape: 'vision', needPixels: false, delegated: true },
  }
  assert.deepEqual(applyGovernResponse(original, resp), [{ type: 'text', text: 'OCR 文本' }])
})

test('applyGovernResponse：未委派时保留原图块', () => {
  const original = [imageBlock()]
  const resp = { content: [{ type: 'text', text: '仅元信息' }], structuredContent: { shape: 'vision', needPixels: true } }
  assert.deepEqual(applyGovernResponse(original, resp), [{ type: 'text', text: '仅元信息' }, imageBlock()])
})

test('handleDelegatePayload：无宿主模型通道降级 SLOT_UNAVAILABLE', async () => {
  const out = await handleDelegatePayload({ task: 'summarize', input: { text: 'x' } }, () => undefined, {})
  assert.equal(out.ok, false)
  assert.equal(out.code, 'SLOT_UNAVAILABLE')
})

test('handleDelegatePayload：vision 把原图块 + 指令交宿主模型', async () => {
  const llm = fakeLlm()
  const selection = { provider: 'p', model: 'm', reasoningEffort: 'low' }
  const img = imageBlock()
  const out = await handleDelegatePayload(
    { task: 'vision', token: 't1', input: { instruction: '描述这张图' }, bounds: { maxOutputTokens: 64 } },
    (t) => (t === 't1' ? { images: [img] } : undefined),
    { llm, selection },
  )
  assert.deepEqual(out, { ok: true, text: 'AB', model: 'm', noThinking: false, reasoningEffort: 'low' })
  const opts = llm.seen[0]
  assert.equal(opts.provider, 'p')
  assert.equal(opts.model, 'm')
  assert.equal(opts.maxTokens, 64)
  assert.equal(opts.reasoningEffort, 'low')
  assert.deepEqual(opts.messages[0].content, [img, { type: 'text', text: '描述这张图' }])
})

test('handleDelegatePayload：summarize 拼接指令与正文', async () => {
  const llm = fakeLlm()
  const out = await handleDelegatePayload(
    { task: 'summarize', input: { instruction: '压缩', text: '一大段文本' } },
    () => undefined,
    { llm, selection: { provider: 'p', model: 'm' } },
  )
  assert.equal(out.ok, true)
  assert.equal(llm.seen[0].messages[0].content[0].text, '压缩\n\n一大段文本')
})

test('handleDelegatePayload：noThinking 用最低可用档 low，不再用 off', async () => {
  const llm = fakeLlm()
  const out = await handleDelegatePayload(
    { task: 'summarize', input: { instruction: '压缩', text: 'x' }, options: { noThinking: true } },
    () => undefined,
    { llm, selection: { provider: 'p', model: 'm', reasoningEffort: 'high' } },
  )
  assert.equal(out.ok, true)
  assert.equal(out.noThinking, true)
  assert.equal(out.reasoningEffort, 'low')
  assert.equal(llm.seen[0].reasoningEffort, 'low')
  assert.notEqual(llm.seen[0].reasoningEffort, 'off')
})

test('createPostHandler：带图时登记 token 并透传委派，成功后丢弃原图', async () => {
  const registered = []
  const unregistered = []
  const delegate = {
    endpoint: 'unix:/tmp/delegate.sock',
    register(token, entry) {
      registered.push({ token, entry })
    },
    unregister(token) {
      unregistered.push(token)
    },
  }
  let captured
  const call = async (_socket, route, req) => {
    captured = { route, req }
    return {
      content: [{ type: 'text', text: 'OCR 文本' }],
      structuredContent: { shape: 'vision', needPixels: false, delegated: true },
      isError: false,
    }
  }
  const handler = createPostHandler(baseCfg, { call, delegate })
  const img = imageBlock()
  const decision = await handler(
    { name: 'read_image' },
    { content: [img] },
    async () => ({ kind: 'accept', content: [img] }),
  )
  assert.equal(captured.route, '/govern')
  assert.equal(captured.req.policy.delegate.token, registered[0].token)
  assert.equal(captured.req.policy.delegate.endpoint, delegate.endpoint)
  assert.deepEqual(registered[0].entry.images, [img])
  assert.deepEqual(unregistered, [registered[0].token])
  assert.equal(decision.kind, 'accept')
  assert.deepEqual(decision.content, [{ type: 'text', text: 'OCR 文本' }])
})

test('createPostHandler：纯文本也附反向委派回调（供 summarize/rerank/classify）', async () => {
  let captured
  const delegate = { endpoint: 'unix:/tmp/d.sock', register() { throw new Error('不应登记 token') }, unregister() {} }
  const call = async (_s, _r, req) => {
    captured = req
    return { content: [{ type: 'text', text: '摘要' }], structuredContent: { shape: 'long_text', delegated: true }, isError: false }
  }
  const handler = createPostHandler(baseCfg, { call, delegate })
  const out = await handler({ name: 'bash' }, { content: [{ type: 'text', text: 'x'.repeat(50) }] }, async () => ({ kind: 'accept', content: [{ type: 'text', text: 'x'.repeat(50) }] }))
  assert.deepEqual(captured.policy.delegate, { endpoint: 'unix:/tmp/d.sock' })
  assert.equal(captured.policy.delegate.token, undefined)
  assert.equal(out.kind, 'accept')
})

test('createDelegateServer：经 socket 完成一次 /delegate 往返', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tg-delegate-'))
  const server = createDelegateServer(
    { ...baseCfg, socketPath: join(dir, 'daemon.sock'), delegateSocket: join(dir, 'd.sock') },
    { llm: fakeLlm(), selection: { provider: 'p', model: 'm' } },
  )
  try {
    await server.listen()
    const img = imageBlock()
    server.register('tok', { images: [img] })
    const res = await callDaemon(server.socketPath, '/delegate', { task: 'vision', token: 'tok', input: { instruction: '看图' } }, 2000)
    assert.deepEqual(res, { ok: true, text: 'AB', model: 'm', noThinking: false, reasoningEffort: null })
  } finally {
    server.close()
    await rm(dir, { recursive: true, force: true })
  }
})

test('warmupDelegate：无宿主模型通道时返回 SLOT_UNAVAILABLE 而不抛', async () => {
  const out = await warmupDelegate({ warmupTimeoutMs: 100 }, {})
  assert.equal(out.ok, false)
  assert.equal(out.code, 'SLOT_UNAVAILABLE')
})

test('warmupDelegate：有模型通道时发一次极小请求并带 noThinking', async () => {
  const llm = fakeLlm()
  const out = await warmupDelegate(
    { warmupTimeoutMs: 100 },
    { llm, selection: { provider: 'p', model: 'm', reasoningEffort: 'high' } },
  )
  assert.equal(out.ok, true)
  assert.equal(out.noThinking, true)
  const opts = llm.seen[0]
  assert.equal(opts.maxTokens, 8)
  assert.equal(opts.reasoningEffort, 'low')
  assert.equal(opts.purpose, 'toolgate-delegate')
})
