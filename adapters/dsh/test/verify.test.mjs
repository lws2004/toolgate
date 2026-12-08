import { test } from 'node:test'
import assert from 'node:assert/strict'
import { parseVerifyBody, createVerifyHandler } from '../lib/verify.js'

test('parseVerifyBody：只保留白名单槽位，空/非法 body 全验', () => {
  assert.deepEqual(parseVerifyBody('{"slots":["decide","bogus","vision"]}'), { slots: ['decide', 'vision'] })
  assert.deepEqual(parseVerifyBody('{}'), { slots: [] })
  assert.deepEqual(parseVerifyBody(''), { slots: [] })
  assert.deepEqual(parseVerifyBody('not json'), { slots: [] })
  assert.deepEqual(parseVerifyBody('{"slots":null}'), { slots: [] })
})

/** 最小 res/res 桩：收集 status + body。 */
function stubRes() {
  return {
    status: 0,
    body: '',
    headers: null,
    writeHead(status, headers) { this.status = status; this.headers = headers },
    end(body) { this.body = body },
  }
}

function reqWith(body) {
  return { async *[Symbol.asyncIterator]() { yield Buffer.from(body, 'utf8') } }
}

test('createVerifyHandler：转发到 daemon /capabilities/verify 并回传结果', async () => {
  let seen = null
  const call = async (socketPath, route, payload, timeout, method) => {
    seen = { socketPath, route, payload, timeout, method }
    return { ok: true, results: [{ slot: 'decide', outcome: 'verified', state: 'verified' }] }
  }
  const res = stubRes()
  await createVerifyHandler({ socketPath: '/tmp/tg.sock' }, { call })(reqWith('{"slots":["decide"]}'), res)
  assert.equal(res.status, 200)
  const out = JSON.parse(res.body)
  assert.equal(out.ok, true)
  assert.equal(out.results[0].outcome, 'verified')
  assert.deepEqual(seen, {
    socketPath: '/tmp/tg.sock',
    route: '/capabilities/verify',
    payload: { slots: ['decide'] },
    timeout: 120000,
    method: 'POST',
  })
})

test('createVerifyHandler：daemon 不可达时回结构化 ok=false，不抛', async () => {
  const call = async () => { throw new Error('ECONNREFUSED') }
  const res = stubRes()
  await createVerifyHandler({ socketPath: '/tmp/tg.sock' }, { call })(reqWith('{}'), res)
  assert.equal(res.status, 200)
  const out = JSON.parse(res.body)
  assert.equal(out.ok, false)
  assert.match(out.error, /ECONNREFUSED/)
  assert.deepEqual(out.results, [])
})
