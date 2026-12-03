# 架构评审报告 2026-12-03：插件配置显示与只读能力诊断

> 本报告是历史证据（§3.6），只作待办来源；修复落在架构正文，不回写本报告结论。
> 评审对象：用户 2026-12-03 请求「适配器的插件也能设置、显示配置，并实时提示配置后的已有能力、缺失能力」；用户确认两项都做。
> 依据：§2 红线第 1 / 5 条、§4.0a、§4.4b、§7.3、§18.2、§18.7、§18.9；DSH 官方 Cordis 教程 `05-config.zh.md`（插件 `Config` schema 与配置更新）与 `06-composition-and-hmr.zh.md`（配置更新触发重载）。

## 1. 定案核对

| 用户口径 | 正文落点 | 结论 |
|---|---|---|
| 插件能设置、显示配置 | §18.7「适配器插件的设置与能力显示」：导出宿主原生 `Config` schema（Standard Schema），宿主设置页显示并校验；`apply` 时报告生效值 | 闭合 |
| 实时提示已有能力 / 缺失能力 | §18.7「能力诊断（`GET /capabilities`）」+「适配器插件的设置与能力显示」：每次请求读 `SlotClient` 内存健康态；插件配置保存后由宿主重载插件重新报告 | 闭合 |
| core 配置不被「实时」带偏 | §18.7 的 `configReload=restart-required` + §18.9 / 附录 D 原定「不支持热加载」 | 闭合 |
| 缺失原因可执行 | §18.7 规定 `reason` / `nextSteps` 取自 `SlotBlocker`，与 `slmStatusDetail` / `SLOT_UNAVAILABLE` / 启动告警同源 | 闭合 |
| 不新增工具 | §18.7 规定报告走宿主日志；`GET /capabilities` 与 `/health` / `/stats` 同属运维只读面，非两个接缝 | 闭合 |

## 2. 结论分级

| 级 | 结论 |
|---|---|
| P0 | 无 |
| P1 | 无（文档层）。实现层缺口单列于第 4 节，进入实现阶段前须闭合，不属本次文档评审的阻断项 |
| P2 | 无 |
| P3 | 无 |

## 3. 一致性核对

- `GET /capabilities` 不承接工具输入输出、不参与治理链、不回写模型上下文、不计入 `/stats`，与 §2 红线第 5 条「工具层无会话状态」一致。
- 插件配置 schema 只作用于插件进程内开关；core 的 `models` / `slots` 变更仍需重启 daemon，与 §18.9「配置变更要重启」不冲突。
- 六槽位状态沿用 §7.3 四态语义；`missing` 的 `reason` / `nextSteps` 复用 `SlotBlocker`，不在插件侧另算能力规则（§18.9 配置幻觉反制）。
- 无本地槽位客户端时全量 `missing`，不以「声明即能力」（§3.11）。
- 本文只在 §18.7 新增内容，未改章节编号、未触碰冻结文档与历史评审报告。

## 4. 遗留（待实现阶段）

1. core / daemon 实现 `GET /capabilities`：六槽位齐备、`available` / `missing` 分组、`configReload=restart-required`，补 daemon 单测与真实 socket 集成断言。
2. 适配器独立仓实现 `Config` schema（宿主设置页显示/校验）与 `apply` 能力报告：插件侧开关 + daemon 连通 + core `GET /capabilities`；daemon 不可达时给可执行下一步；补 schema 与报告单测。
3. 实现状态新增 R14 行与验证基线；文档改动跑 `./scripts/check-doc.sh`。
4. 工作区原有未提交改动（本仓 R13 `/stats` 监控、适配器仓 PTC 往返观测）不属本轮 diff，保留原状，交付时说明。

## 5. 验证结果

| 命令 | 结果 |
|---|---|
| `./scripts/check-doc.sh` | 退出码 0：§0–22 与附录 A–D 齐全、139 个交叉引用全部存在、围栏成对、链接通过、总行数 7154 |
| `git diff --check` | 退出码 0，无空白错误 |
