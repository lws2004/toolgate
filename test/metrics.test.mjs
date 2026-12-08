import test from 'node:test'
import assert from 'node:assert/strict'
import http from 'node:http'
import { mkdtemp, writeFile, rm, readFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const root = join(dirname(fileURLToPath(import.meta.url)), '..')

import { collectMetrics, collectMetricsDetail, foldTotals, foldPtc, foldEvents, readJsonl, foldGovernLog, createMetricsHandler } from '../lib/metrics.js'
import { apply, CONFIG_DEFAULTS, callDaemon, releaseDaemonAgent, createPostHandler, flushMonitor } from '../index.js'

test('foldTotals：按 §18.7 口径折算 token 并保留 P95', () => {
  const out = foldTotals({ totals: { requests: 3, bytesIn: 4000, bytesOut: 1000, estTokensIn: 1000, estTokensOut: 250, estSavedTokens: 750, avgLatencyMs: 12, p95LatencyMs: 30 } })
  assert.equal(out.requests, 3)
  assert.equal(out.estTokensIn, 1000)
  assert.equal(out.estTokensOut, 250)
  assert.equal(out.estSavedTokens, 750)
  assert.equal(out.p95LatencyMs, 30)
})

test('foldTotals：daemon 无 est 字段时按 4 B/token 兜底折算', () => {
  const out = foldTotals({ totals: { bytesIn: 4000, bytesOut: 1000 } })
  assert.equal(out.estSavedTokens, 750)
})

test('readJsonl：坏行跳过、只取尾部 N 行', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tg-metrics-'))
  const path = join(dir, 'x.jsonl')
  try {
    await writeFile(path, ['{"a":1}', 'not json', '{"a":2}', '{"a":3}'].join('\n'), 'utf8')
    const rows = await readJsonl(path, 2)
    assert.deepEqual(rows, [{ a: 2 }, { a: 3 }])
  } finally {
    await rm(dir, { recursive: true, force: true })
  }
})

test('foldPtc：按 rootHash 分出模型可见结果与 PTC 子调用', () => {
  const out = foldPtc([
    { rootHash: 'r1', nested: false, governed: true },
    { rootHash: 'r1', nested: true, governed: false },
    { rootHash: 'r2', nested: false, governed: false },
  ])
  assert.equal(out.roots, 2)
  assert.equal(out.dispatches, 3)
  assert.equal(out.modelVisible, 2)
  assert.equal(out.nested, 1)
  assert.equal(out.governed, 1)
})

test('foldEvents：按 code:reason 聚合降级计数', () => {
  const out = foldEvents([{ code: 'DEGRADED', reason: 'govern_timeout' }, { code: 'DEGRADED', reason: 'govern_timeout' }, { code: 'X' }])
  assert.deepEqual(out.find((e) => e.key === 'DEGRADED:govern_timeout'), { key: 'DEGRADED:govern_timeout', count: 2 })
  assert.deepEqual(out.find((e) => e.key === 'X'), { key: 'X', count: 1 })
})

test('collectMetrics：daemon 不可用时仍返回 JSONL 派生计数（不崩）', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tg-metrics-'))
  const paths = { degraded: join(dir, 'd.jsonl'), ptc: join(dir, 'p.jsonl'), decisions: join(dir, 'dec.jsonl') }
  try {
    await writeFile(paths.degraded, '{"code":"DEGRADED","reason":"govern_timeout"}\n', 'utf8')
    await writeFile(paths.ptc, '{"rootHash":"r1","nested":false,"governed":true}\n', 'utf8')
    await writeFile(paths.decisions, '{"confidence":0.3}\n{"confidence":0.9}\n', 'utf8')
    const cfg = { socketPath: join(dir, 'none.sock') }
    const call = async () => { throw new Error('down') }
    const snap = await collectMetrics(cfg, paths, { call })
    assert.equal(snap.ok, true)
    assert.match(snap.daemonError, /down/)
    assert.equal(snap.ptc.modelVisible, 1)
    const detail = await collectMetricsDetail(cfg, 'degraded', 200, paths)
    assert.equal(detail.rows[0].reason, 'govern_timeout')
    assert.equal(snap.decisions.lowConfidence, 1)
  } finally {
    await rm(dir, { recursive: true, force: true })
  }
})

test('createMetricsHandler：返回 JSON 且含 no-store', async () => {
  let captured = null
  const res = {
    writeHead(status, headers) { captured = { status, headers } },
    end(body) { captured.body = body },
  }
  await createMetricsHandler({ socketPath: '/tmp/none.sock' }, { call: async () => ({ totals: {} }) })({}, res)
  assert.equal(captured.status, 200)
  assert.equal(captured.headers['cache-control'], 'no-store')
  assert.equal(JSON.parse(captured.body).ok, true)
})

test('apply：metricsHttp 默认开时注册 GET /toolgate/metrics（required），关闭时不注册', () => {
  const routes = []
  const ctx = {
    on() {},
    effect(fn) { routes.push(fn()) },
    webServer: { register(route) { routes.push(route); return () => {} } },
  }
  const deadCall = async () => { throw new Error('offline') }
  apply(ctx, { socketPath: '/tmp/x.sock', govern: false, pre: false, delegate: false, warmup: false }, { call: deadCall, log: () => {} })
  const route = routes.find((r) => r && r.path === CONFIG_DEFAULTS.metricsPath)
  assert.ok(route, '应注册监控路由')
  assert.equal(route.kind, 'exact')
  assert.equal(route.auth, 'required')
  assert.equal(typeof route.handler, 'function')

  const routes2 = []
  const ctx2 = { on() {}, effect(fn) { routes2.push(fn()) }, webServer: { register(route) { routes2.push(route); return () => {} } } }
  apply(ctx2, { socketPath: '/tmp/x.sock', metricsHttp: false, govern: false, pre: false, delegate: false, warmup: false }, { call: deadCall, log: () => {} })
  assert.equal(routes2.find((r) => r && r.path === CONFIG_DEFAULTS.metricsPath), undefined)
})

test('callDaemon GET 不虚报 content-length（daemon 按长度读满 body）', async () => {
  const seen = []
  const stub = http.createServer((req, res) => {
    seen.push({ method: req.method, len: req.headers['content-length'] })
    const body = '{"ok":true}'
    res.writeHead(200, { 'content-type': 'application/json', 'content-length': Buffer.byteLength(body), connection: 'close' })
    res.end(body)
  })
  const dir = await mkdtemp(join(tmpdir(), 'tg-get-'))
  const sock = join(dir, 'stub.sock')
  try {
    await new Promise((r) => stub.listen(sock, r))
    const out = await callDaemon(sock, '/stats', {}, 2000, 'GET')
    assert.equal(out.ok, true)
    assert.equal(seen[0].method, 'GET')
    assert.equal(seen[0].len, undefined, 'GET 不应带 content-length，否则 daemon 等 body 超时')
  } finally {
    releaseDaemonAgent(sock)
    stub.closeAllConnections?.()
    stub.close()
    await rm(dir, { recursive: true, force: true })
  }
})

test('browser half 产物是 lazy-CJS、含 plugins.detail.section / actions 与 PACKAGE_ID', async () => {
  const code = await readFile(join(root, 'lib/client.js'), 'utf8')
  assert.match(code, /window\.__ModuleLoader__\.load\(\{id:'@toolgate\/dsh-adapter',factory:require=>/)
  assert.match(code, /plugins\.detail\.section/)
  assert.match(code, /plugins\.detail\.actions/)
  assert.match(code, /toolgate\/metrics\/verify/)
  assert.match(code, /exports\.apply=apply/)
})

test('治理累计落 govern.jsonl，daemon 退出后全量聚合仍保留（§18.7）', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tg-persist-'))
  const governPath = join(dir, 'govern.jsonl')
  try {
    const statePath = join(dir, 'govern-state.json')
    const cfg = { socketPath: '/tmp/none.sock', govern: true, pre: false, failOpen: true, timeoutMs: 100, intent: 'raw', isolation: 'summary', governLogPath: governPath, governStatePath: statePath }
    const call = async () => ({
      content: [{ type: 'text', text: '压缩后' }],
      structuredContent: { shape: 'listing', notices: [{ code: 'TRUNCATED', params: { slot: 'rerank' } }] },
      meta: { slmStatus: { rerank: 'delegated' } },
    })
    const handler = createPostHandler(cfg, { call })
    const downstream = { kind: 'accept', content: [{ type: 'text', text: '原始长文本' }] }
    for (let i = 0; i < 3; i++) {
      await handler({ name: 'grep', callId: `c${i}`, rootCallId: `r${i}` }, downstream, async () => downstream)
    }
    await flushMonitor()
    const persisted = await foldGovernLog(governPath)
    assert.equal(persisted.totals.requests, 3)
    assert.equal(persisted.byShape.listing.requests, 3)
    assert.equal(persisted.slots.rerank.delegated, 3)
    assert.equal(persisted.degradations['TRUNCATED:rerank'], 3)
    // daemon 不可用时 collectMetrics 应以持久聚合为 totals 来源。
    const snap = await collectMetrics({ ...cfg, socketPath: join(dir, 'none.sock') }, undefined, { call: async () => { throw new Error('daemon down') } })
    assert.equal(snap.source, 'govern-state.json')
    assert.equal(snap.totals.requests, 3)
    assert.match(snap.daemonError, /daemon down/)
  } finally {
    await rm(dir, { recursive: true, force: true })
  }
})

test('streamJsonl 全量聚合不受尾部 500 行上限影响', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tg-stream-'))
  const path = join(dir, 'g.jsonl')
  try {
    const lines = Array.from({ length: 700 }, (_, i) => JSON.stringify({ bytesIn: 4, bytesOut: 0, latencyMs: i % 5, shape: 'text' }))
    await writeFile(path, lines.join('\n') + '\n', 'utf8')
    const out = await foldGovernLog(path)
    assert.equal(out.totals.requests, 700)
    assert.equal(out.totals.bytesIn, 2800)
  } finally {
    await rm(dir, { recursive: true, force: true })
  }
})

test('累计快照大小恒定：超过 1024 样本上限后不再增长', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tg-state-'))
  const statePath = join(dir, 'govern-state.json')
  const logPath = join(dir, 'govern.jsonl')
  const cfg = { socketPath: '/tmp/none.sock', govern: true, pre: false, failOpen: true, timeoutMs: 100,
    intent: 'raw', isolation: 'summary', governLogPath: logPath, governStatePath: statePath }
  try {
    const call = async () => ({ content: [{ type: 'text', text: 'x' }], structuredContent: { shape: 'text' }, meta: {} })
    const handler = createPostHandler(cfg, { call })
    const d = { kind: 'accept', content: [{ type: 'text', text: '原始' }] }
    for (let i = 0; i < 1500; i++) {
      await handler({ name: 'read', callId: `c${i}`, rootCallId: `r${i}` }, d, async () => d)
    }
    await flushMonitor()
    const size1 = (await readFile(statePath)).length
    for (let i = 0; i < 500; i++) {
      await handler({ name: 'read', callId: `x${i}`, rootCallId: `x${i}` }, d, async () => d)
    }
    await flushMonitor()
    const size2 = (await readFile(statePath)).length
    assert.ok(size2 - size1 <= 200, `达到 1024 样本上限后快照大小应基本恒定：${size1} → ${size2}`)
    const snap = await collectMetrics(cfg, undefined, { call: async () => { throw new Error('down') } })
    assert.equal(snap.totals.requests, 2000)
    assert.equal(snap.source, 'govern-state.json')
  } finally { await rm(dir, { recursive: true, force: true }) }
})

test('监控写入异步：治理返回不等磁盘 I/O', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tg-async-'))
  const statePath = join(dir, 'govern-state.json')
  const logPath = join(dir, 'govern.jsonl')
  const cfg = { socketPath: '/tmp/none.sock', govern: true, pre: false, failOpen: true, timeoutMs: 100,
    intent: 'raw', isolation: 'summary', governLogPath: logPath, governStatePath: statePath }
  try {
    // 阻塞快照写入：若治理在等写入，该调用会挂住。
    const call = async () => ({ content: [{ type: 'text', text: 'x' }], structuredContent: { shape: 'text' }, meta: {} })
    const handler = createPostHandler(cfg, { call })
    const d = { kind: 'accept', content: [{ type: 'text', text: '原始' }] }
    const started = Date.now()
    await handler({ name: 'read', callId: 'c', rootCallId: 'r' }, d, async () => d)
    assert.ok(Date.now() - started < 500, '治理返回不应等待监控落盘')
    await flushMonitor()
    assert.ok(JSON.parse(await readFile(statePath, 'utf8')).totals.requests === 1, '快照记录了这次治理')
  } finally { await flushMonitor(); await rm(dir, { recursive: true, force: true }) }
})

test('默认统计响应不含明细字段；detail 端点按需返回（§15.6）', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tg-detail-'))
  const ptcPath = join(dir, 'ptc.jsonl')
  const statePath = join(dir, 'state.json')
  try {
    await writeFile(ptcPath, '{"rootHash":"r1","nested":false,"governed":true}\n', 'utf8')
    const cfg = { ptcLogPath: ptcPath, governStatePath: statePath }
    const stats = await collectMetrics(cfg, undefined, { call: async () => { throw new Error('down') } })
    assert.equal(Object.prototype.hasOwnProperty.call(stats, 'degradedEvents'), false)
    assert.equal(Object.prototype.hasOwnProperty.call(stats.ptc, 'recent'), false)
    assert.equal(typeof stats.ptc.dispatches, 'number')
    const detail = await collectMetricsDetail(cfg, 'ptc', 200, undefined)
    assert.equal(detail.ok, true)
    assert.equal(detail.rows.length, 1)
    assert.equal(detail.rows[0].rootHash, 'r1')
    const bad = await collectMetricsDetail(cfg, 'unknown', 10, undefined)
    assert.equal(bad.ok, false)
  } finally { await rm(dir, { recursive: true, force: true }) }
})

test('槽位效果：按实际参与（local/delegated）归因，unavailable 不计入', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tg-sloteff-'))
  const statePath = join(dir, 'state.json')
  try {
    const { accumulate, emptyState } = await import('../lib/metrics-state.js')
    const s = emptyState()
    accumulate(s, { shape: 'long_text', bytesIn: 4000, bytesOut: 1000, estTokensIn: 1000, estTokensOut: 250, latencyMs: 30,
      slmStatus: { summarize: 'delegated', embedding: 'local', decide: 'unavailable', rerank: 'unavailable' } })
    accumulate(s, { shape: 'error', bytesIn: 800, bytesOut: 600, estTokensIn: 200, estTokensOut: 150, latencyMs: 10,
      slmStatus: { decide: 'local', classify: 'unavailable', summarize: 'delegated', embedding: 'unavailable' } })
    assert.equal(s.slotEffects.summarize.requests, 2)
    assert.equal(s.slotEffects.summarize.delegated, 2)
    assert.equal(s.slotEffects.summarize.estTokensIn - s.slotEffects.summarize.estTokensOut, 800)
    assert.equal(s.slotEffects.embedding.requests, 1)
    assert.equal(s.slotEffects.embedding.local, 1)
    assert.equal(s.slotEffects.decide.requests, 1, 'decide 只有第二次实际参与')
    assert.equal(s.slotEffects.rerank, undefined, 'unavailable 槽位不建效果桶')
    assert.equal(s.slotEffects.classify, undefined)
  } finally { await rm(dir, { recursive: true, force: true }) }
})

test('dispatch 覆盖统计对无嵌套形态（F1/F3）成立：nested=0、modelVisible=总数', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tg-f13-'))
  const statePath = join(dir, 'state.json')
  try {
    const { accumulate, emptyState } = await import('../lib/metrics-state.js')
    const s = emptyState()
    // 非 PTC 宿主：exec.parent 不存在 → notePtcDispatch 记 nested=false。
    accumulate(s, { ptc: { dispatches: 2, modelVisible: 2, nested: 0, governed: 2 } })
    assert.equal(s.ptc.dispatches, 2)
    assert.equal(s.ptc.modelVisible, 2)
    assert.equal(s.ptc.nested, 0)
    assert.equal(s.ptc.governed, 2)
  } finally { await rm(dir, { recursive: true, force: true }) }
})
