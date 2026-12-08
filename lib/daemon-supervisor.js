/**
 * 适配器侧的 daemon 生命周期管理（§18.2 进程外形态不变，只把「常驻」改成按需拉起）。
 *
 * 只管理**自己 spawn 的** daemon：外部（launchd / 手工）启动的实例绝不 kill。
 * 宿主被强杀时 effect 不执行：下次宿主恢复靠 owner 记录认领自己拉起的实例，
 * 恢复空闲计时；若留下「无 socket 的活孤儿」，先回收再拉起。
 * @module @toolgate/dsh-adapter/lib/daemon-supervisor
 */

import { existsSync } from 'node:fs'
import { readFile, writeFile, rename, rm, stat } from 'node:fs/promises'
import { execFileSync, spawn } from 'node:child_process'
import { homedir } from 'node:os'
import { dirname, join } from 'node:path'

/** 二进制候选：环境变量优先，其次本机常见 release 路径（可用配置覆盖）。 */
export function defaultDaemonBinary() {
  if (process.env.TOOLGATE_BIN) return process.env.TOOLGATE_BIN
  return join(homedir(), 'workspace', 'toolgate', 'target', 'release', 'toolgate')
}

/**
 * 建一个 supervisor（纯工厂，deps 可注入便于单测）。
 * @param {{socketPath:string, daemonBinary?:string, daemonIdleMs?:number, daemonStartTimeoutMs?:number}} cfg
 * @param {{spawn?:Function, exists?:Function, rm?:Function, stat?:Function, now?:Function,
 *         sleep?:Function, log?:Function, readFile?:Function, writeFile?:Function, rename?:Function,
 *         alive?:Function, commandOf?:Function}} deps
 */
export function createDaemonSupervisor(cfg, deps = {}) {
  const doSpawn = deps.spawn || spawn
  const exists = deps.exists || existsSync
  const remove = deps.rm || rm
  const inspect = deps.stat || stat
  const rf = deps.readFile || readFile
  const wf = deps.writeFile || writeFile
  const rn = deps.rename || rename
  const now = deps.now || (() => Date.now())
  const sleep = deps.sleep || ((ms) => new Promise((r) => setTimeout(r, ms)))
  const log = typeof deps.log === 'function' ? deps.log : () => {}
  const alive = deps.alive || ((pid) => {
    try { process.kill(pid, 0); return true } catch { return false }
  })
  const killPid = deps.kill || ((pid, sig) => {
    try { process.kill(pid, sig || 'SIGTERM') } catch { /* 尽力而为 */ }
  })
  const commandOf = deps.commandOf || ((pid) => {
    try { return execFileSync('ps', ['-p', String(pid), '-o', 'command='], { encoding: 'utf8' }) } catch { return '' }
  })

  const socketPath = cfg.socketPath
  const ownerPath = `${socketPath}.owner`
  const binary = cfg.daemonBinary || defaultDaemonBinary()
  const idleMs = cfg.daemonIdleMs ?? 300_000
  const startTimeoutMs = cfg.daemonStartTimeoutMs ?? 10_000

  let child = null
  let starting = null
  let timer = null
  let lastUsed = 0

  function armIdle() {
    if (timer) clearTimeout(timer)
    if (!child) return
    timer = setTimeout(() => {
      timer = null
      if (starting || (now() - lastUsed) < idleMs) return armIdle()
      void stop()
    }, idleMs)
    if (typeof timer.unref === 'function') timer.unref()
  }

  async function readOwner() {
    try {
      const parsed = JSON.parse(await rf(ownerPath, 'utf8'))
      return parsed && Number.isInteger(parsed.pid) ? parsed : null
    } catch { return null }
  }

  async function writeOwner(pid) {
    const tmp = `${ownerPath}.${process.pid}.tmp`
    await wf(tmp, JSON.stringify({ pid, socketPath, binary, createdAt: now() }), 'utf8')
    await rn(tmp, ownerPath)
  }

  /** owner 且进程命令行仍指向本 socket，才认领；pid 复用不误 kill。 */
  async function isOurProcess(owner) {
    return Boolean(owner && alive(owner.pid) && commandOf(owner.pid).includes(socketPath))
  }

  async function waitDead(pid, budgetMs) {
    const until = now() + budgetMs
    while (now() < until) {
      if (!alive(pid)) return true
      await sleep(50)
    }
    return !alive(pid)
  }

  async function killAndWait(pid) {
    killPid(pid, 'SIGTERM')
    if (!(await waitDead(pid, 3000))) {
      killPid(pid, 'SIGKILL')
      await waitDead(pid, 1500)
    }
  }

  /** 宿主强杀后的孤儿：socket 已丢但进程仍在 → 先回收再拉起，避免双实例。 */
  async function cleanupOrphan(owner) {
    if (await isOurProcess(owner)) await killAndWait(owner.pid)
    await remove(ownerPath, { force: true }).catch(() => {})
  }

  /** 认领句柄：不重新 spawn，只恢复空闲计时；stop 仍只 kill 自己认领的 pid。 */
  function adoptedHandle(pid) {
    return {
      pid,
      exitCode: null,
      stderr: { on() {} },
      once() {},
      kill(sig) { killPid(pid, sig) },
      adopted: true,
    }
  }

  async function ensure() {
    lastUsed = now()
    const owner = await readOwner()
    if (exists(socketPath)) {
      if (await isOurProcess(owner)) {
        child = adoptedHandle(owner.pid)
        armIdle()
        log(`[toolgate] 认领宿主恢复后的 daemon（pid ${owner.pid}, socket ${socketPath}）`)
        return { started: false, adopted: true }
      }
      // 外部实例：不持有、不计时、不 kill。
      if (timer) clearTimeout(timer)
      timer = null
      return { started: false }
    }
    if (owner) await cleanupOrphan(owner)
    if (starting) return starting
    starting = (async () => {
      if (!exists(binary)) throw new Error(`toolgate daemon 二进制不存在：${binary}（配置 daemonBinary 或设 TOOLGATE_BIN）`)
      const dir = dirname(socketPath)
      if (!exists(dir)) throw new Error(`toolgate daemon socket 目录不存在：${dir}`)
      let stderr = ''
      const proc = doSpawn(binary, ['daemon', '--socket', socketPath], {
        stdio: ['ignore', 'ignore', 'pipe'],
      })
      if (proc && proc.stderr && typeof proc.stderr.on === 'function') {
        proc.stderr.on('data', (d) => { stderr += String(d) })
      }
      child = proc
      const deadline = now() + startTimeoutMs
      while (now() < deadline) {
        if (exists(socketPath)) {
          await writeOwner(proc.pid).catch(() => {})
          log(`[toolgate] 已按需拉起 daemon（pid ${proc.pid}, socket ${socketPath}）`)
          armIdle()
          return { started: true }
        }
        if (proc && proc.exitCode !== null && proc.exitCode !== undefined) {
          throw new Error(`toolgate daemon 提前退出（code ${proc.exitCode}）：${stderr.slice(-400)}`)
        }
        await sleep(50)
      }
      await stop()
      throw new Error(`toolgate daemon 启动超时（${startTimeoutMs}ms，socket ${socketPath}）：${stderr.slice(-400)}`)
    })()
    try { return await starting } finally { starting = null }
  }

  /** 调用成功后刷新空闲计时（在途期间不退出）。 */
  function touched() {
    lastUsed = now()
    if (child) armIdle()
  }

  function waitExit(proc, budgetMs) {
    if (proc && proc.exitCode !== null && proc.exitCode !== undefined) return Promise.resolve(true)
    if (proc && typeof proc.once === 'function' && !proc.adopted) {
      return new Promise((resolve) => {
        const t = setTimeout(() => resolve(false), budgetMs)
        proc.once('exit', () => { clearTimeout(t); resolve(true) })
      })
    }
    if (proc && Number.isInteger(proc.pid)) return waitDead(proc.pid, budgetMs)
    return Promise.resolve(false)
  }

  async function stop() {
    if (timer) { clearTimeout(timer); timer = null }
    const proc = child
    child = null
    if (!proc) return
    // SIGTERM 后必须等真正退出：先删 socket 会留下「无 socket 的活孤儿」。
    try { proc.kill('SIGTERM') } catch { /* 尽力而为 */ }
    if (!(await waitExit(proc, 3000))) {
      try { proc.kill('SIGKILL') } catch { /* 尽力而为 */ }
      await waitExit(proc, 1500)
    }
    try { await remove(socketPath, { force: true }) } catch { /* 尽力而为 */ }
    try { await remove(ownerPath, { force: true }) } catch { /* 尽力而为 */ }
    log(`[toolgate] 空闲退出 daemon（pid ${proc.pid}）`)
  }

  return { ensure, touched, stop, get child() { return child } }
}
