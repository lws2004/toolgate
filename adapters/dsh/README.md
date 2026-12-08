# @toolgate/dsh-adapter

toolgate 的 **DSH 薄适配器**：把宿主内置工具（read / bash / edit / search …）的返回与写前参数搬到常驻 daemon 的 `govern`（读侧）/ `pre`（写侧）接缝，再把治理后的形状写回宿主。

- **零执行逻辑、零工具声明**：不注册 MCP 工具，不接管执行；只监听 Cordis 的两个瀑布接缝。
- **免白名单**：钩子是全局的，按返回形状路由由 daemon 侧 `sniff_shape` 判定。
- 架构依据：[架构 §18.2 / §18.6 / §18.7](https://github.com/lws2004/toolgate)（适配器为同仓独立模块、核心仓零框架痕迹；各宿主按信任域拉起自己的 daemon 实例）。

## 它做什么

| 接缝 | 方向 | 行为 |
|---|---|---|
| `tools/post-execute` | 读侧 | 工具成功后取 `content` 文本块 → `POST /govern` → 用治理结果替换文本块（长文截断+落盘指针、列表重排、错误三段式等）；PTC 嵌套调用（`exec.parent` 非空）不治理，因为其结果只回到外层程序、不会进入模型上下文 |
| `tools/pre-execute` | 写侧 | `write`/`edit` 执行前，按「该 agent 上次 read 到的指纹」组装 `POST /pre` → 不一致则 `deny`（PRE_STALE），一致则写前快照 |

设计要点：pre 的期望指纹**不是写前一刻的当前值**（那样永远一致、复核失效），而是拦截 `read` 成功时缓存的真值；因此在 DSH 里「读完再改」受保护，「未读先写」只做快照不做复核。

## 安装与启用

1. daemon 由适配器按需拉起（§18.2 唯一形态，默认 `daemonManage: true`）：首次调用时若 socket 不存在就自行 spawn，空闲 `daemonIdleMs`（默认 5 分钟）后退出，配置变更时自动 `stop`+`ensure` 重启生效。不再支持外部常驻 / launchd 托管形态。

2. 以 Cordis 插件方式加载（本地 file:// 直挂，示例）：

   ```yaml
   # ~/.dsh/cordis.patch.yml
   - insert:
       - id: toolgate-adapter
         name: "file:///Users/you/workspace/toolgate/adapters/dsh/index.js"
         config:
           socketPath: "/Users/you/.toolgate/daemon.sock"
           govern: true
           pre: true
   ```

   或作为自带 bundle 安装，由 `cordis.patch.yml` 的 `insert` 自动 reconcile。

## 配置

| 键 | 默认 | 说明 |
|---|---|---|
| `socketPath` | `$TOOLGATE_SOCKET` 或 `~/.toolgate/daemon.sock` | daemon Unix socket |
| `daemonManage` | `true` | daemon 生命周期归适配器管：按需拉起、空闲退出、配置变更自动重启 |
| `daemonBinary` | 空（按 `TOOLGATE_BIN` 或本机 release 路径） | daemon 二进制路径 |
| `daemonIdleMs` | `300000` | 空闲退出等待（毫秒） |
| `daemonStartTimeoutMs` | `10000` | 等待 socket 就绪上限（毫秒） |
| `govern` | `true` | 是否挂读侧接缝 |
| `pre` | `true` | 是否挂写侧接缝 |
| `failOpen` | `false` | 默认 fail-closed：daemon 不可用/超时时返回结构化错误，不静默放行敏感内容；仅显式配 `true` 才原样放行并记 `DEGRADED` 结构化告警（ADR 0010 决策 3） |
| `degradedLogPath` | `~/.toolgate/degraded.jsonl` | 显式 `failOpen=true` 放行时 `DEGRADED` 告警的 JSONL 落盘路径（与 stderr 双通道）；写失败不影响治理 |
| `ptcMetrics` | `true` | 是否记录 dispatch 覆盖观测（§15.6，全模式适用；键名沿用历史）；关闭后不写文件 |
| `metricsHttp` | `true` | 是否注册只读监控路由 `GET /toolgate/metrics`（插件页 browser half 取数用；`required` 认证） |
| `metricsPath` | `/toolgate/metrics` | 监控路由路径，须与 browser half 的 fetch 路径一致 |
| `governStatePath` | `~/.toolgate/govern-state.json` | 恒定大小累计快照；界面刷新只读它（O(1)） |
| `governLogPath` | `~/.toolgate/govern.jsonl` | 治理明细（核对用）；超过 `governLogMaxBytes` 轮转为 `.1`，只留一代 |
| `governLogMaxBytes` | `5242880`（5MB） | 明细轮换阈值 |
| `ptcLogPath` | `~/.toolgate/ptc.jsonl` | dispatch 覆盖观测的 JSONL 路径（全模式适用）；每行一条 dispatch，只落标识哈希与形状 |
| `timeoutMs` | `30000` | 长文档档超时（毫秒）：需覆盖本地 SLM 热态（实测约 17–20s），过小会 failOpen 透传 |
| `timeoutShortMs` | `5000` | 短文本/小结构化结果档超时（≤16 KiB 且 <200 行） |
| `timeoutListingMs` | `2000` | 列表档超时（≥20 行且半数为 `- ` / `* ` / `path:line:col:` 形状）；daemon 侧 2s 预算外的确定性兜底是毫秒级返回 |
| `timeoutSummaryMs` | `120000` | 仅显式 `intent=summary` 时使用；只有该意图允许放宽 |
| `intent` | `raw` | 读侧意图：raw / summary / structured / visual / auto（v2 首版默认 raw） |
| `isolation` | `summary` | 读侧隔离档，透传 `policy.isolation` |
| `slmPrefer` | `delegate` | 降级链顺序：默认反向委派给宿主会话模型（agent 对话模型）；显式配 `auto` / `local` 才本地 SLM 优先（§3.8） |
| `preTools` | `['write','edit']` | 写侧保护的工具名 |
| `delegate` | `true` | 无本地 SLM 时是否把视觉/长文/列表/错误的理解反向委派给宿主会话模型 |
| `delegateSocket` | 同 `socketPath` 目录下的 `delegate-<pid>.sock` | 委派回投的 Unix socket；适配器自己监听，daemon 回调 `/delegate` |
| `configPath` | `~/.toolgate/config.yaml` | 插件设置页写回的 core 配置文件路径 |
| `configCheckBin` | 空 | `toolgate` 二进制路径；未设置则**拒绝写槽位配置**，避免绕过 `config check` |
| `slotBindings` | `{}` | 设置页槽位绑定：`{slot: {source, baseUrl, model, apiKeyEnv, adapter}}`；空对象不改 core 配置 |
| `capabilityRefreshMs` | `5000` | 能力状态刷新间隔；0 关闭 |

### 设置页与能力报告

插件导出 `Config` schema（`@deepseek-ai/schemastery`），宿主设置页据此显示并校验上表配置项；
普通字段保存后由宿主重载插件，只改变插件进程内的开关，**不热加载 core 配置**。

每次 `apply` 异步读一次 daemon 的 `GET /capabilities`，在宿主日志输出「生效配置 / 已有能力 /
缺失能力」：插件侧开关与 core 六槽位分别列出，缺失项带可执行下一步（例如 `socketPath`
不通时提示检查 daemon；槽位未绑定时转发 core 的 `nextSteps`）。daemon 不可达时只报
「core 能力未知」，不用插件开关冒充槽位绑定。core 的 `models` / `slots` 改动仍需重启 daemon，
报告才会更新。该报告走宿主日志，不注册工具、不改工具签名。

### 设置页配置槽位（§18.7）

`slotBindings` 会把六个槽位的模型绑定写回 `configPath` 的顶层 `models` / `slots` 段，其余配置段与注释原样保留。保存流程：先跑 `toolgate config check --json`，失败不落盘、不重启；成功后若配置真有变化（`changed=true`），适配器自动 `stop`+`ensure` 重启自管 daemon 使新配置生效；实例此刻已空闲退出则下次首次调用自然 spawn 新实例读新配置——两条路都自动生效。无变化不写盘、不重启。设置页/日志按 `capabilityRefreshMs` 定时刷新 `GET /capabilities`。槽位全空时不写文件、不阻断治理，继续走本地 SLM → 宿主委派 → L0 降级链（§3.8）。

## 治理时间预算

适配器按请求形状分级超时（架构 §4.0a）：短文本 5s、列表 2s、长文 30s，只有显式 `intent=summary` 放宽到 120s。`failOpen` 默认 `false`（fail-closed，ADR 0010 决策 3）：daemon 不可用/超时时返回结构化错误，不静默放行敏感内容；仅显式配 `failOpen=true` 才原样放行并记一条 `DEGRADED` 结构化告警，其中超时放行仍附短告知（`（toolgate 治理超时 Nms，已原样返回）`）——模型能据此重试，而不是猜结果为何原样。放行档的 `DEGRADED` 告警同时写 stderr 与 JSONL 文件（`degradedLogPath`，默认 `~/.toolgate/degraded.jsonl`），每行一条结构化记录（含 ts / seam / reason / tool / error），便于离线审计。超时判定在适配器侧（发起前按内容估算），daemon 侧另有自己的预算与确定性兜底（§4.0a 治理时间预算）。

## 测试

```bash
npm test                           # 等价于 node --test --test-concurrency=1 test/*.test.mjs
bun test test/*.test.mjs           # 或 bun run test:bun；bun 1.4.4 没有 bun --test 入口
```

集成用例默认使用 `仓库根 /Users/you/workspace/toolgate/target/release/toolgate`（可用 `TOOLGATE_BIN` 覆盖）；找不到二进制时该套件自动 skip。当前：**77 通过 / 0 失败**（`npm test` 串行口径；`bun test` 口径 72 pass / 0 fail，两者对 skip 用例的计数不同）。含真实 socket 往返、长文截断落盘、PRE_STALE 拒绝、插件装载冒烟、委派协议单测、多 agent 缓存隔离、分级超时与超时告知，fail-closed 拒绝、`DEGRADED` 告警与 JSONL 落盘单测，dispatch 覆盖观测（§15.6，全模式）、监控聚合与 Host 路由单测，以及 lazy-CJS 产物格式断言。连接复用的 keep-alive agent 在插件卸载（`ctx.effect`）与测试 teardown 时由 `releaseDaemonAgent` 释放；GET 请求不再虚报 `content-length`，避免 daemon 按长度读 body 时超时。按需拉起的 daemon 由 `<socket>.owner` 记录 pid：宿主被强杀后下次加载会认领同一实例（校验 pid + 命令行）并恢复空闲计时；socket 丢失但进程仍在则先回收再拉起；owner 缺失时按外部实例处理，绝不 kill。

## 插件页监控面板（§15.6）

在 Web 侧边栏 **Plugins → Installed → toolgate 适配器** 详情页底部显示一个「toolgate 监控」
section：治理请求数 / 字节与估算 token、`estSavedTokens` / 平均与 P95 延迟、调用覆盖分解（全模式；dispatch / 进上下文结果 / 程序内子调用 / 实际治理）、decide 判定与低置信数、降级事件种类，以及
**按槽位的效果归因**（仅显示实际参与 local/delegated 的槽位：请求数与估算节省 token）。
每 5 秒刷新。

数据路径：browser half（`lib/client.js`，懒加载模块）→ `GET /toolgate/metrics`（`required` 认证）
→ Host 侧只读**恒定大小快照** `govern-state.json`；daemon `/stats` 只作 live 对照。
默认响应**只有统计**（totals / byShape / slots / slotEffects / degradations / ptc 计数 / decisions 计数），
不含明细行、不含原文。

**明细按需**：排查时请求 `GET /toolgate/metrics/detail?kind=ptc|degraded|decisions&limit=200`
（同 `required` 认证），返回对应 JSONL 的尾部行。面板默认不读、不展示明细；快照缺失时
`collectMetrics` 回退到明细流式计数（内存恒定）而非展示明细。

**快且准、累计不丢**：每次治理异步入队（不阻塞治理返回），先把结果折进快照（原子 rename
写入），再追加明细 `govern.jsonl`。面板刷新只读小快照（O(1)），不随治理次数增长而变慢；
快照缺失时回退明细全量聚合。明细超过 `governLogMaxBytes` 轮转为 `.1`（只留一代、不无限
增长），累计不受影响——快照是事实源。daemon 空闲退出/重启后累计仍在；不可用时 `daemonError`
如实标注。插件卸载时 `flushMonitor()` 等待最后几笔；进程被 SIGKILL 时最后几笔可能丢失，
这是异步写入的诚实边界。用 `metricsHttp: false` 关闭路由即可让面板显示「读取失败」而不影响治理。

`lib/client.js` 由 `scripts/build-client.mjs` 从 `src/client/index.js` 生成（lazy-CJS 封装，
只依赖 baseline 的 `react`）。仓库外无法复用官方 `clientBundle` 预设，故用最小生成器；
改 browser 代码后必须跑 `bun run build:client` 重新生成，不要手改产物。

## dispatch 覆盖观测（§15.6，全模式适用）

**插件本身对 F1 / F2 / F3 三种形态都适用**：`tools/post-execute` 是全局 waterfall，按返回
形状路由、免白名单（§18.2），不需要为某种模式单独启用。下面这套观测同样覆盖所有模式。

每次 `tools/post-execute` dispatch 追加一行 JSONL 到 `ptcLogPath`（默认 `~/.toolgate/ptc.jsonl`，
键名沿用历史）：`ts` / `rootHash` / `callHash` / `tool` / `nested` / `governed`。`rootHash` 取
`exec.rootCallId`（缺省 `callId`）的 sha256 前 16 位，`nested` 由 `exec.parent` 是否存在判定。
口径对三种形态都成立：

- F2（PTC）：`nested=true` 是只回程序、不进上下文的子调用；`nested=false` 是外层结果。
- F1 / F3 或无嵌套标记的宿主：`nested` 恒为 0，所有 dispatch 都进上下文，`modelVisible` 等于
  dispatch 总数——如实反映「没有程序内子调用」，不是缺失数据。

`governed=false` 的条目含嵌套跳过、无文本块与治理失败。只落标识哈希与形状，**不落参数与
内容原文**，与 `decisions.jsonl`（§15.2）同一纪律；落盘失败不影响治理，可用 `ptcMetrics: false`
整体关闭。`nested` 记的是宿主自身的调用形状，不是 toolgate 造成的减少量——「相对无治理基线
下降」需另开 A/B 对照才能量化。

## Model Experience

插件对模型是**透明的**：它不新增工具、不改工具签名，模型看到的仍是原工具。差异只在返回形状——超长结果变短并附落盘指针（`meta.spillPointer`），错误统一成 `code/fact/reason/nextSteps` 三段式，写侧过期时模型收到一条可执行的 `deny`（「重新读取后再写」）。默认 `failOpen=false`（fail-closed，ADR 0010 决策 3）：daemon 不可用/超时时模型收到结构化错误而不是原文，不静默放行敏感内容；仅显式配 `failOpen=true` 时才原样放行并记 `DEGRADED` 告警，此时超时多收到一行短告知（`（toolgate 治理超时 Nms，已原样返回）`）——这是放行档下超时产生的唯一可见差异。

### KV Cache effect

治理发生在**结果进入上下文之前**（宿主侧后处理），不修改系统提示、工具定义或历史消息前缀。因此对上游模型的 KV 缓存前缀**零影响**：同一工具调用前后，缓存命中范围不变；只有该次工具返回的正文变短/变形，属追加内容而非前缀变更。

## Known Limitations and Deferred Work

- **视觉经反向委派**：DSH 的 image 内容是附件引用（不透明 `attachmentId`，无文件路径/内联字节）。适配器只把引用+元信息传给 daemon，不传 base64 字节；需要看图时由 daemon 回调适配器的 `/delegate`，在原宿主内用 `ctx.llm.stream` 处理原图块。宿主无模型回调时降级为元信息，不解析像素。
- **写侧只覆盖 `write`/`edit`**：`bash` 与脚本副作用不在 `pre` 保护范围（架构 §18.6 明确）。
- **SLM 依赖项降级**：daemon 的 summarize/rerank/vision/classify 在 `delegate` 关闭或宿主无模型时降级 L0（规则兜底），治理偏保守。
- **pi 宿主未实现**：本轮仅 DSH（目标口径「pi 暂不做」）。
