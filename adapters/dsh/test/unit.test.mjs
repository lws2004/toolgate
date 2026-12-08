import test from 'node:test'
import assert from 'node:assert/strict'
import { mkdtemp, writeFile, rm, readFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

import {
  CONFIG_DEFAULTS,
  textContentOf,
  sameContent,
  buildGovernRequest,
  applyGovernResponse,
  createReadCache,
  recordReadFingerprint,
  fingerprintOf,
  buildPreRequest,
  createPostHandler,
  createPreHandler,
  governTimeoutMs,
  naturalQueryOf,
  Config,
  describePluginCapabilities,
  formatCapabilityReport,
  reportCapabilities,
  apply as pluginApply,
} from '../index.js'

const baseCfg = { socketPath: '/tmp/none.sock', govern: true, pre: true, failOpen: true, timeoutMs: 100, intent: 'raw', isolation: 'summary', preTools: ['write', 'edit'] }

test('Config schema 提供设置页所需的完整默认值', () => {
  const c = Config({})
  assert.equal(c.slmPrefer, 'delegate')
  assert.equal(c.intent, 'raw')
  assert.equal(c.ptcMetrics, true)
  assert.deepEqual(c.preTools, ['write', 'edit'])
  assert.equal(typeof c.socketPath, 'string')
})

test('能力报告分列插件开关与 core 六槽位，缺失项带下一步', () => {
  const cfg = { ...CONFIG_DEFAULTS, pre: false }
  const snapshot = {
    ok: true,
    configReload: 'restart-required',
    available: ['decide', 'summarize'],
    missing: [{ slot: 'rerank', reason: 'unbound', nextSteps: ['在 models 的 serves 里声明能服务该槽位的模型'] }],
  }
  const report = describePluginCapabilities(cfg, snapshot)
  assert.ok(report.present.includes('govern'))
  assert.ok(report.present.includes('core:decide'))
  assert.ok(report.missing.some((m) => m.name === 'pre'))
  const rerank = report.missing.find((m) => m.name === 'core:rerank')
  assert.match(rerank.nextStep, /serves/)
  const text = formatCapabilityReport(cfg, report)
  assert.match(text, /生效配置/)
  assert.match(text, /已有能力：/)
  assert.match(text, /缺失能力：core:rerank/)
})

test('apply 输出能力报告；core 不可达只报未知并给下一步', async () => {
  const lines = []
  const ctx = { on() {} }
  pluginApply(ctx, { delegate: false }, {
    call: async () => { throw new Error('down') },
    log: (text) => lines.push(text),
  })
  await new Promise((resolve) => setTimeout(resolve, 10))
  assert.equal(lines.length, 1)
  assert.match(lines[0], /core:capabilities/)
  assert.match(lines[0], /检查 socketPath 与 daemon 是否启动/)
  assert.match(lines[0], /生效配置：/)
})

test('reportCapabilities 把 GET /capabilities 的 available 原样呈现', async () => {
  const lines = []
  const report = await reportCapabilities(CONFIG_DEFAULTS, {
    call: async () => ({ ok: true, available: ['classify'], missing: [] }),
    log: (text) => lines.push(text),
  })
  assert.ok(report.present.includes('core:classify'))
  assert.match(lines[0], /已有能力：/)
  assert.ok(lines[0].includes('core:classify'))
})

test('默认 slmPrefer 为 delegate（宿主会话模型优先）', () => {
  assert.equal(CONFIG_DEFAULTS.slmPrefer, 'delegate')
})

test('§18.2 收敛为宿主管 daemon：默认 daemonManage=true，无外部常驻重启开关', () => {
  assert.equal(CONFIG_DEFAULTS.daemonManage, true)
  assert.equal('allowSharedDaemonRestart' in CONFIG_DEFAULTS, false)
})

test('默认开启 PTC 往返观测（§15.6）', () => {
  assert.equal(CONFIG_DEFAULTS.ptcMetrics, true)
  assert.equal(CONFIG_DEFAULTS.ptcLogPath, '')
})

test('PTC 往返观测：嵌套 dispatch 记 nested=true 且 governed=false（只落哈希）', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'toolgate-ptc-'))
  const logPath = join(dir, 'ptc.jsonl')
  try {
    const cfg = { ...baseCfg, ptcLogPath: logPath }
    let called = 0
    const call = async () => { called++; return { content: [] } }
    const handler = createPostHandler(cfg, { call })
    const exec = { name: 'read', callId: 'call-1', rootCallId: 'root-1', parent: { name: 'run_code' }, arguments: { secret: 'SECRET_原文' } }
    const downstream = { kind: 'accept', content: [{ type: 'text', text: '原始长文本' }] }
    await handler(exec, downstream, async () => downstream)
    assert.equal(called, 0, '嵌套调用不应触发治理')
    const lines = (await readFile(logPath, 'utf8')).trim().split('\n').map((l) => JSON.parse(l))
    assert.equal(lines.length, 1)
    assert.equal(lines[0].nested, true)
    assert.equal(lines[0].governed, false)
    assert.equal(lines[0].tool, 'read')
    assert.match(lines[0].rootHash, /^sha256:[0-9a-f]{16}$/)
    assert.match(lines[0].callHash, /^sha256:[0-9a-f]{16}$/)
    assert.equal(JSON.stringify(lines[0]).includes('SECRET_原文'), false, '不得落参数原文')
    assert.equal(JSON.stringify(lines[0]).includes('原始长文本'), false, '不得落内容原文')
  } finally {
    await rm(dir, { recursive: true, force: true })
  }
})

test('PTC 往返观测：外层治理记 nested=false 且 governed=true', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'toolgate-ptc-'))
  const logPath = join(dir, 'ptc.jsonl')
  try {
    const cfg = { ...baseCfg, ptcLogPath: logPath }
    const call = async () => ({ content: [{ type: 'text', text: '压缩后' }], meta: {} })
    const handler = createPostHandler(cfg, { call })
    const downstream = { kind: 'accept', content: [{ type: 'text', text: '原始长文本' }] }
    await handler({ name: 'bash', callId: 'call-2', rootCallId: 'root-2' }, downstream, async () => downstream)
    const lines = (await readFile(logPath, 'utf8')).trim().split('\n').map((l) => JSON.parse(l))
    assert.equal(lines.length, 1)
    assert.equal(lines[0].nested, false)
    assert.equal(lines[0].governed, true)
  } finally {
    await rm(dir, { recursive: true, force: true })
  }
})

test('PTC 往返观测：治理失败记 governed=false，关闭开关不落盘', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'toolgate-ptc-'))
  const logPath = join(dir, 'ptc.jsonl')
  const originalWarn = console.warn
  console.warn = () => {}
  try {
    const cfg = { ...baseCfg, ptcLogPath: logPath, failOpen: true }
    const handler = createPostHandler(cfg, { call: async () => { throw new Error('down') } })
    const downstream = { kind: 'accept', content: [{ type: 'text', text: 'x' }] }
    await handler({ name: 'bash', callId: 'call-3', rootCallId: 'root-3' }, downstream, async () => downstream)
    const lines = (await readFile(logPath, 'utf8')).trim().split('\n').map((l) => JSON.parse(l))
    assert.equal(lines.length, 1)
    assert.equal(lines[0].governed, false)

    const offPath = join(dir, 'off.jsonl')
    const off = createPostHandler({ ...cfg, ptcMetrics: false, ptcLogPath: offPath, degradedLogPath: join(dir, 'd.jsonl') }, { call: async () => { throw new Error('down') } })
    await off({ name: 'bash', callId: 'call-4', rootCallId: 'root-4' }, downstream, async () => downstream)
    await assert.rejects(readFile(offPath, 'utf8'), { code: 'ENOENT' })
  } finally {
    console.warn = originalWarn
    await rm(dir, { recursive: true, force: true })
  }
})

test('textContentOf 只保留文本块', () => {
  const out = textContentOf([
    { type: 'text', text: 'a' },
    { type: 'image', attachment: {} },
    { type: 'text', text: 'b' },
  ])
  assert.deepEqual(out, [{ type: 'text', text: 'a' }, { type: 'text', text: 'b' }])
})

test('sameContent 只看文本内容', () => {
  assert.equal(sameContent([{ type: 'text', text: 'x' }, { type: 'image' }], [{ type: 'text', text: 'x' }, { type: 'image' }]), true)
  assert.equal(sameContent([{ type: 'text', text: 'x' }], [{ type: 'text', text: 'y' }]), false)
})

test('buildGovernRequest 带上 source/intent/policy', () => {
  const req = buildGovernRequest({ name: 'read' }, [{ type: 'text', text: 'hello' }], baseCfg)
  assert.equal(req.source.kind, 'tool')
  assert.equal(req.source.tool, 'read')
  assert.equal(req.intent, 'raw')
  assert.equal(req.policy.isolation, 'summary')
  const req2 = buildGovernRequest({ name: 'read' }, [{ type: 'text', text: 'hello' }], { ...baseCfg, slmPrefer: 'delegate' })
  assert.equal(req2.policy.slmPrefer, 'delegate')
})

test('buildGovernRequest 只在 query 像自然语言时携带', () => {
  const list = Array.from({ length: 30 }, (_, i) => `- item ${i} src/lib.rs:${i}:1: note`).join('\n')
  const blocks = [{ type: 'text', text: list }]
  const withQ = buildGovernRequest({ name: 'web_search', arguments: { query: '数据库迁移失败的原因' } }, blocks, baseCfg)
  assert.equal(withQ.query, '数据库迁移失败的原因')
  const explicit = buildGovernRequest({ name: 'bash', naturalQuery: '找出数据库迁移失败的原因' }, blocks, baseCfg)
  assert.equal(explicit.query, '找出数据库迁移失败的原因')
  const grepPattern = buildGovernRequest({ name: 'grep', arguments: { query: '数据库迁移失败' } }, blocks, baseCfg)
  assert.equal(grepPattern.query, undefined)
  const regexQ = buildGovernRequest({ name: 'grep', arguments: { query: '^fn .*handler' } }, blocks, baseCfg)
  assert.equal(regexQ.query, undefined)
  const pathQ = buildGovernRequest({ name: 'grep', arguments: { query: 'src/lib.rs:12' } }, blocks, baseCfg)
  assert.equal(pathQ.query, undefined)
  const noArgs = buildGovernRequest({ name: 'read' }, blocks, baseCfg)
  assert.equal(noArgs.query, undefined)
})

test('naturalQueryOf 接受自然语言、拒绝正则与路径', () => {
  assert.equal(naturalQueryOf({ name: 'web_search', arguments: { query: 'error handling in parser' } }), 'error handling in parser')
  assert.equal(naturalQueryOf({ name: 'grep', arguments: { query: 'error handling in parser' } }), undefined)
  assert.equal(naturalQueryOf({ name: 'web_search', arguments: { query: '^fn .*handler' } }), undefined)
  assert.equal(naturalQueryOf({ name: 'web_search', arguments: { query: 'src/lib.rs:12' } }), undefined)
  assert.equal(naturalQueryOf({ name: 'web_search', arguments: { query: ' a ' } }), undefined)
  assert.equal(naturalQueryOf({ name: 'bash', naturalQuery: '读取配置并检查端口占用' }), '读取配置并检查端口占用')
  assert.equal(naturalQueryOf({}), undefined)
})

test('applyGovernResponse 无文本响应时返回 null', () => {
  assert.equal(applyGovernResponse([{ type: 'text', text: 'x' }], { content: [] }), null)
})

test('post 处理器用 daemon 返回替换文本', async () => {
  const call = async () => ({ content: [{ type: 'text', text: '压缩后' }], isError: false, meta: {} })
  const handler = createPostHandler(baseCfg, { call })
  const decision = await handler({ name: 'bash' }, { content: [{ type: 'text', text: '原始长文本' }] }, async () => ({ kind: 'accept' }))
  assert.equal(decision.kind, 'accept')
  assert.deepEqual(decision.content, [{ type: 'text', text: '压缩后' }])
})

test('post 处理器 failOpen：daemon 不可用保持原样', async () => {
  const call = async () => { throw new Error('down') }
  const handler = createPostHandler(baseCfg, { call })
  const downstream = { kind: 'accept' }
  const decision = await handler({ name: 'bash' }, { content: [{ type: 'text', text: 'x' }] }, async () => downstream)
  assert.equal(decision, downstream)
})

test('嵌套执行的 post 不调用 daemon（结果不会进模型上下文）', async () => {
  let called = 0
  const call = async () => { called++; return { content: [{ type: 'text', text: '压缩后' }] } }
  const handler = createPostHandler(baseCfg, { call })
  const downstream = { kind: 'accept', content: [{ type: 'text', text: '原始长文本' }] }
  const decision = await handler({ name: 'bash', parent: { name: 'run_code' } }, downstream, async () => downstream)
  assert.equal(called, 0, '嵌套调用不应触发治理')
  assert.equal(decision, downstream)
})

test('read 记录指纹后 pre 请求带上 before', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tg-unit-'))
  try {
    const file = join(dir, 'a.txt')
    await writeFile(file, 'hello', 'utf8')
    const agent = { session: { header: { cwd: dir } } }
    const cache = createReadCache()

    // 模拟一次 read：记录真值
    const post = createPostHandler(baseCfg, { cache, call: async () => ({ content: [] }) })
    await post({ name: 'read', arguments: { file_path: 'a.txt' }, agent }, { content: [{ type: 'text', text: 'hello' }] }, async () => ({ kind: 'accept' }))

    // pre 校验请求使用已记录的期望指纹
    let seen = null
    const pre = createPreHandler(baseCfg, { cache, call: async (_s, _r, req) => { seen = req; return { decision: 'allow' } } })
    await pre({ name: 'write', arguments: { file_path: 'a.txt', content: 'new' }, agent }, async () => ({ kind: 'allow' }))

    const fp = await fingerprintOf(file)
    assert.ok(seen, '应发出 pre 请求')
    assert.deepEqual(seen.ops[0].before, fp)
    assert.equal(seen.ops[0].path, file)
  } finally {
    await rm(dir, { recursive: true, force: true })
  }
})

test('无 read 记录时 pre 不复核（before 缺省）', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tg-unit-'))
  try {
    const file = join(dir, 'b.txt')
    await writeFile(file, 'x', 'utf8')
    const agent = { session: { header: { cwd: dir } } }
    const cache = createReadCache()
    let seen = null
    const pre = createPreHandler(baseCfg, { cache, call: async (_s, _r, req) => { seen = req; return { decision: 'allow' } } })
    await pre({ name: 'write', arguments: { file_path: 'b.txt', content: 'y' }, agent }, async () => ({ kind: 'allow' }))
    assert.ok(seen)
    assert.equal(seen.ops[0].before, undefined)
  } finally {
    await rm(dir, { recursive: true, force: true })
  }
})

test('pre 返回 block 时转成 deny', async () => {
  const cache = createReadCache()
  const pre = createPreHandler(baseCfg, {
    cache,
    call: async () => ({ decision: 'block', ops: [{ op: 'write', path: '/x', decision: 'block', error: { code: 'PRE_STALE', fact: '写前复核失败：/x 自上次读取后已变更' } }] }),
  })
  const agent = { session: { header: { cwd: '/' } } }
  cacheMapSeed(cache, agent, '/x')
  const d = await pre({ name: 'write', arguments: { file_path: '/x', content: 'z' }, agent }, async () => ({ kind: 'allow' }))
  assert.equal(d.kind, 'deny')
  assert.equal(d.info.code, 'PRE_STALE')
})

test('read 真值缓存按 agent 隔离（多 agent / 子会话）', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tg-unit-'))
  try {
    const file = join(dir, 'c.txt')
    await writeFile(file, 'v1', 'utf8')
    const fp1 = await fingerprintOf(file)
    const agentA = { session: { header: { cwd: dir } } }
    const agentB = { session: { header: { cwd: dir } } }
    const cache = createReadCache()
    const post = createPostHandler(baseCfg, { cache, call: async () => ({ content: [] }) })

    await post({ name: 'read', arguments: { file_path: 'c.txt' }, agent: agentA }, { content: [{ type: 'text', text: 'v1' }] }, async () => ({ kind: 'accept' }))

    await writeFile(file, 'v2-longer', 'utf8')
    const fp2 = await fingerprintOf(file)
    await post({ name: 'read', arguments: { file_path: 'c.txt' }, agent: agentB }, { content: [{ type: 'text', text: 'v2-longer' }] }, async () => ({ kind: 'accept' }))

    // call 无法区分 agent，分别抓取各自请求
    let aReq, bReq
    const preA = createPreHandler(baseCfg, { cache, call: async (_s, _r, req) => { aReq = req; return { decision: 'allow' } } })
    const preB = createPreHandler(baseCfg, { cache, call: async (_s, _r, req) => { bReq = req; return { decision: 'allow' } } })
    await preA({ name: 'write', arguments: { file_path: 'c.txt', content: 'x' }, agent: agentA }, async () => ({ kind: 'allow' }))
    await preB({ name: 'write', arguments: { file_path: 'c.txt', content: 'x' }, agent: agentB }, async () => ({ kind: 'allow' }))

    assert.equal(aReq.ops[0].before.sha256, fp1.sha256)
    assert.equal(bReq.ops[0].before.sha256, fp2.sha256)
    assert.notEqual(fp1.sha256, fp2.sha256)
  } finally {
    await rm(dir, { recursive: true, force: true })
  }
})

function cacheMapSeed(cache, agent, path) {
  let m = cache.byAgent.get(agent)
  if (!m) { m = new Map(); cache.byAgent.set(agent, m) }
  m.set(path, { mtime: 1, size: 1, sha256: 'deadbeef' })
}

test('governTimeoutMs：按形状/大小分级（短 5s、列表 2s、长文 30s、summary 120s）', () => {
  const reqOf = (text, cfg = baseCfg) => buildGovernRequest({ name: 'bash' }, [{ type: 'text', text }], cfg)
  assert.equal(governTimeoutMs(baseCfg, reqOf('hello')), 5000)

  const listing = Array.from({ length: 300 }, (_, i) => `- item ${i} src/lib.rs:${i}:1: note`).join('\n')
  assert.equal(governTimeoutMs(baseCfg, reqOf(listing)), 2000)

  const longText = Array.from({ length: 1200 }, (_, i) => `lorem ipsum ${i} ${'x'.repeat(30)}`).join('\n')
  // baseCfg 的 timeoutMs=100 是小超时测试值：长文档档应跟随配置；缺省时兜底 30000。
  assert.equal(governTimeoutMs({ ...baseCfg, timeoutMs: 30000 }, reqOf(longText)), 30000)
  assert.equal(governTimeoutMs({ ...baseCfg, timeoutMs: undefined }, reqOf(longText)), 30000)

  // 只有显式 summary 意图放宽到 120s。
  assert.equal(governTimeoutMs({ ...baseCfg, intent: 'summary' }, reqOf('hello')), 120000)
  assert.equal(governTimeoutMs({ ...baseCfg, timeoutShortMs: 3000 }, reqOf('hello')), 3000)
})

test('post 处理器：超时 failOpen 附一条短告知', async () => {
  let seenTimeout = 0
  const call = async (_s, _r, _req, timeoutMs) => {
    seenTimeout = timeoutMs
    const err = new Error('timeout')
    err.code = 'TOOLGATE_TIMEOUT'
    throw err
  }
  const handler = createPostHandler(baseCfg, { call })
  const downstream = { kind: 'accept', content: [{ type: 'text', text: '原文' }] }
  const decision = await handler({ name: 'bash' }, { content: [{ type: 'text', text: '原文' }] }, async () => downstream)
  assert.equal(seenTimeout, 5000)
  assert.equal(decision.kind, 'accept')
  assert.equal(decision.content.length, 2)
  assert.ok(decision.content[1].text.includes('治理超时'), decision.content[1].text)
  assert.ok(decision.content[1].text.includes('5000ms'), decision.content[1].text)
  assert.equal(decision.value, undefined)
})

test('默认 failOpen=false：post 治理不可用返回结构化 block（不带原文）', async () => {
  const cfg = { ...baseCfg, failOpen: false }
  const call = async () => { throw new Error('down') }
  const handler = createPostHandler(cfg, { call })
  const downstream = { kind: 'accept', content: [{ type: 'text', text: '敏感原文' }] }
  const decision = await handler({ name: 'bash' }, downstream, async () => downstream)
  assert.equal(decision.kind, 'block')
  assert.equal(decision.info.code, 'TOOLGATE_UNAVAILABLE')
  assert.equal(decision.info.name, 'ToolgateGovernError')
  assert.equal(decision.content, undefined, 'fail-closed 不应带原文')
  assert.ok(!JSON.stringify(decision).includes('敏感原文'), '结构化错误不得夹带原文')
  assert.ok(decision.feedback[0].text.includes('不可用'))
})

test('默认 failOpen=false：pre 不可用返回 deny', async () => {
  const cfg = { ...baseCfg, failOpen: false }
  const call = async () => { throw new Error('down') }
  const handler = createPreHandler(cfg, { call })
  const downstream = { kind: 'allow' }
  const decision = await handler({ name: 'write', arguments: { file_path: '/tmp/tg-failclosed.txt', content: 'x' } }, async () => downstream)
  assert.equal(decision.kind, 'deny')
  assert.equal(decision.info.code, 'TOOLGATE_UNAVAILABLE')
  assert.equal(decision.info.name, 'ToolgatePreUnavailable')
})

test('显式 failOpen=true 放行并记 DEGRADED 结构化告警（post 其他错误/超时、pre 错误）', async () => {
  const captured = []
  const original = console.warn
  console.warn = (...args) => {
    try {
      const obj = JSON.parse(args.join(' '))
      if (obj && obj.code === 'DEGRADED') captured.push(obj)
    } catch { /* 忽略非结构化输出 */ }
  }
  const degraded = (pred) => captured.some((r) => r.code === 'DEGRADED' && pred(r))
  try {
    const unavailable = async () => { throw new Error('down') }
    const downstream = { kind: 'accept', content: [{ type: 'text', text: '原文' }] }

    // 1) post 其他错误：原样放行 + govern_unavailable 告警
    captured.length = 0
    const post = createPostHandler(baseCfg, { call: unavailable })
    const d1 = await post({ name: 'tg-post-unavailable' }, downstream, async () => downstream)
    assert.equal(d1, downstream, '显式 true 应原样放行')
    assert.ok(degraded((r) => r.seam === 'govern' && r.reason === 'govern_unavailable' && r.tool === 'tg-post-unavailable' && typeof r.error === 'string'))

    // 2) post 超时：仍附短告知 + govern_timeout 告警
    captured.length = 0
    const timedOut = async () => { const e = new Error('timeout'); e.code = 'TOOLGATE_TIMEOUT'; throw e }
    const post2 = createPostHandler(baseCfg, { call: timedOut })
    const d2 = await post2({ name: 'tg-post-timeout' }, downstream, async () => downstream)
    assert.equal(d2.kind, 'accept')
    assert.ok(d2.content.some((b) => b && b.text && b.text.includes('治理超时')), '超时短告知保持不变')
    assert.ok(degraded((r) => r.seam === 'govern' && r.reason === 'govern_timeout' && r.tool === 'tg-post-timeout' && r.timeoutMs === 5000 && typeof r.error === 'string'))

    // 3) pre 错误：原样放行 + pre 接缝告警
    captured.length = 0
    const pre = createPreHandler(baseCfg, { call: unavailable })
    const allow = { kind: 'allow' }
    const d3 = await pre({ name: 'write', arguments: { file_path: '/tmp/tg-failopen.txt', content: 'x' } }, async () => allow)
    assert.equal(d3, allow, '显式 true 应原样放行')
    assert.ok(degraded((r) => r.seam === 'pre' && r.reason === 'govern_unavailable' && r.tool === 'write' && typeof r.error === 'string'))
  } finally {
    console.warn = original
  }
})

test('显式 failOpen=true 的 DEGRADED 告警同时落 JSONL 日志', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'toolgate-degraded-'))
  const logPath = join(dir, 'degraded.jsonl')
  const originalWarn = console.warn
  console.warn = () => {}
  try {
    const cfg = { ...baseCfg, failOpen: true, degradedLogPath: logPath }
    const downstream = { kind: 'accept', content: [{ type: 'text', text: '原文' }] }
    const call = async () => { throw new Error('down') }
    const handler = createPostHandler(cfg, { call })
    await handler({ name: 'tg-log' }, downstream, async () => downstream)
    const lines = (await readFile(logPath, 'utf8')).trim().split('\n').map((l) => JSON.parse(l))
    assert.equal(lines.length, 1)
    assert.equal(lines[0].code, 'DEGRADED')
    assert.equal(lines[0].seam, 'govern')
    assert.equal(lines[0].reason, 'govern_unavailable')
    assert.equal(lines[0].tool, 'tg-log')
    assert.equal(lines[0].error, 'down')
    assert.ok(typeof lines[0].ts === 'string' && lines[0].ts.length > 0)
  } finally {
    console.warn = originalWarn
    await rm(dir, { recursive: true, force: true })
  }
})
