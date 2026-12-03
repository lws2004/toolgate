# decide 槽位固定样本基准（§15.2 / §15.5 / §15.6）

仓库里第一个可跑的判定基准脚本，回答「`bench/` 下没有脚本不算待测」（§15.5）。

## 运行

```bash
python3 bench/decide-accuracy/run.py --self-check      # 统计逻辑自测
python3 bench/decide-accuracy/run.py                   # fixture：用样本 mockAnswers，不调模型
python3 bench/decide-accuracy/run.py --mode live \
  --bin target/release/toolgate --config ~/.toolgate/config.yaml
```

`live` 需要带 `external-protocols` 构建的 CLI、`--config` 中 decide 槽位已绑定；配置语义见 §18.1。
每次输出一行/一段 JSON：`samples` / `stats{matched,total,accuracy,lowConfidenceCount,lowConfidenceRatio}` /
`labelSource` / `hardware` / `timestamp` / `errors` / `note`。

## 口径（诚实边界）

- `samples.jsonl` 每行一条固定样本：`state` + `questions` + `expected` + `mockAnswers`。
  `expected` 当前标 `labelSource=fixture-reference`，是**参考标注**，未经人工或云端确认；
- `fixture` 模式的 `accuracy` 是统计逻辑自测结果，**不是模型准确率**；
  `live` 模式的 `accuracy` 是逐题一致率，因标签仍是参考值，只能作回归基线，
  不是 §15.6 的「实测准确率」；要成为实测，需把 `expected` 换成人工/云端标注并把
  `labelSource` 改成 `human-annotated-<日期>` 后重跑；
- 判定按概率 `>= --threshold`（默认 0.5）转二元；低置信比例只统计 CLI 返回的
  `gate=adopt_with_low_confidence`，fixture 模式无 gate 时报 `null`，不编造；
- `hardware` 与 `timestamp` 满足 §15.5 的「实测给命令与条件」要求；本文不写任何未经标注的准确率数字。

## 本机模型复核标注（2026-12-03 已完成）

按 §15.2 的 F3 路径，用本机 QA 模型复核 6 条样本（`local/qwen3.6-35b-a3b`，经 LiteLLM `local/` 路由，**不出本机**）：

```bash
python3 bench/decide-accuracy/annotate_local.py
python3 bench/decide-accuracy/run.py --mode live \
  --samples bench/decide-accuracy/samples.local-annotated-2026-12-03.jsonl \
  --bin target/release/toolgate --config ~/.toolgate/config.yaml
```

结果：`labelSource=local-model-annotated-2026-12-03`，`matched=5 / total=6`，报告在
`reports/decide-accuracy-local-annotated-2026-12-03.json`（含硬件与时间戳）。按 §15.5 标
**实测（本机模型复核，2026-12-03，条件见上述命令与报告）**；它不是人工真值，不能当作
§15.6 的实测准确率定案。

## 标签替换流程

1. 抽 `samples.jsonl` 的 `state` + `questions` 送人工或云端复核；
2. 把复核结果写回对应 `expected`，`labelSource` 改为 `human-annotated-YYYY-MM-DD`；
3. 跑 `--mode live`，把输出 JSON 存到 `reports/` 并在 §15.6 的「判定准确率」行引用条件。
