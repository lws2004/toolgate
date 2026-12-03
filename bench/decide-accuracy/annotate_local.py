#!/usr/bin/env python3
"""§15.2 F3 路径：用本机大模型复核固定样本，生成可重跑的标注文件。

不出本机：只经 LiteLLM 的 `local/` 路由（默认 local/qwen3.6-35b-a3b → rapid-mlx :10010）。
产出 `samples.local-annotated-<date>.jsonl`，每行复制原字段并替换 expected，
labelSource 标为 `local-model-annotated-<date>`，与人工标注区分（§15.5 证据等级）。
"""
from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import urllib.request
from datetime import datetime, timezone
from pathlib import Path

HERE = Path(__file__).resolve().parent
GATEWAY = os.environ.get("LITELLM_BASE", "http://127.0.0.1:4000/v1/chat/completions")
SYSTEM = (
    "你是判定复核器。只输出一个 JSON 对象：键必须逐字使用输入 questions 数组里的字符串，"
    "值为 true/false。不要输出解释、代码块或多余文本。"
)


def key() -> str:
    k = os.environ.get("LITELLM_MASTER_KEY", "").strip()
    if not k:
        k = subprocess.run(["ga-keys", "get", "LITELLM_MASTER_KEY"],
                           capture_output=True, text=True).stdout.strip()
    if not k:
        raise RuntimeError("LITELLM_MASTER_KEY 不可用")
    return k


def ask(model: str, state: str, questions: list[str], timeout: int) -> dict:
    payload = {
        "model": model,
        "messages": [
            {"role": "system", "content": SYSTEM},
            {"role": "user", "content": json.dumps(
                {"state": state, "questions": questions}, ensure_ascii=False)},
        ],
        "temperature": 0,
        "max_tokens": 256,
    }
    req = urllib.request.Request(
        GATEWAY,
        data=json.dumps(payload, ensure_ascii=False).encode(),
        headers={"Content-Type": "application/json", "Authorization": "Bearer " + key()},
    )
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        body = json.loads(resp.read())
    text = body["choices"][0]["message"]["content"].strip()
    text = re.sub(r"^```(?:json)?\s*|\s*```$", "", text).strip()
    data = json.loads(text)
    if not isinstance(data, dict):
        raise ValueError("复核输出不是对象")
    if not all(q in data for q in questions) and len(data) == 1:
        # 本机模型偶发用 state 当键：单值答案可安全映射到全部问题。
        only = next(iter(data.values()))
        data = {q: only for q in questions}
    return data


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="本机模型复核标注固定样本")
    ap.add_argument("--samples", type=Path, default=HERE / "samples.jsonl")
    ap.add_argument("--model", default="local/qwen3.6-35b-a3b")
    ap.add_argument("--date", default=datetime.now(timezone.utc).date().isoformat())
    ap.add_argument("--out", type=Path, default=None)
    ap.add_argument("--timeout", type=int, default=120)
    args = ap.parse_args(argv)
    out = args.out or HERE / f"samples.local-annotated-{args.date}.jsonl"
    label = f"local-model-annotated-{args.date}"

    rows = [json.loads(line) for line in args.samples.read_text(encoding="utf8").splitlines()
            if line.strip() and not line.lstrip().startswith("#")]
    errors: list[str] = []
    with out.open("w", encoding="utf8") as fh:
        for row in rows:
            annotated = dict(row)
            annotated["labelSource"] = label
            annotated["annotator"] = args.model
            annotated["annotatedAt"] = datetime.now(timezone.utc).isoformat(timespec="seconds")
            try:
                answers = ask(args.model, row["state"], row["questions"], args.timeout)
                for question in row["questions"]:
                    if question not in answers:
                        raise ValueError(f"缺答案 {question}")
                    annotated["expected"][question] = bool(answers[question])
            except Exception as err:
                errors.append(f"{row['id']}: {err}")
            fh.write(json.dumps(annotated, ensure_ascii=False) + "\n")

    report = {
        "ok": not errors,
        "out": str(out),
        "model": args.model,
        "labelSource": label,
        "samples": len(rows),
        "errors": errors,
        "note": "本机模型复核标注，非人工真值；不出本机（local/ 路由）",
    }
    print(json.dumps(report, ensure_ascii=False, indent=2))
    return 0 if not errors else 1


if __name__ == "__main__":
    sys.exit(main())
