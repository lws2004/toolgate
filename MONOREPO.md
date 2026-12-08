# toolgate monorepo 目录边界

本仓是 toolgate 总项目：Rust 核心与宿主薄适配器同仓维护、独立构建、独立发版边界。
架构权威仍在 [docs/architecture.md](docs/architecture.md)；本文件只说明目录边界，不重复架构决策。

## 目录职责

| 路径 | 职责 | 边界 |
|---|---|---|
| `Cargo.toml` / `crates/` | Rust workspace：daemon / CLI / core / MCP 调试通道等 | Cargo workspace **不包含** JS adapter；默认构建不引入宿主框架依赖 |
| `adapters/dsh/` | DSH Cordis 宿主薄适配器（`@toolgate/dsh-adapter`） | 零执行逻辑、零工具声明；只搬运工具返回与写前请求到 daemon 的 `govern` / `pre` 接缝 |
| `docs/` | 架构正文、分册、ADR、评审报告、实现状态 | 架构正文与分册是唯一权威；历史评审报告不回写 |
| `scripts/` | 文档检查、基准与探针脚本 | 脚本不依赖 adapter 的 npm 包管理 |
| `reports/` / `bench/` | 实测记录与基准产物 | 报告是历史证据，不作为架构决策来源 |

## 开发入口

```bash
# Rust 核心
cargo test --workspace
cargo build --release
cargo clippy --workspace --all-targets

# DSH 适配器（独立 npm 包）
cd adapters/dsh
bun test test/*.test.mjs

# 文档
./scripts/check-doc.sh
```

## 仓库历史与远端

- `lws2004/toolgate` 是唯一主仓；`toolgate-dsh-adapter` 已以 `git subtree` 方式并入
  `adapters/dsh/`，保留 squashed 提交历史。
- 旧仓 `lws2004/toolgate-dsh-adapter` 已归档，描述与 homepage 均指向 `lws2004/toolgate`。
- 适配器 `package.json` 的 `homepage` / `repository` 已指向本仓。
