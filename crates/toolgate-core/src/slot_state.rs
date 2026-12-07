//! 槽位失效状态机（§3.11）：declared → verified → degraded → disabled，
//! transient 禁用冷却到期后进入 recovering（半开）等待下一次真实调用探测。
//!
//! 状态是进程内可丢弃缓存（§22.5），不持久化；改配置并重启后重新校验。
//! 本模块只维护状态与转移，不发起模型调用、不读配置、不写磁盘。
//! 时间用注入的 now（毫秒）而非 Instant，便于测试且不持有系统时钟资源。
//!
//! 架构依据：03-slots.md §3.9/§3.11、06-cost.md §7.3、20-behavior.md §22.5。

use serde::{Deserialize, Serialize};

use crate::slots::SlotKind;

/// 连续失败多少次后禁用（§3.11 默认 3）。
pub const DEFAULT_MAX_FAILURES: u32 = 3;
/// transient 禁用后的默认冷却毫秒数（§3.11 / 附录 D：60s）。
pub const DEFAULT_COOLDOWN_MS: u64 = 60_000;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "snake_case")]
pub enum SlotState {
    /// 配置声明，尚未经首次真实调用校验。
    #[default]
    Declared,
    /// 首次校验通过。
    Verified,
    /// 单次失败，按 §7.3 降级。
    Degraded,
    /// 连续失败或形状完全不符；不再尝试调用。
    Disabled,
    /// transient 禁用冷却到期，等待下一次真实调用探测（半开，§3.11）。
    /// 对外 slmStatus 仍映射为 degraded（§7.3），不是第五态。
    Recovering,
}

impl SlotState {
    pub fn as_str(&self) -> &'static str {
        match self {
            SlotState::Declared => "declared",
            SlotState::Verified => "verified",
            SlotState::Degraded => "degraded",
            SlotState::Disabled => "disabled",
            SlotState::Recovering => "recovering",
        }
    }
}

/// 单个槽位的状态与诊断信息（供 toolgate list / GET /capabilities 显示）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SlotHealth {
    pub state: SlotState,
    pub failure_count: u32,
    pub reason: Option<String>,
    /// 禁用原因：决定能否自动恢复（§3.11）。None = 尚未因失败禁用。
    pub disabled_kind: Option<FailureKind>,
    /// 禁用时刻（毫秒，注入时钟）；transient 禁用后用于冷却判定。
    pub disabled_at_ms: Option<u64>,
    /// 半开探测在途标志（single-flight，§3.11）：recovering 期间只允许一个真实探测。
    /// 入口只读短路不置位；client 内部 admit 占位；on_success/on_failure 清除。
    pub probe_in_flight: bool,
}

/// 失败类别：形状完全不符直接硬禁用，其余按连续失败计数 + 冷却恢复（§3.11）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FailureKind {
    #[default]
    Transient,
    ShapeMismatch,
}

/// 六个槽位的状态表。match 穷举，新增槽位即编译失败。
fn slot_index(kind: SlotKind) -> usize {
    match kind {
        SlotKind::Classify => 0,
        SlotKind::Rerank => 1,
        SlotKind::Decide => 2,
        SlotKind::Summarize => 3,
        SlotKind::Vision => 4,
        SlotKind::Embedding => 5,
    }
}

pub struct SlotHealthMap {
    entries: [SlotHealth; 6],
    max_failures: u32,
    /// transient 禁用的冷却毫秒数（§3.11）；到期进入 recovering。0 = 不自动恢复。
    cooldown_ms: u64,
}

impl Default for SlotHealthMap {
    fn default() -> Self {
        Self::new()
    }
}

impl SlotHealthMap {
    pub fn new() -> Self {
        Self::with_max_failures(DEFAULT_MAX_FAILURES)
    }

    pub fn with_max_failures(max_failures: u32) -> Self {
        Self::with_policy(max_failures, DEFAULT_COOLDOWN_MS)
    }

    pub fn with_policy(max_failures: u32, cooldown_ms: u64) -> Self {
        Self {
            entries: std::array::from_fn(|_| SlotHealth::default()),
            max_failures,
            cooldown_ms,
        }
    }

    pub fn status(&self, slot: SlotKind) -> &SlotHealth {
        &self.entries[slot_index(slot)]
    }

    /// 是否允许调用（冷却期内 disabled 不尝试，recovering 放行一次探测，§3.11）。
    pub fn is_usable(&self, slot: SlotKind) -> bool {
        self.status(slot).state != SlotState::Disabled
    }

    /// 冷却到期把 transient 禁用推进到 recovering（半开）；其余状态不变。
    /// 返回是否刚进入 recovering，供调用方决定是否记录探测告知。
    /// 不置 probe_in_flight——占位由 admit 做，入口只读短路可安全反复调用。
    pub fn maybe_recover(&mut self, slot: SlotKind, now_ms: u64) -> bool {
        let h = &mut self.entries[slot_index(slot)];
        if h.state != SlotState::Disabled || h.disabled_kind != Some(FailureKind::Transient) {
            return false;
        }
        if self.cooldown_ms == 0 {
            return false;
        }
        let due = h
            .disabled_at_ms
            .is_some_and(|t| now_ms.saturating_sub(t) >= self.cooldown_ms);
        if due {
            h.state = SlotState::Recovering;
        }
        due
    }

    /// single-flight 占位（§3.11）：recovering 态只允许一个真实探测在途。
    /// 已占位则拒绝（并发/连续调用都不再发第二个探测）；否则占位放行。
    /// 与 maybe_recover 分开：daemon 入口只读短路不占位，client 内部 admit 唯一占位。
    pub fn claim_probe(&mut self, slot: SlotKind) -> bool {
        let h = &mut self.entries[slot_index(slot)];
        if h.state != SlotState::Recovering {
            return true; // 非半开态：正常调用，不受 single-flight 限制
        }
        if h.probe_in_flight {
            false
        } else {
            h.probe_in_flight = true;
            true
        }
    }

    /// 首次真实调用 / 半开探测成功即视为校验通过；成功重置连续失败计数。
    /// transient disabled 只能靠冷却半开或显式验证恢复；shape mismatch 只能改配置重启。
    pub fn on_success(&mut self, slot: SlotKind) {
        let h = &mut self.entries[slot_index(slot)];
        h.failure_count = 0;
        h.reason = None;
        h.disabled_kind = None;
        h.disabled_at_ms = None;
        h.probe_in_flight = false;
        match h.state {
            SlotState::Declared
            | SlotState::Verified
            | SlotState::Degraded
            | SlotState::Recovering => {
                h.state = SlotState::Verified;
            }
            SlotState::Disabled => {}
        }
    }

    /// 显式验证（§18.7 POST /capabilities/verify）：绕过 disabled 独立重试一次。
    /// 先用 force_usable 打开准入，再由真实调用结果写回状态。
    pub fn force_usable(&mut self, slot: SlotKind) {
        let h = &mut self.entries[slot_index(slot)];
        h.state = SlotState::Recovering;
        // 显式验证绕过 single-flight 占位：清掉可能残留的在途标志。
        h.probe_in_flight = false;
    }

    pub fn on_failure(
        &mut self,
        slot: SlotKind,
        reason: impl Into<String>,
        kind: FailureKind,
        now_ms: u64,
    ) {
        let h = &mut self.entries[slot_index(slot)];
        h.failure_count += 1;
        h.reason = Some(reason.into());
        h.probe_in_flight = false; // 探测失败/任何失败都释放在途标志
        match kind {
            FailureKind::ShapeMismatch => {
                h.state = SlotState::Disabled;
                h.disabled_kind = Some(kind);
                h.disabled_at_ms = None; // 硬禁用，不冷却恢复
            }
            FailureKind::Transient => {
                h.disabled_kind = Some(kind);
                h.disabled_at_ms = Some(now_ms); // 每次失败重置冷却起点
                h.state = if h.failure_count >= self.max_failures {
                    SlotState::Disabled
                } else {
                    SlotState::Degraded
                };
            }
        }
    }

    /// 冷却剩余毫秒；硬禁用 / 非 disabled 返回 None（§18.7 细粒度状态）。
    pub fn cooldown_remaining_ms(&self, slot: SlotKind, now_ms: u64) -> Option<u64> {
        let h = self.status(slot);
        if h.state != SlotState::Disabled || h.disabled_kind != Some(FailureKind::Transient) {
            return None;
        }
        if self.cooldown_ms == 0 {
            return Some(0);
        }
        let elapsed = h.disabled_at_ms.map(|t| now_ms.saturating_sub(t)).unwrap_or(0);
        Some(self.cooldown_ms.saturating_sub(elapsed))
    }

    /// 改配置并重启后恢复：全部回到 declared，重新走首次校验。
    pub fn reset(&mut self) {
        self.entries = std::array::from_fn(|_| SlotHealth::default());
    }

    /// 供 toolgate list 打印，顺序与 SlotKind::ALL 一致。
    pub fn all(&self) -> Vec<(SlotKind, SlotHealth)> {
        SlotKind::ALL
            .iter()
            .map(|kind| (*kind, self.status(*kind).clone()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn health() -> SlotHealthMap {
        SlotHealthMap::new()
    }

    #[test]
    fn initial_all_declared_and_usable() {
        let m = health();
        for k in SlotKind::ALL {
            let h = m.status(k);
            assert_eq!(h.state, SlotState::Declared);
            assert_eq!(h.failure_count, 0);
            assert!(h.reason.is_none());
            assert!(m.is_usable(k));
        }
    }

    #[test]
    fn first_success_verifies_only_that_slot() {
        let mut m = health();
        m.on_success(SlotKind::Decide);
        assert_eq!(m.status(SlotKind::Decide).state, SlotState::Verified);
        assert_eq!(m.status(SlotKind::Classify).state, SlotState::Declared);
    }

    #[test]
    fn single_failure_degrades_and_records_reason() {
        let mut m = health();
        m.on_success(SlotKind::Decide);
        m.on_failure(SlotKind::Decide, "调用超时", FailureKind::Transient, 0);
        let h = m.status(SlotKind::Decide);
        assert_eq!(h.state, SlotState::Degraded);
        assert_eq!(h.failure_count, 1);
        assert_eq!(h.reason.as_deref(), Some("调用超时"));
        assert!(m.is_usable(SlotKind::Decide));
    }

    #[test]
    fn three_consecutive_failures_disable() {
        let mut m = health();
        for i in 1..=3 {
            m.on_failure(
                SlotKind::Vision,
                format!("失败 {i}"),
                FailureKind::Transient,
                i as u64 * 1000,
            );
        }
        assert_eq!(m.status(SlotKind::Vision).state, SlotState::Disabled);
        assert_eq!(m.status(SlotKind::Vision).failure_count, 3);
        assert!(!m.is_usable(SlotKind::Vision));
    }

    #[test]
    fn success_resets_count_and_recovers_from_degraded() {
        let mut m = health();
        m.on_failure(SlotKind::Rerank, "超时", FailureKind::Transient, 0);
        m.on_failure(SlotKind::Rerank, "超时", FailureKind::Transient, 1000);
        assert_eq!(m.status(SlotKind::Rerank).state, SlotState::Degraded);
        m.on_success(SlotKind::Rerank);
        let h = m.status(SlotKind::Rerank);
        assert_eq!(h.state, SlotState::Verified);
        assert_eq!(h.failure_count, 0);
        assert!(h.reason.is_none());
        m.on_failure(SlotKind::Rerank, "又失败", FailureKind::Transient, 2000);
        assert_eq!(m.status(SlotKind::Rerank).failure_count, 1);
        assert_eq!(m.status(SlotKind::Rerank).state, SlotState::Degraded);
    }

    #[test]
    fn shape_mismatch_disables_immediately() {
        let mut m = health();
        m.on_success(SlotKind::Decide);
        m.on_failure(
            SlotKind::Decide,
            "输出缺 probability",
            FailureKind::ShapeMismatch,
            0,
        );
        assert_eq!(m.status(SlotKind::Decide).state, SlotState::Disabled);
        assert_eq!(m.status(SlotKind::Decide).failure_count, 1);
    }

    #[test]
    fn disabled_slot_stays_disabled_on_success() {
        let mut m = health();
        for i in 0..3 {
            m.on_failure(SlotKind::Summarize, "fail", FailureKind::Transient, i * 1000);
        }
        assert_eq!(m.status(SlotKind::Summarize).state, SlotState::Disabled);
        m.on_success(SlotKind::Summarize);
        assert_eq!(m.status(SlotKind::Summarize).state, SlotState::Disabled);
    }

    #[test]
    fn reset_after_config_change_restores_all() {
        let mut m = health();
        for i in 0..3 {
            m.on_failure(SlotKind::Classify, "fail", FailureKind::Transient, i * 1000);
        }
        assert!(!m.is_usable(SlotKind::Classify));
        m.reset();
        for k in SlotKind::ALL {
            assert_eq!(m.status(k).state, SlotState::Declared);
            assert_eq!(m.status(k).failure_count, 0);
        }
    }

    #[test]
    fn custom_max_failures() {
        let mut m = SlotHealthMap::with_max_failures(2);
        m.on_failure(SlotKind::Vision, "1", FailureKind::Transient, 0);
        assert_eq!(m.status(SlotKind::Vision).state, SlotState::Degraded);
        m.on_failure(SlotKind::Vision, "2", FailureKind::Transient, 1000);
        assert_eq!(m.status(SlotKind::Vision).state, SlotState::Disabled);
    }

    #[test]
    fn transient_disabled_recovers_after_cooldown() {
        let mut m = SlotHealthMap::with_policy(3, 1000);
        for i in 0..3 {
            m.on_failure(SlotKind::Decide, "网络抖动", FailureKind::Transient, i * 100);
        }
        assert_eq!(m.status(SlotKind::Decide).state, SlotState::Disabled);
        assert!(!m.is_usable(SlotKind::Decide));
        assert!(!m.maybe_recover(SlotKind::Decide, 200)); // 冷却未到（禁用起点 i=2 → 200ms）
        assert_eq!(m.cooldown_remaining_ms(SlotKind::Decide, 200), Some(1000));
        assert!(m.maybe_recover(SlotKind::Decide, 1200)); // 冷却到期（200+1000）
        assert_eq!(m.status(SlotKind::Decide).state, SlotState::Recovering);
        assert!(m.is_usable(SlotKind::Decide)); // 放行一次探测
        m.on_success(SlotKind::Decide);
        assert_eq!(m.status(SlotKind::Decide).state, SlotState::Verified);
        assert_eq!(m.status(SlotKind::Decide).failure_count, 0);
    }

    #[test]
    fn probe_failure_resets_cooldown() {
        let mut m = SlotHealthMap::with_policy(1, 1000);
        m.on_failure(SlotKind::Decide, "超时", FailureKind::Transient, 100);
        assert!(m.maybe_recover(SlotKind::Decide, 2000));
        m.on_failure(SlotKind::Decide, "探测失败", FailureKind::Transient, 2000);
        assert_eq!(m.status(SlotKind::Decide).state, SlotState::Disabled);
        assert_eq!(m.cooldown_remaining_ms(SlotKind::Decide, 2000), Some(1000));
    }

    #[test]
    fn single_flight_allows_one_probe_only() {
        let mut m = SlotHealthMap::with_policy(3, 1000);
        for i in 0..3 {
            m.on_failure(SlotKind::Decide, "网络抖动", FailureKind::Transient, i * 100);
        }
        assert!(m.maybe_recover(SlotKind::Decide, 2000));
        assert_eq!(m.status(SlotKind::Decide).state, SlotState::Recovering);
        // 入口只读短路反复调用不占位：is_usable 仍 true。
        assert!(m.is_usable(SlotKind::Decide));
        assert!(m.is_usable(SlotKind::Decide));
        // 真正准入只有一个能占位：第二个并发探测被拒。
        assert!(m.claim_probe(SlotKind::Decide));
        assert!(!m.claim_probe(SlotKind::Decide));
        // 探测失败回写：清标志、回 disabled 并重置冷却。
        m.on_failure(SlotKind::Decide, "探测失败", FailureKind::Transient, 2000);
        assert_eq!(m.status(SlotKind::Decide).state, SlotState::Disabled);
        assert!(!m.status(SlotKind::Decide).probe_in_flight);
    }

    #[test]
    fn probe_success_clears_in_flight() {
        let mut m = SlotHealthMap::with_policy(3, 1000);
        for i in 0..3 {
            m.on_failure(SlotKind::Rerank, "抖动", FailureKind::Transient, i);
        }
        assert!(m.maybe_recover(SlotKind::Rerank, 5000));
        assert!(m.claim_probe(SlotKind::Rerank));
        m.on_success(SlotKind::Rerank);
        assert_eq!(m.status(SlotKind::Rerank).state, SlotState::Verified);
        assert!(!m.status(SlotKind::Rerank).probe_in_flight);
        // 恢复后正常调用不受 single-flight 限制（非 recovering 态 claim 恒 true）。
        assert!(m.claim_probe(SlotKind::Rerank));
    }

    #[test]
    fn shape_mismatch_never_auto_recovers() {
        let mut m = SlotHealthMap::with_policy(3, 1000);
        m.on_failure(SlotKind::Embedding, "形状不符", FailureKind::ShapeMismatch, 0);
        assert!(!m.maybe_recover(SlotKind::Embedding, 100_000));
        assert_eq!(m.status(SlotKind::Embedding).state, SlotState::Disabled);
        assert_eq!(m.cooldown_remaining_ms(SlotKind::Embedding, 100_000), None);
    }

    #[test]
    fn zero_cooldown_disables_auto_recovery() {
        let mut m = SlotHealthMap::with_policy(3, 0);
        for i in 0..3 {
            m.on_failure(SlotKind::Classify, "fail", FailureKind::Transient, i);
        }
        assert!(!m.maybe_recover(SlotKind::Classify, 1_000_000));
    }

    #[test]
    fn force_usable_enables_explicit_verify() {
        let mut m = health();
        m.on_failure(SlotKind::Decide, "形状不符", FailureKind::ShapeMismatch, 0);
        assert!(!m.is_usable(SlotKind::Decide));
        m.force_usable(SlotKind::Decide);
        assert!(m.is_usable(SlotKind::Decide));
        m.on_success(SlotKind::Decide);
        assert_eq!(m.status(SlotKind::Decide).state, SlotState::Verified);
    }

    #[test]
    fn state_serde_stable_and_exhaustive() {
        let all = [
            SlotState::Declared,
            SlotState::Verified,
            SlotState::Degraded,
            SlotState::Disabled,
            SlotState::Recovering,
        ];
        for s in all {
            match s {
                SlotState::Declared => {}
                SlotState::Verified => {}
                SlotState::Degraded => {}
                SlotState::Disabled => {}
                SlotState::Recovering => {}
            }
            assert_eq!(serde_json::to_value(s).unwrap(), json!(s.as_str()));
        }
        assert_eq!(DEFAULT_MAX_FAILURES, 3);
    }

    /// §22.5：状态是可丢弃缓存，实例间互不共享。
    #[test]
    fn state_is_in_memory_cache_only() {
        let mut a = health();
        a.on_failure(SlotKind::Decide, "x", FailureKind::ShapeMismatch, 0);
        let b = health();
        assert_eq!(b.status(SlotKind::Decide).state, SlotState::Declared);
    }

    #[test]
    fn all_reports_six_slots_in_fixed_order() {
        let m = health();
        let rows = m.all();
        assert_eq!(rows.len(), 6);
        let kinds: Vec<SlotKind> = rows.iter().map(|(k, _)| *k).collect();
        assert_eq!(kinds, SlotKind::ALL.to_vec());
    }
}
