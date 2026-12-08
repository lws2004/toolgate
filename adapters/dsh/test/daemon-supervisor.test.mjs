import test from 'node:test'
import assert from 'node:assert/strict'
import { mkdtemp, writeFile, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { existsSync } from 'node:fs'
import { spawn } from 'node:child_process'

import { createDaemonSupervisor, defaultDaemonBinary } from '../lib/daemon-supervisor.js'

test('defaultDaemonBinary：TOOLGATE_BIN 优先', () => {
  const prev = process.env.TOOLGATE_BIN
  process.env.TOOLGATE_BIN = '/tmp/custom-toolgate'
  try { assert.equal(defaultDaemonBinary(), '/tmp/custom-toolgate') }
  finally { if (prev === undefined) delete process.env.TOOLGATE_BIN; else process.env.TOOLGATE_BIN = prev }
})

test('supervisor：socket 已存在时不 spawn、不 kill', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tg-sup-'))
  const sock = join(dir, 'daemon.sock')
  await writeFile(sock, '')
  let spawned = 0
  try {
    const sup = createDaemonSupervisor({ socketPath: sock, daemonBinary: '/bin/sh' }, { spawn: () => { spawned++; return { pid: 1, exitCode: null } } })
    const r = await sup.ensure()
    assert.equal(r.started, false)
    assert.equal(spawned, 0)
    await sup.stop()
  } finally { await rm(dir, { recursive: true, force: true }) }
})

test('supervisor：二进制不存在时报错并给出配置提示', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tg-sup-'))
  const sock = join(dir, 'daemon.sock')
  try {
    const sup = createDaemonSupervisor({ socketPath: sock, daemonBinary: join(dir, 'missing') })
    await assert.rejects(sup.ensure(), /daemonBinary/)
  } finally { await rm(dir, { recursive: true, force: true }) }
})

test('supervisor：spawn 后等 socket 就绪，空闲后 kill 自己启动的进程', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tg-sup-'))
  const sock = join(dir, 'daemon.sock')
  let killed = 0
  let tick = 0
  try {
    const fakeChild = { pid: 4242, exitCode: null, stderr: { on() {} }, once(event, fn) { if (event === 'exit') fn() }, kill() { killed++ } }
    const sup = createDaemonSupervisor(
      { socketPath: sock, daemonBinary: '/bin/sh', daemonIdleMs: 100, daemonStartTimeoutMs: 500 },
      {
        spawn: () => {
          // 第二次轮询时创建 socket，模拟 daemon 就绪。
          setTimeout(() => { tick++; writeFile(sock, '') }, 30)
          return fakeChild
        },
        now: () => Date.now(),
        sleep: (ms) => new Promise((r) => setTimeout(r, ms)),
        log: () => {},
      },
    )
    const r = await sup.ensure()
    assert.equal(r.started, true)
    assert.equal(sup.child, fakeChild)
    // 手动 stop 验证只 kill 自己启动的进程。
    await sup.stop()
    assert.equal(killed, 1)
    assert.equal(sup.child, null)
    assert.equal(existsSync(sock), false)
  } finally { await rm(dir, { recursive: true, force: true }) }
})

test('supervisor：SIGTERM 不退出时 SIGKILL 兜底，退出后才删 socket', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tg-sup-'))
  const sock = join(dir, 'daemon.sock')
  let exitCb = null
  const signals = []
  const fakeChild = {
    pid: 9, exitCode: null, stderr: { on() {} },
    once(event, fn) { if (event === 'exit') exitCb = fn },
    kill(sig) {
      signals.push(sig)
      if (sig === 'SIGKILL') { this.exitCode = 137; exitCb && exitCb() }
    },
  }
  try {
    const sup = createDaemonSupervisor(
      { socketPath: sock, daemonBinary: '/bin/sh', daemonIdleMs: 50, daemonStartTimeoutMs: 500 },
      { spawn: () => { setTimeout(() => writeFile(sock, ''), 10); return fakeChild }, sleep: (ms) => new Promise((r) => setTimeout(r, ms)), log: () => {} },
    )
    await sup.ensure()
    await sup.stop()
    assert.deepEqual(signals, ['SIGTERM', 'SIGKILL'])
    assert.equal(existsSync(sock), false, '应等退出后再删 socket，避免留下无 socket 的活孤儿')
  } finally { await rm(dir, { recursive: true, force: true }) }
})

test('supervisor：并发 ensure 共享同一次启动（不重复 spawn）', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tg-sup-'))
  const sock = join(dir, 'daemon.sock')
  let spawned = 0
  try {
    const fakeChild = { pid: 1, exitCode: null, stderr: { on() {} }, once(event, fn) { if (event === 'exit') fn() }, kill() {} }
    const sup = createDaemonSupervisor(
      { socketPath: sock, daemonBinary: '/bin/sh', daemonStartTimeoutMs: 500 },
      {
        spawn: () => { spawned++; setTimeout(() => writeFile(sock, ''), 20); return fakeChild },
        sleep: (ms) => new Promise((r) => setTimeout(r, ms)),
        log: () => {},
      },
    )
    const [a, b, c] = await Promise.all([sup.ensure(), sup.ensure(), sup.ensure()])
    assert.equal(spawned, 1, '并发调用只应启动一次')
    assert.ok(a.started && b.started && c.started)
    await sup.stop()
  } finally { await rm(dir, { recursive: true, force: true }) }
})

function ownerDeps(sock, bin, live) {
  const files = new Map()
  return {
    files,
    deps: {
      exists: (p) => p === sock ? files.has(sock) : true,
      readFile: async (p) => { if (!files.has(p)) throw Object.assign(new Error('missing'), { code: 'ENOENT' }); return files.get(p) },
      writeFile: async (p, c) => { files.set(p, c) },
      rename: async (a, b) => { files.set(b, files.get(a)); files.delete(a) },
      rm: async (p) => { files.delete(p) },
      alive: (pid) => live.has(pid),
      kill: (pid) => live.delete(pid),
      commandOf: () => `toolgate daemon --socket ${sock}`,
      sleep: (ms) => new Promise((r) => setTimeout(r, ms)),
      log: () => {},
    },
  }
}

test('宿主恢复：socket 存在且 owner 匹配时认领复用，不重复 spawn', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tg-sup-'))
  const sock = join(dir, 'daemon.sock')
  const bin = '/bin/sh'
  const live = new Set([4321])
  const { files, deps } = ownerDeps(sock, bin, live)
  files.set(sock, '')
  files.set(`${sock}.owner`, JSON.stringify({ pid: 4321, socketPath: sock, binary: bin }))
  let spawned = 0
  try {
    const sup = createDaemonSupervisor({ socketPath: sock, daemonBinary: bin }, { ...deps, spawn: () => { spawned++; return { pid: 1 } } })
    const r = await sup.ensure()
    assert.equal(spawned, 0)
    assert.equal(r.adopted, true)
    await sup.stop()
    assert.equal(live.has(4321), false, '认领后 stop 只 kill 自己认领的 pid')
  } finally { await rm(dir, { recursive: true, force: true }) }
})

test('宿主恢复：无 socket 但 owner 进程仍在时先回收孤儿再拉起', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tg-sup-'))
  const sock = join(dir, 'daemon.sock')
  const bin = '/bin/sh'
  const live = new Set([4322])
  const { files, deps } = ownerDeps(sock, bin, live)
  files.set(`${sock}.owner`, JSON.stringify({ pid: 4322, socketPath: sock, binary: bin }))
  let spawned = 0
  const fake = { pid: 99, exitCode: null, stderr: { on() {} }, once(e, fn) { if (e === 'exit') fn() }, kill() {} }
  try {
    const sup = createDaemonSupervisor(
      { socketPath: sock, daemonBinary: bin, daemonStartTimeoutMs: 500 },
      { ...deps, spawn: () => { spawned++; setTimeout(() => files.set(sock, ''), 10); return fake } },
    )
    const r = await sup.ensure()
    assert.equal(r.started, true)
    assert.equal(spawned, 1)
    assert.equal(live.has(4322), false, '无 socket 的存活孤儿必须先回收')
    await sup.stop()
  } finally { await rm(dir, { recursive: true, force: true }) }
})
