# 架构评审报告 2026-12-09：宿主适配器同仓（monorepo）

> 本报告是历史证据（§3.6），只作待办来源；修复落在架构正文，不回写本报告结论。
> 评审对象：用户请求「toolgate-dsh-adapter 和 toolgate 应该在同一总项目 toolgate 下」
> 并明确选择「合并成一个 git 仓库（monorepo）」。
> 依据：§2 红线第 1 / 2 / 4 条、§18.2、§18.6、§18.7、ADR 0001、ADR 0012。

## 1. 定案核对

| 用户口径 | 正文落点 | 结论 |
|---|---|---|
| 两个项目放同一总项目 | ADR 0012 决策：核心与 DSH 适配器同仓；adapter 放 `adapters/dsh/` | 闭合 |
| GitHub 同步调整 | ADR 0012：`lws2004/toolgate` 为主仓；旧仓迁移后归档（归档动作待人工确认门控） | 闭合（待执行） |
| 接缝契约不变 | §18.2 / §18.6 / §18.7：`govern` / `pre` 仍为唯一接缝，适配器零执行逻辑 | 闭合 |
| 核心零框架依赖 | §18.2 / AGENTS §2 红线 2：表述改为「同仓独立模块」，Cargo workspace 不含 JS | 闭合 |

## 2. 结论分级

| 级 | 结论 |
|---|---|
| P0 | 无 |
| P1 | 无（迁移不改变运行契约与依赖方向） |
| P2 | 冻结文档与历史评审报告中的「独立仓」是历史口径，按规范不回写，保留原样 |
| P3 | 未来 pi 适配器若落地，按同一目录约定放 `adapters/pi/` |

## 3. 一致性核对（含红线）

- **红线 1**：未新增任何工具；`govern` / `pre` 仍为唯一对外接缝。
- **红线 2**：核心 crate 不引入 JS / Cordis 依赖；适配器放 `adapters/dsh/`，运行时仍只通过
  Unix socket 调 `govern` / `pre`。文档中的「独立仓」改为「同仓独立模块」以匹配新仓库形态。
- **红线 4**：不把 JS 包纳入 Cargo workspace；默认 Rust 构建依赖不变。
- **ADR 0001**：未基于任何宿主框架构建核心；ADR 0012 只改仓库物理布局。
- 未改章节编号；未修改冻结文档与历史评审报告。

## 4. 执行清单（实现阶段）

1. 把 `toolgate-dsh-adapter` 工作树内容迁入 `adapters/dsh/`，保留其 `index.js` / `lib/` /
   `test/` / `package.json` / README 与历史 git 提交（用 subtree 合并保留历史）。
2. 更新 adapter README：安装示例路径改为 `adapters/dsh/index.js`，测试默认二进制路径改为
   仓库根 `target/release/toolgate`。
3. 更新主仓 README、AGENTS.md、架构正文与实现状态中的仓库路径口径。
4. `./scripts/check-doc.sh`、`cargo test --workspace`、`cargo build --release`、
   `cargo clippy --workspace --all-targets`、adapter `bun test` 全量验证。
5. 经门控确认后 git 提交推送；GitHub 旧仓归档并指向新仓（不可逆，转人工确认）。

## 5. 验证结果（文档阶段）

| 命令 | 结果 |
|---|---|
| `./scripts/check-doc.sh` | 待落文档后执行 |
| `git diff --check` | 待落文档后执行 |
