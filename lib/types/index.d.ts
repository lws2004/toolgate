import type { Context } from '@deepseek-ai/cordis'

/** 适配器配置（与 index.js 的 CONFIG_DEFAULTS 对应）。 */
export interface Config {
  /** daemon 的 Unix socket 路径。 */
  socketPath?: string
  /** 读侧：监听 tools/post-execute。 */
  govern?: boolean
  /** 写侧：监听 tools/pre-execute。 */
  pre?: boolean
  /** daemon 不可用/超时时是否放行。 */
  failOpen?: boolean
  /** DEGRADED 告警的 JSONL 落盘路径；空串按 ~/.toolgate/degraded.jsonl。 */
  degradedLogPath?: string
  /** 单次 daemon 往返超时（毫秒）。 */
  timeoutMs?: number
  /** 读侧意图：raw | summary | structured | visual | auto。 */
  intent?: string
  /** 读侧隔离档（policy.isolation）。 */
  isolation?: string
  /** 写侧保护的工具名。 */
  preTools?: string[]
  /** core 配置文件路径；空串按 ~/.toolgate/config.yaml。 */
  configPath?: string
  /** 校验用 toolgate 二进制；未设置则拒绝写槽位配置。 */
  configCheckBin?: string
  /** 能力状态刷新间隔（毫秒）；0 关闭。 */
  capabilityRefreshMs?: number
  /** 设置页槽位绑定：{slot: {source, baseUrl, model, apiKeyEnv, adapter}}。 */
  slotBindings?: Record<string, Partial<{ source: string; baseUrl: string; model: string; apiKeyEnv: string; adapter: string }>>
}

/** Cordis 插件名。 */
export declare const name: 'toolgate-adapter'
/** 声明的服务依赖。 */
export declare const inject: string[]
/** 默认配置。 */
export declare const CONFIG_DEFAULTS: Readonly<Required<Config>>
/** 宿主设置页使用的运行时配置 schema（调用后返回校验并补默认值的新对象）。 */
export declare const Config: (config?: Partial<Config>) => Required<Config>

/** 通过 Unix socket 请求 daemon；默认 POST，GET /capabilities 用第五参指定 GET。 */
export declare function callDaemon(socketPath: string, route: string, payload: unknown, timeoutMs?: number, method?: 'POST' | 'GET'): Promise<any>
/** 只保留文本块并转成 govern 协议的 content。 */
export declare function textContentOf(blocks: unknown[] | undefined): Array<{ type: 'text'; text: string }>
/** 组装 govern 请求。 */
export declare function buildGovernRequest(exec: { name?: string }, blocks: unknown[] | undefined, cfg: Config): unknown
/** 把 govern 响应写回内容块；无文本返回 null。 */
export declare function applyGovernResponse(originalBlocks: unknown[] | undefined, resp: any): unknown[] | null
/** 判断两组内容块文本是否一致。 */
export declare function sameContent(a: unknown[] | undefined, b: unknown[] | undefined): boolean
/** 建立 read 时真值缓存（写侧 pre 的期望指纹来源，按 agent 隔离）。 */
export declare function createReadCache(): { byAgent: WeakMap<object, Map<string, { mtime: number; size: number; sha256: string }>>; global: Map<string, { mtime: number; size: number; sha256: string }> }
/** read 成功后记录目标文件指纹。 */
export declare function recordReadFingerprint(cache: ReturnType<typeof createReadCache>, exec: any, fpOf?: typeof fingerprintOf): Promise<void>
/** 读侧处理器工厂。 */
export declare function createPostHandler(cfg: Config, deps?: Record<string, unknown>): (exec: any, result: any, next: () => Promise<any>) => Promise<any>
/** 取会话工作目录。 */
export declare function cwdOf(exec: any): string
/** 解析写目标绝对路径；非写工具返回 null。 */
export declare function targetPathOf(exec: any): string | null
/** 读取当前文件指纹（mtime 为秒）。 */
export declare function fingerprintOf(filePath: string): Promise<{ mtime: number; size: number; sha256: string } | null>
/** 组装 pre 请求。 */
export declare function buildPreRequest(exec: any, absPath: string, fingerprint: { mtime: number; size: number; sha256: string } | null): unknown
/** 写侧处理器工厂。 */
export declare function createPreHandler(cfg: Config, deps?: Record<string, unknown>): (exec: any, next: () => Promise<any>) => Promise<any>
/** 插件侧 + core 六槽位的「已有 / 缺失」能力报告。 */
export declare function describePluginCapabilities(cfg: Required<Config>, coreSnapshot: any | null): { present: string[]; missing: Array<{ name: string; nextStep: string }> }
/** 把能力报告压成宿主日志可读文本。 */
export declare function formatCapabilityReport(cfg: Required<Config>, report: ReturnType<typeof describePluginCapabilities>): string
/** 异步取一次 core 诊断并输出报告；失败只进报告，不影响治理。 */
export declare function reportCapabilities(cfg: Required<Config>, deps?: { call?: typeof callDaemon; log?: (text: string) => void }): Promise<ReturnType<typeof describePluginCapabilities>>
/** Cordis 插件入口。 */
export declare function apply(ctx: Context, config?: Config, deps?: { call?: typeof callDaemon; log?: (text: string) => void }): void
