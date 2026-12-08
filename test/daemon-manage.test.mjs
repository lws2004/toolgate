import test from 'node:test'
import assert from 'node:assert/strict'
import { existsSync } from 'node:fs'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

import { createDaemonSupervisor } from '../lib/daemon-supervisor.js'
import { callDaemon } from '../index.js'

const BIN = process.env.TOOLGATE_BIN || '/Users/lanws/workspace/toolgate/target/release/toolgate'
const canRun = existsSync(BIN)

test('按需拉起真实 daemon：空 socket → spawn → govern 可用 → stop 清理', { skip: canRun ? false : '未找到 toolgate release 二进制' }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tg-manage-'))
  const sock = join(dir, 'daemon.sock')
  try {
    const sup = createDaemonSupervisor({
      socketPath: sock,
      daemonBinary: BIN,
      daemonStartTimeoutMs: 5000,
      daemonIdleMs: 100000,
    })
    const r = await sup.ensure()
    assert.equal(r.started, true)
    assert.equal(existsSync(sock), true)
    const gov = await callDaemon(sock, '/govern', {
      source: { kind: 'tool', tool: 'read' },
      content: [{ type: 'text', text: 'hello' }],
    }, 5000, 'POST')
    assert.equal(gov.isError, false)
    await sup.stop()
    assert.equal(existsSync(sock), false)
  } finally {
    await rm(dir, { recursive: true, force: true })
  }
})
