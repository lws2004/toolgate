# 架构评审：OCR 核心复用 `ocr-rusto-core`

日期：2026-12-09  
范围：toolgate 视觉 / OCR 可选层的共享实现收敛，涉及 §4.0a ⑤⑥、§5.3、§19.6 与附件 E.8。

## 背景

用户确认 `ocr-rusto-core` 已是共享 crate，此前要求「正确集成，避免多处逻辑重复」。现状是 toolgate daemon 直接依赖 `rusto-rs`，并在 `toolgate-core/src/media/ocr.rs` 与 `local_slots.rs` 复制了长图切块、重叠去重、低置信判定与 bbox 转换。该状态违反「逻辑只有一处实现」的约束。

## 决策

- `ocr-rusto-core` 是 OCR 核心唯一事实源：引擎封装、长图切块、去重、低置信 / 易混 token 判定、结构化结果与 JSON 协议适配均在它内部实现。
- `toolgate-daemon` 在 `vision-native` feature 下依赖 `ocr-rusto-core`；`toolgate-core` 不依赖推理后端，只保留输出契约、notices 映射与 toolgate 独有的表格后处理。
- `ocr-tool` 继续通过 `ocr-rusto` worker 消费同一核心；协议字段区分 `needs_cross_check`（待复核）与 `cross_checked`（已复核）。
- 不新建共享 crate；不引入 Python / Node 子进程；不破坏 `--no-default-features` 纯 L0 构建。

## P0：必须修复，未修复不得实现

1. **P0-1 共享实现落点**
   - 问题：toolgate 复制了 `ocr-rusto-core` 的切块 / 去重 / 低置信逻辑。
   - 处置：`ocr-rusto-core` 暴露结构化 API；toolgate 删除重复算法并改依赖共享 crate。
   - 状态：已写入架构正文，本轮实现。

2. **P0-2 复核字段语义**
   - 问题：`cross_checked=true` 在 worker 侧表示「需要复核」，在 ocr-tool 侧被当「已复核」。
   - 处置：worker 输出改为 `needs_cross_check` / `needs_cross_check_reason`；toolgate 输出用 `needsCrossCheck` / `needsCrossCheckReason`，`crossChecked` 只在真实复核后为 true。
   - 状态：已写入架构正文，本轮实现。

## P1：实现必须同时满足

1. **P1-1 core 分层不破**
   - `toolgate-core` 不得依赖 `rusto-rs` / `ocr-rusto-core` 的引擎绑定部分；`OcrEngine` 改为返回完整 `OcrOutcome`，引擎侧负责填充。
   - 状态：本轮实现。

2. **P1-2 单一适配器**
   - `local_slots.rs` 与 `ocr_probe` 共用一个 `RustoOcrEngine` 适配层，不各自实现 `RustoEngine`。
   - 状态：本轮实现。

3. **P1-3 依赖台账同步**
   - §19.6 可选层台账、§19.3 默认版说明、E.8 结论同步到 `ocr-rusto-core`。
   - 状态：已写入架构正文。

## P2：遗留与后续

- `~/.ocr-tool/ocr-rusto-worker/` 是旧源码副本，当前默认 worker 路径不指向它；本轮不改它，但应后续确认删除或改为薄壳，避免再次漂移。
- `needs_cross_check` 触发后真正执行第二引擎复核的闭环，本轮只修正字段语义与判定来源，不扩大第二引擎调用范围。

## 结论

P0 与 P1 均在架构正文中有明确落点，用户已确认方向。按 AGENTS.md §3.4 完成文档前置后进入实现；验证结果写入交付报告与 `implementation-status.md`。

## 补充落地（2026-12-09，同日）

- P2 的第 1 项已处理：删除 `~/.ocr-tool/ocr-rusto-worker/` 旧源码与构建产物副本（经不可逆门控 PROCEED），默认 worker 仍为 `~/workspace/ocr-rusto/target/release/ocr-rusto`。
- P2 的第 2 项已处理：`needsCrossCheck=true` 现在强制升 HTTP VLM `task=ocr` 复核；成功返回复核文本并标 `crossChecked=true`，失败保留本地文本并标 `crossCheckFailed=true`，经 `DEGRADED(reason=cross_check_failed)` 进入 notices。
