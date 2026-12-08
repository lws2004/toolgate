/**
 * 生成 lazy-CJS browser bundle（lib/client.js）：把 src/client/index.js 的 ESM
 * 源码转成 __ModuleLoader__.load({id, factory}) 封装。仓库外无法复用官方
 * clientBundle 预设（见 dsh cookbook/adding-a-settings-card.md §5），这里只
 * 处理本包用到的最小语法：一条 `export function/const` 与 React.createElement。
 * 不引入 tsdown/TS 工具链；生成物与源码同源，避免手工漂移。
 */
import { readFile, writeFile, mkdir } from 'node:fs/promises'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const root = join(dirname(fileURLToPath(import.meta.url)), '..')
const src = join(root, 'src/client/index.js')
const out = join(root, 'lib/client.js')

const source = await readFile(src, 'utf8')

// 1) 去掉模块级 JSDoc 注释块（保留其余注释无碍，但头部注释含 "module" 标记，去掉更干净）。
const body = source
  .replace(/^\/\*\*[\s\S]*?\*\/\s*/, '')
  // 2) export 改成 exports 赋值（仅本包用的两种形式）。
  .replace(/^export function (\w+)/gm, 'function $1')
  .replace(/^export const (\w+)/gm, 'const $1')
  .trim()

const id = '@toolgate/dsh-adapter'
const preamble = `var module={exports:{}};var exports=module.exports;Object.defineProperty(exports,Symbol.toStringTag,{value:'Module'});`
const ending = `\nexports.apply=apply;exports.inject=inject;return module.exports`

const bundle =
  `window.__ModuleLoader__.load({id:'${id}',factory:require=>{${preamble}\n${body}${ending}}});\n` +
  `// 由 scripts/build-client.mjs 从 src/client/index.js 生成，请勿手改。\n`

await mkdir(dirname(out), { recursive: true })
await writeFile(out, bundle, 'utf8')
process.stdout.write(`built ${out} (${Buffer.byteLength(bundle)} bytes)\n`)
