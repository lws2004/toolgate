/**
 * 恒定大小的监控累计快照（§18.7）：界面刷新只读一个小 JSON，不随治理次数增长。
 *
 * 写入用「临时文件 + rename」原子替换，避免半写；明细 govern.jsonl 仍逐行 append
 * 供核对，但达到阈值即轮转为 .1（只保留一代），不让单文件无限增长。
 * 快照丢损时可由明细重建（rebuild），两种落点都不进治理主路径。
 * @module @toolgate/dsh-adapter/lib/metrics-state
 */

import { existsSync } from 'node:fs'
import { readFile, rename, writeFile } from 'node:fs/promises'
import { dirname } from 'node:path'

const VERSION = 1
const LATENCY_LIMIT = 1024

/** 空快照（结构固定，大小恒定）。 */
export function emptyState() {
  return {
    version: VERSION,
    totals: { requests: 0, bytesIn: 0, bytesOut: 0, estTokensIn: 0, estTokensOut: 0, latencyMs: 0 },
    byShape: {}, slots: {}, degradations: {}, latencies: [],
    /**
     * 按槽位的效果归因（§15.6）：只统计 slmStatus 为 local/delegated（实际参与）的槽位，
     * 一次治理多槽位参与时各桶都记（归因计数，非互斥分配）。
     */
    slotEffects: {},
    /** PTC 往返计数（§15.6）：dispatch / 模型可见 / 子调用 / 实际治理 / 根。 */
    ptc: { dispatches: 0, modelVisible: 0, nested: 0, governed: 0 },
    /** decide 判定计数（§15.2）：记录数与低置信数。 */
    decisions: { records: 0, lowConfidence: 0 },
  }
}

/** 把一次治理记录折进快照；原地修改并返回同一对象。 */
export function accumulate(state, row) {
  const n = (v) => (Number.isFinite(v) ? v : 0)
  const add = (b) => {
    b.requests = (b.requests || 0) + 1
    b.bytesIn = (b.bytesIn || 0) + n(row.bytesIn)
    b.bytesOut = (b.bytesOut || 0) + n(row.bytesOut)
    b.estTokensIn = (b.estTokensIn || 0) + n(row.estTokensIn)
    b.estTokensOut = (b.estTokensOut || 0) + n(row.estTokensOut)
    b.latencyMs = (b.latencyMs || 0) + n(row.latencyMs)
  }
  add(state.totals)
  const shape = typeof row.shape === 'string' ? row.shape : 'unknown'
  if (!state.byShape[shape]) state.byShape[shape] = { requests: 0, bytesIn: 0, bytesOut: 0, estTokensIn: 0, estTokensOut: 0, latencyMs: 0 }
  add(state.byShape[shape])
  state.latencies.push(n(row.latencyMs))
  if (state.latencies.length > LATENCY_LIMIT) state.latencies.splice(0, state.latencies.length - LATENCY_LIMIT)
  const status = row.slmStatus && typeof row.slmStatus === 'object' ? row.slmStatus : {}
  for (const [slot, value] of Object.entries(status)) {
    if (value !== 'local' && value !== 'delegated' && value !== 'unavailable') continue
    if (!state.slots[slot]) state.slots[slot] = { local: 0, delegated: 0, unavailable: 0 }
    state.slots[slot][value] = (state.slots[slot][value] || 0) + 1
  }
  // 槽位效果：只按实际参与（local/delegated）的槽位归因，便于核查哪个槽位省了多少。
  if (!state.slotEffects) state.slotEffects = {}
  for (const [slot, value] of Object.entries(status)) {
    if (value !== 'local' && value !== 'delegated') continue
    if (!state.slotEffects[slot]) state.slotEffects[slot] = { requests: 0, bytesIn: 0, bytesOut: 0, estTokensIn: 0, estTokensOut: 0, latencyMs: 0, local: 0, delegated: 0 }
    const e = state.slotEffects[slot]
    add(e)
    e[value] = (e[value] || 0) + 1
  }
  for (const notice of (Array.isArray(row.notices) ? row.notices : [])) {
    const code = notice && typeof notice.code === 'string' ? notice.code : 'UNKNOWN'
    const slot = notice && notice.params && typeof notice.params.slot === 'string' ? notice.params.slot : null
    const key = slot ? `${code}:${slot}` : code
    state.degradations[key] = (state.degradations[key] || 0) + 1
  }
  // PTC 与判定计数也进快照：否则从明细尾部 500 行算会封顶，不满足「准」。
  if (row.ptc && typeof row.ptc === 'object') {
    const p = state.ptc || (state.ptc = { dispatches: 0, modelVisible: 0, nested: 0, governed: 0 })
    for (const k of ['dispatches', 'modelVisible', 'nested', 'governed']) p[k] = (p[k] || 0) + n(row.ptc[k])
  }
  if (row.decisions && typeof row.decisions === 'object') {
    const d = state.decisions || (state.decisions = { records: 0, lowConfidence: 0 })
    d.records = (d.records || 0) + n(row.decisions.records)
    d.lowConfidence = (d.lowConfidence || 0) + n(row.decisions.lowConfidence)
  }
  return state
}

/** 把快照折成展示口径（与 §18.7 一致）。 */
export function snapshotView(state) {
  const t = state.totals || {}
  const sorted = (state.latencies || []).slice().sort((a, b) => a - b)
  return {
    requests: t.requests || 0,
    bytesIn: t.bytesIn || 0,
    bytesOut: t.bytesOut || 0,
    estTokensIn: t.estTokensIn || 0,
    estTokensOut: t.estTokensOut || 0,
    estSavedTokens: (t.estTokensIn || 0) - (t.estTokensOut || 0),
    latencyMs: t.latencyMs || 0,
    avgLatencyMs: t.requests ? Math.trunc(t.latencyMs / t.requests) : 0,
    p95LatencyMs: sorted.length ? sorted[Math.ceil(sorted.length * 0.95) - 1] : 0,
  }
}

/** 读快照；缺失/坏版本/损坏返回 null（调用方回退到明细重建）。 */
export async function readState(path) {
  try {
    const parsed = JSON.parse(await readFile(path, 'utf8'))
    if (!parsed || parsed.version !== VERSION || !parsed.totals) return null
    return parsed
  } catch {
    return null
  }
}

/** 原子写快照：先写 .tmp 再 rename（同目录，原子替换）。 */
export async function writeState(path, state) {
  const tmp = `${path}.tmp`
  await writeFile(tmp, JSON.stringify(state), 'utf8')
  await rename(tmp, path)
}

/** 读-改-写一次（串行调用者保证无并发；适配器治理链是单线程 await 序列）。 */
export async function updateState(path, row, base = undefined) {
  const state = base || (await readState(path)) || emptyState()
  accumulate(state, row)
  await writeState(path, state)
  return state
}

/** 从明细 govern.jsonl 全量重建快照（快照丢失时的自愈）。 */
export async function rebuildState(statePath, logPath, streamJsonl) {
  const state = emptyState()
  await streamJsonl(logPath, (row) => accumulate(state, row))
  await writeState(statePath, state)
  return state
}

/** 明细轮换：超阈值时把 govern.jsonl 改名为 .1（只保留一代）。 */
export function rotateIfLarge(logPath, bytes, sizeLimit, deps = {}) {
  if (!existsSync(logPath)) return false
  const inspect = deps.stat || (() => null)
  const move = deps.rename || (() => {})
  let info = null
  try { info = inspect(logPath) } catch { return false }
  if (!info || !Number.isFinite(info.size) || info.size < sizeLimit) return false
  try { move(logPath, `${logPath}.1`, true) } catch { /* 轮换失败不影响写入 */ }
  return true
}
