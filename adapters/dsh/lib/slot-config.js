/** 插件设置页 → core 配置文件的槽位写回（§18.7）。
 *  只改顶层 models / slots 两段；其它段原样保留。配置校验由 CLI 负责，失败不落盘。
 *  未配置（空 bindings）不写文件、不重启，不影响 §3.8 降级链。
 */
import { execFile } from 'node:child_process'
import { promisify } from 'node:util'
import { readFile, writeFile, rename, mkdir } from 'node:fs/promises'
import { dirname, join } from 'node:path'
import { homedir } from 'node:os'

const exec = promisify(execFile)
export const SLOTS = ['classify', 'decide', 'embedding', 'rerank', 'summarize', 'vision']

export function defaultConfigPath() {
  return join(homedir(), '.toolgate', 'config.yaml')
}

/** 把顶层段替换为新文本；其余段（含注释）原样保留。 */
function replaceSection(text, name, body) {
  const lines = text.split('\n')
  const start = lines.findIndex((l) => new RegExp(`^${name}:\\s*(#.*)?$`).test(l))
  if (start < 0) return `${text.trimEnd()}\n${name}:\n${body}`.trimEnd() + '\n'
  let end = start + 1
  while (end < lines.length && (lines[end].startsWith(' ') || lines[end].startsWith('\t') || lines[end].trim() === '')) end += 1
  return [...lines.slice(0, start), `${name}:`, ...body.trimEnd().split('\n'), ...lines.slice(end)].join('\n')
}

/** bindings → YAML 的两段文本（models / slots），模型 id 稳定为 tg-<slot>。 */
export function renderSlotSections(bindings) {
  const ids = SLOTS.filter((slot) => bindings && bindings[slot] && Object.keys(bindings[slot]).length)
  const models = ids.map((slot) => {
    const b = bindings[slot]
    const lines = [`  tg-${slot}:`, `    serves: [${slot}]`]
    if (b.source) lines.push(`    source: ${b.source}`)
    if (b.baseUrl) lines.push(`    base_url: ${b.baseUrl}`)
    if (b.model) lines.push(`    model: ${b.model}`)
    if (b.apiKeyEnv) lines.push(`    api_key_env: ${b.apiKeyEnv}`)
    if (b.adapter) lines.push(`    adapter: ${b.adapter}`)
    return lines.join('\n')
  }).join('\n')
  const slots = ids.map((slot) => `  ${slot}: tg-${slot}`).join('\n')
  return { models: models || '  {}', slots: slots || '  {}' }
}

export function mergeSlotBindings(existing, bindings) {
  const { models, slots } = renderSlotSections(bindings)
  let out = replaceSection(existing || '', 'models', models)
  out = replaceSection(out, 'slots', slots)
  return out
}

async function validate(configPath, bin) {
  if (!bin) return { ok: true, skipped: 'no-bin' }
  try {
    const { stdout } = await exec(bin, ['config', 'check', '--config', configPath, '--json'], { timeout: 15000 })
    const parsed = JSON.parse(stdout.trim().split('\n').pop() || '{}')
    return { ok: parsed.ok !== false, detail: parsed }
  } catch (err) {
    return { ok: false, error: String(err && err.message || err).slice(0, 400) }
  }
}

/** 写回 + 校验 + 重启策略。deps: { readFile, writeFile, rename, mkdir, validate, restart, now }（测试注入）。 */
export async function writeSlotConfig(cfg, bindings, deps = {}) {
  const ids = SLOTS.filter((slot) => bindings && bindings[slot] && Object.keys(bindings[slot]).length)
  if (ids.length === 0) return { ok: true, changed: false, reason: 'empty' }

  const path = cfg.configPath || defaultConfigPath()
  const rf = deps.readFile || readFile
  const wf = deps.writeFile || writeFile
  const rn = deps.rename || rename
  const mk = deps.mkdir || mkdir
  const check = deps.validate || validate
  const bin = cfg.configCheckBin || cfg.daemonBinary || process.env.TOOLGATE_BIN || ''
  // 没有校验入口时不写盘：静默跳过 config check 等于绕过 §18.9 的「配错必须显式失败」。
  if (!deps.validate && !bin) {
    return { ok: false, changed: false, reason: 'no_bin', error: '未配置 configCheckBin：拒绝在无校验的情况下写槽位配置' }
  }

  let existing = ''
  try { existing = await rf(path, 'utf8') } catch (err) { if (err && err.code !== 'ENOENT') throw err }
  const next = mergeSlotBindings(existing, bindings)
  if (next === existing) return { ok: true, changed: false, reason: 'same' }

  const tmp = `${path}.toolgate-plugin-${process.pid}.tmp`
  await mk(dirname(path), { recursive: true })
  await wf(tmp, next, 'utf8')
  const verdict = await check(path, bin)
  if (!verdict.ok) {
    await rn(tmp, `${tmp}.rejected`).catch(() => {})
    return { ok: false, changed: false, path, error: verdict.error || verdict.detail, reason: 'validation_failed' }
  }
  await rn(tmp, path)

  let restart = { action: 'manual', message: '已保存，下一次 daemon 启动时生效' }
  if (typeof deps.restart === 'function') {
    restart = await deps.restart({ path, cfg }) || restart
  }
  return { ok: true, changed: true, path, restart, slots: ids }
}

/** 两态回显文案：当前 daemon 能力 + 已保存待重启的槽位。 */
export function describePending(cfg, pendingSlots = []) {
  if (!pendingSlots.length) return '当前生效：以 GET /capabilities 为准'
  return `已保存待重启：${pendingSlots.join(', ')}；当前生效：以 GET /capabilities 为准`
}
