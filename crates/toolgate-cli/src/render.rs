//! CLI 输出渲染：JSON / 文本 / 错误报告。
//!
//! 这里只把已算好的数据压成对外文案，不读配置、不调模型。

use std::process::ExitCode;

use serde_json::json;
use toolgate_core::config::ConfigErrors;
use toolgate_core::locale::{Language, localize_value, tf};
use toolgate_core::slm::{DecideOutcome, SlotCallError, SlotClient, SummarizeOutcome};
use toolgate_core::slots::{ConfidenceGate, SlotKind, confidence_gate};
use toolgate_core::tools::bash::ProcessIdentity;
use toolgate_core::tools::round2;

use crate::context::SlotRow;

/// JSON 输出按用户语言本地化其中的文案（§18.1b）。
pub(crate) fn pretty_json(lang: Language, value: &serde_json::Value) -> String {
    serde_json::to_string_pretty(&localize_value(lang, value)).unwrap_or_default()
}

/// 六个槽位的 JSON 形态。
pub(crate) fn slots_json(rows: &[SlotRow]) -> serde_json::Value {
    let items: Vec<serde_json::Value> = rows.iter().map(|r| r.json()).collect();
    json!({"ok": true, "slots": items})
}

/// status 的 JSON 形态：与 MCP serverInfo.identity 同一形状（一个事实源）。
pub(crate) fn status_json(identity: ProcessIdentity) -> serde_json::Value {
    json!({ "ok": true, "identity": identity.to_json() })
}

/// status 的文本形态。新增文案没有登记进 locale.rs（不在本次改动范围），
/// 故按语言二选一——与 USAGE / USAGE_EN 同一处理方式。
pub(crate) fn identity_line(lang: Language, identity: ProcessIdentity) -> String {
    let uid = id_text(identity.uid, lang);
    let gid = id_text(identity.gid, lang);
    match lang {
        Language::En => format!("Identity: uid={uid} gid={gid}"),
        Language::Zh => format!("身份：uid={uid} gid={gid}"),
    }
}

/// 取不到身份时给「未知」而不是 0——0 会被读成 root（§4.6 诚实）。
fn id_text(value: Option<u32>, lang: Language) -> String {
    value.map_or_else(
        || match lang {
            Language::En => "unknown".to_owned(),
            Language::Zh => "未知".to_owned(),
        },
        |n| n.to_string(),
    )
}

/// 打印六个槽位的最终绑定（§3.10 可审计）。
pub(crate) fn print_slot_rows(lang: Language, rows: &[SlotRow], client: Option<&SlotClient>) {
    println!("{}", tf(lang, "槽位绑定（§3.10）：", &[]));
    for row in rows {
        let model = row
            .model_id
            .clone()
            .unwrap_or_else(|| tf(lang, "未绑定", &[]));
        let source = row.source.clone().unwrap_or_else(|| "-".to_owned());
        let mode = row.mode.clone().unwrap_or_else(|| "-".to_owned());
        let adapter = row.adapter.clone().unwrap_or_else(|| "-".to_owned());
        let binding = if row.explicit {
            tf(lang, "显式", &[])
        } else {
            tf(lang, "自动", &[])
        };
        // §4.4b：不可用的具体原因与工具返回的 slmStatusDetail 同源，不各自再算。
        let reason = client
            .and_then(|c| {
                SlotKind::ALL
                    .iter()
                    .copied()
                    .find(|k| k.as_str() == row.slot)
                    .and_then(|k| c.slot_blocker(k))
            })
            .map(|blocker| tf(lang, "  原因={v}", &[("v", blocker.as_str().to_owned())]))
            .unwrap_or_default();
        println!(
            "  {:<9} {}  {}  {}  {}  {}{reason}",
            row.slot,
            tf(lang, "模型={v}", &[("v", model)]),
            tf(lang, "来源={v}", &[("v", source)]),
            tf(lang, "模式={v}", &[("v", mode)]),
            tf(lang, "适配器={v}", &[("v", adapter)]),
            tf(lang, "绑定={v}", &[("v", binding)]),
        );
    }
}

/// 打印配置错误：多错误一次列全，每条四段齐全（code / field / value / expected / fix）。
pub(crate) fn report_errors(lang: Language, errors: &ConfigErrors, json_out: bool) {
    // §18.1b：expected / fix 是自然语言，按用户语言取；code / field / value 不译。
    let errors = errors.localized(lang);
    if json_out {
        let mut payload = errors.to_json();
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("ok".to_owned(), json!(false));
        }
        println!("{}", pretty_json(lang, &payload));
        return;
    }

    eprintln!("{}", tf(lang, "配置有误：", &[]));
    let total = errors.items.len();
    for (i, issue) in errors.items.iter().enumerate() {
        eprintln!(
            "  [{}/{}] code={} field={}",
            i + 1,
            total,
            issue.code,
            issue.field
        );
        if let Some(value) = &issue.value {
            eprintln!("      value={value}");
        }
        eprintln!("      expected={}", issue.expected);
        eprintln!("      fix={}", issue.fix);
    }
}

/// 打印一条「事实 + 下一步」两行错误（§1.4.5）：文案由调用方给出，这里只套模板。
fn report_failure(lang: Language, fact_tmpl: &str, next_tmpl: &str, vars: &[(&str, String)]) {
    eprintln!("{}", tf(lang, fact_tmpl, vars));
    eprintln!("{}", tf(lang, next_tmpl, vars));
}

/// 打印判定调用失败：事实 + 可执行的下一步（§1.4.5）。
pub(crate) fn report_slot_error(lang: Language, err: &SlotCallError) {
    match err {
        SlotCallError::NotBound { slot } => report_failure(
            lang,
            "槽位 {slot} 未绑定模型。",
            "在配置的 models 里让某个模型的 serves 含 {slot}",
            &[("slot", slot.as_str().to_owned())],
        ),
        SlotCallError::ClientUnavailable { slot, reason } => report_failure(
            lang,
            "槽位 {slot} 不可用：{reason}",
            "用 cargo build --features external-protocols 重新构建后再试",
            &[
                ("slot", slot.as_str().to_owned()),
                ("reason", reason.clone()),
            ],
        ),
        SlotCallError::Transport { slot, reason } => report_failure(
            lang,
            "槽位调用失败：{slot} {reason}",
            "确认判定服务已启动且 base_url 与端口可达，再重试",
            &[
                ("slot", slot.as_str().to_owned()),
                ("reason", reason.clone()),
            ],
        ),
        SlotCallError::Contract { slot, reason } => report_failure(
            lang,
            "结果形状不符合槽位契约：{slot} {reason}",
            "确认上游形状符合槽位契约（decide 为 noul 概率，summarize 为 chat content）",
            &[
                ("slot", slot.as_str().to_owned()),
                ("reason", reason.clone()),
            ],
        ),
    }
}

/// 打印判定结果：每问一行概率与门控结论，最后一行给整体门控结论。
pub(crate) fn print_decide_outcome(
    lang: Language,
    outcome: &DecideOutcome,
    json_out: bool,
) -> ExitCode {
    // answers 的键是问题原文（core 解析时已从 qN 回映），值带概率。
    // §4.7 数值精度：概率只保留两位小数，CLI 与 MCP 返回同一口径。
    let mut answers: Vec<(String, f64)> = outcome
        .output
        .answers
        .iter()
        .map(|(question, answer)| (question.clone(), round2(answer.probability)))
        .collect();
    answers.sort_by(|a, b| a.0.cmp(&b.0));

    if json_out {
        let payload = json!({
            "ok": true,
            "answers": answers
                .iter()
                .map(|(question, probability)| answer_json(question, *probability))
                .collect::<Vec<_>>(),
            "gate": gate_label(outcome.gate),
            "latencyMs": outcome.latency_ms,
        });
        println!("{}", pretty_json(lang, &payload));
        return ExitCode::SUCCESS;
    }

    for (question, probability) in &answers {
        println!(
            "{}",
            tf(lang, "问题：{q}", &[("q", question.as_str().to_owned())])
        );
        println!(
            "  {}",
            tf(lang, "概率：{p}", &[("p", format!("{probability:.2}"))])
        );
        println!("  {}", gate_text(lang, confidence_gate(*probability)));
    }
    println!(
        "{}",
        tf(
            lang,
            "整体门控结论：{gate}",
            &[("gate", gate_label(outcome.gate).to_owned())]
        )
    );
    println!(
        "{}",
        tf(
            lang,
            "判定耗时 {ms} ms",
            &[("ms", outcome.latency_ms.to_string())]
        )
    );
    ExitCode::SUCCESS
}

/// 单个回答的 JSON 形态：概率口径与门控标签与文本输出共用同一算法。
fn answer_json(question: &str, probability: f64) -> serde_json::Value {
    json!({
        "question": question,
        "probability": probability,
        "gate": gate_label(confidence_gate(probability)),
    })
}

/// 门控三档的机器可读标签（§7.2）：采用 / 低置信 / 两种视图。
fn gate_label(gate: ConfidenceGate) -> &'static str {
    gate.as_str()
}

/// 门控三档的人读结论。
fn gate_text(lang: Language, gate: ConfidenceGate) -> String {
    match gate {
        ConfidenceGate::Adopt => tf(lang, "门控结论：采用", &[]),
        ConfidenceGate::AdoptWithLowConfidence => tf(lang, "门控结论：低置信", &[]),
        ConfidenceGate::BothViews => tf(lang, "门控结论：两种视图", &[]),
    }
}

/// 打印摘要结果：一行文本 + 耗时，或 JSON。
pub(crate) fn print_summarize_outcome(
    lang: Language,
    outcome: &SummarizeOutcome,
    json_out: bool,
) -> ExitCode {
    let text = outcome.output.text.clone().unwrap_or_default();
    if json_out {
        let payload = json!({
            "ok": true,
            "text": text,
            "latencyMs": outcome.latency_ms,
        });
        println!("{}", pretty_json(lang, &payload));
        return ExitCode::SUCCESS;
    }
    println!("{text}");
    println!(
        "{}",
        tf(
            lang,
            "摘要耗时 {ms} ms",
            &[("ms", outcome.latency_ms.to_string())]
        )
    );
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    /// §17.2：status 的 JSON 形态与 MCP serverInfo.identity 同形；
    /// 取不到身份时给 null 而不是 0（0 会被读成 root）。
    #[test]
    fn status_json_reports_integer_identity() {
        let payload = status_json(ProcessIdentity {
            uid: Some(501),
            gid: Some(20),
        });
        assert_eq!(payload["ok"].as_bool(), Some(true));
        assert_eq!(payload["identity"]["uid"].as_u64(), Some(501));
        assert_eq!(payload["identity"]["gid"].as_u64(), Some(20));

        let unknown = status_json(ProcessIdentity {
            uid: None,
            gid: None,
        });
        assert!(
            unknown["identity"]["uid"].is_null(),
            "取不到身份不应编造 0：{unknown}"
        );
    }

    /// §17.2：本机探测拿到的是真实 uid/gid，不是占位值。
    #[test]
    fn status_reports_probed_identity() {
        let identity = toolgate_core::tools::bash::identity();
        assert!(identity.uid.is_some(), "uid 探测失败");
        assert!(identity.gid.is_some(), "gid 探测失败");
    }

    /// 文本形态按语言二选一，取不到身份给「未知 / unknown」。
    #[test]
    fn status_line_follows_language() {
        let identity = ProcessIdentity {
            uid: Some(501),
            gid: Some(20),
        };
        assert!(
            identity_line(Language::Zh, identity).starts_with("身份：uid=501"),
            "中文文案不对"
        );
        assert!(
            identity_line(Language::En, identity).starts_with("Identity: uid=501"),
            "英文文案不对"
        );
        let unknown = ProcessIdentity {
            uid: None,
            gid: None,
        };
        assert!(identity_line(Language::Zh, unknown).contains("未知"));
        assert!(identity_line(Language::En, unknown).contains("unknown"));
    }
}
