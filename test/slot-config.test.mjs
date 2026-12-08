import test from 'node:test'
import assert from 'node:assert/strict'
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

import { mergeSlotBindings, writeSlotConfig, describePending } from '../lib/slot-config.js'

const bindings = { decide: { source: 'systemone', baseUrl: 'http://127.0.0.1:8082', model: 'jev-1.14.0' } }

test('mergeSlotBindings 只替换 models/slots，保留其它段与注释', () => {
  const out = mergeSlotBindings('# 注释\nslots:\n  summarize: old\nlogging:\n  level: info\n', bindings)
  assert.match(out, /^# 注释/)
  assert.match(out, /logging:\n  level: info/)
  assert.match(out, /decide: tg-decide/)
  assert.doesNotMatch(out, /summarize: old/)
})

test('空 bindings 不写盘、不重启', async () => {
  let wrote = 0
  const res = await writeSlotConfig({}, {}, { writeFile: async () => { wrote++ }, restart: async () => { throw new Error('不应重启') } })
  assert.deepEqual({ ok: res.ok, reason: res.reason, wrote }, { ok: true, reason: 'empty', wrote: 0 })
})

test('无 configCheckBin 时拒绝写盘（不绕过 config check）', async () => {
  const res = await writeSlotConfig({ configPath: '/tmp/none.yaml' }, bindings, { writeFile: async () => { throw new Error('不应写盘') } })
  assert.equal(res.ok, false)
  assert.equal(res.reason, 'no_bin')
})

test('校验失败不落盘，保留 .rejected 供排查', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tg-slot-'))
  const path = join(dir, 'config.yaml')
  try {
    await writeFile(path, 'logging:\n  level: info\n', 'utf8')
    let renamedTo = ''
    const res = await writeSlotConfig({ configPath: path }, bindings, {
      validate: async () => ({ ok: false, error: 'CONFIG_UNKNOWN_FIELD' }),
      rename: async (_from, to) => { renamedTo = to },
    })
    assert.equal(res.ok, false)
    assert.equal(res.reason, 'validation_failed')
    assert.match(renamedTo, /\.rejected$/)
    assert.doesNotMatch(await readFile(path, 'utf8'), /tg-decide/)
  } finally { await rm(dir, { recursive: true, force: true }) }
})

test('校验通过后写盘并触发受管重启', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tg-slot-'))
  const path = join(dir, 'config.yaml')
  try {
    let restarted = false
    const res = await writeSlotConfig({ configPath: path }, bindings, {
      validate: async () => ({ ok: true }),
      restart: async () => { restarted = true; return { action: 'managed-restart', message: 'ok' } },
    })
    assert.equal(res.ok, true)
    assert.deepEqual(res.slots, ['decide'])
    assert.equal(restarted, true)
    assert.match(await readFile(path, 'utf8'), /source: systemone/)
    assert.match(describePending({}, res.slots), /已保存待重启：decide/)
  } finally { await rm(dir, { recursive: true, force: true }) }
})
