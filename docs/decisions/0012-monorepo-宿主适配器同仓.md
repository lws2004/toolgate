# ADR 0012：宿主适配器与核心同仓（monorepo）

- 状态：已采纳
- 日期：2026-12-09

## 背景

toolgate 核心（Rust daemon / CLI）与 DSH 宿主适配器（Cordis 插件）长期分属两个 git 仓库，
用户认为它们应放在同一总项目 `toolgate` 下，并要求 GitHub 同步调整。

已有架构红线要求「核心仓零框架依赖、宿主适配器与核心解耦、只走 `govern` / `pre`
两个接缝」（ADR 0001、§18.2）。该约束针对的是**代码与构建依赖**，并非 git 仓库边界；
仓库分合不改变运行形态、接缝契约与依赖方向。

## 决策

采用单一 git 仓库（monorepo）：

- 仓库根保持 `toolgate` 当前根目录：Rust workspace（`Cargo.toml` / `crates/`）与文档
  （`docs/`）位置不变；
- DSH 适配器作为独立模块迁入 `adapters/dsh/`（包名 `@toolgate/dsh-adapter` 不变）；
- 核心 crate 不依赖适配器包；适配器 JS 包不进入 Cargo workspace；二者继续只通过
  `govern` / `pre` 接缝通信；
- GitHub 上以 `lws2004/toolgate` 作为唯一主仓；`lws2004/toolgate-dsh-adapter` 在迁移
  完成后归档并标注迁移去向（具体归档动作受不可逆操作门控，需用户确认后执行）。

## 理由

1. 同一总项目便于一起改接缝、一起评审、一起发版；跨仓改动容易出现契约不同步。
2. 保留独立模块目录与零框架依赖，架构红线不变：核心仓仍是纯 Rust、默认构建不含
   JS / 宿主 SDK 依赖。
3. 最小迁移：不改 Rust workspace 和既有路径，只把 adapter 仓库的内容整目录搬入，
   避免 30G `target/` 重建与大规模路径重写。

## 代价

- `adapters/dsh/` 下的 npm 包与 Rust workspace 共处一仓，README / CI / 发版说明需明确
  边界；不把 JS 依赖声明到 Cargo workspace。
- 历史文档与实现状态中的「独立仓」表述需改为「同仓独立模块」，但冻结文档与历史评审
  报告保留原样。

## 相关

- 架构 §18.2 / §18.6 / §18.7
- ADR 0001（不基于既有 agent 框架构建）
- 评审报告 `docs/architecture-review-2026-12-09-monorepo.md`
