/**
 * toolgate DSH 薄适配器（§18.2 / §18.6 / §18.7）。
 *
 * 挂宿主两个接缝，把内置工具的返回 / 写前参数搬到常驻 daemon 的 `govern` /
 * `pre`，再把形状写回宿主。**零执行逻辑、零工具声明**：它不注册 MCP 工具，
 * 只监听 `tools/post-execute`（读侧）与 `tools/pre-execute`（写侧）。
 *
 * 免白名单：钩子是全局的，按返回内容路由由 daemon 侧的 `sniff_shape` 判定。
 *
 * @module @toolgate/dsh-adapter
 */

import http from 'node:http'
import Schema from '@deepseek-ai/schemastery'
import { createHash, randomUUID } from 'node:crypto'
import { appendFileSync, mkdirSync, statSync, renameSync } from 'node:fs'
import { readFile, stat, unlink } from 'node:fs/promises'
import { homedir } from 'node:os'
import { dirname, isAbsolute, join, resolve } from 'node:path'

import { writeSlotConfig, describePending } from './lib/slot-config.js'
import { createMetricsHandler } from './lib/metrics.js'
import { createVerifyHandler } from './lib/verify.js'
import { createDaemonSupervisor } from './lib/daemon-supervisor.js'
import { updateState, rotateIfLarge, readState, emptyState, writeState } from './lib/metrics-state.js'

/** 监控写入串行队列：异步 fire-and-forget，不阻塞治理主路径；同键任务顺序执行。 */
const monitorQueues = new Map()
function enqueueMonitor(key, task) {
  const prev = monitorQueues.get(key) || Promise.resolve()
  const next = prev.then(task, task)
  monitorQueues.set(key, next)
  next.finally(() => { if (monitorQueues.get(key) === next) monitorQueues.delete(key) })
  return next
}
/** 等待所有监控写入完成（插件卸载 / 测试收尾用）。 */
export async function flushMonitor() {
  await Promise.all([...monitorQueues.values()].map((p) => p.catch(() => {})))
}

/** Cordis 插件名（loader 诊断与热重载识别用）。 */
export const name = 'toolgate-adapter'

/** 依赖 tools 服务：监听工具流水线的两个瀑布接缝。 */
export const inject = ['tools']

/** 默认配置；`apply` 第二参与之浅合并。 */
export const CONFIG_DEFAULTS = Object.freeze({
  socketPath: process.env.TOOLGATE_SOCKET || join(homedir(), '.toolgate', 'daemon.sock'),
  /** 读侧：监听 tools/post-execute。 */
  govern: true,
  /** 写侧：监听 tools/pre-execute。 */
  pre: true,
  /** daemon 不可用 / 超时时是否放行：默认 false（fail-closed，返回结构化错误，不静默放行敏感内容）；仅显式配 true 才原样放行并记 DEGRADED 结构化告警（ADR 0010 决策 3）。 */
  failOpen: false,
  /** DEGRADED 告警的 JSONL 落盘路径；空串按 ~/.toolgate/degraded.jsonl。 */
  degradedLogPath: '',
  /** dispatch 覆盖观测的 JSONL 路径（§15.6，全模式适用；键名沿用历史）；空串按 ~/.toolgate/ptc.jsonl。 */
  ptcLogPath: '',
  /** 治理累计观测的 JSONL 落盘路径（持久 totals，daemon 退出不丢）；空串按 ~/.toolgate/govern.jsonl。 */
  governLogPath: '',
  /** 恒定大小的累计快照路径；界面刷新只读它（O(1)），空串按 ~/.toolgate/govern-state.json。 */
  governStatePath: '',
  /** 明细 govern.jsonl 超过该字节数即轮换（只留一代）；默认 5MB。 */
  governLogMaxBytes: 5 * 1024 * 1024,
  /** 是否记录 dispatch 覆盖观测（§15.6，全模式适用；键名沿用历史）；关闭后不写文件、不增加主路径开销。 */
  ptcMetrics: true,
  /** 是否注册只读监控路由 GET /toolgate/metrics（插件页展示用；默认开）。 */
  metricsHttp: true,
  /** 监控路由路径（Host webserver exact route）；改动须与 client half 的 fetch 路径一致。 */
  metricsPath: '/toolgate/metrics',
  /** daemon 生命周期归适配器管：按需拉起、空闲退出、配置变更自动重启（§18.2 唯一形态）。 */
  daemonManage: true,
  /** daemon 二进制路径；空串按 TOOLGATE_BIN 或本机 release 路径探测。 */
  daemonBinary: '',
  /** 空闲多久退出自启的 daemon（毫秒）。 */
  daemonIdleMs: 300_000,
  /** 等待 daemon socket 就绪的上限（毫秒）。 */
  daemonStartTimeoutMs: 10_000,
  /** core 配置文件路径；空串按 ~/.toolgate/config.yaml（§18.7）。 */
  configPath: '',
  /** 校验用 toolgate 二进制；空串则拒绝写槽位配置（避免绕过 config check）。 */
  configCheckBin: '',
  /** 能力状态刷新间隔（毫秒）；0 关闭。 */
  capabilityRefreshMs: 5000,
  /** 设置页槽位绑定：{slot: {source, baseUrl, model, apiKeyEnv, adapter}}；空 = 不改 core 配置。 */
  slotBindings: {},
  /** 长文档档超时（毫秒）：本地 SLM 热态实测约 17–20s，需覆盖，否则等于 failOpen 透传（§4.0a）。 */
  timeoutMs: 30000,
  /** 读侧治理意图：raw | summary | structured | visual | auto（默认 raw，§4.2）。 */
  intent: 'raw',
  /** 读侧隔离档，透传给 daemon 的 policy.isolation。 */
  isolation: 'summary',
  /** 降级链顺序偏好：delegate（宿主会话模型优先，默认）| auto | local（本地优先），透传给 policy.slmPrefer（§3.8）。 */
  slmPrefer: 'delegate',
  /** 写侧保护的工具名集合。 */
  preTools: ['write', 'edit'],
  /** 反向委派：图片/长文等槽位借宿主会话模型（§18.7）。 */
  delegate: true,
  /** 委派回调 socket；缺省按 daemon socket 同目录 + 进程号生成，避免多宿主冲突。 */
  delegateSocket: process.env.TOOLGATE_DELEGATE_SOCK || '',
  /** 委派关闭思考时使用的推理档：宿主模型无 off 档时取最低可用档（默认 low）；可覆盖为其它已声明档。 */
  delegateNoThinkEffort: 'low',
  /** 短文本 / 小结构化结果档超时（§4.0a 治理时间预算）。 */
  timeoutShortMs: 5000,
  /** 列表档超时：daemon 侧 2s 预算外的确定性兜底毫秒级返回，此档只覆盖边界模型调用。 */
  timeoutListingMs: 2000,
  /** 显式 summary 意图档超时（§4.0a 允许放宽）。 */
  timeoutSummaryMs: 120000,
  /** 启动预热会话模型通道（§18.7）：把冷启挪到插件加载后的空闲时刻，降低首个真实请求的首字延迟。 */
  warmup: true,
  /** 预热延迟（毫秒）：等宿主 llm 服务就绪后再发。 */
  warmupDelayMs: 3000,
  /** 预热请求超时（毫秒）：预热只暖连通与权重，不宜久等。 */
  warmupTimeoutMs: 15000,
})

/** 列表形状的前端估算（与 daemon 的 looks_like_listing 对齐，§4.0a 列表档 2s）。 */
function looksLikePathLine(s) {
  const looksPath = s.includes('/') || s.includes('\\') || s.includes('.rs') || s.includes('.md')
  return looksPath && /\d/.test(s) && s.includes(':')
}

function looksLikeListingText(text) {
  const lines = String(text || '')
    .split('\n')
    .filter((l) => l.trim() !== '')
  if (lines.length < 20) return false
  let hits = 0
  for (const l of lines) {
    const t = l.trimStart()
    if (t.startsWith('- ') || t.startsWith('* ') || looksLikePathLine(t)) hits += 1
  }
  return hits * 2 >= lines.length
}

/**
 * 宿主原生配置 schema（§18.7）：Cordis 设置页据此显示并校验插件配置；
 * 普通字段变化由宿主重载插件，apply 重新输出能力报告。默认值与 CONFIG_DEFAULTS 同源。
 */
export const Config = Schema.object({
  socketPath: Schema.string().default(CONFIG_DEFAULTS.socketPath).description('daemon 的 Unix socket 路径'),
  govern: Schema.boolean().default(CONFIG_DEFAULTS.govern).description('是否挂读侧 /govern 接缝'),
  pre: Schema.boolean().default(CONFIG_DEFAULTS.pre).description('是否挂写侧 /pre 接缝'),
  failOpen: Schema.boolean().default(CONFIG_DEFAULTS.failOpen).description('daemon 不可用/超时时是否原样放行（默认 fail-closed）'),
  degradedLogPath: Schema.string().default(CONFIG_DEFAULTS.degradedLogPath).description('DEGRADED 告警 JSONL 路径；空串用默认路径'),
  ptcMetrics: Schema.boolean().default(CONFIG_DEFAULTS.ptcMetrics).description('是否记录 dispatch 覆盖观测（全模式适用，键名沿用历史）'),
  ptcLogPath: Schema.string().default(CONFIG_DEFAULTS.ptcLogPath).description('dispatch 覆盖观测 JSONL 路径（全模式适用）；空串用默认路径'),
  governLogPath: Schema.string().default(CONFIG_DEFAULTS.governLogPath).description('治理累计观测 JSONL 路径（持久 totals）；空串用默认路径'),
  governStatePath: Schema.string().default(CONFIG_DEFAULTS.governStatePath).description('恒定大小累计快照路径；界面只读它；空串用默认路径'),
  governLogMaxBytes: Schema.number().default(CONFIG_DEFAULTS.governLogMaxBytes).description('明细 govern.jsonl 轮换阈值（字节）'),
  metricsHttp: Schema.boolean().default(CONFIG_DEFAULTS.metricsHttp).description('是否注册只读监控路由 GET /toolgate/metrics'),
  metricsPath: Schema.string().default(CONFIG_DEFAULTS.metricsPath).description('监控路由路径，须与浏览器 half 的 fetch 路径一致'),
  daemonManage: Schema.boolean().default(CONFIG_DEFAULTS.daemonManage).description('daemon 生命周期归适配器管：按需拉起、空闲退出、配置变更自动重启'),
  daemonBinary: Schema.string().default(CONFIG_DEFAULTS.daemonBinary).description('daemon 二进制路径；空串按 TOOLGATE_BIN 或本机 release 路径'),
  daemonIdleMs: Schema.number().default(CONFIG_DEFAULTS.daemonIdleMs).description('空闲退出等待（毫秒）'),
  daemonStartTimeoutMs: Schema.number().default(CONFIG_DEFAULTS.daemonStartTimeoutMs).description('等待 daemon socket 就绪上限（毫秒）'),
  configPath: Schema.string().default(CONFIG_DEFAULTS.configPath).description('core 配置文件路径；空串按 ~/.toolgate/config.yaml'),
  configCheckBin: Schema.string().default(CONFIG_DEFAULTS.configCheckBin).description('校验用 toolgate 二进制路径；未设置则不写槽位配置'),
  capabilityRefreshMs: Schema.number().default(CONFIG_DEFAULTS.capabilityRefreshMs).description('能力状态刷新间隔（毫秒）；0 关闭'),
  slotBindings: Schema.dict(Schema.object({
    source: Schema.string().default('').description('模型来源：openai/systemone/rerank/embedding 等'),
    baseUrl: Schema.string().default('').description('外部来源接口地址'),
    model: Schema.string().default('').description('上游模型名'),
    apiKeyEnv: Schema.string().default('').description('密钥环境变量名（不落明文）'),
    adapter: Schema.string().default('').description('形状适配器：auto/native/json/text/ordered'),
  })).default({}).description('设置页槽位绑定；空对象表示不改 core 配置'),
  timeoutMs: Schema.number().default(CONFIG_DEFAULTS.timeoutMs).description('长文档档超时（毫秒）'),
  timeoutShortMs: Schema.number().default(CONFIG_DEFAULTS.timeoutShortMs).description('短文本档超时（毫秒）'),
  timeoutListingMs: Schema.number().default(CONFIG_DEFAULTS.timeoutListingMs).description('列表档超时（毫秒）'),
  timeoutSummaryMs: Schema.number().default(CONFIG_DEFAULTS.timeoutSummaryMs).description('显式 summary 意图档超时（毫秒）'),
  intent: Schema.string().default(CONFIG_DEFAULTS.intent).description('读侧意图：raw / summary / structured / visual / auto'),
  isolation: Schema.string().default(CONFIG_DEFAULTS.isolation).description('读侧隔离档，透传 policy.isolation'),
  slmPrefer: Schema.string().default(CONFIG_DEFAULTS.slmPrefer).description('降级链：delegate / auto / local'),
  preTools: Schema.array(Schema.string()).default(CONFIG_DEFAULTS.preTools).description('写侧保护的工具名'),
  delegate: Schema.boolean().default(CONFIG_DEFAULTS.delegate).description('无本地 SLM 时是否反向委派宿主会话模型'),
  delegateSocket: Schema.string().default(CONFIG_DEFAULTS.delegateSocket).description('委派回调 socket；空串按 daemon socket 同目录生成'),
  delegateNoThinkEffort: Schema.string().default(CONFIG_DEFAULTS.delegateNoThinkEffort).description('宿主无 off 档时使用的推理档'),
  warmup: Schema.boolean().default(CONFIG_DEFAULTS.warmup).description('是否在插件加载后预热会话模型通道'),
  warmupDelayMs: Schema.number().default(CONFIG_DEFAULTS.warmupDelayMs).description('预热延迟（毫秒）'),
  warmupTimeoutMs: Schema.number().default(CONFIG_DEFAULTS.warmupTimeoutMs).description('预热超时（毫秒）'),
})

/**
 * 按形状/大小分级 govern 超时（§4.0a 治理时间预算）：短文本 5s、列表 2s、长文 30s，
 * 只有显式 summary 意图放宽到 120s。
 * @param {typeof CONFIG_DEFAULTS} cfg 配置
 * @param {{content?: any[]}} req govern 请求
 * @returns {number} 毫秒
 */
export function governTimeoutMs(cfg, req) {
  if (cfg.intent === 'summary') return cfg.timeoutSummaryMs ?? 120000
  const joined = (req && req.content ? req.content : [])
    .filter((b) => b && b.type === 'text')
    .map((b) => String(b.text || ''))
    .join('\n')
  const bytes = Buffer.byteLength(joined, 'utf8')
  const lines = joined === '' ? 0 : joined.split('\n').length
  if (looksLikeListingText(joined)) return cfg.timeoutListingMs ?? 2000
  if (bytes <= 16 * 1024 && lines < 200) return cfg.timeoutShortMs ?? 5000
  return cfg.timeoutMs ?? 30000
}

/** 每个 socketPath 一个 keep-alive agent：复用传输连接，不跨请求持有状态（§18.7）。 */
const daemonAgents = new Map()

function agentFor(socketPath) {
  let agent = daemonAgents.get(socketPath)
  if (!agent) {
    agent = new http.Agent({ keepAlive: true, maxSockets: 1, maxFreeSockets: 1 })
    daemonAgents.set(socketPath, agent)
  }
  return agent
}

function dropAgent(socketPath, agent) {
  if (daemonAgents.get(socketPath) === agent) daemonAgents.delete(socketPath)
  agent.destroy()
}

/** 服务端声明 Connection: close 时，仅从缓存移除以便下次新建，不 destroy 当前连接。 */
function retireAgent(socketPath, agent) {
  if (daemonAgents.get(socketPath) === agent) daemonAgents.delete(socketPath)
}

/**
 * 释放某个 socketPath 的 keep-alive agent（连接失效或测试 teardown 时清理空闲 socket）。
 * 生产路径在连接错误时已由 dropAgent 自动调用；此导出供插件卸载与测试主动释放。
 * @param {string} socketPath
 */
export function releaseDaemonAgent(socketPath) {
  const agent = daemonAgents.get(socketPath)
  if (agent) dropAgent(socketPath, agent)
}

const CONNECTION_ERRORS = new Set([
  'ECONNRESET', 'ECONNREFUSED', 'EPIPE', 'ENOENT', 'EHOSTUNREACH', 'ENOTFOUND', 'ETIMEDOUT',
  'TOOLGATE_TIMEOUT',
])

/**
 * 通过 Unix socket 发一次 JSON POST 到 daemon；连接复用，失效即从缓存移除、下次调用重建。
 * @param {string} socketPath daemon 的 Unix socket 路径
 * @param {string} route '/govern' | '/pre'
 * @param {unknown} payload 请求对象
 * @param {number} timeoutMs 超时毫秒
 * @param {string} method HTTP 方法（GET /capabilities 用 GET，其余沿用 POST）
 * @returns {Promise<any>} 解析后的响应对象
 */
export function callDaemon(socketPath, route, payload, timeoutMs = 30000, method = 'POST') {
  const agent = agentFor(socketPath)
  return new Promise((resolveP, rejectP) => {
    const body = Buffer.from(payload === undefined ? '' : JSON.stringify(payload), 'utf8')
    const req = http.request(
      {
        socketPath,
        agent,
        path: route,
        method,
        // GET 不发 body，必须让 content-length 与实发一致；daemon 会按此读满 body，
        // 虚报长度会让 GET /stats 一直等到超时。
        headers: method === 'GET'
          ? { accept: 'application/json' }
          : { 'content-type': 'application/json', 'content-length': body.length },
        timeout: timeoutMs,
      },
      (res) => {
        // daemon 回 Connection: close 时不得以 keep-alive 复用：复用已关闭 socket 会挂到超时。
        const conn = String(res.headers && res.headers.connection || '').toLowerCase()
        if (conn === 'close') retireAgent(socketPath, agent)
        const chunks = []
        res.on('data', (c) => chunks.push(c))
        res.on('end', () => {
          const text = Buffer.concat(chunks).toString('utf8')
          if (res.statusCode !== 200) {
            rejectP(new Error(`toolgate ${route} HTTP ${res.statusCode}: ${text.slice(0, 400)}`))
            return
          }
          try {
            resolveP(JSON.parse(text))
          } catch (err) {
            rejectP(new Error(`toolgate ${route} 响应不是 JSON: ${err.message}`))
          }
        })
      },
    )
    req.on('timeout', () => {
      const err = new Error(`toolgate ${route} 请求超时 (${timeoutMs}ms)`)
      err.code = 'TOOLGATE_TIMEOUT'
      err.timeoutMs = timeoutMs
      req.destroy(err)
    })
    req.on('error', (err) => {
      if (err && CONNECTION_ERRORS.has(err.code)) dropAgent(socketPath, agent)
      rejectP(err)
    })
    if (method !== 'GET') req.write(body)
    req.end()
  })
}

/** 只保留 DSH 文本块，转成 govern 协议的 content 数组。 */
export function textContentOf(blocks) {
  const out = []
  for (const b of blocks || []) {
    if (b && b.type === 'text' && typeof b.text === 'string') out.push({ type: 'text', text: b.text })
  }
  return out
}

/** 收集图片附件引用（原样保留 DSH 块，供委派回调把图交还宿主模型）。 */
export function collectImages(blocks) {
  return (blocks || []).filter((b) => b && b.type === 'image' && b.attachment)
}

/**
 * 组装 govern 的 content：文本直传；图片只传**引用 + 元信息**，不传字节（§18.7）。
 * attachmentId 为宿主不透明句柄（DSH 为 sha256），daemon 不解释。
 */
export function contentBlocksFor(blocks) {
  const out = []
  for (const b of blocks || []) {
    if (!b) continue
    if (b.type === 'text' && typeof b.text === 'string') {
      out.push({ type: 'text', text: b.text })
    } else if (b.type === 'image' && b.attachment) {
      const a = b.attachment
      const block = {
        type: 'image',
        attachmentId: a.attachmentId,
        mimeType: a.mediaType,
        bytes: a.bytes,
        width: a.width,
        height: a.height,
      }
      if (typeof a.attachmentId === 'string' && /^[0-9a-f]{64}$/i.test(a.attachmentId)) block.sha256 = a.attachmentId
      out.push(block)
    }
  }
  return out
}

/**
 * 从工具参数取可用的自然语言意图（§18.7）：优先宿主注入的 exec.naturalQuery，否则只在
 * 「参数本身即自然语言查询」的白名单工具上取 arguments.query；不像自然语言（含元字符、
 * 换行、过短过长）返回 undefined，daemon 侧退回固定通用意图串。
 * @param {{name?: string, arguments?: any, naturalQuery?: string}} exec 工具执行
 * @returns {string | undefined}
 */
// 参数 query 本身就是自然语言查询的工具（§18.7）；其余工具的参数是 pattern/路径，不得当 query。
const NATURAL_QUERY_TOOL_NAMES = new Set([
  'web_search',
  'anysearch_search',
  'anysearch_batch_search',
  'search_web',
  'search_docs',
])

export function naturalQueryOf(exec) {
  const args = (exec && exec.arguments) || {}
  // 优先宿主显式注入的 naturalQuery；否则只在「参数即自然语言查询」的工具上取 arguments.query。
  const explicit = exec && typeof exec.naturalQuery === 'string' ? exec.naturalQuery : ''
  const fromArgs =
    exec && NATURAL_QUERY_TOOL_NAMES.has(exec.name) && typeof args.query === 'string' ? args.query : ''
  const q = (explicit || fromArgs).trim()
  if (q.length < 2 || q.length > 200 || q.includes('\n')) return undefined
  if (/[\^$\\|\[\]{}*+?\/<>]/.test(q)) return undefined
  return q
}

/**
 * 组装 govern 请求（§18.7）。`delegateRef` 存在时透传 policy.delegate；
 * `cfg.slmPrefer` 存在时透传 policy.slmPrefer（降级链顺序，§3.8）。
 * @param {{name?: string, arguments?: any, naturalQuery?: string}} exec 工具执行（取 name 与 query 来源）
 * @param {any[]} blocks 待治理的 DSH 内容块
 * @param {typeof CONFIG_DEFAULTS} cfg 配置
 * @param {{endpoint:string, token:string}} [delegateRef] 反向委派回调
 */
export function buildGovernRequest(exec, blocks, cfg, delegateRef) {
  const policy = { isolation: cfg.isolation }
  if (cfg.slmPrefer) policy.slmPrefer = cfg.slmPrefer
  if (delegateRef) policy.delegate = delegateRef
  const req = {
    source: { kind: 'tool', tool: exec && exec.name ? String(exec.name) : undefined },
    content: contentBlocksFor(blocks),
    intent: cfg.intent,
    policy,
  }
  // §18.7：query 是可选的「本次调用意图」，只影响列表重排；不带就不发该字段。
  const query = naturalQueryOf(exec)
  if (query) req.query = query
  return req
}

/**
 * 把 govern 响应的文本块写回。默认保留原有非文本块；但当视觉委派已把图转成文本
 * （shape=vision、needPixels=false、delegated=true）时丢弃原图块，避免重复。
 * @param {any[]} originalBlocks 原始内容块
 * @param {any} resp govern 响应
 * @returns {any[] | null}
 */
export function applyGovernResponse(originalBlocks, resp) {
  const textBlocks = (resp && resp.content ? resp.content : [])
    .filter((b) => b && b.type === 'text' && typeof b.text === 'string')
    .map((b) => ({ type: 'text', text: b.text }))
  if (textBlocks.length === 0) return null
  const sc = resp && resp.structuredContent
  const dropImages = Boolean(sc && sc.shape === 'vision' && sc.needPixels === false && sc.delegated === true)
  const others = (originalBlocks || [])
    .filter((b) => !b || b.type !== 'text')
    .filter((b) => !(dropImages && b && b.type === 'image'))
  return [...textBlocks, ...others]
}

/** 判断两组内容块文本是否完全一致（避免无谓替换）。 */
export function sameContent(a, b) {
  const norm = (xs) => (xs || []).map((x) => (x && x.type === 'text' ? { type: 'text', text: x.text } : x))
  return JSON.stringify(norm(a)) === JSON.stringify(norm(b))
}

/**
 * 建立「read 时真值」缓存：写侧 pre 的期望指纹必须取调用方**上次 read 到的**
 * 真值，而不是写前一刻的当前值（否则永远一致、复核形同虚设）。按 agent 隔离。
 */
export function createReadCache() {
  return { byAgent: new WeakMap(), global: new Map() }
}

function cacheMap(cache, exec) {
  const agent = exec && exec.agent
  if (agent && (typeof agent === 'object' || typeof agent === 'function')) {
    let m = cache.byAgent.get(agent)
    if (!m) {
      m = new Map()
      cache.byAgent.set(agent, m)
    }
    return m
  }
  return cache.global
}

/** read 成功后记录目标文件指纹（文件消失则清除记录）。 */
export async function recordReadFingerprint(cache, exec, fpOf = fingerprintOf) {
  const target = targetPathOf(exec)
  if (!target) return
  try {
    const fp = await fpOf(target)
    const m = cacheMap(cache, exec)
    if (fp) m.set(target, fp)
    else m.delete(target)
  } catch {
    /* 记录失败不影响读工具本身 */
  }
}

/** failOpen 显式放行时记一条结构化 DEGRADED 告警（ADR 0010 决策 3）。
 *  双通道：console.warn（宿主 stderr）+ JSONL 落盘（离线审计）；落盘失败不影响治理放行。 */
function warnDegraded(seam, reason, exec, err, timeoutMs, cfg) {
  const record = {
    ts: new Date().toISOString(),
    code: 'DEGRADED',
    seam,
    reason,
    tool: exec && exec.name,
  }
  if (timeoutMs !== undefined) record.timeoutMs = timeoutMs
  record.error = err && err.message
  const line = JSON.stringify(record) + '\n'
  console.warn(line.trimEnd())
  const path = (cfg && cfg.degradedLogPath) || join(homedir(), '.toolgate', 'degraded.jsonl')
  try {
    mkdirSync(dirname(path), { recursive: true })
    appendFileSync(path, line)
  } catch {
    /* 日志落盘失败不影响治理放行 */
  }
}

/**
 * PTC 往返观测（§15.6）：每个 dispatch 追加一行明细 + 折进快照计数（不随尾部截断封顶）。
 * 离线按 rootHash 分组即可数出「一次任务内模型可见的 tool 结果数」（parent 为空者）与
 * PTC 嵌套数（parent 非空者）；落盘失败不影响治理（同 DEGRADED 告警纪律）。
 * @param {typeof CONFIG_DEFAULTS} cfg
 * @param {any} exec
 * @param {{governed:boolean}} extra
 */
function notePtcDispatch(cfg, exec, extra = {}) {
  if (cfg.ptcMetrics === false) return
  const path = (cfg && cfg.ptcLogPath) || join(homedir(), '.toolgate', 'ptc.jsonl')
  const hashOf = (v) => {
    if (v === undefined || v === null) return null
    try {
      return 'sha256:' + createHash('sha256').update(String(v)).digest('hex').slice(0, 16)
    } catch {
      return null
    }
  }
  const record = {
    ts: new Date().toISOString(),
    rootHash: hashOf(exec && (exec.rootCallId !== undefined ? exec.rootCallId : exec.callId)),
    callHash: hashOf(exec && exec.callId),
    tool: exec && exec.name,
    /** PTC 程序内调用的结果只回外层程序，不进模型上下文（§15.6）。 */
    nested: Boolean(exec && exec.parent !== undefined),
    /** 该次 dispatch 是否实际调用了 /govern（跳过时记 false，便于核对无谓治理）。 */
    governed: Boolean(extra.governed),
  }
  const line = JSON.stringify(record) + '\n'
  // 明细异步写；计数折进快照（界面只读快照，不读明细）。
  const statePath = (cfg && cfg.governStatePath) || join(homedir(), '.toolgate', 'govern-state.json')
  void enqueueMonitor(statePath, async () => {
    try {
      const state = (await readState(statePath)) || emptyState()
      const p = state.ptc || (state.ptc = { dispatches: 0, modelVisible: 0, nested: 0, governed: 0 })
      p.dispatches = (p.dispatches || 0) + 1
      if (record.nested) p.nested = (p.nested || 0) + 1
      else p.modelVisible = (p.modelVisible || 0) + 1
      if (record.governed) p.governed = (p.governed || 0) + 1
      await writeState(statePath, state)
    } catch { /* 观测不进主路径 */ }
  })
  try {
    mkdirSync(dirname(path), { recursive: true })
    appendFileSync(path, line)
  } catch {
    /* 观测不进主路径：落盘失败不改变治理结果 */
  }
}

/**
 * 治理累计观测（§18.7）：每次成功 /govern 追加一行持久记录，供插件页全量聚合，
 * daemon 空闲退出/重启后累计不丢。只记形状/字节/估算 token/延迟/槽位态/降级码，
 * 不记参数与内容原文（与 decisions.jsonl 同一纪律）；落盘失败不影响治理。
 * @param {typeof CONFIG_DEFAULTS} cfg
 * @param {any} exec
 * @param {{bytesIn:number, bytesOut:number, latencyMs:number, resp:any}} obs
 */
function noteGovernRecord(cfg, exec, obs) {
  const path = (cfg && cfg.governLogPath) || join(homedir(), '.toolgate', 'govern.jsonl')
  const sc = obs.resp && obs.resp.structuredContent ? obs.resp.structuredContent : {}
  const meta = obs.resp && obs.resp.meta ? obs.resp.meta : {}
  const record = {
    ts: new Date().toISOString(),
    tool: exec && exec.name,
    shape: typeof sc.shape === 'string' ? sc.shape : 'unknown',
    bytesIn: obs.bytesIn,
    bytesOut: obs.bytesOut,
    estTokensIn: Math.trunc(obs.bytesIn / 4),
    estTokensOut: Math.trunc(obs.bytesOut / 4),
    latencyMs: obs.latencyMs,
    slmStatus: meta.slmStatus && typeof meta.slmStatus === 'object' ? meta.slmStatus : {},
    notices: Array.isArray(sc.notices) ? sc.notices.map((n) => ({
      code: n && n.code,
      params: n && n.params && n.params.slot ? { slot: n.params.slot } : undefined,
    })) : [],
  }
  // 异步入队：治理路径不等待磁盘 I/O；失败只落空，不改变返回。
  // 队列 key 必须与 notePtcDispatch 一致（都用 statePath），否则两个队列并发读-改-写同一快照会丢更新。
  const statePath = (cfg && cfg.governStatePath) || join(homedir(), '.toolgate', 'govern-state.json')
  void enqueueMonitor(statePath, async () => {
    try {
      mkdirSync(dirname(path), { recursive: true })
      await updateState(statePath, record)
      appendFileSync(path, JSON.stringify(record) + '\n')
      rotateIfLarge(path, 0, cfg.governLogMaxBytes ?? 5 * 1024 * 1024, { stat: statSync, rename: renameSync })
    } catch {
      /* 观测不进主路径：落盘失败不改变治理结果 */
    }
  })
}

/**
 * 读侧处理器工厂。
 * @param {typeof CONFIG_DEFAULTS} cfg
 * @param {{call?: typeof callDaemon}} deps 可注入依赖（测试用）
 * @returns {(exec:any, result:any, next:()=>Promise<any>)=>Promise<any>}
 */
export function createPostHandler(cfg, deps = {}) {
  const call = deps.call || callDaemon
  const cache = deps.cache || createReadCache()
  return async function postExecute(exec, result, next) {
    const downstream = await next()
    if (!downstream || downstream.kind !== 'accept') return downstream

    // 读工具成功后记录文件真值：写侧 pre 用它作为「调用方上次读到的」期望指纹。
    if (exec && exec.name === 'read') await recordReadFingerprint(cache, exec, deps.fingerprintOf || fingerprintOf)

    // PTC 嵌套调用（exec.parent 非空）的结果只回到外层程序，不会进入模型上下文；
    // 治理它只会白耗槽位并拖慢整轮，真正进上下文的是外层 run_code 的输出。
    if (exec && exec.parent !== undefined) {
      notePtcDispatch(cfg, exec, { governed: false })
      return downstream
    }

    const srcBlocks = downstream.content !== undefined ? downstream.content : (result && result.content) || []
    if (!contentBlocksFor(srcBlocks).length) {
      notePtcDispatch(cfg, exec, { governed: false })
      return downstream
    }

    // 内容走引用 + 元信息；反向委派回调总是附上，带图时登记 token→原 image block
    // 供视觉委派交还宿主模型，文本类（summarize/rerank/classify）用请求内的文本。
    const images = collectImages(srcBlocks)
    let delegateRef
    let token
    if (cfg.delegate && deps.delegate) {
      if (images.length) {
        token = randomUUID()
        deps.delegate.register(token, { images })
      }
      delegateRef = { endpoint: deps.delegate.endpoint }
      if (token) delegateRef.token = token
    }
    const req = buildGovernRequest(exec, srcBlocks, cfg, delegateRef)
    const reqBytes = Buffer.byteLength(JSON.stringify(req), 'utf8')
    const governStarted = Date.now()
    const timeoutMs = governTimeoutMs(cfg, req)
    let resp
    try {
      resp = await call(cfg.socketPath, '/govern', req, timeoutMs)
    } catch (err) {
      // 治理失败但 dispatch 仍完成：外层结果照样进上下文，观测须记（governed=false）。
      notePtcDispatch(cfg, exec, { governed: false })
      // 超时 failOpen 时附一条短告知（§4.0a）：模型可据此重试，不必猜结果为何原样。
      if (cfg.failOpen === true) {
        if (err && err.code === 'TOOLGATE_TIMEOUT') {
          warnDegraded('govern', 'govern_timeout', exec, err, timeoutMs, cfg)
          const content = [...srcBlocks, { type: 'text', text: `（toolgate 治理超时 ${timeoutMs}ms，已原样返回）` }]
          const noted = { ...downstream, kind: 'accept', content }
          delete noted.value
          return noted
        }
        warnDegraded('govern', 'govern_unavailable', exec, err, undefined, cfg)
        return downstream
      }
      return {
        kind: 'block',
        feedback: [{ type: 'text', text: `toolgate govern 不可用：${err.message}` }],
        info: { name: 'ToolgateGovernError', code: 'TOOLGATE_UNAVAILABLE' },
      }
    } finally {
      if (token && deps.delegate) deps.delegate.unregister(token)
    }
    notePtcDispatch(cfg, exec, { governed: true })
    noteGovernRecord(cfg, exec, {
      bytesIn: reqBytes,
      bytesOut: Buffer.byteLength(JSON.stringify(resp), 'utf8'),
      latencyMs: Date.now() - governStarted,
      resp,
    })
    const content = applyGovernResponse(srcBlocks, resp)
    if (!content || sameContent(content, srcBlocks)) return downstream
    const nextDecision = { ...downstream, kind: 'accept', content }
    delete nextDecision.value
    return nextDecision
  }
}

/** 从宿主服务取一次调用所需的 llm 与默认模型（可选，不声明硬依赖）。 */
export function resolveServices(ctx) {
  const get = (n) => {
    try {
      return typeof ctx.get === 'function' ? ctx.get(n) : ctx[n]
    } catch {
      return undefined
    }
  }
  const llm = get('llm')
  let selection
  try {
    const m = get('agentDefaultModel')
    selection = m && typeof m.currentSelection === 'function' ? m.currentSelection() : undefined
  } catch {
    selection = undefined
  }
  return { llm, selection }
}

/**
 * 处理一次 /delegate 请求（纯函数，便于单测）。
 * @param {any} payload {task,token,input,bounds}
 * @param {(token:string)=>any} lookup token → {images}
 * @param {{llm?:any, selection?:any, getLlm?:()=>any, getSelection?:()=>any}} deps
 */
export async function handleDelegatePayload(payload, lookup, deps = {}) {
  const { task, token, input, bounds } = payload || {}
  const payloadOptions = (payload && payload.options) || {}
  if (!task || !input || typeof input !== 'object') {
    return { ok: false, code: 'BAD_REQUEST', message: 'task / input 缺失' }
  }
  const llm = deps.llm || (typeof deps.getLlm === 'function' ? deps.getLlm() : undefined)
  const selection = deps.selection || (typeof deps.getSelection === 'function' ? deps.getSelection() : undefined)
  if (!llm || typeof llm.stream !== 'function' || !selection || !selection.provider || !selection.model) {
    return { ok: false, code: 'SLOT_UNAVAILABLE', message: '宿主无会话模型通道' }
  }
  const content = []
  if (task === 'vision') {
    const entry = lookup(token)
    const images = (entry && entry.images) || []
    for (const b of images) content.push(b)
    content.push({ type: 'text', text: String(input.instruction || 'OCR / 描述这张图') })
  } else {
    content.push({ type: 'text', text: `${input.instruction || ''}\n\n${input.text || ''}` })
  }
  const maxTokens = bounds && Number.isFinite(bounds.maxOutputTokens) ? bounds.maxOutputTokens : 512
  const timeoutMs = bounds && Number.isFinite(bounds.timeoutMs) ? bounds.timeoutMs : 8000
  const controller = new AbortController()
  const timer = setTimeout(() => controller.abort(new Error('delegate timeout')), timeoutMs)
  try {
    const options = {
      provider: selection.provider,
      model: selection.model,
      messages: [{ role: 'user', content }],
      maxTokens,
      signal: controller.signal,
      purpose: 'toolgate-delegate',
    }
    // toolgate 使用模型一律关闭思考（§18.7）：不继承宿主会话推理档。
    // 该模型无 off 档（如 auto/deepseek-v4.1-flash 只声明 low/high/max）时用最低可用档 low，
    // 否则传 off 会被网关立即空返回。payload.options.reasoningEffort 可显式覆盖。
    const noThinking = Boolean(payloadOptions.noThinking)
    const wantEffort = noThinking
      ? payloadOptions.reasoningEffort || deps.noThinkEffort || 'low'
      : payloadOptions.reasoningEffort || selection.reasoningEffort
    if (wantEffort) options.reasoningEffort = wantEffort
    let text = ''
    for await (const chunk of llm.stream(options)) {
      if (chunk && chunk.type === 'text-delta' && typeof chunk.text === 'string') text += chunk.text
    }
    if (!text.trim()) return { ok: false, code: 'EMPTY', message: '模型未返回文本' }
    return { ok: true, text, model: selection.model, noThinking, reasoningEffort: wantEffort || null }
  } catch (err) {
    return { ok: false, code: 'DELEGATE_FAILED', message: String((err && err.message) || err) }
  } finally {
    clearTimeout(timer)
  }
}

/**
 * 启动预热：对宿主会话模型通道发一次极小委派请求（§18.7）。
 *
 * 会话模型首字慢多来自冷启动（进程/权重首次加载）。把这次冷启放到插件启动后的空闲
 * 时刻，而非用户首个真实工具请求——首个真实请求即落在热态，首字延迟显著降低。
 * 失败只吞掉（预热不应影响工具），返回结构化结果便于单测。
 * @param {typeof CONFIG_DEFAULTS} cfg
 * @param {{getLlm?:()=>any, getSelection?:()=>any, llm?:any, selection?:any}} deps
 */
export async function warmupDelegate(cfg, deps = {}) {
  const payload = {
    task: 'summarize',
    input: { instruction: '只回复 OK', text: 'warmup' },
    bounds: { maxOutputTokens: 8, timeoutMs: cfg.warmupTimeoutMs ?? 15000 },
    options: { noThinking: true },
  }
  try {
    return await handleDelegatePayload(payload, () => undefined, {
      ...deps,
      noThinkEffort: cfg.delegateNoThinkEffort,
    })
  } catch (err) {
    return { ok: false, code: 'WARMUP_FAILED', message: String((err && err.message) || err) }
  }
}

/**
 * 起反向委派 Unix socket 服务（§18.7）。只服务 POST /delegate。
 * @param {typeof CONFIG_DEFAULTS} cfg
 * @param {{getLlm?:()=>any, getSelection?:()=>any, llm?:any, selection?:any}} deps
 */
export function createDelegateServer(cfg, deps = {}) {
  const socketPath = cfg.delegateSocket || join(dirname(cfg.socketPath), `delegate-${process.pid}.sock`)
  const entries = new Map()
  const server = http.createServer((req, res) => {
    if (req.method !== 'POST' || !String(req.url || '').startsWith('/delegate')) {
      res.statusCode = 404
      res.end('not found')
      return
    }
    const chunks = []
    req.on('data', (c) => chunks.push(c))
    req.on('end', async () => {
      let payload
      try {
        payload = JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}')
      } catch (err) {
        res.statusCode = 400
        res.setHeader('content-type', 'application/json')
        res.end(JSON.stringify({ ok: false, code: 'BAD_JSON', message: String(err.message) }))
        return
      }
      const result = await handleDelegatePayload(payload, (t) => entries.get(t), { ...deps, noThinkEffort: cfg.delegateNoThinkEffort })
      res.statusCode = 200
      res.setHeader('content-type', 'application/json')
      res.end(JSON.stringify(result))
    })
  })
  return {
    socketPath,
    endpoint: `unix:${socketPath}`,
    register(token, entry) {
      entries.set(token, entry)
    },
    unregister(token) {
      entries.delete(token)
    },
    async listen() {
      try {
        await unlink(socketPath)
      } catch {
        /* 陈旧 socket 可忽略 */
      }
      await new Promise((resolveListen, rejectListen) => {
        server.once('error', rejectListen)
        server.listen(socketPath, () => {
          server.unref()
          resolveListen()
        })
      })
    },
    close() {
      entries.clear()
      try {
        server.close()
      } catch {
        /* 已关闭 */
      }
    },
    server,
  }
}
/** 取会话工作目录（相对路径按它解析，与 DSH fs 工具一致）。 */
export function cwdOf(exec) {
  const cwd =
    exec && exec.agent && exec.agent.session && exec.agent.session.header
      ? exec.agent.session.header.cwd
      : undefined
  return typeof cwd === 'string' && cwd.length > 0 ? cwd : process.cwd()
}

/** 解析该工具的写目标绝对路径；非 write/edit 或参数缺失返回 null。 */
export function targetPathOf(exec) {
  const raw = exec && exec.arguments ? exec.arguments.file_path : undefined
  if (typeof raw !== 'string' || raw.length === 0) return null
  return isAbsolute(raw) ? raw : resolve(cwdOf(exec), raw)
}

/** 读取当前文件指纹（mtime 为秒，与 precheck.rs 的 as_secs 对齐）。 */
export async function fingerprintOf(filePath) {
  try {
    const [st, buf] = await Promise.all([stat(filePath), readFile(filePath)])
    return {
      mtime: Math.trunc(st.mtimeMs / 1000),
      size: st.size,
      sha256: createHash('sha256').update(buf).digest('hex'),
    }
  } catch (err) {
    if (err && err.code === 'ENOENT') return null
    throw err
  }
}

/**
 * 组装 pre 请求（§18.7）。
 * @param {any} exec 工具执行
 * @param {string} absPath 目标绝对路径
 * @param {{mtime:number,size:number,sha256:string}|null} fingerprint 当前真值（新文件为 null）
 */
export function buildPreRequest(exec, absPath, fingerprint) {
  const args = (exec && exec.arguments) || {}
  const op = exec && exec.name === 'edit' ? 'edit' : 'write'
  const payload =
    op === 'write'
      ? { content: args.content }
      : { old_string: args.old_string, new_string: args.new_string, replace_all: args.replace_all === true }
  const preOp = { op, path: absPath, payload }
  if (fingerprint) preOp.before = fingerprint
  return { source: { tool: exec ? String(exec.name) : undefined, path: absPath }, ops: [preOp], policy: { snapshot: true, verify: true } }
}

function denyFromPre(resp, absPath) {
  const first = (resp && resp.ops ? resp.ops : []).find((o) => o && o.decision === 'block') || (resp && resp.ops ? resp.ops[0] : null)
  const err = (first && first.error) || (resp && resp.error) || {}
  const fact = typeof err.fact === 'string' ? err.fact : `写前复核失败：${absPath}`
  const reason = typeof err.reason === 'string' ? err.reason : '目标文件自上次读取后已变更，请重新读取后再写'
  return {
    kind: 'deny',
    reason: `${fact}（${reason}）`,
    info: { name: 'ToolgatePreStale', code: typeof err.code === 'string' ? err.code : 'PRE_STALE' },
  }
}

/**
 * 写侧处理器工厂。
 * @param {typeof CONFIG_DEFAULTS} cfg
 * @param {{call?: typeof callDaemon, fingerprintOf?: typeof fingerprintOf, targetPathOf?: typeof targetPathOf}} deps
 */
export function createPreHandler(cfg, deps = {}) {
  const call = deps.call || callDaemon
  const targetOf = deps.targetPathOf || targetPathOf
  const cache = deps.cache || createReadCache()
  return async function preExecute(exec, next) {
    const downstream = await next()
    if (downstream && downstream.kind !== 'allow') return downstream
    if (!cfg.preTools.includes(exec && exec.name)) return downstream

    const absPath = targetOf(exec)
    if (!absPath) return downstream

    // 期望指纹取「该 agent 上次 read 到的真值」；无记录则不复核（新文件/未读先写），只做写前快照。
    const expected = cacheMap(cache, exec).get(absPath) || null

    const req = buildPreRequest(exec, absPath, expected)
    let resp
    try {
      resp = await call(cfg.socketPath, '/pre', req, cfg.timeoutMs)
    } catch (err) {
      if (cfg.failOpen === true) {
        warnDegraded('pre', err && err.code === 'TOOLGATE_TIMEOUT' ? 'govern_timeout' : 'govern_unavailable', exec, err, undefined, cfg)
        return downstream
      }
      return {
        kind: 'deny',
        reason: `toolgate pre 不可用：${err.message}`,
        info: { name: 'ToolgatePreUnavailable', code: 'TOOLGATE_UNAVAILABLE' },
      }
    }
    if (resp && resp.decision === 'block') return denyFromPre(resp, absPath)
    return downstream
  }
}

/**
 * Cordis 插件入口：按配置挂两个接缝。
 * @param {import('@deepseek-ai/cordis').Context} ctx
 * @param {Partial<typeof CONFIG_DEFAULTS>} [config]
 */
/**
 * §18.7：把插件开关与 core 六槽位诊断拼成「已有 / 缺失」两栏。
 * core 快照为 null 时只报「core 能力未知」，不用插件开关冒充槽位绑定。
 * @param {typeof CONFIG_DEFAULTS} cfg
 * @param {any|null} coreSnapshot GET /capabilities 的响应
 */
export function describePluginCapabilities(cfg, coreSnapshot) {
  const present = []
  const missing = []
  const flag = (name, on, nextStep) => {
    if (on) present.push(name)
    else missing.push({ name, nextStep })
  }
  flag('govern', cfg.govern === true, '在插件 config 里设 govern=true')
  flag('pre', cfg.pre === true, '在插件 config 里设 pre=true')
  flag('delegate', cfg.delegate === true, '在插件 config 里设 delegate=true')
  flag('ptcMetrics', cfg.ptcMetrics === true, '在插件 config 里设 ptcMetrics=true')
  if (coreSnapshot && coreSnapshot.ok === true) {
    for (const slot of coreSnapshot.available || []) present.push(`core:${slot}`)
    for (const item of coreSnapshot.missing || []) {
      const steps = Array.isArray(item.nextSteps) ? item.nextSteps.join('；') : ''
      missing.push({
        name: `core:${item.slot}`,
        reason: item.reason,
        nextStep: steps || '按 core 提示补齐槽位配置后重启 daemon',
      })
    }
  } else {
    missing.push({
      name: 'core:capabilities',
      nextStep: '检查 socketPath 与 daemon 是否启动；core 配置改动需重启 daemon',
    })
  }
  return { present, missing }
}

/** 把能力报告压成宿主日志可读的四段式：生效配置 / 已有 / 缺失。 */
export function formatCapabilityReport(cfg, report) {
  const effective = {
    socketPath: cfg.socketPath,
    govern: cfg.govern,
    pre: cfg.pre,
    delegate: cfg.delegate,
    slmPrefer: cfg.slmPrefer,
    intent: cfg.intent,
    isolation: cfg.isolation,
    ptcMetrics: cfg.ptcMetrics,
  }
  const lines = [
    `[toolgate] 生效配置：${JSON.stringify(effective)}`,
    `[toolgate] 已有能力：${report.present.join(', ') || '无'}`,
  ]
  if (report.missing.length === 0) lines.push('[toolgate] 缺失能力：无')
  else
    for (const item of report.missing) {
      const reason = item.reason ? ` (${item.reason})` : ''
      lines.push(`[toolgate] 缺失能力：${item.name}${reason} → ${item.nextStep}`)
    }
  return lines.join('\n')
}

/** §18.7：apply 时异步取一次 core 诊断并输出报告；失败只进报告，不影响治理。 */
export async function reportCapabilities(cfg, deps = {}) {
  const call = deps.call || callDaemon
  let snapshot = null
  try {
    snapshot = await call(cfg.socketPath, '/capabilities', undefined, 2000, 'GET')
  } catch {
    /* daemon 不可达：缺失项由 describePluginCapabilities 给下一步 */
  }
  const report = describePluginCapabilities(cfg, snapshot)
  const text = formatCapabilityReport(cfg, report)
  if (typeof deps.log === 'function') deps.log(text)
  else console.info(text)
  return report
}

export function apply(ctx, config = {}, deps = {}) {
  const cfg = { ...CONFIG_DEFAULTS, ...(config || {}) }
  const cache = createReadCache()

  // 可选按需拉起 daemon：只在显式开启时包装 call，外部启动的实例不受管理。
  let managedCall = deps.call || callDaemon
  let supervisor = null
  if (cfg.daemonManage && !deps.call) {
    supervisor = createDaemonSupervisor(cfg, deps)
    const rawCall = callDaemon
    managedCall = async (socketPath, route, payload, timeoutMs, method) => {
      try {
        await supervisor.ensure()
        const out = await rawCall(socketPath, route, payload, timeoutMs, method)
        supervisor.touched()
        return out
      } catch (err) {
        // 启动/连接失败保留原错误语义（fail-closed 由下游处理器决定）。
        throw err
      }
    }
    if (typeof ctx.effect === 'function') ctx.effect(() => () => { void supervisor.stop() })
  }

  // 读侧要视觉/摘要增强时起回环委派服务；起不来则静默降级 L0，不阻断工具。
  let delegate = null
  if (cfg.govern && cfg.delegate) {
    delegate = createDelegateServer(cfg, {
      getLlm: () => resolveServices(ctx).llm,
      getSelection: () => resolveServices(ctx).selection,
    })
    delegate.listen().catch(() => {
      /* 回调不可用：daemon 侧会降级为 L0 元信息档 */
    })
    // 启动预热：把会话模型冷启挪到插件加载后的空闲时刻（§18.7），避免首个真实请求承担冷启。
    if (cfg.warmup) {
      const delay = cfg.warmupDelayMs ?? 3000
      const timer = setTimeout(() => {
        warmupDelegate(cfg, {
          getLlm: () => resolveServices(ctx).llm,
          getSelection: () => resolveServices(ctx).selection,
        }).catch(() => {
          /* 预热失败不影响治理 */
        })
      }, delay)
      if (timer && typeof timer.unref === 'function') timer.unref()
      if (typeof ctx.effect === 'function') ctx.effect(() => () => clearTimeout(timer))
    }
    if (typeof ctx.effect === 'function') ctx.effect(() => () => delegate.close())
  }

  if (cfg.govern) ctx.on('tools/post-execute', createPostHandler(cfg, { cache, delegate, call: managedCall }))
  if (cfg.pre) ctx.on('tools/pre-execute', createPreHandler(cfg, { cache, call: managedCall }))

  // 只读监控路由（§15.6）：供插件页 browser half 取数；webServer 不存在（headless/CLI）时静默跳过。
  if (cfg.metricsHttp && ctx.webServer && typeof ctx.webServer.register === 'function' && typeof ctx.effect === 'function') {
    ctx.effect(() => ctx.webServer.register({
      kind: 'exact',
      path: cfg.metricsPath || '/toolgate/metrics',
      // 只读但含本机观测计数：默认 required（浏览器已连接 Peer），不对外匿名开放（§17）。
      auth: 'required',
      handler: createMetricsHandler(cfg, { call: managedCall }),
    }))
    // 按需明细：排查时才请求，默认面板不读；同 required 认证。
    ctx.effect(() => ctx.webServer.register({
      kind: 'exact',
      path: `${cfg.metricsPath || '/toolgate/metrics'}/detail`,
      auth: 'required',
      handler: createMetricsHandler(cfg, { call: managedCall }, 'detail'),
    }))
    // §18.7 设置页验证按钮：POST 转发到 daemon /capabilities/verify；同 required 认证。
    ctx.effect(() => ctx.webServer.register({
      kind: 'exact',
      path: `${cfg.metricsPath || '/toolgate/metrics'}/verify`,
      auth: 'required',
      handler: createVerifyHandler(cfg, { call: managedCall }),
    }))
  }

  // 插件卸载：等待监控异步写入落盘（避免丢最后几条），再释放 keep-alive agent。
  if (typeof ctx.effect === 'function') ctx.effect(() => async () => {
    await flushMonitor()
    releaseDaemonAgent(cfg.socketPath)
  })

  // §18.7：设置页保存槽位后写回 core 配置；配置真变化时自动重启自管 daemon。
  // 不再有外部常驻档 —— daemon 生命周期归适配器管（§18.2），无变化/校验失败不重启。
  if (cfg.slotBindings && Object.keys(cfg.slotBindings).length > 0) {
    const restartFn = (supervisor && typeof supervisor.stop === 'function')
      ? async () => {
        await supervisor.stop()
        await supervisor.ensure()
        return { action: 'managed-restart', message: '已自动重启 daemon 使新配置生效' }
      }
      : undefined
    void writeSlotConfig(cfg, cfg.slotBindings, { restart: restartFn }).then((res) => {
      const log = typeof deps.log === 'function' ? deps.log : console.info
      if (!res.ok) { console.warn(`[toolgate] 槽位配置失败：${res.error || res.reason}`); return }
      log(`[toolgate] 槽位配置：${describePending(cfg, res.slots || [])}`)
      if (res.restart && res.restart.message) log(`[toolgate] daemon：${res.restart.message}`)
      void reportCapabilities(cfg, { ...deps, call: managedCall })
    }).catch((err) => console.warn(`[toolgate] 槽位配置异常：${err && err.message || err}`))
  }

  void reportCapabilities(cfg, { ...deps, call: managedCall })
  const refreshMs = cfg.capabilityRefreshMs ?? 5000
  if (refreshMs > 0) {
    const timer = setInterval(() => { void reportCapabilities(cfg, { ...deps, call: managedCall }) }, refreshMs)
    if (timer && typeof timer.unref === 'function') timer.unref()
    if (typeof ctx.effect === 'function') ctx.effect(() => () => clearInterval(timer))
  }
}
