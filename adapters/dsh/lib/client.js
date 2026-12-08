window.__ModuleLoader__.load({id:'@toolgate/dsh-adapter',factory:require=>{var module={exports:{}};var exports=module.exports;Object.defineProperty(exports,Symbol.toStringTag,{value:'Module'});
const PACKAGE_ID = '@toolgate/dsh-adapter'
const METRICS_PATH = '/toolgate/metrics'
const VERIFY_PATH = '/toolgate/metrics/verify'

/** 监控路由的响应形状（只含聚合计数与哈希，不含原文）。 */
function emptySnapshot() {
  return {
    ok: false,
    ts: '',
    daemonError: null,
    totals: { requests: 0, bytesIn: 0, bytesOut: 0, estTokensIn: 0, estTokensOut: 0, estSavedTokens: 0, avgLatencyMs: 0, p95LatencyMs: 0 },
    ptc: { dispatches: 0, modelVisible: 0, nested: 0, governed: 0 },
    degradations: {},
    slotEffects: {},
    decisions: { records: 0, lowConfidence: 0 },
  }
}

/** 拉一次监控快照；失败返回带 error 的空快照，不让页面崩。 */
async function fetchMetrics(React) {
  const { useEffect, useState } = React
  const [state, setState] = useState(() => ({ loading: true, data: emptySnapshot(), error: '' }))
  useEffect(() => {
    let alive = true
    const load = async () => {
      try {
        const res = await fetch(METRICS_PATH, { headers: { accept: 'application/json' } })
        if (!res.ok) throw new Error(`HTTP ${res.status}`)
        const data = await res.json()
        if (alive) setState({ loading: false, data: { ...emptySnapshot(), ...data }, error: '' })
      } catch (err) {
        if (alive) setState({ loading: false, data: emptySnapshot(), error: String(err && err.message ? err.message : err) })
      }
    }
    void load()
    const timer = setInterval(() => void load(), 5000)
    return () => { alive = false; clearInterval(timer) }
  }, [])
  return state
}

/** 把数字格式化成可读文本（原始值也保留在 title，便于核对）。 */
function fmt(value) {
  if (typeof value !== 'number' || !Number.isFinite(value)) return '—'
  return value.toLocaleString('zh-CN')
}

/** 一行 键值；value 可以是数字或已格式化字符串。 */
function row(React, label, value) {
  const h = React.createElement
  const text = typeof value === 'number' ? fmt(value) : String(value ?? '—')
  return h('div', { key: label, style: { display: 'flex', justifyContent: 'space-between', gap: 12, padding: '2px 0' } },
    h('span', null, label),
    h('span', null, text),
  )
}

/** 监控 section：只在自己的 bundle 详情页渲染。 */
function MetricsSection(React) {
  const h = React.createElement
  return function Section({ subject }) {
    if (!subject || subject.kind !== 'bundle' || subject.pkg?.name !== PACKAGE_ID) return null
    const { loading, data, error } = fetchMetrics(React)
    const t = data.totals || {}
    const p = data.ptc || {}
    const d = data.decisions || {}
    const saved = t.estSavedTokens
    return h('section', { 'data-toolgate-metrics': 'true', style: { marginTop: 16, borderTop: '1px solid var(--border, #8884)', paddingTop: 12 } },
      h('h3', null, 'toolgate 监控'),
      loading ? h('p', null, '加载中…') : null,
      error ? h('p', { role: 'alert' }, `读取失败：${error}`) : null,
      h('div', { style: { display: 'grid', gridTemplateColumns: 'repeat(auto-fit, minmax(180px, 1fr))', gap: 12 } },
        h('div', null,
          h('h4', null, '治理总量'),
          row(React, '请求数', t.requests),
          row(React, '字节入 → 出', `${fmt(t.bytesIn)} → ${fmt(t.bytesOut)}`),
          row(React, '估算 token 入 / 出', `${fmt(t.estTokensIn)} / ${fmt(t.estTokensOut)}`),
          row(React, '估算节省 token', saved),
          row(React, '平均 / P95 延迟(ms)', `${fmt(t.avgLatencyMs)} / ${fmt(t.p95LatencyMs)}`),
        ),
        h('div', null,
          h('h4', null, '调用覆盖（全模式）'),
          row(React, 'dispatch 总数', p.dispatches),
          row(React, '进上下文的结果', p.modelVisible),
          row(React, '程序内子调用', p.nested),
          row(React, '实际治理次数', p.governed),
        ),
        h('div', null,
          h('h4', null, '判定与降级'),
          row(React, 'decide 判定记录', d.records),
          row(React, '低置信(<0.6)', d.lowConfidence),
          row(React, '降级事件种类', Object.keys(data.degradations || {}).length),
        ),
        h('div', null,
          h('h4', null, '槽位效果（实际参与）'),
          ...Object.entries(data.slotEffects || {})
            .filter(([, e]) => e && e.requests > 0)
            .map(([slot, e]) => row(React, slot, `${fmt(e.requests)} 次 · 省 ${fmt((e.estTokensIn || 0) - (e.estTokensOut || 0))} tok`)),
        ),
      ),
      h('p', { style: { fontSize: 12, opacity: 0.7, marginTop: 8 } },
        '4 B/token 为估算；「估算节省」不含增强模型成本，不是净省。每 5 秒刷新。'),
    )
  }
}

/** 验证按钮：只在本包详情页出现；POST /toolgate/metrics/verify 后把结果渲染在按钮下。 */
function VerifyAction(React) {
  const h = React.createElement
  return function Action({ subject }) {
    if (!subject || subject.kind !== 'bundle' || subject.pkg?.name !== PACKAGE_ID) return null
    const [state, setState] = React.useState(() => ({ busy: false, results: [], error: '' }))
    const run = async () => {
      if (state.busy) return
      setState({ ...state, busy: true, error: '' })
      try {
        const res = await fetch(VERIFY_PATH, {
          method: 'POST',
          headers: { 'content-type': 'application/json', accept: 'application/json' },
          body: '{}',
        })
        if (!res.ok) throw new Error(`HTTP ${res.status}`)
        const data = await res.json()
        if (data.ok === false) throw new Error(data.error || '验证失败')
        setState({ busy: false, results: Array.isArray(data.results) ? data.results : [], error: '' })
      } catch (err) {
        setState({ busy: false, results: [], error: String(err && err.message ? err.message : err) })
      }
    }
    return h('div', { 'data-toolgate-verify': 'true', style: { display: 'flex', flexDirection: 'column', gap: 6 } },
      h('button', { type: 'button', disabled: state.busy, onClick: run }, state.busy ? '验证中…' : '验证槽位'),
      state.error ? h('span', { role: 'alert', style: { color: 'var(--danger, #c33)' } }, state.error) : null,
      ...state.results.map((r) => h('span', { key: r.slot, style: { fontSize: 12, opacity: 0.8 } },
        `${r.slot}: ${r.outcome}${r.reason ? ` — ${r.reason}` : ''}`,
      )),
    )
  }
}

/** 浏览器插件入口：注册监控 section 与验证按钮。 */
function apply(ctx) {
  // require 由 lazy-CJS factory 注入（loader 模块表，baseline 提供 react）。
  const React = require('react')
  if (!React || !ctx.slots) return
  const Section = MetricsSection(React)
  ctx.slots.inject('plugins.detail.section', () => ctx.slots.register({
    name: 'plugins.detail.section',
    id: `${PACKAGE_ID}#metrics`,
    order: 100,
  }, Section))
  const Action = VerifyAction(React)
  ctx.slots.inject('plugins.detail.actions', () => ctx.slots.register({
    name: 'plugins.detail.actions',
    id: `${PACKAGE_ID}#verify`,
    order: 100,
  }, Action))
}

const inject = []
exports.apply=apply;exports.inject=inject;return module.exports}});
// 由 scripts/build-client.mjs 从 src/client/index.js 生成，请勿手改。
