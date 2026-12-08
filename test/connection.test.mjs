import test from 'node:test'
import assert from 'node:assert/strict'
import net from 'node:net'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { callDaemon, releaseDaemonAgent } from '../index.js'

/** 最小 HTTP over Unix socket stub：只数连接、回固定 JSON。 */
async function startStub(dir, { closeAfterFirst = false } = {}) {
  const sock = join(dir, 'stub.sock')
  let connections = 0
  const server = net.createServer((socket) => {
    connections += 1
    let buf = ''
    socket.on('data', (chunk) => {
      buf += chunk.toString('utf8')
      const sep = buf.indexOf('\r\n\r\n')
      if (sep < 0) return
      const header = buf.slice(0, sep)
      const match = header.match(/content-length:\s*(\d+)/i)
      const need = Number(match?.[1] || 0)
      if (buf.length < sep + 4 + need) return
      buf = ''
      const body = JSON.stringify({ ok: true })
      socket.write(
        'HTTP/1.1 200 OK\r\n' +
          'content-type: application/json\r\n' +
          `content-length: ${Buffer.byteLength(body)}\r\n` +
          'connection: keep-alive\r\n\r\n' +
          body,
      )
      if (closeAfterFirst && connections === 1) setTimeout(() => socket.destroy(), 10)
    })
    socket.on('error', () => {})
  })
  await new Promise((resolve) => server.listen(sock, resolve))
  return { sock, server, count: () => connections }
}

test('callDaemon 复用同一 Unix socket 连接', async (t) => {
  const dir = await mkdtemp(join(tmpdir(), 'tg-conn-'))
  const stub = await startStub(dir)
  t.after(async () => {
    releaseDaemonAgent(stub.sock)
    stub.server.closeAllConnections?.()
    stub.server.close()
    await rm(dir, { recursive: true, force: true })
  })
  assert.deepEqual(await callDaemon(stub.sock, '/govern', { n: 1 }), { ok: true })
  assert.deepEqual(await callDaemon(stub.sock, '/pre', { n: 2 }), { ok: true })
  assert.equal(stub.count(), 1, 'keep-alive 应复用连接')
})

test('连接失效后下次调用重建连接', async (t) => {
  const dir = await mkdtemp(join(tmpdir(), 'tg-conn-'))
  const stub = await startStub(dir, { closeAfterFirst: true })
  t.after(async () => {
    releaseDaemonAgent(stub.sock)
    stub.server.closeAllConnections?.()
    stub.server.close()
    await rm(dir, { recursive: true, force: true })
  })
  assert.deepEqual(await callDaemon(stub.sock, '/govern', { n: 1 }), { ok: true })
  await new Promise((resolve) => setTimeout(resolve, 50))
  let ok = false
  for (let i = 0; i < 3 && !ok; i += 1) {
    try {
      await callDaemon(stub.sock, '/govern', { n: 2 })
      ok = true
    } catch {
      await new Promise((resolve) => setTimeout(resolve, 10))
    }
  }
  assert.ok(ok, '连接重建后应成功')
  assert.equal(stub.count(), 2, '失效连接应被替换')
})
