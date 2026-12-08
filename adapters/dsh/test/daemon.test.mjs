import test from 'node:test'
import assert from 'node:assert/strict'
import { existsSync } from 'node:fs'
import { mkdtemp, writeFile, appendFile, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { spawn } from 'node:child_process'

import { callDaemon, createPostHandler, createPreHandler, createReadCache, recordReadFingerprint } from '../index.js'

const BIN = process.env.TOOLGATE_BIN || '/Users/lanws/workspace/toolgate/target/release/toolgate'
const canRun = existsSync(BIN)

async function startDaemon(cwd) {
  const sock = join(cwd, 'daemon.sock')
  // 用临时 HOME 启动：接缝测试不依赖本机 ~/.toolgate 的槽位配置与外部模型。
  const child = spawn(BIN, ['daemon', '--socket', sock], { cwd, env: { ...process.env, HOME: cwd }, stdio: ['ignore', 'pipe', 'pipe'] })
  const errs = []
  child.stderr.on('data', (d) => errs.push(String(d)))
  const deadline = Date.now() + 8000
  while (Date.now() < deadline) {
    if (existsSync(sock)) return { child, sock }
    if (child.exitCode !== null) throw new Error('daemon 提前退出: ' + errs.join(''))
    await new Promise((r) => setTimeout(r, 50))
  }
  child.kill('SIGKILL')
  throw new Error('等待 daemon socket 超时')
}

test('daemon 接缝集成（真实二进制）', { skip: canRun ? false : '未找到 toolgate release 二进制' }, async (t) => {
  const cwd = await mkdtemp(join(tmpdir(), 'tg-dmn-'))
  const { child, sock } = await startDaemon(cwd)
  t.after(async () => { child.kill('SIGKILL'); await rm(cwd, { recursive: true, force: true }) })

  await t.test('长文本被治理并落盘', async () => {
    const big = Array.from({ length: 2600 }, (_, i) => '第' + i + '行内容').join('\n')
    const resp = await callDaemon(sock, '/govern', {
      source: { kind: 'tool', tool: 'read' },
      content: [{ type: 'text', text: big }],
      intent: 'raw',
      policy: { isolation: 'summary' },
    }, 5000)
    assert.equal(resp.isError, false)
    assert.equal(resp.meta.truncated, true)
    assert.ok(resp.meta.spillPointer, '应有落盘指针')
    assert.ok(resp.content[0].text.length < big.length)
  })

  await t.test('GET /capabilities 返回六槽位能力分组', async () => {
    const resp = await callDaemon(sock, '/capabilities', undefined, 2000, 'GET')
    assert.equal(resp.ok, true)
    assert.equal(resp.configReload, 'restart-required')
    assert.equal(resp.available.length + resp.missing.length, 6)
    // 临时 HOME 无 core 配置：六槽位全 missing，且每条带可执行下一步。
    assert.equal(resp.missing.length, 6)
    for (const item of resp.missing) {
      assert.ok(item.reason, '缺失项应有 reason')
      assert.ok(Array.isArray(item.nextSteps) && item.nextSteps.length > 0, '缺失项应有 nextSteps')
    }
  })

  await t.test('pre 指纹不一致返回 PRE_STALE 并 block', async () => {
    const file = join(cwd, 'stale.txt')
    await writeFile(file, 'v1', 'utf8')
    const resp = await callDaemon(sock, '/pre', {
      source: { tool: 'write', path: file },
      ops: [{ op: 'write', path: file, before: { mtime: 1, size: 2, sha256: 'deadbeef' }, payload: { content: 'v2' } }],
      policy: { snapshot: true, verify: true },
    }, 5000)
    assert.equal(resp.decision, 'block')
    assert.equal(resp.ops[0].error.code, 'PRE_STALE')
  })

  await t.test('post 处理器端到端压缩', async () => {
    const cfg = { socketPath: sock, govern: true, pre: true, failOpen: true, timeoutMs: 5000, intent: 'raw', isolation: 'summary', preTools: ['write', 'edit'] }
    const big = Array.from({ length: 2600 }, (_, i) => 'line' + i).join('\n')
    const h = createPostHandler(cfg)
    const d = await h({ name: 'bash' }, { content: [{ type: 'text', text: big }] }, async () => ({ kind: 'accept' }))
    assert.equal(d.kind, 'accept')
    assert.ok(d.content[0].text.length < big.length)
  })

  await t.test('pre 处理器端到端：读到过期写被拒', async () => {
    const cfg = { socketPath: sock, govern: true, pre: true, failOpen: true, timeoutMs: 5000, intent: 'raw', isolation: 'summary', preTools: ['write', 'edit'] }
    const file = join(cwd, 'e2e.txt')
    await writeFile(file, 'orig', 'utf8')
    const agent = { session: { header: { cwd } } }
    const cache = createReadCache()
    await recordReadFingerprint(cache, { name: 'read', arguments: { file_path: file }, agent })

    // 第一次写：指纹一致 → allow
    const pre = createPreHandler(cfg, { cache })
    const allow = await pre({ name: 'write', arguments: { file_path: file, content: 'next' }, agent }, async () => ({ kind: 'allow' }))
    assert.equal(allow.kind, 'allow')

    // 文件被外部改动后，仍用旧期望指纹 → 拒绝
    await appendFile(file, ' external', 'utf8')
    const deny = await pre({ name: 'write', arguments: { file_path: file, content: 'again' }, agent }, async () => ({ kind: 'allow' }))
    assert.equal(deny.kind, 'deny')
    assert.equal(deny.info.code, 'PRE_STALE')
  })
})
