import test from 'node:test'
import assert from 'node:assert/strict'
import { readFile } from 'node:fs/promises'
import { fileURLToPath } from 'node:url'
import { dirname, join } from 'node:path'

import * as plugin from '../index.js'

const here = dirname(fileURLToPath(import.meta.url))
const root = join(here, '..')

/** 最小 Cordis Context 替身：记录 on() 注册。 */
function fakeContext() {
  const handlers = new Map()
  return { handlers, on(event, fn) { const list = handlers.get(event) || []; list.push(fn); handlers.set(event, list) } }
}

test('插件元数据：name 与 inject', () => {
  assert.equal(plugin.name, 'toolgate-adapter')
  assert.deepEqual(plugin.inject, ['tools'])
})

test('apply 默认挂两个接缝', () => {
  const ctx = fakeContext()
  plugin.apply(ctx, { socketPath: '/tmp/x.sock', delegate: false })
  assert.equal(ctx.handlers.get('tools/post-execute').length, 1)
  assert.equal(ctx.handlers.get('tools/pre-execute').length, 1)
})

test('apply 按配置关闭写侧', () => {
  const ctx = fakeContext()
  plugin.apply(ctx, { pre: false, delegate: false })
  assert.equal(ctx.handlers.get('tools/post-execute').length, 1)
  assert.equal(ctx.handlers.get('tools/pre-execute'), undefined)
})

test('cordis.patch.yml 存在且含 insert', async () => {
  const text = await readFile(join(root, 'cordis.patch.yml'), 'utf8')
  assert.match(text, /insert:/)
  assert.match(text, /toolgate-adapter/)
})
