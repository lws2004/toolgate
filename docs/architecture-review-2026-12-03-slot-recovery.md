# 架构评审报告 2026-12-03：槽位恢复策略、可用性监控与验证按钮

> 本报告是历史证据（§3.6），只作待办来源；修复落在架构正文，不回写本报告结论。
> 评审对象：用户请求「网络抖动需要恢复策略，并能在插件配置中更新状态（模型可用性监控），设置页提供验证按钮」。
> 依据：§2 红线第 1 / 5 条、§3.8、§3.10、§3.11、§7.3、§18.1、§18.7、§18.9、§22.5、附录 D；
> DSH 官方 Cordis 教程 `05-config.zh.md` 与插件页 README `ui-plugin-manager/README.zh.md`（`plugins.detail.actions` 扩展点）。

## 1. 定案核对

| 用户口径 | 正文落点 | 结论 |
|---|---|---|
| 网络抖动要有恢复策略 | §3.11 失效状态机：transient 禁用冷却到期 → recovering 半开 → 下一次真实调用探测，成功回 verified、失败重置冷却 | 闭合 |
| 只在必须时探测，不是每次都变 | §3.11：冷却期内零尝试、到期只放行一次；不后台轮询、不跨协议重选（§3.10） | 闭合 |
| 能力问题不被伪装成抖动 | §3.11：shape mismatch 硬禁用，只能改配置重启或显式验证；两类失败路径分离 | 闭合 |
| 插件配置里能更新状态（可用性监控） | §18.7 `/capabilities` 响应加 `state` / `failureCount`，插件侧定时刷新（已有 `capabilityRefreshMs`） | 闭合 |
| 设置页验证按钮 | §18.7 新增 `POST /capabilities/verify`（运维管理面）+ 浏览器半侧 `plugins.detail.actions` 按钮 | 闭合 |
| 不改对外工具契约 | §7.3 封闭四态不变，`recovering` 只映射到 `degraded`；细粒度状态只在诊断面与 `toolgate list` 暴露 | 闭合 |

## 2. 结论分级

| 级 | 结论 |
|---|---|
| P0 | 无 |
| P1 | 无（文档层）。实现层缺口单列第 4 节，进入实现阶段前须闭合 |
| P2 | 无 |
| P3 | 无 |

## 3. 一致性核对（含红线）

- **红线 1**：`POST /capabilities/verify` 与 `/capabilities` / `/stats` / `/health` 同属运维管理面——不是 MCP 工具、不承接工具输入、不参与治理决策、不回写模型上下文。验证按钮只在自身 bundle 详情页渲染，不新增工具声明，符合 §4.0a。
- **红线 5**：健康状态（含冷却时刻、失败计数）是进程内可丢弃缓存，不持久化、不跨请求复用为会话状态（§22.5）。
- **红线 6**：验证是宿主用户显式动作，模型不能通过 intent 触发；不改变隔离档位。
- **§7.3 契约稳定**：`slmStatus` 仍是四态，recovering 映射 degraded；新增字段只在 `GET /capabilities` / `toolgate list` 出现，旧消费者不受影响。
- **§18.9 不热加载**：验证只改内存健康态，不改配置；配置变更（冷却时长 / 失败阈值 / serves）仍需重启。
- **§3.11 失败分类**：transient 与 shape mismatch 的恢复差异与「不做静默转换」同源；冷却时长可配为 0 回到硬禁用，保留旧行为。
- **样本真实性**：验证用最小合法样本，vision 无 `dataBase64` 返回 `skipped` 不造假图（§4.0a ⑦「daemon 不自行取字节」）。
- 本次改 §3.11 / §18.7 / 附录 D 三处，未改章节编号、未触碰冻结文档与历史评审报告。

## 4. 遗留（待实现阶段）

1. core：`slot_state.rs` 加 recovering 态 + 冷却计时 + 失败类别区分；`config.rs` 解析 `slm.recovery_cooldown_secs`；`SlotClient` 提供 `probe(slot)`（绕过 disabled 一次）+ 健康态细粒度视图 + 验证样本构造。
2. daemon：`/capabilities` 响应加 `state` / `failureCount`；新增 `POST /capabilities/verify`，经专属 Runtime 执行真实调用，复用 `SlotCallError` 给 reason/nextSteps。
3. 适配器：浏览器半侧加「验证」按钮（`plugins.detail.actions`，仅本包详情页），POST `/capabilities/verify` 并渲染结果；重建 `lib/client.js`（不手改产物）。
4. 实现状态新增 R19 行与验证基线；文档改动跑 `./scripts/check-doc.sh`。

## 5. 验证结果（文档阶段）

| 命令 | 结果 |
|---|---|
| `./scripts/check-doc.sh` | 退出码 0：§0–22 与附录 A–D 齐全、139 个交叉引用全部存在、围栏成对、链接通过、总行数 7336 |
| `git diff --check`（文档） | 退出码 0，无空白错误 |

工作区原有未提交改动（本仓 R18 表格 worker、适配器仓 index.js 既有改动）不属本轮 diff，保留原状，交付时说明。
