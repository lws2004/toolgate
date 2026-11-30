//! 配置加载与槽位上下文（§3.10 / §18.9）。
//!
//! [`ConfigOutcome`] 把「文件缺失」与「配置有误」分开；[`build_context`]
//! 把解析结果注入 `ToolContext`。取值统一用 `Option` 组合子表达。

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use serde_json::json;
use toolgate_core::capability::SlotBlocker;
use toolgate_core::config::{
    ConfigError, ConfigErrors, ResolvedConfig, default_config_path, load_config,
};
use toolgate_core::locale::{Language, tf};
use toolgate_core::slm::SlotClient;
use toolgate_core::slots::SlotKind;
use toolgate_core::tools::ToolContext;
use toolgate_core::truncate::TruncationOptions;

use crate::render::report_errors;

/// 槽位绑定的一行视图（§3.10 可审计）：模型、来源、模式、适配器、显式/自动。
pub(crate) struct SlotRow {
    pub(crate) slot: String,
    pub(crate) model_id: Option<String>,
    pub(crate) source: Option<String>,
    pub(crate) mode: Option<String>,
    pub(crate) adapter: Option<String>,
    pub(crate) explicit: bool,
}

impl SlotRow {
    pub(crate) fn from_config(cfg: &ResolvedConfig) -> Vec<Self> {
        cfg.bindings
            .iter()
            .map(|b| Self {
                slot: b.slot.as_str().to_owned(),
                model_id: b.model_id.clone(),
                source: b.source.as_ref().map(|s| s.as_str().to_owned()),
                mode: b.mode.as_ref().map(|m| m.as_str().to_owned()),
                adapter: b.adapter.as_ref().map(|a| a.as_str().to_owned()),
                explicit: b.explicit,
            })
            .collect()
    }

    /// 六个槽位全空：无配置文件时的内置默认（§3.8）。
    pub(crate) fn empty() -> Vec<Self> {
        SlotKind::ALL
            .iter()
            .map(|k| Self {
                slot: k.as_str().to_owned(),
                model_id: None,
                source: None,
                mode: None,
                adapter: None,
                explicit: false,
            })
            .collect()
    }

    pub(crate) fn json(&self) -> serde_json::Value {
        json!({
            "slot": self.slot,
            "model_id": self.model_id,
            "source": self.source,
            "mode": self.mode,
            "adapter": self.adapter,
            "explicit": self.explicit,
        })
    }
}

/// 加载配置的四种结局：解析成功 / 文件缺失 / 校验失败。
pub(crate) enum ConfigOutcome {
    Resolved(Box<ResolvedConfig>),
    Missing,
    Failed(ConfigErrors),
}

/// 加载配置并区分「文件不存在」的两种情形（§18.9）。
///
/// 默认路径不存在用内置默认；显式 --config 指定但不存在是错误。
/// 配置错误一律 fail loud。
pub(crate) fn load_cli_config(lang: Language, config_path: Option<&Path>) -> ConfigOutcome {
    let (path, explicit) = match config_path {
        Some(p) => (p.to_path_buf(), true),
        None => (default_config_path(), false),
    };

    match load_config(&path) {
        Ok(Some(cfg)) => ConfigOutcome::Resolved(Box::new(cfg)),
        Ok(None) if explicit => ConfigOutcome::Failed(ConfigErrors {
            items: vec![ConfigError {
                code: "CONFIG_FILE_NOT_FOUND".to_owned(),
                field: path.to_string_lossy().into_owned(),
                value: None,
                expected: tf(lang, "存在的配置文件路径", &[]),
                fix: tf(lang, "检查路径或先创建文件", &[]),
            }],
        }),
        Ok(None) => ConfigOutcome::Missing,
        Err(errors) => ConfigOutcome::Failed(errors),
    }
}

/// 构造工具上下文：按配置加载槽位客户端并注入（§18.1）。
///
/// 配置文件不存在不是错误：槽位全空（slm = None），工具照常降级（§3.8）。
/// 配置有误是错误：沿用四段式报错格式并以非 0 退出。
pub(crate) fn build_context(
    lang: Language,
    config_path: Option<&Path>,
) -> Result<(ToolContext, Vec<SlotRow>), ExitCode> {
    let cwd = std::env::current_dir().map_err(|e| {
        eprintln!(
            "{}",
            tf(lang, "无法确定当前工作目录：{e}", &[("e", e.to_string())])
        );
        ExitCode::FAILURE
    })?;
    let mut ctx = ToolContext::new(cwd).map_err(|e| {
        eprintln!(
            "{}",
            tf(lang, "无法创建工具上下文：{e}", &[("e", e.to_string())])
        );
        ExitCode::FAILURE
    })?;
    ctx.language = lang;

    let (slm, rows, extra_roots, limits) = match load_cli_config(lang, config_path) {
        ConfigOutcome::Resolved(cfg) => {
            let cfg = *cfg;
            // §8.11 阶段4：路径呈现开关由外部配置注入工具上下文。
            ctx.expose_absolute = cfg.paths.expose_absolute;
            let rows = SlotRow::from_config(&cfg);
            let roots = cfg.paths.allowed_roots.clone();
            let limits = TruncationOptions::new(cfg.limits.max_lines, cfg.limits.max_bytes);
            ctx.spill
                .set_policy(cfg.spill.ttl_days, cfg.spill.max_bytes);
            ctx.snapshots.set_snapshot_policy(
                cfg.snapshot.ttl_days,
                cfg.snapshot.max_bytes,
                cfg.snapshot.keep_per_file,
                cfg.snapshot.min_retention_hours,
                cfg.snapshot.min_free_bytes,
            );
            (Some(Arc::new(SlotClient::new(cfg))), rows, roots, limits)
        }
        ConfigOutcome::Missing => (
            None,
            SlotRow::empty(),
            Vec::new(),
            TruncationOptions::default(),
        ),
        ConfigOutcome::Failed(errors) => {
            report_errors(lang, &errors, false);
            return Err(ExitCode::FAILURE);
        }
    };
    ctx.slm = slm;
    ctx.limits = limits;
    // §17.2：配置的允许根是在「启动时工作目录」之上的追加，不是替换。
    if !extra_roots.is_empty() {
        ctx.set_allowed_roots(merge_allowed_roots(&ctx.allowed_roots, &extra_roots));
    }

    Ok((ctx, rows))
}

/// §17.2：配置的允许根追加到默认根上；空清单保持默认。
///
/// 不能直接 set_allowed_roots(extra)：那会把「启动时工作目录」这个默认根丢掉，
/// 而 set_allowed_roots(vec![]) 等于拒绝一切文件路径。
pub(crate) fn merge_allowed_roots(defaults: &[PathBuf], extra: &[String]) -> Vec<PathBuf> {
    let mut roots = defaults.to_vec();
    roots.extend(extra.iter().map(PathBuf::from));
    roots
}

/// 一行摘要，用于启动日志（§18.9：槽位绑定写进启动日志）。
pub(crate) fn slot_summary(lang: Language, rows: &[SlotRow]) -> String {
    rows.iter()
        .map(|row| {
            let model = row
                .model_id
                .clone()
                .unwrap_or_else(|| tf(lang, "未绑定", &[]));
            match &row.source {
                Some(source) => format!("{}=[{}]({})", row.slot, model, source),
                None => format!("{}=[{}]", row.slot, model),
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// §18.9 / §4.4b：把不可用槽位按原因聚合成一条启动告警（不逐槽刷屏）。
///
/// 原因与下一步都来自 `SlotBlocker`，与工具返回的 `slmStatusDetail.reason` 同源。
pub(crate) fn slot_blocker_summary(lang: Language, client: &SlotClient) -> Option<String> {
    let pairs: Vec<(SlotKind, SlotBlocker)> = SlotKind::ALL
        .iter()
        .copied()
        .filter_map(|kind| client.slot_blocker(kind).map(|blocker| (kind, blocker)))
        .collect();
    if pairs.is_empty() {
        return None;
    }
    let slots = pairs
        .iter()
        .map(|(kind, blocker)| format!("{}={}", kind.as_str(), blocker.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    let steps = pairs
        .iter()
        .filter_map(|(kind, blocker)| {
            blocker
                .next_steps()
                .first()
                .map(|step| format!("{}:{}", kind.as_str(), step))
        })
        .collect::<Vec<_>>()
        .join("；");
    Some(tf(
        lang,
        "槽位降级（§18.9）：{slots}；下一步：{steps}",
        &[("slots", slots), ("steps", steps)],
    ))
}

/// 判定能力状态：decide 槽位是否绑定了模型（§18.1）。
pub(crate) fn decide_state(lang: Language, rows: &[SlotRow]) -> String {
    let bound = rows
        .iter()
        .find(|row| row.slot == SlotKind::Decide.as_str())
        .and_then(|row| row.model_id.clone());
    match bound {
        Some(model) => tf(lang, "decide 已绑定模型 {model}", &[("model", model)]),
        None => tf(lang, "decide 未绑定模型（工具按 §3.8 走机械路径）", &[]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// §17.2：配置的允许根是追加到默认根上，不是替换；空清单保持默认。
    #[test]
    fn allowed_roots_append_to_defaults() {
        let defaults = vec![PathBuf::from("/work")];
        assert_eq!(merge_allowed_roots(&defaults, &[]), defaults);
        assert_eq!(
            merge_allowed_roots(&defaults, &["/data".to_owned()]),
            vec![PathBuf::from("/work"), PathBuf::from("/data")]
        );
    }
}
