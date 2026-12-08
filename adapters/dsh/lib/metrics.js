/**
 * 监控聚合（§15.6 / §18.7）：把 daemon `/stats` 与三份 JSONL 汇总成一份只读快照，
 * 供插件页（browser half）通过 Host HTTP 路由读取。
 *
 * 纪律：只做确定性折叠，不参与治理决策、不回写模型上下文；只落/转发已存在的
 * 观测字段，不产生新原文（与 decisions.jsonl「只存哈希不存原文」一致）。
 * @module @toolgate/dsh-adapter/lib/metrics
 */

import { createReadStream } from 'node:fs'
import { readFile } from 'node:fs/promises'
import { readState, snapshotView } from './metrics-state.js'
import { homedir } from 'node:os'
import { join } from 'node:path'

/** 默认日志落点（与 index.js 的 notePtcDispatch / warnDegraded 一致）。 */
export const DEFAULT_LOG_PATHS = Object.freeze({
  degraded: join(homedir(), '.toolgate', 'degraded.jsonl'),
  ptc: join(homedir(), '.toolgate', 'ptc.jsonl'),
  decisions: join(homedir(), '.toolgate', 'logs', 'decisions.jsonl'),
  govern: join(homedir(), '.toolgate', 'govern.jsonl'),
  state: join(homedir(), '.toolgate', 'govern-state.json'),
})

/** 单个 JSONL 最多读多少行（尾部），避免大日志拖慢页面打开。 */
const MAX_LINES = 500

/**
 * 读 JSONL 尾部 N 行；文件缺失或坏行跳过（观测不进主路径）。
 * @param {string} path
 * @param {number} [limit]
 * @returns {Promise<Array<Record<string, unknown>>>}
 */
export async function readJsonl(path, limit = MAX_LINES) {
  let text
  try {
    text = await readFile(path, 'utf8')
  } catch {
    return []
  }
  const lines = text.split('\n').filter((l) => l.trim() !== '')
  const tail = lines.length > limit ? lines.slice(lines.length - limit) : lines
  const out = []
  for (const line of tail) {
    try {
      const value = JSON.parse(line)
      if (value && typeof value === 'object') out.push(value)
    } catch {
      /* 坏行跳过，不影响其余记录 */
    }
  }
  return out
}

/**
 * 流式逐行读 JSONL，对每行调用 visit；文件缺失视为空。
 * 与 readJsonl（尾部 N 行）不同，这里用于「累计不丢」的全量聚合，内存恒定。
 * @param {string} path
 * @param {(row:Record<string, unknown>)=>void} visit
 */
export async function streamJsonl(path, visit) {
  let stream
  try {
    stream = createReadStream(path, { encoding: 'utf8' })
  } catch {
    return
  }
  let pending = ''
  for await (const chunk of stream) {
    pending += chunk
    let nl
    while ((nl = pending.indexOf('\n')) >= 0) {
      const line = pending.slice(0, nl)
      pending = pending.slice(nl + 1)
      if (!line.trim()) continue
      try {
        const value = JSON.parse(line)
        if (value && typeof value === 'object') visit(value)
      } catch {
        /* 坏行跳过 */
      }
    }
  }
}

/**
 * 从 govern.jsonl 全量聚合出持久 totals / byShape / slots / degradations（§18.7）。
 * daemon 空闲退出后 /stats 清零，但这里累计不丢——这是「监控数据避免丢失」的落点。
 * @param {string} path
 */
export async function foldGovernLog(path) {
  const totals = { requests: 0, bytesIn: 0, bytesOut: 0, estTokensIn: 0, estTokensOut: 0, latencyMs: 0 }
  const byShape = new Map()
  const slots = new Map()
  const degradations = new Map()
  const latencies = []

  const shapeOf = (row) => (typeof row.shape === 'string' ? row.shape : 'unknown')
  const bucket = (map, key) => {
    let b = map.get(key)
    if (!b) { b = { requests: 0, bytesIn: 0, bytesOut: 0, estTokensIn: 0, estTokensOut: 0, latencyMs: 0 }; map.set(key, b) }
    return b
  }
  const add = (b, row) => {
    const n = (v) => (Number.isFinite(v) ? v : 0)
    b.requests += 1
    b.bytesIn += n(row.bytesIn)
    b.bytesOut += n(row.bytesOut)
    b.estTokensIn += n(row.estTokensIn)
    b.estTokensOut += n(row.estTokensOut)
    b.latencyMs += n(row.latencyMs)
  }

  await streamJsonl(path, (row) => {
    add(totals, row)
    add(bucket(byShape, shapeOf(row)), row)
    latencies.push(Number.isFinite(row.latencyMs) ? row.latencyMs : 0)
    if (latencies.length > 1024) latencies.shift()
    const status = row.slmStatus && typeof row.slmStatus === 'object' ? row.slmStatus : {}
    for (const [slot, state] of Object.entries(status)) {
      const counts = bucket(slots, slot)
      if (state === 'local' || state === 'delegated' || state === 'unavailable') counts[state] = (counts[state] || 0) + 1
    }
    const notices = Array.isArray(row.notices) ? row.notices : []
    for (const notice of notices) {
      const code = notice && typeof notice.code === 'string' ? notice.code : 'UNKNOWN'
      const slot = notice && notice.params && typeof notice.params.slot === 'string' ? notice.params.slot : null
      const key = slot ? `${code}:${slot}` : code
      degradations.set(key, (degradations.get(key) || 0) + 1)
    }
  })

  const sorted = latencies.slice().sort((a, b) => a - b)
  const p95 = sorted.length ? sorted[Math.ceil(sorted.length * 0.95) - 1] : 0
  return {
    totals: {
      ...totals,
      estSavedTokens: totals.estTokensIn - totals.estTokensOut,
      avgLatencyMs: totals.requests ? Math.trunc(totals.latencyMs / totals.requests) : 0,
      p95LatencyMs: p95,
    },
    byShape: Object.fromEntries(byShape),
    slots: Object.fromEntries(slots),
    degradations: Object.fromEntries(degradations),
  }
}

/**
 * 把 daemon /stats 的 totals 折成展示用的指标（4 B/token 口径，§18.7）。
 * @param {any} stats
 */
export function foldTotals(stats) {
  const t = stats && stats.totals ? stats.totals : {}
  const num = (v) => (Number.isFinite(v) ? v : 0)
  const bytesIn = num(t.bytesIn)
  const bytesOut = num(t.bytesOut)
  return {
    requests: num(t.requests),
    bytesIn,
    bytesOut,
    estTokensIn: num(t.estTokensIn),
    estTokensOut: num(t.estTokensOut),
    estSavedTokens: Number.isFinite(t.estSavedTokens) ? t.estSavedTokens : Math.trunc(bytesIn / 4) - Math.trunc(bytesOut / 4),
    latencyMs: num(t.latencyMs),
    avgLatencyMs: num(t.avgLatencyMs),
    p95LatencyMs: num(t.p95LatencyMs),
  }
}

/**
 * 按 rootHash 折叠 PTC 往返：模型可见结果数（nested=false）与 PTC 子调用数。
 * @param {Array<Record<string, unknown>>} rows
 */
export function foldPtc(rows) {
  const groups = new Map()
  for (const row of rows) {
    const key = typeof row.rootHash === 'string' ? row.rootHash : '(unknown)'
    let g = groups.get(key)
    if (!g) {
      g = { rootHash: key, dispatches: 0, modelVisible: 0, nested: 0, governed: 0 }
      groups.set(key, g)
    }
    g.dispatches += 1
    if (row.nested === true) g.nested += 1
    else g.modelVisible += 1
    if (row.governed === true) g.governed += 1
  }
  const roots = [...groups.values()]
  return {
    dispatches: roots.reduce((n, g) => n + g.dispatches, 0),
    modelVisible: roots.reduce((n, g) => n + g.modelVisible, 0),
    nested: roots.reduce((n, g) => n + g.nested, 0),
    governed: roots.reduce((n, g) => n + g.governed, 0),
    roots: roots.length,
    recent: roots.slice(-20).reverse(),
  }
}

/**
 * 折叠降级/观测日志为计数（不返回原文，只返回 code/reason 与数量）。
 * @param {Array<Record<string, unknown>>} rows
 */
export function foldEvents(rows) {
  const counts = new Map()
  for (const row of rows) {
    const code = typeof row.code === 'string' ? row.code : 'UNKNOWN'
    const reason = typeof row.reason === 'string' ? row.reason : ''
    const key = reason ? `${code}:${reason}` : code
    counts.set(key, (counts.get(key) || 0) + 1)
  }
  return [...counts.entries()]
    .map(([key, count]) => ({ key, count }))
    .sort((a, b) => b.count - a.count)
}

/**
 * 汇总一次监控快照。deps 可注入以便单测不依赖真实文件。
 * @param {typeof import('./metrics.js').DEFAULT_LOG_PATHS} paths
 * @param {{call?: (socket:string, route:string, payload:any, timeoutMs:number, method:string)=>Promise<any>, socketPath?: string}} deps
 */
export async function collectMetrics(cfg, paths = DEFAULT_LOG_PATHS, deps = {}) {
  const call = deps.call
  let stats = null
  let daemonError = null
  if (typeof call === 'function') {
    try {
      stats = await call(cfg.socketPath || join(homedir(), '.toolgate', 'daemon.sock'), '/stats', {}, 3000, 'GET')
    } catch (err) {
      daemonError = String(err && err.message ? err.message : err)
    }
  }
  // 快照优先：恒定大小小文件，界面刷新 O(1)，不随治理次数增长而变慢。
  // 快照缺失（老版本/损坏）时回退到明细全量聚合，再由下一次写入重建快照。
  // 只读快照：界面需要的是统计，不是明细；明细按需走 collectMetricsDetail。
  // 快照缺失（老版本/损坏）时回退明细全量聚合，再由下一次写入重建快照。
  const state = await readState(cfg.governStatePath || paths.state)
  const fallbackCounts = state ? null : await foldCountsFromLogs({
    ptc: cfg.ptcLogPath || paths.ptc, decisions: paths.decisions,
  })
  const persisted = state
    ? {
        totals: snapshotView(state),
        byShape: state.byShape || {}, slots: state.slots || {}, degradations: state.degradations || {},
        slotEffects: state.slotEffects || {},
        ptc: state.ptc || { dispatches: 0, modelVisible: 0, nested: 0, governed: 0 },
        decisions: state.decisions || { records: 0, lowConfidence: 0 },
      }
    : await foldGovernLog(cfg.governLogPath || paths.govern)
  // 降级计数由 daemon /stats 的 degradations 提供（进程内）；快照的 degradations 是跨进程累计。
  // 快照无记录时 ptc/decisions 无累计来源，记 0 并如实标注 source。
  if (!persisted.ptc) persisted.ptc = fallbackCounts ? fallbackCounts.ptc : { dispatches: 0, modelVisible: 0, nested: 0, governed: 0 }
  if (!persisted.decisions) persisted.decisions = fallbackCounts ? fallbackCounts.decisions : { records: 0, lowConfidence: 0 }
  // 持久聚合优先：daemon 空闲退出/重启后 /stats 清零，但快照/明细累计不丢。
  // 无记录时（老版本/未启用）退回 /stats 的实时口径。
  const usePersisted = persisted.totals.requests > 0
  const live = foldTotals(stats)
  return {
    ok: true,
    ts: new Date().toISOString(),
    note: '4 B/token 估算；estSavedTokens 不含增强模型成本，不是净省（§18.7）',
    source: usePersisted ? (state ? 'govern-state.json' : 'govern.jsonl') : 'daemon.stats',
    daemonError,
    totals: usePersisted ? persisted.totals : live,
    live: { totals: live, byShape: stats?.byShape || {}, slots: stats?.slots || {} },
    byShape: usePersisted ? persisted.byShape : (stats?.byShape || {}),
    slots: usePersisted ? persisted.slots : (stats?.slots || {}),
    slotEffects: usePersisted ? (persisted.slotEffects || {}) : {},
    degradations: usePersisted ? persisted.degradations : (stats?.degradations || {}),
    ptc: persisted.ptc,
    decisions: persisted.decisions,
  }
}

/**
 * 快照缺失时的回退：从明细流式计数（不保留行，内存恒定）。
 * @param {{ptc?:string, degraded?:string, decisions?:string}} paths
 */
export async function foldCountsFromLogs(paths) {
  let ptc = { dispatches: 0, modelVisible: 0, nested: 0, governed: 0 }
  let decisions = { records: 0, lowConfidence: 0 }
  await streamJsonl(paths.ptc, (row) => {
    ptc.dispatches += 1
    if (row.nested === true) ptc.nested += 1
    else ptc.modelVisible += 1
    if (row.governed === true) ptc.governed += 1
  })
  await streamJsonl(paths.decisions, (row) => {
    decisions.records += 1
    if (typeof row.confidence === 'number' && row.confidence < 0.6) decisions.lowConfidence += 1
  })
  return { ptc, decisions }
}

/**
 * 按需明细（§15.6）：只在排查时请求，默认面板不读、不展示。
 * @param {string} kind 'ptc' | 'degraded' | 'decisions'
 * @param {number} [limit] 尾部行数
 */
export async function collectMetricsDetail(cfg, kind, limit = 200, paths = DEFAULT_LOG_PATHS) {
  const map = {
    ptc: cfg.ptcLogPath || paths.ptc,
    degraded: cfg.degradedLogPath || paths.degraded,
    decisions: paths.decisions,
  }
  if (!(kind in map)) return { ok: false, error: `未知明细类型：${kind}` }
  const rows = await readJsonl(map[kind], limit)
  return { ok: true, kind, count: rows.length, rows }
}

/**
 * Host HTTP 路由 handler（GET /toolgate/metrics 返回统计；/toolgate/metrics/detail 按需明细）。
 * @param {any} cfg
 * @param {any} deps
 */
export function createMetricsHandler(cfg, deps = {}, kind = 'stats') {
  return async (req, res) => {
    try {
      let payload
      if (kind === 'stats') {
        payload = await collectMetrics(cfg, DEFAULT_LOG_PATHS, deps)
      } else {
        const url = new URL(String(req && req.url || '/'), 'http://localhost')
        const requested = url.searchParams.get('kind') || kind
        const limit = Number(url.searchParams.get('limit')) || 200
        payload = await collectMetricsDetail(cfg, requested, limit, DEFAULT_LOG_PATHS)
      }
      const body = JSON.stringify(payload)
      res.writeHead(200, {
        'content-type': 'application/json; charset=utf-8',
        'content-length': Buffer.byteLength(body),
        'cache-control': 'no-store',
        'x-content-type-options': 'nosniff',
      })
      res.end(body)
    } catch (err) {
      const body = JSON.stringify({ ok: false, error: String(err && err.message ? err.message : err) })
      res.writeHead(500, { 'content-type': 'application/json; charset=utf-8', 'content-length': Buffer.byteLength(body) })
      res.end(body)
    }
  }
}
