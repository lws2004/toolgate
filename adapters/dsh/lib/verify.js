/**
 * 宿主 HTTP 路由：把设置页「验证」按钮的请求转发到 daemon `/capabilities/verify`（§18.7）。
 *
 * 纪律：运维管理面转发，不是工具、不参与治理、不回写模型上下文；只回传 daemon 的
 * 结构化结果（slot / outcome / state / reason），不产生新原文。认证由宿主路由 required 承担。
 * @module @toolgate/dsh-adapter/lib/verify
 */

/** 只接受白名单槽位名；未知名字忽略，空数组 = daemon 全验。 */
const SLOTS = new Set(['classify', 'decide', 'embedding', 'rerank', 'summarize', 'vision'])

/** 从请求体取 slots；非法 body 按空数组（全验）处理，不报错。 */
export function parseVerifyBody(raw) {
  try {
    const parsed = JSON.parse(String(raw || '{}'))
    const names = Array.isArray(parsed.slots) ? parsed.slots : []
    return { slots: names.filter((n) => typeof n === 'string' && SLOTS.has(n)) }
  } catch {
    return { slots: [] }
  }
}

/**
 * Host HTTP handler（POST /toolgate/capabilities/verify）：转发到 daemon。
 * @param {any} cfg 插件配置
 * @param {any} deps { call }
 */
export function createVerifyHandler(cfg, deps = {}) {
  const call = deps.call
  return async (req, res) => {
    const reply = (status, payload) => {
      const body = JSON.stringify(payload)
      res.writeHead(status, {
        'content-type': 'application/json; charset=utf-8',
        'content-length': Buffer.byteLength(body),
        'cache-control': 'no-store',
        'x-content-type-options': 'nosniff',
      })
      res.end(body)
    }
    try {
      const chunks = []
      for await (const chunk of req) chunks.push(chunk)
      const body = parseVerifyBody(Buffer.concat(chunks).toString('utf8'))
      const snapshot = await call(cfg.socketPath, '/capabilities/verify', body, 120000, 'POST')
      reply(200, { ok: true, results: Array.isArray(snapshot && snapshot.results) ? snapshot.results : [] })
    } catch (err) {
      reply(200, { ok: false, results: [], error: String(err && err.message ? err.message : err) })
    }
  }
}
