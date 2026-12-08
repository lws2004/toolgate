# toolgate 架构设计 · 边界、差距与路线图（§11–§14）

> 本文是 [architecture.md](../architecture.md) 的分册，章节编号与总目录一致。
> 返回总目录：[architecture.md](../architecture.md)

## 11. 边界：什么归工具层

**边界决策：本地小模型归工具层，不划到调用侧。** 边界如下：

| 能力 | 归属 | 理由 |
|---|---|---|
| 工具执行 | **toolgate** | 本职 |
| 确定性治理（截断/落盘/压缩） | **toolgate** | 必须早于数据离开 |
| **本地 SLM 判定与摘要** | **toolgate** | 这是工具的一部分，不是外部服务 |
| **本地 SLM 视觉理解** | **toolgate** | 同上 |
| 置信度门控 | **toolgate** | 判定的自然延伸 |
| agent 循环 | 调用侧 | 工具层看不到目标与步数 |
| 会话存储 / 检查点 | 调用侧 | 工具层无状态（缓存不算状态，见 §22.5） |
| 上下文压缩（跨轮） | 调用侧 | 需要看整个对话 |
| 云端模型选择 | 调用侧 | toolgate 不知道对面是谁 |
| 提示词构造 | 调用侧 | 不生成 prompt |

### 11.1 为什么 SLM 默认由工具层承担

这里的「内部」是**逻辑归属**（toolgate 负责调用与结果处理），不等于**进程内**；
物理形态（embedded / http）见 §18.1。三条理由权重不同：第一条决定默认档位，
后两条说明为什么不能把这件事外包。

1. **延迟**：跨进程调用本地模型要多一次 IPC（本机回环 1-3ms）。在判定槽位
   几十毫秒的预算里这笔开销不可忽略；30B 级 agent 模型推理是秒级，IPC 可以
   忽略，所以它更适合进程外（§18.1）。
2. **数据边界**：真正的边界是「数据不出机器」，不是「不出进程」。进程外只要走
   127.0.0.1 回环，仍在本机边界内；进程内只多一层「不经内核 socket」的保证，
   不是隔离成立与否的分水岭。要跨机器就违背 §8 的隔离目标。
3. **判据**：什么时候该调模型，取决于工具的上下文（输出多长、什么类型），
   外部服务看不到。

### 11.2 仍然不归工具层的三件事

- **跨轮压缩**：需要看整个对话历史，工具层只看单次结果
- **检查点**：需要知道「任务进行到哪」，工具层无状态
- **任务规划**：需要目标，工具层没有目标

第三条说的是**工具层**不做规划。目标可以由云端给，也可以由本地 agent 接——无论哪种，
规划都发生在工具层**之外**的循环里。本地模型如果会规划，那是「本地 agent」形态：
它**消费** toolgate 的工具，而不是成为 toolgate 的一部分（§21.7）。



### 11.3 与客户端会话压缩层的分工

**决策**：
- 跨轮压缩归客户端会话层；toolgate 只做单次结果定形（§11.2）。
- 不接受「先发送、后回写」的压缩方式；已发送内容不可回写（§16.3 对策五）。
- 工具层吸收三条：机械基线优先、结构化账卡、省略必须附可执行恢复路径。
- 判定式折叠采用保守门控：缺失不等于 0，低 margin 回退机械路径。
- 降级必须可观测，静默回退视为 bug。

dsh-ledger-compact 的对照与六条借鉴见附件 E.5。

---

## 12. 前提修正（已归档）

原设计的 8 处事实前提修正见附件 E.6 与 [ADR 0005](../decisions/0005-前提修正.md)；
正文不再重复。架构选择不依赖这些事实。


## 13. 现有实现与新架构的差距

本节是 **v2 定稿时**相对 v1 骨架的差距基线快照：当时仓库里的代码
（57 个测试通过）实现的是 v1 骨架，没有 SLM。下表只记录「差什么」，
**当前实现状态、逐项证据与验证基线一律以
[implementation-status.md](../implementation-status.md) 为准**（实现状态的唯一事实源），
本表不随实现进度更新。

### 13.1 可直接复用

| 模块 | 状态 | 说明 |
|---|---|---|
| 双阈值截断 | 完成 | v2 的第一层治理，不变 |
| 内容寻址落盘 | 完成 | v2 的落盘，不变 |
| 类型嗅探 | 完成 | v2 的 L0，不变 |
| 图片压缩流水线 | 完成 | v2 的降级路径，不变 |
| 行锚点 | 完成 | v2 保留为可选模式 |
| edit 归一化匹配 | 部分完成 | v1 已做行尾/空白归一化（含 CRLF、智能引号、破折号），第 4 级语义对齐未做；v2 扩到四级（§5.4） |
| MCP 传输 | 完成 | 无握手请求 + 标准 initialize 握手（接入主路径，见 §13.2 / §14 阶段 1.5）；per-request `_meta` 解析与版本校验在 `compat.rs` / `toolgate-mcp/src/lib.rs` |
| 六类处理器的 L0 层 | 部分完成 | 路径根校验、search 超时、env 白名单已补（§17.2）；剩余 edit 模式 C 与 read 单行超长落盘（逐项状态见 [implementation-status.md](../implementation-status.md)） |

### 13.2 需要新增

> 除 embedded 推理后端外，下表各项均已落地；逐项状态、证据与验证方式见
> [implementation-status.md](../implementation-status.md)（实现状态的唯一事实源）。

| 模块 | 工作量 | 依赖 |
|---|---|---|
| SLM 客户端（六个槽位的契约适配：classify / rerank / embedding / decide / summarize / vision） | 中 | 本地推理后端（llama.cpp / MLX / vLLM） |
| embedded 推理后端（动态库加载、模型实例与常驻管理、故障边界，§18.1） | 大 | llama.cpp / MLX 的 Rust 绑定 |
| 判定封装（命名问题 → 带概率的答案） | 中 | decide 槽位的接口形态 |
| `_meta` 解析 + 协议兼容层（2026-07-28 无握手 + 标准 initialize 握手） | 中 | MCP 传输层 |
| 协商层（intent → 输出形态） | 小 | 纯逻辑 |
| 置信度门控 | 小 | 纯逻辑 |
| 降级路径 | 小 | 纯逻辑 |
| 各工具的 L1/L2/L3 接入 | 大 | 上述全部 |
| 错误自检三层（类型/返回/测试） | 小 | 纯逻辑 + 测试 |
| 槽位可空时的降级分支 | 小 | 纯逻辑 |
| 改动后的事实返回（§5.7） | 小 | 纯逻辑 + 一次目录列表（第 2/3 级按配置） |
| L0 预热与 L1 预判（§22） | 中 | 缓存层 + 按 intent 的规则表 |

### 13.3 需要改动

| 模块 | 改动 |
|---|---|
| 每个工具的 run() | 从「执行 → 返回」改为「执行 → 理解 → 协商 → 返回」 |
| ToolResponse | 增加 confidence、slmStatus、intent、notices 字段（含 meta.noticeOverflow）；content 与 structuredContent 按 §4.4/§4.4b 分流；输出密度按 §4.7 |
| ToolSpec | 每个工具增加 intent 参数与 outputSchema 声明；description 按 §4.6 写三段式（能做什么 / 不能做什么 / 什么时候用别的工具）。write / edit 的 intent 只做统一校验与标注，输出形态按 §4.0 固定 |
| ToolError | 按 §1.4.5 重构：四个变体 + ErrorCode 枚举 + 三段式 |
| Cargo.toml | 按 §19.6 划分 default / optional feature；模型后端 feature 默认关闭 |

### 13.4 一个必须先解决的设计问题

**decide 槽位的调用形态与 MCP 的请求形态不匹配。**

decide 槽位的输入是「一个 state + 任意数量命名问题」，输出是「带概率的答案集合」。
这是**一次调用问多个问题**的批量形态。

而工具调用是逐个的：read 一次、bash 一次。如果每次工具调用都单独叫一次
decide 槽位，就浪费了它「一次问多个」的能力。

解法两条，取舍已按 §6.4 的实测定案（不再是待实测项）：

**方案 A：每工具单独调 decide 槽位**。简单，但每次只问 1-2 个问题，没用到批量能力。

**方案 B：请求级批处理**。在一次工具调用的处理过程中收集所有需要判定的点，
最后统一问一次 decide 槽位。复杂，但如果一个 agent turn 里有多个工具调用（PTC 场景
常见），收益明显。

**注意用词**：这里的「一次」指的是「一次 agent turn」，不是「一次 MCP 请求」。
PTC 里每次子调用仍是一个独立的 MCP 请求，工具层不做批量入口（§21.1、§21.4）。

**前提：turn 的载体**（2026-07-28 协议无状态后新增）

方案 B 要跨多个 MCP 请求聚合判定，但无状态协议没有 turn 概念。所以：

- `_meta.toolgate/turn` 是**可选**字段：`{ turn_id, seq, budget }`；
- 客户端传了，服务端才在 turn 内聚合判定；不传退化为方案 A（每工具单独调 decide 槽位）；
- 聚合状态只在 turn 内存在、可随时丢弃（§22.5）；不得跨 turn 复用，否则 §21.2 的「无隐藏状态」被破坏；
- §13.2 已列「`_meta` 解析 + 新旧协议兼容层」这一项。

**影响面限于服务端聚合类功能**：§21.7.1 的目标链路与 §18.4 的可重放由调用方持有 turn 状态，不需要服务端参与；真正需要服务端 turn 的只有本节方案 B 与 §22 的跨调用预判。

**建议已按 §6.4 的实测改判：B 的优先级上调，在阶段 1 做判定封装时留好 turn
聚合钩子，不必等到阶段 4。** 原判据是「A 的 5.7ms 本身可忽略」，那是 H100
短输入的推理口径；本机实测（§6.4）表明一次判定的真实成本由 state 长度决定。
方案 B 把同一 turn 内的多个判定合成一次 decide 槽位调用，
收益从「省几毫秒」变成「省 N 份 prefill 与 N 次固定开销」，是数量级的。
前提仍是本节已列的 `_meta.toolgate/turn` 载体：客户端不传则退化为方案 A。

**实现阶段的落点**：阶段 1 的判定封装先实现方案 A（每工具单独调 decide 槽位）作为默认路径，
并在封装里预留 turn 聚合钩子（接收 `_meta.toolgate/turn`）；跨请求聚合判定（方案 B）
随阶段 1.5 的兼容层与阶段 4 的优化落地。客户端不传 turn 字段时永远退化为方案 A，
工具层不因此产生跨请求状态（§22.5）。

**方案 B 的协议载体已经有了，不需要新协议。** 「一次调用问多个问题」的形状在协议层
已是现成的：

- **systemone 原生就是一次请求读出多个命名问题的概率**——toolgate 已实测（§18.1）：
  一次请求九问、一次前向读出全部概率，这正是 §5.1 的九问分解能一次调用问完的原因；
- **网关侧还有同构的 batch 端点**：`POST /v1/decide/batch` 入参
  `{state, questions: {qid: {type, instructions, criteria}}}`，出参 `{qid: 与单问同构的结果}`
  （来源见附件 E.10）。

所以方案 B 要做的只有一件事：**在 turn 内把多个工具的判定问题合并成一次调用**——
问题合并、结果按 qid 回填到各自的判定槽位。协议侧不新增，适配器侧不新增形状，
只有 turn 内的聚合状态。

**聚合状态的边界不变**：只在 turn 内存在、可随时丢弃（§22.5）；不得跨 turn 复用，
否则 §21.2 的「无隐藏状态」被破坏。这与本节已有的 turn 载体要求一致——方案 B
的难点从来不是协议，是 turn 内的聚合与丢弃。

**实现状态（2026-11-09）**：方案 A 已落地为默认路径（每工具单独调 decide 槽位，
一次调用问完该工具的全部问题）。方案 B 的「跨请求聚合」**未实现**，原因不是工作量，
而是收益前提不成立：

- systemone 一次请求只读**一个 state**；不同工具的输出各自是 state，无法合并成一次调用；
- 能合并的只有「同一 state 的多个问题」，而这在单次工具调用内**已经一次问完**
  （bash 九问、read 图片七问、read 文本十问、edit 六问、task 七问）；
- `_meta.toolgate/turn` 载体已解析（`compat.rs` / `understanding.rs`），留作后续
  出现「同一 state 跨请求复用」的调用形态时再接线。

**这不算违约**：本节已定「客户端不传 turn 字段则退化为方案 A」，工具层不产生跨请求
状态（§22.5）。若将来要真正落地跨请求批量，需要协议层让客户端一次带一批问题——
那会触碰 §4.0 / §21.4 的「工具层不做批量入口」，属架构变更，需另行评审。

---

## 14. 路线图

第一期（阶段 1–4）只覆盖 macOS（§19.7）；Windows / Linux 从阶段 6 起规划。

**实现状态的唯一事实源是 [implementation-status.md](../implementation-status.md)**：本节只写阶段划分与验收口径，逐项做到哪、证据在哪、下一步做什么，一律查那张表。

### 阶段 R：daemon + govern/pre 接缝（2026-11-14 新形态）

> 2026-11-14 reframe 把 toolgate 从 MCP 六工具供应商重定位为 agent 内置工具感知增强层
> （见 [reframe-2026-11-14.md](../reframe-2026-11-14.md) 与
> [architecture-review-2026-11-14.md](../architecture-review-2026-11-14.md)）。本阶段是新目标
> 形态；下方阶段 0–5 记录的是六工具 MCP 形态，现保留 `serve` 作调试通道（§18.2）。

- R1 定位层：常驻 daemon 进程外运行，手写本地回环 HTTP / Unix socket 传输（禁止层无 Web 框架，§1.5），对外只暴露 govern / pre 两个非 MCP 接缝（§18.7）。
- R2 读侧治理：govern 按返回形状路由到六类处理器（视觉 / 长文 / 错误 / 列表 / 结构化 / 元信息，§4.0a），免白名单；无 SLM 时确定性 L0 兜底。
- R3 写侧治理：pre 对经其的 write / edit 做 (mtime,size,sha256) 复核 + 写前快照，不一致 PRE_STALE 阻断（§18.6 / §20）。
- R4 接入层：薄适配器同仓独立模块（一期 pi / dsh），只搬运，核心仓零框架依赖；各宿主按需拉起自己的 daemon 实例（§18.2 唯一形态，配置变更自动重启）。
- R5 反向委派：本地无 SLM 时不自行出网，回投宿主会话模型，或降级 L0（§18.7 三约束）。

验收：daemon 在 Unix socket 上稳定提供 /govern 与 /pre；六处理器按形状可路由且有回归测试；
写前复核能阻断 PRE_STALE；核心仓零新增框架依赖。

### 阶段 0：架构定稿

- [x] 前提修正
- [x] 分工模型与三层结构
- [x] 各工具的智能路径
- [x] 成本模型与介入判据
- [x] 最少依赖原则与依赖台账（§1.5、§19.6）
- [x] **已审阅（2026-11-07，见 docs/architecture-review-2026-11-07.md）**

### 阶段 1：SLM 接入层

- 六个槽位的客户端适配（classify / rerank / embedding / decide / summarize / vision）
- 判定封装：把「命名问题」映射到 decide 槽位的输入格式
- 置信度门控
- 降级路径（模型不可用时静默回退到 L0）

验收：能对一段固定文本问「有错吗」，拿到带概率的答案。

**验收形态（2026-11-09 实测通过）**：`toolgate decide` 子命令 + 本机 StartLux
服务（127.0.0.1:8090，StartLux-Decision-v1.1-4B-AutoThink）端到端，走
`source: systemone` 协议（§18.1）。实测三组 noul 概率：肯定事实 0.997、
肯定错误 0.960、state 未提及 0.126——形态与 §7.2 门控同向（概率而非布尔）。

**这一条勾选记的是实现状态，不是架构决策**：§14 是路线图，「带概率的答案」这个
验收目标在 §3.2 的 decide 契约与 §7.2 的门控里已经定案，本轮没有改动任何架构
决策，只是首次有端到端实测证据。systemone 协议本身见 §18.1。

**尚未覆盖的部分**（不影响本条验收）：六个槽位的客户端适配六条全落——decide
（systemone / noul）、summarize（text 适配器）、rerank（ordered 适配器）、
embedding（原生 `/v1/embeddings` 适配器，余弦排序在工具层）、vision（多模态 chat
适配器）、classify（json 适配器，模型自报分数、非校准）；
§13.4 的 turn 聚合钩子（方案 B）随阶段 1.5 与阶段 4 落地；`external-protocols`
feature 默认关闭，默认构建下这条路径不可用（§19.6）。

同期完成错误自检三层（§1.4.5）与 `ErrorCode` 枚举——它们是纯逻辑，不依赖模型，可以先做完。

### 阶段 1.5：兼容性

- v2 首版默认 `raw`（§4.2）
- MCP 协议兼容层：2026-07-28 无握手 + 标准 initialize 握手（§13.2）。
  **initialize 不是「旧版兼容」而是接入主路径**：官方 SDK 客户端
  （`@modelcontextprotocol/client`，本机 capability-catalog 与 dsh-mcp-client 都用它）
  连接时先发 `initialize` 再发 `notifications/initialized`，之后才 `tools/list`；
  删掉这条分支，任何官方 SDK 客户端都连不上
- 升级指南与客户端迁移说明

验收：v1 客户端不改参数升级后，行为与 v1 一致；新客户端可用 `auto` 与 `_meta`。

### 阶段 2：单工具接入

按收益排序接入，不做并行：

1. **bash**（收益最大）→ decide 判定 + summarize 摘要
2. **read 图片**（第二）→ decide 槽位判 image_kind / need_pixels + vision 槽位理解（§5.3 / §10.1）
3. **search**（第三）→ rerank 槽位
4. **edit**（第四）→ 四级匹配 + decide 槽位失败归因 + 改动后的事实返回（§5.7）
5. **task**（第五）→ decide 槽位状态判断

验收：bash / read 图片 / search / task 都有 raw 与协商两条路径，且 auto 判定正确；edit 的失败归因按 §5.4 在 decide 槽位不可用时降级告知；write / edit 不产生可协商的大块内容（§4.0 是上位约束，不是放宽验收），intent 只做统一校验与 meta 标注；理解链（§4.8）先在 bash 与 read 图片落地，多步与并发行为有测试。

**进度记录（2026-11-09，实现状态，非架构决策）**：

- **bash 的 decide 判定已接入工具层**——真实调用槽位（不是占位）、产出结构化事实
  （`exitCode` / `errorKind` / `severity` / `spillPath`）、走 §7.2 的门控。判定的
  落地口径（多值语义分解成 9 个二元问题、有界 state、触发条件、失败语义）见 §5.1
  的「L1 判定的落地口径」；槽位状态与 confidence 的产出规则见 §7.3。
  判定不可用时结构化字段给 `errorKind` = `"unknown"`、`severity` = `"unknown"`、
  `failedItems` = 空数组——**与「判定为无错」是两回事**（`"none"` 才是判定得出
  「没有错误」）。
- **edit 第 4 级已接 decide 槽位**——语义对齐的实际路径是
  「**机械分诊 → 判定 → 安全应用或归因报错**」：三级机械匹配都没命中时先算机械
  相似度，相似度低于阈值直接按「根本不存在」归因（不调判定）；命中候选才问
  六个二元问题（差异类型五选一 + 能否安全应用），`failure_kind` 取概率最大者，
  建议由 `failure_kind` 机械映射、位置由机械相似度给出（判定不产出自由文本、
  不产出位置）。落地口径见 §5.4 的「第 4 级的落地口径」。
  **判定的结论要驱动写操作，所以门控在 §7.2 三档之上叠了一层不可逆性约束**：
  只有 p ≥ 0.85 才允许自动写回，0.60–0.85 的低置信档一律不自动改（报错 + 归因
  + 建议，把决定权交回调用方）。
- **task 的 L1 状态判断已接 decide 槽位**——`state?` / `progress?` 按 §5.5 的落地
  口径分解成七个二元问题，一次调用问完再归并；产出结构化事实 `state` / `progress` /
  `confidence`，走 §7.2 的门控。判定不可用时三者给 `unknown` / `unknown` / `null`，
  **不编造状态**（§3.8 / §4.6）。落地口径见 §5.5 的「L1 判定的落地口径」。
- **bash / task 的 `intent=summary` 都已接 summarize 槽位**——L1 判定后分别按
  §5.1 / §5.5 的「L2 落地口径」尝试摘要：成功时 content 只给摘要（判定事实与落盘
  指针在 meta），不可用时按 §3.8 退到原文 + 降级告知，**不编造摘要**（§4.6）。
  task 的 `auto` 路径按 §5.5 的 > 2000 token 条件进入摘要，显式 summary 不受该门槛。
- **search 的 rerank 已接入工具层**——命中 > 20 且槽位可用时真实调用 rerank 槽位，
  按 §5.2「rerank 接线的落地口径」重排命中后再截断；调用失败或槽位不可用时降级为
  `unavailable` + `SLOT_UNAVAILABLE` 告知，**不谎报 applied**（§4.6）。
- **read 图片的 vision 文本理解已接入**——`plan_image` 的 vision 可用性按绑定 +
  §3.10 能力矩阵真实判定（不再硬编码 false）；上游不收图且 vision 可用时走
  `TextUnderstanding`（压缩流水线 → vision 的 `describe`），上游收图时
  `structured` / `summary` 也走本地理解；调用失败按上游能力降级（收图退压缩后
  原图、不收图退元信息）并按 §4.4b 告知。**按 `image_kind` 分流与 `need_pixels`
  三档当时未接**（依赖 decide 判定），本轮已由下一条接入。
- **read 图片的 decide 判定已接入**——auto / structured / summary 走 §5.3 的七问
  （五类 image_kind + has_text + need_pixels）：image_kind 取五个候选的最大概率、
  最大者 < 0.5 记 unknown；need_pixels 按 §10.1 三档（不另设阈值）；vision 任务档
  按 kind 分流（UI 截图 → ground / 文档与代码截图 → OCR / 图表与照片 → describe）。
  auto 的三档分别给原图 / 结构化 / 两者都给（结构化在前）；decide 不可用时保守给
  原图并告知。真实链路实测（2026-11-09 本机 StartLux systemone）：320x180 合成图
  七问一次调用返回，need_pixels 概率 0.708 落中间区间（对外 meta 给 `both`）、
  imageKind 判 unknown（合成图不是真实 UI 截图）；另用真实截图（2346x1032）实测
  imageKind=ui_screenshot、hasText=true、need_pixels 概率 0.91（对外 `original_only`），
  判定形态正确——**真实场景多图复核与阶段 2 整体验收仍待完成**。
- **write 的 §5.7 事实返回已补齐**——新建与覆盖都返回 `facts`：`changed`（diff
  增删行数与行号范围）、`file`（行数/字节/编码/行尾）、`nearby`（同目录构建描述
  文件清单）、`diff`（unified，超 200 行 / 40KB 截断并标 `diffTruncated`）；
  原有 `created` / `snapshot` / `encoding` 字段保留。edit 与 write 共用
  `edit_path::unified_diff` 的实现（§5.7 只给事实，不给指令）。
- **read 图片 auto 判定的真实截图复核已通过**（2026-11-09，带 `external-protocols`
  构建 + 本机 StartLux systemone）：用 moli 渲染的真实管理后台截图（1920x1080，
  订单表格 + 侧边栏 + 状态标签）实测 `intent=structured` 得 `imageKind=ui_screenshot`、
  `hasText=true`、`confidence=1.0`；`intent=auto` 得 `confidence=0.9`（= need_pixels
  概率，落 0.2–0.8 中间区间）。**vision 文本理解的端到端未实测**——本机没有视觉模型，
  该路径只由单测覆盖；这不影响「auto 判定正确性」这条验收。
- **阶段 2 验收已满足**：bash / read 图片 / search / task 都有 raw 与协商两条路径；
  edit 的失败归因按 §5.4 在 decide 不可用时降级告知；write / edit 不产生可协商的大块
  内容；理解链在 bash 与 read 图片落地。classify 槽位无真实分类模型实测，不影响本阶段。
  上面八条是当前进度记录，**不是架构决策的变更**——§5.1、§5.2、§5.3、§5.4、§5.5、§5.7、§7.2、§7.3 的契约
  早已定案，本轮只是把实现状态写清楚。

### 阶段 3：协商层与 intent

- intent 参数全面接入
- 结构化输出的 schema 固定
- 置信度与 slmStatus 进 meta

验收：调用方能用 intent 精确控制拿到什么。

### 阶段 4：优化

- decide 槽位批处理（方案 B）：优先级已按 §6.4 实测上调，见 §13.4；仍需 §13.4 的 turn 载体
- L0 预热与 L1 预判（§22）
- 流式输出（暂不做：MCP progress notification 只报进度，不改变工具结果的返回形态）
- 质量阶梯标定（优先：不需要新依赖，收益确定，见 §10.2b）
- 理解链的并发调度调优（§4.8：链级并发上限与 DAG 拓扑）
- 有损 WebP（条件触发，三条判据见 §10.2b）
- 进程组管理

### 阶段 5（可选）：本地 agent 消费形态验证

- 工具在「本地 agent 消费」形态下的行为校验（§21.7）：intent=raw、事实返回、错误 nextSteps、structuredContent 稳定
- **不包含**本地 agent 自身的实现、模型部署与完成率评测——归调用方（§21.7.9）

**说明**：这是兼容性验证，不是 toolgate 的功能阶段；是否值得做取决于调用方是否采用本地 agent。

**进度记录（2026-11-09，实现状态）**：四项已落成集成测试
`crates/toolgate-core/tests/agent_consumption.rs`（4 个用例）：raw 下六工具不调模型且
`slmStatus` 全 `unavailable` / 五类错误带 code + nextSteps / write-edit-search-bash-read
的结构化事实字段名稳定 / 告知同时进 content 与 structuredContent。**集成测试发现并修掉
一个真实缺陷**：bash 截断告知此前只进 content，structuredContent 没有 `TRUNCATED` 条目
（违反 §4.4b 两个通道）。

### 阶段 6（后续规划）：Windows / Linux

- 进程管理（Job Object / POSIX）、快照数据面（FICLONE / ReFS）、路径与权限（ACL / 盘符）的移植（§19.7）
- 不在第一期承诺，不预留实现

---
