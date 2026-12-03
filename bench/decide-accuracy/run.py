#!/usr/bin/env python3
"""§15.2 / §15.5 判定准确率固定样本基准。

两种模式：
  fixture（默认）用样本的 mockAnswers 验证统计逻辑，不调用模型；输出的 accuracy
                 只是自测一致率，**不是模型准确率**。
  live           调 `toolgate decide --json` 真实跑 decide 槽位，逐题与 expected 比对。
                 expected 当前是 fixture-reference 参考标注，未经人工/云端确认，
                 因此 accuracy 只作回归基线，**不是 §15.6 的实测准确率**。

固定样本与标签来源见 samples.jsonl 与同目录 README.md。
"""
from __future__ import annotations

import argparse
import json
import platform
import subprocess
import sys
from datetime import datetime, timezone
from pathlib import Path

HERE = Path(__file__).resolve().parent
DEFAULT_SAMPLES = HERE / "samples.jsonl"
DEFAULT_BIN = HERE.parent.parent / "target" / "release" / "toolgate"


def load_samples(path: Path) -> list[dict]:
    rows = []
    for lineno, line in enumerate(path.read_text(encoding="utf8").splitlines(), 1):
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        row = json.loads(line)
        for key in ("id", "state", "questions", "expected"):
            if key not in row:
                raise ValueError(f"{path}:{lineno} 缺字段 {key}")
        rows.append(row)
    return rows


def evaluate(results: list[dict], threshold: float) -> dict:
    """逐题比对：概率 >= threshold 视为 true；gate 只统计 CLI 实返回值。"""
    total = len(results)
    matched = sum(1 for r in results if (r["probability"] >= threshold) == r["expected"])
    gated = [r for r in results if r.get("gate") is not None]
    low = sum(1 for r in gated if r["gate"] == "adopt_with_low_confidence")
    return {
        "matched": matched,
        "total": total,
        "accuracy": round(matched / total, 4) if total else None,
        "lowConfidenceCount": low if gated else None,
        "lowConfidenceRatio": round(low / len(gated), 4) if gated else None,
    }


def fixture_results(sample: dict) -> list[dict]:
    out = []
    for question in sample["questions"]:
        if question in sample.get("mockAnswers", {}):
            out.append({
                "id": sample["id"],
                "question": question,
                "probability": sample["mockAnswers"][question],
                "expected": sample["expected"][question],
                "gate": None,
            })
    return out


def live_results(sample: dict, bin_path: str, config: str | None, timeout: int) -> tuple[list[dict], list[str]]:
    cmd = [bin_path, "decide", "--state", sample["state"]]
    for question in sample["questions"]:
        cmd += ["--question", question]
    cmd.append("--json")
    if config:
        cmd += ["--config", config]
    try:
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout, check=False)
    except (OSError, subprocess.TimeoutExpired) as err:
        return [], [f"{sample['id']}: 调用失败 {err}"]
    if proc.returncode != 0:
        return [], [f"{sample['id']}: 退出码 {proc.returncode} —— {proc.stderr.strip()[:200]}"]
    try:
        payload = json.loads(proc.stdout)
    except json.JSONDecodeError as err:
        return [], [f"{sample['id']}: 输出不是 JSON —— {err}"]
    answers = {a.get("question"): a for a in payload.get("answers", [])}
    out, errors = [], []
    for question in sample["questions"]:
        answer = answers.get(question)
        if answer is None or "probability" not in answer:
            errors.append(f"{sample['id']}: 缺答案 {question}")
            continue
        out.append({
            "id": sample["id"],
            "question": question,
            "probability": answer["probability"],
            "expected": sample["expected"][question],
            "gate": answer.get("gate"),
        })
    return out, errors


def self_check() -> int:
    stats = evaluate([
        {"probability": 0.9, "expected": True, "gate": "adopt"},
        {"probability": 0.3, "expected": True, "gate": "adopt_with_low_confidence"},
    ], 0.5)
    assert stats["matched"] == 1 and stats["total"] == 2, stats
    assert stats["accuracy"] == 0.5, stats
    assert stats["lowConfidenceCount"] == 1 and stats["lowConfidenceRatio"] == 0.5, stats
    print("SELF-CHECK OK")
    return 0


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="decide 槽位固定样本准确率基准（§15.2 / §15.5）")
    ap.add_argument("--mode", choices=("fixture", "live"), default="fixture")
    ap.add_argument("--samples", type=Path, default=DEFAULT_SAMPLES)
    ap.add_argument("--bin", default=str(DEFAULT_BIN))
    ap.add_argument("--config", default=None, help="透传给 toolgate decide 的 --config")
    ap.add_argument("--threshold", type=float, default=0.5)
    ap.add_argument("--timeout", type=int, default=60)
    ap.add_argument("--self-check", action="store_true")
    args = ap.parse_args(argv)

    if args.self_check:
        return self_check()

    try:
        samples = load_samples(args.samples)
    except (OSError, ValueError, json.JSONDecodeError) as err:
        print(f"样本加载失败：{err}", file=sys.stderr)
        return 2

    results: list[dict] = []
    errors: list[str] = []
    for sample in samples:
        if args.mode == "fixture":
            results.extend(fixture_results(sample))
        else:
            rows, errs = live_results(sample, args.bin, args.config, args.timeout)
            results.extend(rows)
            errors.extend(errs)

    report_label = samples[0].get("labelSource", "fixture-reference") if samples else "none"
    report = {
        "ok": not errors,
        "mode": args.mode,
        "labelSource": report_label,
        "samples": len(samples),
        "threshold": args.threshold,
        "hardware": {"platform": platform.platform(), "machine": platform.machine()},
        "timestamp": datetime.now(timezone.utc).isoformat(timespec="seconds"),
        "stats": evaluate(results, args.threshold),
        "errors": errors,
        "note": (
            "fixture 模式只验证统计逻辑，accuracy 不是模型准确率"
            if args.mode == "fixture"
            else (
                "人工/云端标注：可作为 §15.6 实测口径"
                if report_label.startswith("human-annotated-")
                else (
                    "F3 路径本地模型复核标注（§15.2），可作回归基线；非人工真值"
                    if report_label.startswith("local-model-annotated-")
                    else "live 模式使用参考标注；准确率需标注替换后才算 §15.6 实测"
                )
            )
        ),
    }
    print(json.dumps(report, ensure_ascii=False, indent=2))
    return 0 if report["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
