//! decide 槽位的调用编排：绑定 → 构造 → 发送 → 解析 → 契约校验 → §7.2 门控 → §3.11 状态机。
//!
//! HTTP 发送在 #[cfg(feature = "external-protocols")] 后面：默认构建不含外部协议客户端
//! （§19.6 可选层），此时 decide 直接返回 ClientUnavailable，其余编排逻辑照常可测。
//!
//! 架构依据：03-slots.md §3.2（decide 槽位契约）、§3.11（能力声明与失效状态机）、
//! 06-cost.md §7.2（置信度门控）、18-deployment.md §19.6（依赖分层与可选层）。

use std::sync::Mutex;
#[cfg(feature = "external-protocols")]
use std::time::Instant;

use crate::config::{Adapter, ModelSource, ResolvedConfig};
#[cfg(feature = "external-protocols")]
use crate::slot_state::FailureKind;
use crate::slot_state::{DEFAULT_MAX_FAILURES, SlotHealth, SlotHealthMap};
use crate::slots::{
    ClassifyInput, ClassifyOutput, ConfidenceGate, DecideInput, DecideOutput, EmbeddingInput,
    EmbeddingOutput, RerankInput, RerankOutput, SlotKind, SummarizeInput, SummarizeOutput,
    VisionInput, VisionOutput, confidence_gate,
};

#[cfg(feature = "external-protocols")]
use super::{
    classify_protocol, decide_protocol, embedding_protocol, ordered_protocol, rerank_protocol,
    systemone, text_protocol, vision_protocol,
};

/// 单次外部协议请求的默认超时（架构暂无该项配置，先用常量）。
pub const REQUEST_TIMEOUT_SECONDS: u64 = 30;

/// summarize 首次调用可能触发本地模型冷启与长文 prefill，单请求超时放宽到 120s。
pub const SUMMARIZE_TIMEOUT_SECONDS: u64 = 120;

/// rerank 在 daemon 侧按上游文档上限分片串行发送，3000 条量级需数批，单批超时放宽到 180s。
pub const RERANK_TIMEOUT_SECONDS: u64 = 180;

/// classify 调用结果。
#[derive(Debug, Clone)]
pub struct ClassifyOutcome {
    /// 槽位契约形状的输出：每个标签的分数（§3.2）。
    pub output: ClassifyOutput,
    /// 端到端耗时（毫秒）。
    pub latency_ms: u64,
    /// 概率性质：json 适配器产出的是模型自报值、非校准（§3.10）。
    pub calibrated: bool,
}

/// decide 调用结果。
#[derive(Debug, Clone)]
pub struct DecideOutcome {
    /// 槽位契约形状的输出：各问题的概率。
    pub output: DecideOutput,
    /// §7.2 门控结论；多问题取各问题概率的最小值。
    pub gate: ConfidenceGate,
    /// 端到端耗时（毫秒）。
    pub latency_ms: u64,
    /// 概率是否校准；systemone 的 noul 是校准概率 → true。
    pub calibrated: bool,
}

/// summarize 调用结果。
#[derive(Debug, Clone)]
pub struct SummarizeOutcome {
    /// 槽位契约形状的输出：无 schema 给 text，有 schema 给 data。
    pub output: SummarizeOutput,
    /// 端到端耗时（毫秒）。
    pub latency_ms: u64,
}

/// rerank 调用结果。
#[derive(Debug, Clone)]
pub struct RerankOutcome {
    /// 槽位契约形状的输出：按 score 降序、覆盖全部输入文档（§3.2）。
    pub output: RerankOutput,
    /// 端到端耗时（毫秒）。
    pub latency_ms: u64,
}

/// embedding 调用结果。
#[derive(Debug, Clone)]
pub struct EmbeddingOutcome {
    /// 槽位契约形状的输出：与输入等长、同序、同维的向量（§3.2）。
    pub output: EmbeddingOutput,
    /// 端到端耗时（毫秒）。
    pub latency_ms: u64,
}

/// vision 调用结果。
#[derive(Debug, Clone)]
pub struct VisionOutcome {
    /// 槽位契约形状的输出：文本描述或元素坐标（§3.2）。
    pub output: VisionOutput,
    /// 端到端耗时（毫秒）。
    pub latency_ms: u64,
}

/// 显式验证结果（§18.7 POST /capabilities/verify）。
#[derive(Debug, Clone, PartialEq)]
pub struct VerifyOutcome {
    /// 验证槽位。
    pub slot: SlotKind,
    /// verified=调用成功 / failed=调用失败 / skipped=样本不足（如 vision 无字节）。
    pub outcome: &'static str,
    /// 验证后的内部状态。
    pub state: &'static str,
    /// 失败或跳过时的可行动原因。
    pub reason: Option<String>,
}

/// 槽位调用失败。
#[derive(Debug, thiserror::Error)]
pub enum SlotCallError {
    /// 槽位未绑定模型（§3.8）。
    #[error("槽位 {slot:?} 未绑定模型")]
    NotBound {
        /// 出问题的槽位。
        slot: SlotKind,
    },
    /// 客户端不可用：feature 未开、来源不支持、槽位已禁用、缺地址。
    #[error("槽位 {slot:?} 不可用：{reason}")]
    ClientUnavailable {
        /// 出问题的槽位。
        slot: SlotKind,
        /// 可行动的原因说明。
        reason: String,
    },
    /// 传输失败：连接、超时、非 2xx。
    #[error("槽位 {slot:?} 调用失败：{reason}")]
    Transport {
        /// 出问题的槽位。
        slot: SlotKind,
        /// 失败原因。
        reason: String,
    },
    /// 响应形状不符（§3.11）。
    #[error("槽位 {slot:?} 响应形状不符：{reason}")]
    Contract {
        /// 出问题的槽位。
        slot: SlotKind,
        /// 失败原因。
        reason: String,
    },
}

/// 槽位客户端：持有配置绑定与槽位健康状态（§3.11）。
pub struct SlotClient {
    cfg: ResolvedConfig,
    health: Mutex<SlotHealthMap>,
    /// HTTP 客户端：构造时建一次并复用，保留连接池（§18.1 的实例管理）。
    #[cfg(feature = "external-protocols")]
    http: Option<reqwest::Client>,
}

/// SlotClient 手写 Debug：内部有锁与 HTTP 客户端，只暴露可读摘要。
/// Clone 语义由 Arc 提供（共享同一个客户端，§22.5 状态是进程内缓存）。
impl std::fmt::Debug for SlotClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let health = self.health.lock().expect("健康状态锁中毒");
        let slots: Vec<String> = SlotKind::ALL
            .iter()
            .map(|kind| {
                let state = health.status(*kind).state;
                format!("{}={}", kind.as_str(), state.as_str())
            })
            .collect();
        f.debug_struct("SlotClient").field("slots", &slots).finish()
    }
}

impl SlotClient {
    /// 用解析后的配置建立客户端；健康状态是进程内可丢弃缓存（§22.5）。
    pub fn new(cfg: ResolvedConfig) -> Self {
        let max_failures = cfg
            .slm
            .disable_after_failures
            .unwrap_or(DEFAULT_MAX_FAILURES);
        // 客户端只建一次并复用，避免每次调用重建连接池（§18.1）。
        #[cfg(feature = "external-protocols")]
        let http = reqwest::Client::builder()
            // 首字门控（连接阶段）：服务未起/冷启未监听时快速失败，不必等满整体超时；
            // 真正首 token 慢（prefill）由整体 timeout + 适配器侧启动预热覆盖（§18.1 / §18.7）。
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_secs(REQUEST_TIMEOUT_SECONDS))
            .build()
            .ok();
        Self {
            cfg,
            health: Mutex::new(SlotHealthMap::with_max_failures(max_failures)),
            #[cfg(feature = "external-protocols")]
            http,
        }
    }

    /// 六个槽位的健康状态，供 toolgate list 打印（§3.11）。
    pub fn health(&self) -> Vec<(SlotKind, SlotHealth)> {
        self.health.lock().expect("健康状态锁中毒").all()
    }

    /// 某槽位是否绑定了模型（配置层，§3.10）。
    pub fn is_bound(&self, slot: SlotKind) -> bool {
        self.cfg
            .bindings
            .iter()
            .find(|binding| binding.slot == slot)
            .and_then(|binding| binding.model_id.as_ref())
            .is_some()
    }

    /// 某槽位最终绑定模型的来源（§18.1）；供返回出口按 §3.10 能力矩阵判真实可用性。
    pub fn source_for_slot(&self, slot: SlotKind) -> Option<ModelSource> {
        self.cfg
            .bindings
            .iter()
            .find(|binding| binding.slot == slot)
            .and_then(|binding| binding.source)
    }

    /// §3.10 / §19.6 单一判定：绑定了模型，且来源对槽位的能力不是 unavailable、构建含其客户端。
    /// 工具返回出口与 MCP 协商告知共用这一份判定，避免两处各拼一遍（§7.3 一份事实源）。
    /// 健康状态（§3.11 disabled）不在此判：调用方按语义另判。
    pub fn slot_usable(&self, slot: SlotKind) -> bool {
        self.is_bound(slot)
            && self
                .source_for_slot(slot)
                .map(|source| crate::capability::source_slot_usable(source, slot))
                .unwrap_or(true)
    }

    /// §4.4b / §18.9：某槽位不可用的具体原因；可用时返回 None。
    ///
    /// 判定顺序：未绑定 → 禁用 → 来源层（构建缺客户端 / 能力矩阵不可用）。
    /// 这是 `slot_usable` 的「为什么」视图，两处读同一份判定，不各算一遍。
    pub fn slot_blocker(&self, slot: SlotKind) -> Option<crate::capability::SlotBlocker> {
        use crate::capability::SlotBlocker;
        if !self.is_bound(slot) {
            return Some(SlotBlocker::Unbound);
        }
        // 来源层优先：构建缺客户端 / 能力矩阵不可用时，禁用只是次要现象。
        if let Some(blocker) = self
            .source_for_slot(slot)
            .and_then(|source| crate::capability::source_blocker(source, slot))
        {
            return Some(blocker);
        }
        // 资源失败（§18.9 第四层）：api_key_env 指向的环境变量未设置。不拒绝启动，
        // 只把该槽位标为不可用并告警（此前是配置硬错误，会把整个 daemon 挡在门外）。
        if self.api_key_missing(slot) {
            return Some(SlotBlocker::ApiKeyMissing);
        }
        if self.slot_health(slot).state == crate::slot_state::SlotState::Disabled {
            return Some(SlotBlocker::Disabled);
        }
        None
    }

    /// vision 槽位绑定模型声明的 `vision_tasks`（None = 未声明）。
    /// 供 `/capabilities` 展示「该模型实际能服务哪些 task」（§3.11）。
    pub fn declared_vision_tasks(&self) -> Option<Vec<String>> {
        let binding = self.cfg.bindings.iter().find(|b| b.slot == SlotKind::Vision)?;
        let model_id = binding.model_id.as_ref()?;
        self.cfg
            .models
            .iter()
            .find(|m| &m.id == model_id)
            .and_then(|m| m.config.vision_tasks.clone())
    }

    /// 该槽位绑定模型的 `api_key_env` 是否未设置。
    fn api_key_missing(&self, slot: SlotKind) -> bool {
        let Some(binding) = self.cfg.bindings.iter().find(|b| b.slot == slot) else {
            return false;
        };
        let Some(model_id) = binding.model_id.as_ref() else {
            return false;
        };
        let Some(entry) = self.cfg.models.iter().find(|m| &m.id == model_id) else {
            return false;
        };
        entry
            .config
            .api_key_env
            .as_ref()
            .is_some_and(|var| std::env::var(var).is_err())
    }

    /// 某槽位的健康状态（§3.11）；未绑定的槽位是 declared。
    pub fn slot_health(&self, slot: SlotKind) -> SlotHealth {
        self.health
            .lock()
            .expect("健康状态锁中毒")
            .status(slot)
            .clone()
    }

    /// §15.2 判定日志：decide 槽位绑定模型的上游模型名，未声明时用模型 id。
    /// 与 `decide` 里解析 model_name 的口径一致（§18.1）。
    pub fn decide_model_name(&self) -> Option<String> {
        let binding = self
            .cfg
            .bindings
            .iter()
            .find(|b| b.slot == SlotKind::Decide)?;
        let model_id = binding.model_id.as_ref()?;
        let model = self.cfg.models.iter().find(|m| &m.id == model_id);
        Some(
            model
                .and_then(|m| m.config.model.clone())
                .unwrap_or_else(|| model_id.clone()),
        )
    }

    /// decide 槽位调用：绑定 → 构造 → 发送 → 解析 → 契约校验 → 门控。
    pub async fn decide(&self, input: &DecideInput) -> Result<DecideOutcome, SlotCallError> {
        let slot = SlotKind::Decide;

        let binding = self.cfg.bindings.iter().find(|b| b.slot == slot);
        let model_id = match binding.and_then(|b| b.model_id.as_ref()) {
            Some(model_id) => model_id.clone(),
            None => return Err(SlotCallError::NotBound { slot }),
        };
        let source = binding.and_then(|b| b.source).unwrap_or(ModelSource::Auto);
        let adapter = binding.and_then(|b| b.adapter).unwrap_or(match source {
            ModelSource::SystemOne | ModelSource::Local => Adapter::Native,
            _ => Adapter::Json,
        });
        // §3.10 准入：能力矩阵 + 适配器组合共同决定。当前实现支持
        // systemone/native（校准概率）与通用 LLM 的 json（自报概率、非校准）；
        // 其余组合属「形状可转换但适配未落」，fail loud 并给可行动理由。
        let supported = matches!(
            (source, adapter),
            (ModelSource::SystemOne, Adapter::Native)
                | (
                    ModelSource::Openai | ModelSource::Anthropic | ModelSource::Responses,
                    Adapter::Json
                )
        );
        if !supported {
            let capability = crate::capability::source_slot_capability(source, slot);
            return Err(SlotCallError::ClientUnavailable {
                slot,
                reason: format!(
                    "source {} + adapter {} 的 decide 组合不可用（能力档={}：{}）；改用 source: systemone / adapter: native，或通用 LLM 的 adapter: json",
                    source.as_str(),
                    adapter.as_str(),
                    capability.grade.as_str(),
                    capability.reason
                ),
            });
        }
        let model = self.cfg.models.iter().find(|m| m.id == model_id);
        let base_url = model
            .and_then(|m| m.config.base_url.clone())
            .or_else(|| self.cfg.slm.http.as_ref().and_then(|h| h.base_url.clone()));
        let base_url = match base_url {
            Some(base_url) => base_url,
            None => {
                return Err(SlotCallError::ClientUnavailable {
                    slot,
                    reason: "模型没有配置 base_url".to_owned(),
                });
            }
        };
        let model_name = model
            .and_then(|m| m.config.model.clone())
            .unwrap_or(model_id);
        let api_key_env = model.and_then(|m| m.config.api_key_env.clone());

        // 连续失败达上限后不再尝试（§3.11）。
        if !self.admit(slot) {
            return Err(SlotCallError::ClientUnavailable {
                slot,
                reason: "槽位已因连续失败被禁用（冷却期内或能力不符），冷却到期自动探测、显式验证或改配置重启后恢复".to_owned(),
            });
        }

        #[cfg(feature = "external-protocols")]
        {
            let http = match &self.http {
                Some(http) => http,
                None => {
                    return Err(SlotCallError::ClientUnavailable {
                        slot,
                        reason: "构造 HTTP 客户端失败".to_owned(),
                    });
                }
            };
            match adapter {
                Adapter::Native => {
                    self.decide_over_http(
                        http,
                        input,
                        &base_url,
                        api_key_env.as_deref(),
                        Some(model_name.as_str()),
                    )
                    .await
                }
                Adapter::Json => {
                    self.decide_json_over_http(
                        http,
                        input,
                        &base_url,
                        &model_name,
                        api_key_env.as_deref(),
                    )
                    .await
                }
                _ => Err(SlotCallError::ClientUnavailable {
                    slot,
                    reason: "decide 的适配器组合不可用".to_owned(),
                }),
            }
        }
        #[cfg(not(feature = "external-protocols"))]
        {
            let _ = (input, base_url, model_name, api_key_env);
            Err(SlotCallError::ClientUnavailable {
                slot,
                reason:
                    "默认构建不含外部协议客户端（§19.6），需 cargo build --features external-protocols"
                        .to_owned(),
            })
        }
    }

    /// classify 槽位调用：绑定 → 准入 → 构造 → 发送 → 解析 → 契约校验 → 状态机。
    pub async fn classify(&self, input: &ClassifyInput) -> Result<ClassifyOutcome, SlotCallError> {
        let slot = SlotKind::Classify;
        let binding = self.cfg.bindings.iter().find(|b| b.slot == slot);
        let model_id = match binding.and_then(|b| b.model_id.as_ref()) {
            Some(model_id) => model_id.clone(),
            None => return Err(SlotCallError::NotBound { slot }),
        };
        let source = binding.and_then(|b| b.source).unwrap_or(ModelSource::Auto);
        // §3.10 准入：能力矩阵是唯一事实源；systemone 的 choice 映射已落（Available）。
        let capability = crate::capability::source_slot_capability(source, slot);
        if capability.grade != crate::capability::CapabilityGrade::Available {
            return Err(SlotCallError::ClientUnavailable {
                slot,
                reason: format!(
                    "source {} 的 classify 槽位能力={}：{}",
                    source.as_str(),
                    capability.grade.as_str(),
                    capability.reason
                ),
            });
        }
        let model = self.cfg.models.iter().find(|m| m.id == model_id);
        let base_url = model
            .and_then(|m| m.config.base_url.clone())
            .or_else(|| self.cfg.slm.http.as_ref().and_then(|h| h.base_url.clone()));
        let base_url = match base_url {
            Some(base_url) => base_url,
            None => {
                return Err(SlotCallError::ClientUnavailable {
                    slot,
                    reason: "模型没有配置 base_url".to_owned(),
                });
            }
        };
        let model_name = model
            .and_then(|m| m.config.model.clone())
            .unwrap_or(model_id);
        let api_key_env = model.and_then(|m| m.config.api_key_env.clone());

        if !self.admit(slot) {
            return Err(SlotCallError::ClientUnavailable {
                slot,
                reason: "槽位已因连续失败被禁用（冷却期内或能力不符），冷却到期自动探测、显式验证或改配置重启后恢复".to_owned(),
            });
        }

        #[cfg(feature = "external-protocols")]
        {
            let http = match &self.http {
                Some(http) => http,
                None => {
                    return Err(SlotCallError::ClientUnavailable {
                        slot,
                        reason: "构造 HTTP 客户端失败".to_owned(),
                    });
                }
            };
            if matches!(source, ModelSource::SystemOne) {
                self.classify_over_systemone(
                    http,
                    input,
                    &base_url,
                    api_key_env.as_deref(),
                    Some(model_name.as_str()),
                )
                .await
            } else {
                self.classify_over_http(http, input, &base_url, &model_name, api_key_env.as_deref())
                    .await
            }
        }
        #[cfg(not(feature = "external-protocols"))]
        {
            let _ = (input, base_url, model_name, api_key_env);
            Err(SlotCallError::ClientUnavailable {
                slot,
                reason:
                    "默认构建不含外部协议客户端（§19.6），需 cargo build --features external-protocols"
                        .to_owned(),
            })
        }
    }

    /// classify 的 HTTP 调用：只在开启 external-protocols 时存在（§19.6）。
    #[cfg(feature = "external-protocols")]
    async fn classify_over_http(
        &self,
        http: &reqwest::Client,
        input: &ClassifyInput,
        base_url: &str,
        model: &str,
        api_key_env: Option<&str>,
    ) -> Result<ClassifyOutcome, SlotCallError> {
        let slot = SlotKind::Classify;
        let request = match classify_protocol::build_request(input, model) {
            Ok(request) => request,
            Err(violation) => {
                return Err(SlotCallError::Contract {
                    slot,
                    reason: format!("请求构造失败（输入形态问题）：{}", violation.fact),
                });
            }
        };
        let url = text_protocol::endpoint(base_url);
        let mut builder = http.post(&url).json(&request);
        if let Some(env_name) = api_key_env
            && let Ok(value) = std::env::var(env_name)
        {
            builder = builder.bearer_auth(value);
        }
        let started = Instant::now();
        let response = match builder.send().await {
            Ok(response) => response,
            Err(err) => {
                let reason = format!("请求 {url} 失败：{err}");
                self.record_failure(slot, reason.clone(), FailureKind::Transient);
                return Err(SlotCallError::Transport { slot, reason });
            }
        };
        let status = response.status();
        let body = match response.text().await {
            Ok(body) => body,
            Err(err) => {
                let reason = format!("读取 {url} 响应失败：{err}");
                self.record_failure(slot, reason.clone(), FailureKind::Transient);
                return Err(SlotCallError::Transport { slot, reason });
            }
        };
        if !status.is_success() {
            let reason = format!("上游返回 {status}：{}", summarize(&body));
            self.record_failure(slot, reason.clone(), FailureKind::Transient);
            return Err(SlotCallError::Transport { slot, reason });
        }
        let parsed: text_protocol::ChatResponse = match serde_json::from_str(&body) {
            Ok(parsed) => parsed,
            Err(err) => {
                let reason = format!("响应不是合法 JSON：{err}");
                self.record_failure(slot, reason.clone(), FailureKind::ShapeMismatch);
                return Err(SlotCallError::Contract { slot, reason });
            }
        };
        let output = match classify_protocol::parse_output(&parsed, input) {
            Ok(output) => output,
            Err(violation) => {
                let reason = violation.fact.clone();
                self.record_failure(slot, reason.clone(), FailureKind::ShapeMismatch);
                return Err(SlotCallError::Contract { slot, reason });
            }
        };
        if let Err(violation) = output.validate(input) {
            let reason = violation.fact.clone();
            self.record_failure(slot, reason.clone(), FailureKind::ShapeMismatch);
            return Err(SlotCallError::Contract { slot, reason });
        }
        self.record_success(slot);
        Ok(ClassifyOutcome {
            output,
            latency_ms: started.elapsed().as_millis() as u64,
            calibrated: false,
        })
    }

    /// systemone 原生路径：choice → 逐标签分数（校准概率，§3.10 / §19.6）。
    #[cfg(feature = "external-protocols")]
    async fn classify_over_systemone(
        &self,
        http: &reqwest::Client,
        input: &ClassifyInput,
        base_url: &str,
        api_key_env: Option<&str>,
        model_name: Option<&str>,
    ) -> Result<ClassifyOutcome, SlotCallError> {
        let slot = SlotKind::Classify;
        let request = match systemone::build_classify_request(input, model_name) {
            Ok(request) => request,
            Err(violation) => {
                let reason = format!("请求构造失败（输入形态问题）：{}", violation.fact);
                return Err(SlotCallError::Contract { slot, reason });
            }
        };
        let url = systemone::endpoint(base_url);
        let mut builder = http.post(&url).json(&request);
        if request.assets.is_some() {
            builder = builder.header("TypeSafe-Danger-Zone-Images", "true");
        }
        if let Some(env_name) = api_key_env
            && let Ok(value) = std::env::var(env_name)
        {
            builder = builder.bearer_auth(value);
        }
        let started = Instant::now();
        let response = match builder.send().await {
            Ok(response) => response,
            Err(err) => {
                let reason = format!("请求 {url} 失败：{err}");
                self.record_failure(slot, reason.clone(), FailureKind::Transient);
                return Err(SlotCallError::Transport { slot, reason });
            }
        };
        let status = response.status();
        let body = match response.text().await {
            Ok(body) => body,
            Err(err) => {
                let reason = format!("读取 {url} 响应失败：{err}");
                self.record_failure(slot, reason.clone(), FailureKind::Transient);
                return Err(SlotCallError::Transport { slot, reason });
            }
        };
        if !status.is_success() {
            let reason = format!("上游返回 {status}：{}", summarize(&body));
            self.record_failure(slot, reason.clone(), FailureKind::Transient);
            return Err(SlotCallError::Transport { slot, reason });
        }
        let parsed: systemone::SystemOneResponse = match serde_json::from_str(&body) {
            Ok(parsed) => parsed,
            Err(err) => {
                let reason = format!("响应不是合法 JSON：{err}");
                self.record_failure(slot, reason.clone(), FailureKind::ShapeMismatch);
                return Err(SlotCallError::Contract { slot, reason });
            }
        };
        let output = match systemone::parse_classify_output(&parsed, input) {
            Ok(output) => output,
            Err(violation) => {
                let reason = violation.fact.clone();
                self.record_failure(slot, reason.clone(), FailureKind::ShapeMismatch);
                return Err(SlotCallError::Contract { slot, reason });
            }
        };
        self.record_success(slot);
        Ok(ClassifyOutcome {
            output,
            latency_ms: started.elapsed().as_millis() as u64,
            calibrated: true,
        })
    }

    /// summarize 槽位调用：绑定 → 准入 → 构造 → 发送 → 解析 → 契约校验 → 状态机。
    pub async fn summarize(
        &self,
        input: &SummarizeInput,
    ) -> Result<SummarizeOutcome, SlotCallError> {
        let slot = SlotKind::Summarize;

        let binding = self.cfg.bindings.iter().find(|b| b.slot == slot);
        let model_id = match binding.and_then(|b| b.model_id.as_ref()) {
            Some(model_id) => model_id.clone(),
            None => return Err(SlotCallError::NotBound { slot }),
        };
        let source = binding.and_then(|b| b.source).unwrap_or(ModelSource::Auto);
        // §3.10 准入：能力矩阵是唯一事实源（systemone 只做判定、不生成文本 → 不可用）。
        let capability = crate::capability::source_slot_capability(source, slot);
        if capability.grade != crate::capability::CapabilityGrade::Available {
            return Err(SlotCallError::ClientUnavailable {
                slot,
                reason: format!(
                    "source {} 的 summarize 槽位能力={}：{}",
                    source.as_str(),
                    capability.grade.as_str(),
                    capability.reason
                ),
            });
        }
        let model = self.cfg.models.iter().find(|m| m.id == model_id);
        let base_url = model
            .and_then(|m| m.config.base_url.clone())
            .or_else(|| self.cfg.slm.http.as_ref().and_then(|h| h.base_url.clone()));
        let base_url = match base_url {
            Some(base_url) => base_url,
            None => {
                return Err(SlotCallError::ClientUnavailable {
                    slot,
                    reason: "模型没有配置 base_url".to_owned(),
                });
            }
        };
        let model_name = model
            .and_then(|m| m.config.model.clone())
            .unwrap_or(model_id);
        let api_key_env = model.and_then(|m| m.config.api_key_env.clone());

        if !self.admit(slot) {
            return Err(SlotCallError::ClientUnavailable {
                slot,
                reason: "槽位已因连续失败被禁用（冷却期内或能力不符），冷却到期自动探测、显式验证或改配置重启后恢复".to_owned(),
            });
        }

        #[cfg(feature = "external-protocols")]
        {
            let http = match &self.http {
                Some(http) => http,
                None => {
                    return Err(SlotCallError::ClientUnavailable {
                        slot,
                        reason: "构造 HTTP 客户端失败".to_owned(),
                    });
                }
            };
            self.summarize_over_http(http, input, &base_url, &model_name, api_key_env.as_deref())
                .await
        }
        #[cfg(not(feature = "external-protocols"))]
        {
            let _ = (input, base_url, model_name, api_key_env);
            Err(SlotCallError::ClientUnavailable {
                slot,
                reason:
                    "默认构建不含外部协议客户端（§19.6），需 cargo build --features external-protocols"
                        .to_owned(),
            })
        }
    }

    /// summarize 的 HTTP 调用：只在开启 external-protocols 时存在（§19.6）。
    #[cfg(feature = "external-protocols")]
    async fn summarize_over_http(
        &self,
        http: &reqwest::Client,
        input: &SummarizeInput,
        base_url: &str,
        model: &str,
        api_key_env: Option<&str>,
    ) -> Result<SummarizeOutcome, SlotCallError> {
        let slot = SlotKind::Summarize;
        let request = match text_protocol::build_request(input, model) {
            Ok(request) => request,
            Err(violation) => {
                return Err(SlotCallError::Contract {
                    slot,
                    reason: format!("请求构造失败（输入形态问题）：{}", violation.fact),
                });
            }
        };
        let url = text_protocol::endpoint(base_url);
        let mut builder = http
            .post(&url)
            .json(&request)
            .timeout(std::time::Duration::from_secs(SUMMARIZE_TIMEOUT_SECONDS));
        if let Some(env_name) = api_key_env
            && let Ok(value) = std::env::var(env_name)
        {
            builder = builder.bearer_auth(value);
        }
        let started = Instant::now();
        let response = match builder.send().await {
            Ok(response) => response,
            Err(err) => {
                let reason = format!("请求 {url} 失败：{err}");
                self.record_failure(slot, reason.clone(), FailureKind::Transient);
                return Err(SlotCallError::Transport { slot, reason });
            }
        };
        let status = response.status();
        let body = match response.text().await {
            Ok(body) => body,
            Err(err) => {
                let reason = format!("读取 {url} 响应失败：{err}");
                self.record_failure(slot, reason.clone(), FailureKind::Transient);
                return Err(SlotCallError::Transport { slot, reason });
            }
        };
        if !status.is_success() {
            // summarize() 是同名的自由函数（截断错误响应体），不是本方法。
            let reason = format!("上游返回 {status}：{}", summarize(&body));
            self.record_failure(slot, reason.clone(), FailureKind::Transient);
            return Err(SlotCallError::Transport { slot, reason });
        }
        let parsed: text_protocol::ChatResponse = match serde_json::from_str(&body) {
            Ok(parsed) => parsed,
            Err(err) => {
                let reason = format!("响应不是合法 JSON：{err}");
                self.record_failure(slot, reason.clone(), FailureKind::ShapeMismatch);
                return Err(SlotCallError::Contract { slot, reason });
            }
        };
        let output = match text_protocol::parse_output(&parsed, input) {
            Ok(output) => output,
            Err(violation) => {
                let reason = violation.fact.clone();
                self.record_failure(slot, reason.clone(), FailureKind::ShapeMismatch);
                return Err(SlotCallError::Contract { slot, reason });
            }
        };
        if let Err(violation) = output.validate(input) {
            let reason = violation.fact.clone();
            self.record_failure(slot, reason.clone(), FailureKind::ShapeMismatch);
            return Err(SlotCallError::Contract { slot, reason });
        }
        self.record_success(slot);
        Ok(SummarizeOutcome {
            output,
            latency_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// rerank 槽位调用：绑定 → 准入 → 构造 → 发送 → 解析 → 契约校验 → 状态机。
    pub async fn rerank(&self, input: &RerankInput) -> Result<RerankOutcome, SlotCallError> {
        let slot = SlotKind::Rerank;
        let binding = self.cfg.bindings.iter().find(|b| b.slot == slot);
        let model_id = match binding.and_then(|b| b.model_id.as_ref()) {
            Some(model_id) => model_id.clone(),
            None => return Err(SlotCallError::NotBound { slot }),
        };
        let source = binding.and_then(|b| b.source).unwrap_or(ModelSource::Auto);
        // §3.10 准入：能力矩阵判「不可用」才拒绝；通用 LLM 的 ordered 适配器是
        // 「受限」但可用（分数非校准），由调用侧按 §18.1 标注。
        let capability = crate::capability::source_slot_capability(source, slot);
        if capability.grade == crate::capability::CapabilityGrade::Unavailable {
            return Err(SlotCallError::ClientUnavailable {
                slot,
                reason: format!(
                    "source {} 的 rerank 槽位能力={}：{}",
                    source.as_str(),
                    capability.grade.as_str(),
                    capability.reason
                ),
            });
        }
        let model = self.cfg.models.iter().find(|m| m.id == model_id);
        let base_url = model
            .and_then(|m| m.config.base_url.clone())
            .or_else(|| self.cfg.slm.http.as_ref().and_then(|h| h.base_url.clone()));
        let base_url = match base_url {
            Some(base_url) => base_url,
            None => {
                return Err(SlotCallError::ClientUnavailable {
                    slot,
                    reason: "模型没有配置 base_url".to_owned(),
                });
            }
        };
        let model_name = model
            .and_then(|m| m.config.model.clone())
            .unwrap_or(model_id);
        let api_key_env = model.and_then(|m| m.config.api_key_env.clone());

        if !self.admit(slot) {
            return Err(SlotCallError::ClientUnavailable {
                slot,
                reason: "槽位已因连续失败被禁用（冷却期内或能力不符），冷却到期自动探测、显式验证或改配置重启后恢复".to_owned(),
            });
        }

        #[cfg(feature = "external-protocols")]
        {
            let http = match &self.http {
                Some(http) => http,
                None => {
                    return Err(SlotCallError::ClientUnavailable {
                        slot,
                        reason: "构造 HTTP 客户端失败".to_owned(),
                    });
                }
            };
            self.rerank_over_http(
                http,
                input,
                &base_url,
                &model_name,
                api_key_env.as_deref(),
                source,
            )
            .await
        }
        #[cfg(not(feature = "external-protocols"))]
        {
            let _ = (input, base_url, model_name, api_key_env);
            Err(SlotCallError::ClientUnavailable {
                slot,
                reason:
                    "默认构建不含外部协议客户端（§19.6），需 cargo build --features external-protocols"
                        .to_owned(),
            })
        }
    }

    /// rerank 的 HTTP 调用：只在开启 external-protocols 时存在（§19.6）。
    #[cfg(feature = "external-protocols")]
    async fn rerank_over_http(
        &self,
        http: &reqwest::Client,
        input: &RerankInput,
        base_url: &str,
        model: &str,
        api_key_env: Option<&str>,
        source: ModelSource,
    ) -> Result<RerankOutcome, SlotCallError> {
        let slot = SlotKind::Rerank;
        let (url, request, native) = if source == ModelSource::Rerank {
            let request = match rerank_protocol::build_request(input, model) {
                Ok(request) => request,
                Err(violation) => {
                    return Err(SlotCallError::Contract {
                        slot,
                        reason: format!("请求构造失败（输入形态问题）：{}", violation.fact),
                    });
                }
            };
            (rerank_protocol::endpoint(base_url), request, true)
        } else {
            let request = match ordered_protocol::build_request(input, model) {
                Ok(request) => request,
                Err(violation) => {
                    return Err(SlotCallError::Contract {
                        slot,
                        reason: format!("请求构造失败（输入形态问题）：{}", violation.fact),
                    });
                }
            };
            let value = match serde_json::to_value(request) {
                Ok(value) => value,
                Err(err) => {
                    return Err(SlotCallError::Contract {
                        slot,
                        reason: format!("chat 请求序列化失败：{err}"),
                    });
                }
            };
            (text_protocol::endpoint(base_url), value, false)
        };
        let mut builder = http
            .post(&url)
            .json(&request)
            .timeout(std::time::Duration::from_secs(RERANK_TIMEOUT_SECONDS));
        if let Some(env_name) = api_key_env
            && let Ok(value) = std::env::var(env_name)
        {
            builder = builder.bearer_auth(value);
        }
        let started = Instant::now();
        let response = match builder.send().await {
            Ok(response) => response,
            Err(err) => {
                let reason = format!("请求 {url} 失败：{err}");
                self.record_failure(slot, reason.clone(), FailureKind::Transient);
                return Err(SlotCallError::Transport { slot, reason });
            }
        };
        let status = response.status();
        let body = match response.text().await {
            Ok(body) => body,
            Err(err) => {
                let reason = format!("读取 {url} 响应失败：{err}");
                self.record_failure(slot, reason.clone(), FailureKind::Transient);
                return Err(SlotCallError::Transport { slot, reason });
            }
        };
        if !status.is_success() {
            // summarize() 是同名的自由函数（截断错误响应体），不是本方法。
            let reason = format!("上游返回 {status}：{}", summarize(&body));
            self.record_failure(slot, reason.clone(), FailureKind::Transient);
            return Err(SlotCallError::Transport { slot, reason });
        }
        let value: serde_json::Value = match serde_json::from_str(&body) {
            Ok(value) => value,
            Err(err) => {
                let reason = format!("响应不是合法 JSON：{err}");
                self.record_failure(slot, reason.clone(), FailureKind::ShapeMismatch);
                return Err(SlotCallError::Contract { slot, reason });
            }
        };
        let output = if native {
            rerank_protocol::parse_output(&value)
        } else {
            match serde_json::from_value::<text_protocol::ChatResponse>(value) {
                Ok(parsed) => ordered_protocol::parse_output(&parsed),
                Err(err) => Err(crate::slots::ContractViolation {
                    code: "CAPABILITY_MISMATCH",
                    fact: format!("chat 响应形状不符：{err}"),
                    next_steps: vec![
                        "确认上游返回 chat 形状的 choices[0].message.content".to_owned(),
                        "把 source 改为通用 LLM 来源，或改用 ordered 适配器".to_owned(),
                        "从该模型的 serves 里移除此槽位，让它按 §3.8 降级".to_owned(),
                    ],
                }),
            }
        };
        let output = match output {
            Ok(output) => output,
            Err(violation) => {
                let reason = violation.fact.clone();
                self.record_failure(slot, reason.clone(), FailureKind::ShapeMismatch);
                return Err(SlotCallError::Contract { slot, reason });
            }
        };
        // §3.2：覆盖全部输入、index 指向原始位置、按 score 降序。
        if let Err(violation) = output.validate(input) {
            let reason = violation.fact.clone();
            self.record_failure(slot, reason.clone(), FailureKind::ShapeMismatch);
            return Err(SlotCallError::Contract { slot, reason });
        }
        self.record_success(slot);
        Ok(RerankOutcome {
            output,
            latency_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// embedding 槽位调用：绑定 → 准入 → 构造 → 发送 → 解析 → 契约校验 → 状态机。
    pub async fn embedding(
        &self,
        input: &EmbeddingInput,
    ) -> Result<EmbeddingOutcome, SlotCallError> {
        let slot = SlotKind::Embedding;
        let binding = self.cfg.bindings.iter().find(|b| b.slot == slot);
        let model_id = match binding.and_then(|b| b.model_id.as_ref()) {
            Some(model_id) => model_id.clone(),
            None => return Err(SlotCallError::NotBound { slot }),
        };
        let source = binding.and_then(|b| b.source).unwrap_or(ModelSource::Auto);
        // §3.10 准入：只有能力矩阵判 Available 的来源可走原生向量端点；
        // 其余来源（含 local/auto）本轮无实现，按 §3.8 由调用方降级。
        let capability = crate::capability::source_slot_capability(source, slot);
        if capability.grade != crate::capability::CapabilityGrade::Available {
            return Err(SlotCallError::ClientUnavailable {
                slot,
                reason: format!(
                    "source {} 的 embedding 槽位能力={}：{}",
                    source.as_str(),
                    capability.grade.as_str(),
                    capability.reason
                ),
            });
        }
        let model = self.cfg.models.iter().find(|m| m.id == model_id);
        let base_url = model
            .and_then(|m| m.config.base_url.clone())
            .or_else(|| self.cfg.slm.http.as_ref().and_then(|h| h.base_url.clone()));
        let base_url = match base_url {
            Some(base_url) => base_url,
            None => {
                return Err(SlotCallError::ClientUnavailable {
                    slot,
                    reason: "模型没有配置 base_url".to_owned(),
                });
            }
        };
        let model_name = model
            .and_then(|m| m.config.model.clone())
            .unwrap_or(model_id);
        let api_key_env = model.and_then(|m| m.config.api_key_env.clone());

        if !self.admit(slot) {
            return Err(SlotCallError::ClientUnavailable {
                slot,
                reason: "槽位已因连续失败被禁用（冷却期内或能力不符），冷却到期自动探测、显式验证或改配置重启后恢复".to_owned(),
            });
        }

        #[cfg(feature = "external-protocols")]
        {
            let http = match &self.http {
                Some(http) => http,
                None => {
                    return Err(SlotCallError::ClientUnavailable {
                        slot,
                        reason: "构造 HTTP 客户端失败".to_owned(),
                    });
                }
            };
            self.embedding_over_http(http, input, &base_url, &model_name, api_key_env.as_deref())
                .await
        }
        #[cfg(not(feature = "external-protocols"))]
        {
            let _ = (input, base_url, model_name, api_key_env);
            Err(SlotCallError::ClientUnavailable {
                slot,
                reason:
                    "默认构建不含外部协议客户端（§19.6），需 cargo build --features external-protocols"
                        .to_owned(),
            })
        }
    }

    /// embedding 的 HTTP 调用：只在开启 external-protocols 时存在（§19.6）。
    #[cfg(feature = "external-protocols")]
    async fn embedding_over_http(
        &self,
        http: &reqwest::Client,
        input: &EmbeddingInput,
        base_url: &str,
        model: &str,
        api_key_env: Option<&str>,
    ) -> Result<EmbeddingOutcome, SlotCallError> {
        let slot = SlotKind::Embedding;
        let request = match embedding_protocol::build_request(input, model) {
            Ok(request) => request,
            Err(violation) => {
                return Err(SlotCallError::Contract {
                    slot,
                    reason: format!("请求构造失败（输入形态问题）：{}", violation.fact),
                });
            }
        };
        let url = embedding_protocol::endpoint(base_url);
        let mut builder = http.post(&url).json(&request);
        if let Some(env_name) = api_key_env
            && let Ok(value) = std::env::var(env_name)
        {
            builder = builder.bearer_auth(value);
        }
        let started = Instant::now();
        let response = match builder.send().await {
            Ok(response) => response,
            Err(err) => {
                let reason = format!("请求 {url} 失败：{err}");
                self.record_failure(slot, reason.clone(), FailureKind::Transient);
                return Err(SlotCallError::Transport { slot, reason });
            }
        };
        let status = response.status();
        let body = match response.text().await {
            Ok(body) => body,
            Err(err) => {
                let reason = format!("读取 {url} 响应失败：{err}");
                self.record_failure(slot, reason.clone(), FailureKind::Transient);
                return Err(SlotCallError::Transport { slot, reason });
            }
        };
        if !status.is_success() {
            let reason = format!("上游返回 {status}：{}", summarize(&body));
            self.record_failure(slot, reason.clone(), FailureKind::Transient);
            return Err(SlotCallError::Transport { slot, reason });
        }
        let value: serde_json::Value = match serde_json::from_str(&body) {
            Ok(value) => value,
            Err(err) => {
                let reason = format!("响应不是合法 JSON：{err}");
                self.record_failure(slot, reason.clone(), FailureKind::ShapeMismatch);
                return Err(SlotCallError::Contract { slot, reason });
            }
        };
        let output = match embedding_protocol::parse_output(&value, input.texts.len()) {
            Ok(output) => output,
            Err(violation) => {
                let reason = violation.fact.clone();
                self.record_failure(slot, reason.clone(), FailureKind::ShapeMismatch);
                return Err(SlotCallError::Contract { slot, reason });
            }
        };
        if let Err(violation) = output.validate(input) {
            let reason = violation.fact.clone();
            self.record_failure(slot, reason.clone(), FailureKind::ShapeMismatch);
            return Err(SlotCallError::Contract { slot, reason });
        }
        self.record_success(slot);
        Ok(EmbeddingOutcome {
            output,
            latency_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// vision 槽位调用：绑定 → 准入 → 构造 → 发送 → 解析 → 契约校验 → 状态机。
    pub async fn vision(&self, input: &VisionInput) -> Result<VisionOutcome, SlotCallError> {
        let slot = SlotKind::Vision;
        let binding = self.cfg.bindings.iter().find(|b| b.slot == slot);
        let model_id = match binding.and_then(|b| b.model_id.as_ref()) {
            Some(model_id) => model_id.clone(),
            None => return Err(SlotCallError::NotBound { slot }),
        };
        let source = binding.and_then(|b| b.source).unwrap_or(ModelSource::Auto);
        // §3.10 准入：只有能力矩阵判 Available 的来源可走 chat 多模态端点；
        // local / auto 的 embedded 后端本轮未实现（§19.6）。
        let capability = crate::capability::source_slot_capability(source, slot);
        if capability.grade != crate::capability::CapabilityGrade::Available {
            return Err(SlotCallError::ClientUnavailable {
                slot,
                reason: format!(
                    "source {} 的 vision 槽位能力={}：{}",
                    source.as_str(),
                    capability.grade.as_str(),
                    capability.reason
                ),
            });
        }
        let model = self.cfg.models.iter().find(|m| m.id == model_id);
        // §3.11 能力声明：模型可用 vision_tasks 声明支持的 task。声明了却不含当前 task
        // 就明确拒绝——纯 OCR 模型被叫 describe 时不该静默返回空、让上层以为只是没识别出来。
        // 未声明视为「未承诺」（首次使用校验 + 失败降级），不在这里拦。
        if let Some(tasks) = model.and_then(|m| m.config.vision_tasks.as_ref())
            && !tasks.iter().any(|t| t == input.task.as_str())
        {
            return Err(SlotCallError::ClientUnavailable {
                slot,
                reason: format!(
                    "模型 {model_id} 的 vision_tasks 未声明 {}（只声明了 {}）",
                    input.task.as_str(),
                    if tasks.is_empty() {
                        "无".to_owned()
                    } else {
                        tasks.join(" / ")
                    }
                ),
            });
        }
        let base_url = model
            .and_then(|m| m.config.base_url.clone())
            .or_else(|| self.cfg.slm.http.as_ref().and_then(|h| h.base_url.clone()));
        let base_url = match base_url {
            Some(base_url) => base_url,
            None => {
                return Err(SlotCallError::ClientUnavailable {
                    slot,
                    reason: "模型没有配置 base_url".to_owned(),
                });
            }
        };
        let model_name = model
            .and_then(|m| m.config.model.clone())
            .unwrap_or(model_id);
        let api_key_env = model.and_then(|m| m.config.api_key_env.clone());

        if !self.admit(slot) {
            return Err(SlotCallError::ClientUnavailable {
                slot,
                reason: "槽位已因连续失败被禁用（冷却期内或能力不符），冷却到期自动探测、显式验证或改配置重启后恢复".to_owned(),
            });
        }

        #[cfg(feature = "external-protocols")]
        {
            let http = match &self.http {
                Some(http) => http,
                None => {
                    return Err(SlotCallError::ClientUnavailable {
                        slot,
                        reason: "构造 HTTP 客户端失败".to_owned(),
                    });
                }
            };
            self.vision_over_http(http, input, &base_url, &model_name, api_key_env.as_deref())
                .await
        }
        #[cfg(not(feature = "external-protocols"))]
        {
            let _ = (input, base_url, model_name, api_key_env);
            Err(SlotCallError::ClientUnavailable {
                slot,
                reason:
                    "默认构建不含外部协议客户端（§19.6），需 cargo build --features external-protocols"
                        .to_owned(),
            })
        }
    }

    /// vision 的 HTTP 调用：只在开启 external-protocols 时存在（§19.6）。
    #[cfg(feature = "external-protocols")]
    async fn vision_over_http(
        &self,
        http: &reqwest::Client,
        input: &VisionInput,
        base_url: &str,
        model: &str,
        api_key_env: Option<&str>,
    ) -> Result<VisionOutcome, SlotCallError> {
        let slot = SlotKind::Vision;
        let request = match vision_protocol::build_request(input, model) {
            Ok(request) => request,
            Err(violation) => {
                return Err(SlotCallError::Contract {
                    slot,
                    reason: format!("请求构造失败（输入形态问题）：{}", violation.fact),
                });
            }
        };
        let url = text_protocol::endpoint(base_url);
        let mut builder = http.post(&url).json(&request);
        if let Some(env_name) = api_key_env
            && let Ok(value) = std::env::var(env_name)
        {
            builder = builder.bearer_auth(value);
        }
        let started = Instant::now();
        let response = match builder.send().await {
            Ok(response) => response,
            Err(err) => {
                let reason = format!("请求 {url} 失败：{err}");
                self.record_failure(slot, reason.clone(), FailureKind::Transient);
                return Err(SlotCallError::Transport { slot, reason });
            }
        };
        let status = response.status();
        let body = match response.text().await {
            Ok(body) => body,
            Err(err) => {
                let reason = format!("读取 {url} 响应失败：{err}");
                self.record_failure(slot, reason.clone(), FailureKind::Transient);
                return Err(SlotCallError::Transport { slot, reason });
            }
        };
        if !status.is_success() {
            // summarize() 是同名的自由函数（截断错误响应体），不是本方法。
            let reason = format!("上游返回 {status}：{}", summarize(&body));
            self.record_failure(slot, reason.clone(), FailureKind::Transient);
            return Err(SlotCallError::Transport { slot, reason });
        }
        let parsed: text_protocol::ChatResponse = match serde_json::from_str(&body) {
            Ok(parsed) => parsed,
            Err(err) => {
                let reason = format!("响应不是合法 JSON：{err}");
                self.record_failure(slot, reason.clone(), FailureKind::ShapeMismatch);
                return Err(SlotCallError::Contract { slot, reason });
            }
        };
        let output = match vision_protocol::parse_output(&parsed, input) {
            Ok(output) => output,
            Err(violation) => {
                let reason = violation.fact.clone();
                self.record_failure(slot, reason.clone(), FailureKind::ShapeMismatch);
                return Err(SlotCallError::Contract { slot, reason });
            }
        };
        // §3.2：task=ground 时 boxes 必填且 bbox 有限非负。
        if let Err(violation) = output.validate(input) {
            let reason = violation.fact.clone();
            self.record_failure(slot, reason.clone(), FailureKind::ShapeMismatch);
            return Err(SlotCallError::Contract { slot, reason });
        }
        self.record_success(slot);
        Ok(VisionOutcome {
            output,
            latency_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// 真正的 HTTP 调用：只在开启 external-protocols 时存在（§19.6）。
    #[cfg(feature = "external-protocols")]
    async fn decide_over_http(
        &self,
        http: &reqwest::Client,
        input: &DecideInput,
        base_url: &str,
        api_key_env: Option<&str>,
        model_name: Option<&str>,
    ) -> Result<DecideOutcome, SlotCallError> {
        let slot = SlotKind::Decide;

        // 请求构造失败是「我们的请求不合法」，不是模型不可用：不计入槽位失败，健康状态不变。
        let request = match systemone::build_request(input, model_name) {
            Ok(request) => request,
            Err(violation) => {
                let reason = format!("请求构造失败（输入形态问题）：{}", violation.fact);
                return Err(SlotCallError::Contract { slot, reason });
            }
        };

        let url = systemone::endpoint(base_url);
        let mut builder = http.post(&url).json(&request);
        // 官方规范：带 assets 时必须声明 TypeSafe-Danger-Zone-Images。
        if request.assets.is_some() {
            builder = builder.header("TypeSafe-Danger-Zone-Images", "true");
        }
        // 密钥只从环境读，不落配置、不进日志（§18.1）。
        if let Some(env_name) = api_key_env
            && let Ok(value) = std::env::var(env_name)
        {
            builder = builder.bearer_auth(value);
        }

        let started = Instant::now();
        let response = match builder.send().await {
            Ok(response) => response,
            Err(err) => {
                let reason = format!("请求 {url} 失败：{err}");
                self.record_failure(slot, reason.clone(), FailureKind::Transient);
                return Err(SlotCallError::Transport { slot, reason });
            }
        };
        let status = response.status();
        let body = match response.text().await {
            Ok(body) => body,
            Err(err) => {
                let reason = format!("读取 {url} 响应失败：{err}");
                self.record_failure(slot, reason.clone(), FailureKind::Transient);
                return Err(SlotCallError::Transport { slot, reason });
            }
        };
        if !status.is_success() {
            let reason = format!("上游返回 {status}：{}", summarize(&body));
            self.record_failure(slot, reason.clone(), FailureKind::Transient);
            return Err(SlotCallError::Transport { slot, reason });
        }

        let parsed: systemone::SystemOneResponse = match serde_json::from_str(&body) {
            Ok(parsed) => parsed,
            Err(err) => {
                let reason = format!("响应不是合法 JSON：{err}");
                self.record_failure(slot, reason.clone(), FailureKind::ShapeMismatch);
                return Err(SlotCallError::Contract { slot, reason });
            }
        };
        let output = match systemone::parse_decide_output(&parsed, &input.questions) {
            Ok(output) => output,
            Err(violation) => {
                let reason = violation.fact.clone();
                self.record_failure(slot, reason.clone(), FailureKind::ShapeMismatch);
                return Err(SlotCallError::Contract { slot, reason });
            }
        };
        if let Err(violation) = output.validate(input) {
            let reason = violation.fact.clone();
            self.record_failure(slot, reason.clone(), FailureKind::ShapeMismatch);
            return Err(SlotCallError::Contract { slot, reason });
        }

        self.record_success(slot);
        let gate = gate_for_output(&output);
        Ok(DecideOutcome {
            output,
            gate,
            latency_ms: started.elapsed().as_millis() as u64,
            calibrated: true,
        })
    }

    /// json 适配器的 decide HTTP 调用（通用 LLM；自报概率非校准，§3.10 / §19.6）。
    #[cfg(feature = "external-protocols")]
    async fn decide_json_over_http(
        &self,
        http: &reqwest::Client,
        input: &DecideInput,
        base_url: &str,
        model: &str,
        api_key_env: Option<&str>,
    ) -> Result<DecideOutcome, SlotCallError> {
        let slot = SlotKind::Decide;
        let request = match decide_protocol::build_request(input, model) {
            Ok(request) => request,
            Err(violation) => {
                return Err(SlotCallError::Contract {
                    slot,
                    reason: format!("请求构造失败（输入形态问题）：{}", violation.fact),
                });
            }
        };
        let url = text_protocol::endpoint(base_url);
        let mut builder = http.post(&url).json(&request);
        if let Some(env_name) = api_key_env
            && let Ok(value) = std::env::var(env_name)
        {
            builder = builder.bearer_auth(value);
        }
        let started = Instant::now();
        let response = match builder.send().await {
            Ok(response) => response,
            Err(err) => {
                let reason = format!("请求 {url} 失败：{err}");
                self.record_failure(slot, reason.clone(), FailureKind::Transient);
                return Err(SlotCallError::Transport { slot, reason });
            }
        };
        let status = response.status();
        let body = match response.text().await {
            Ok(body) => body,
            Err(err) => {
                let reason = format!("读取 {url} 响应失败：{err}");
                self.record_failure(slot, reason.clone(), FailureKind::Transient);
                return Err(SlotCallError::Transport { slot, reason });
            }
        };
        if !status.is_success() {
            let reason = format!("上游返回 {status}：{}", summarize(&body));
            self.record_failure(slot, reason.clone(), FailureKind::Transient);
            return Err(SlotCallError::Transport { slot, reason });
        }
        let parsed: text_protocol::ChatResponse = match serde_json::from_str(&body) {
            Ok(parsed) => parsed,
            Err(err) => {
                let reason = format!("响应不是合法 JSON：{err}");
                self.record_failure(slot, reason.clone(), FailureKind::ShapeMismatch);
                return Err(SlotCallError::Contract { slot, reason });
            }
        };
        let output = match decide_protocol::parse_output(&parsed, input) {
            Ok(output) => output,
            Err(violation) => {
                let reason = violation.fact.clone();
                self.record_failure(slot, reason.clone(), FailureKind::ShapeMismatch);
                return Err(SlotCallError::Contract { slot, reason });
            }
        };
        if let Err(violation) = output.validate(input) {
            let reason = violation.fact.clone();
            self.record_failure(slot, reason.clone(), FailureKind::ShapeMismatch);
            return Err(SlotCallError::Contract { slot, reason });
        }
        self.record_success(slot);
        let gate = gate_for_output(&output);
        Ok(DecideOutcome {
            output,
            gate,
            latency_ms: started.elapsed().as_millis() as u64,
            calibrated: false,
        })
    }

    /// 记一次成功：首次真实调用即视为校验通过（§3.11）。
    #[cfg(feature = "external-protocols")]
    fn record_success(&self, slot: SlotKind) {
        let mut health = self.health.lock().expect("健康状态锁中毒");
        health.on_success(slot);
    }

    /// 记一次失败：形状不符直接硬禁用，其余按连续失败计数 + 冷却（§3.11）。
    #[cfg(feature = "external-protocols")]
    fn record_failure(&self, slot: SlotKind, reason: String, kind: FailureKind) {
        let mut health = self.health.lock().expect("健康状态锁中毒");
        health.on_failure(slot, reason, kind, now_ms());
    }

    /// daemon 入口只读短路（§3.11 高效）：禁用槽位不必 spawn 线程再快速失败。
    /// 不推进状态、不占 single-flight 名额——真正的准入由各调用方法内的 admit 做。
    pub fn can_call(&self, slot: SlotKind) -> bool {
        self.health.lock().expect("健康状态锁中毒").is_usable(slot)
    }

    /// 调用准入（§3.11）：冷却到期把 transient 禁用推进到 recovering；
    /// recovering 态用 single-flight 只放行一个真实探测，其余并发/连续调用拒绝。
    /// 只在 client 调用方法内部调，是唯一占位点。
    pub fn admit(&self, slot: SlotKind) -> bool {
        let mut health = self.health.lock().expect("健康状态锁中毒");
        health.maybe_recover(slot, now_ms());
        health.is_usable(slot) && health.claim_probe(slot)
    }

    /// 显式验证（§18.7 POST /capabilities/verify）：绕过 disabled 强制放行一次。
    /// 只由运维管理面调用，模型不能经 intent 触发（红线 6）。
    pub fn force_for_verify(&self, slot: SlotKind) {
        let mut health = self.health.lock().expect("健康状态锁中毒");
        health.force_usable(slot);
    }

    /// 冷却剩余毫秒（§18.7 细粒度状态）；None = 非 transient 禁用。
    pub fn cooldown_remaining_ms(&self, slot: SlotKind) -> Option<u64> {
        self.health
            .lock()
            .expect("健康状态锁中毒")
            .cooldown_remaining_ms(slot, now_ms())
    }

    /// 显式验证（§18.7）：用最小合法样本真实调用一次，绕过 disabled 准入。
    /// 只由运维管理面调用；失败按 §3.11 写回状态，vision 无字节返回 skipped。
    pub async fn verify_slot(&self, slot: SlotKind) -> VerifyOutcome {
        if !self.is_bound(slot) {
            return VerifyOutcome {
                slot,
                outcome: "skipped",
                state: self.health.lock().expect("健康状态锁中毒").status(slot).state.as_str(),
                reason: Some("槽位未绑定模型".to_owned()),
            };
        }
        if slot == SlotKind::Vision {
            return VerifyOutcome {
                slot,
                outcome: "skipped",
                state: self.health.lock().expect("健康状态锁中毒").status(slot).state.as_str(),
                reason: Some("vision 验证需要调用方携带 dataBase64 图片字节，daemon 不自行取字节（§4.0a ⑦）".to_owned()),
            };
        }
        self.force_for_verify(slot);
        let result = match slot {
            SlotKind::Decide => self
                .decide(&DecideInput {
                    state: serde_json::json!("验证样本：一段正常短文本"),
                    images: None,
                    questions: vec!["这段文本是否正常".to_owned()],
                })
                .await
                .map(|_| ()),
            SlotKind::Classify => self
                .classify(&ClassifyInput {
                    text: "验证样本：一段正常短文本".to_owned(),
                    labels: vec!["正常".to_owned(), "异常".to_owned()],
                })
                .await
                .map(|_| ()),
            SlotKind::Summarize => self
                .summarize(&SummarizeInput {
                    text: "验证样本：一段正常短文本，用于确认摘要槽位可用。".to_owned(),
                    schema: None,
                    max_tokens: Some(32),
                })
                .await
                .map(|_| ()),
            SlotKind::Rerank => self
                .rerank(&RerankInput {
                    query: "验证样本".to_owned(),
                    documents: vec!["第一条候选".to_owned(), "第二条候选".to_owned()],
                    top_n: None,
                })
                .await
                .map(|_| ()),
            SlotKind::Embedding => self
                .embedding(&EmbeddingInput {
                    texts: vec!["验证样本".to_owned()],
                })
                .await
                .map(|_| ()),
            SlotKind::Vision => unreachable!("vision 已在上面 skipped"),
        };
        let state = self
            .health
            .lock()
            .expect("健康状态锁中毒")
            .status(slot)
            .state
            .as_str();
        match result {
            Ok(()) => VerifyOutcome {
                slot,
                outcome: "verified",
                state,
                reason: None,
            },
            Err(err) => VerifyOutcome {
                slot,
                outcome: "failed",
                state,
                reason: Some(err.to_string()),
            },
        }
    }
}

/// 单调时钟基准的毫秒读数（§3.11 冷却判定）；进程内同一基准，避免系统时间回拨。
fn now_ms() -> u64 {
    static ORIGIN: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    ORIGIN
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

/// 多问题时取各问题概率的最小值作为本次结论（最不确定的那个决定结论，§7.2）。
pub fn gate_for_output(output: &DecideOutput) -> ConfidenceGate {
    let min = output
        .answers
        .values()
        .map(|answer| answer.probability)
        .fold(f64::INFINITY, f64::min);
    confidence_gate(min)
}

/// 上游响应体的摘要：只留前若干字符，避免把大 body 塞进错误信息。
#[cfg(feature = "external-protocols")]
fn summarize(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.chars().count() <= 200 {
        return trimmed.to_owned();
    }
    let head: String = trimmed.chars().take(200).collect();
    format!("{head}…")
}

/// 测试用：造一个绑定了 systemone 模型的配置。
#[cfg(test)]
fn systemone_config() -> ResolvedConfig {
    use std::collections::BTreeMap;

    use crate::config::{ModelConfig, ModelEntry, SlmConfig, SlotBinding};
    ResolvedConfig {
        models: vec![ModelEntry {
            id: "jev".to_owned(),
            config: ModelConfig {
                source: Some(ModelSource::SystemOne),
                mode: None,
                adapter: None,
                path: None,
                base_url: Some("http://127.0.0.1:8090".to_owned()),
                model: None,
                api_key_env: None,
                allow_remote: false,
                serves: vec![SlotKind::Decide],
                vision_tasks: None,
            },
        }],
        slots: BTreeMap::new(),
        paths: Default::default(),
        limits: Default::default(),
        spill: Default::default(),
        snapshot: Default::default(),
        logging: Default::default(),
        isolation: Default::default(),
        slm: SlmConfig {
            mode: None,
            probe: None,
            disable_after_failures: None,
            recovery_cooldown_secs: None,
            embedded: None,
            http: None,
        },
        bindings: vec![SlotBinding {
            slot: SlotKind::Decide,
            model_id: Some("jev".to_owned()),
            source: Some(ModelSource::SystemOne),
            mode: None,
            adapter: None,
            explicit: false,
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::slots::DecideAnswer;
    use serde_json::json;
    use std::collections::BTreeMap;

    /// §18.7：未绑定槽位验证返回 skipped，不改状态。
    #[tokio::test]
    async fn verify_unbound_slot_is_skipped() {
        let cfg = ResolvedConfig {
            models: vec![],
            slots: BTreeMap::new(),
            paths: Default::default(),
            limits: Default::default(),
            spill: Default::default(),
            snapshot: Default::default(),
            logging: Default::default(),
            isolation: Default::default(),
            slm: crate::config::SlmConfig {
                mode: None,
                probe: None,
                disable_after_failures: None,
                recovery_cooldown_secs: None,
                embedded: None,
                http: None,
            },
            bindings: vec![],
        };
        let out = SlotClient::new(cfg).verify_slot(SlotKind::Decide).await;
        assert_eq!(out.outcome, "skipped");
        assert_eq!(out.state, "declared");
        assert!(out.reason.is_some_and(|r| r.contains("未绑定")));
    }

    /// §18.7：vision 无字节返回 skipped，不构造假图（§4.0a ⑦）。
    #[tokio::test]
    async fn verify_vision_without_bytes_is_skipped() {
        let cfg = systemone_config();
        let mut cfg = cfg;
        cfg.bindings[0].slot = SlotKind::Vision;
        cfg.models[0].config.serves = vec![SlotKind::Vision];
        let out = SlotClient::new(cfg).verify_slot(SlotKind::Vision).await;
        assert_eq!(out.outcome, "skipped");
        assert!(out.reason.as_ref().is_some_and(|r| r.contains("dataBase64")), "{out:?}");
    }

    fn output(probabilities: &[(&str, f64)]) -> DecideOutput {
        DecideOutput {
            answers: probabilities
                .iter()
                .map(|(key, probability)| {
                    (
                        (*key).to_owned(),
                        DecideAnswer {
                            probability: *probability,
                            span: None,
                        },
                    )
                })
                .collect(),
        }
    }

    /// §7.2：多问题取最小概率作为整体结论。
    #[test]
    fn gate_uses_minimum_probability_across_questions() {
        assert_eq!(
            gate_for_output(&output(&[("a", 0.97), ("b", 0.70)])),
            ConfidenceGate::AdoptWithLowConfidence
        );
        assert_eq!(
            gate_for_output(&output(&[("a", 0.97), ("b", 0.92)])),
            ConfidenceGate::Adopt
        );
        assert_eq!(
            gate_for_output(&output(&[("a", 0.97), ("b", 0.10)])),
            ConfidenceGate::BothViews
        );
    }

    /// §7.2：三档边界。
    #[test]
    fn gate_boundaries_match_seven_two() {
        assert_eq!(
            gate_for_output(&output(&[("a", 0.85)])),
            ConfidenceGate::Adopt
        );
        assert_eq!(
            gate_for_output(&output(&[("a", 0.849)])),
            ConfidenceGate::AdoptWithLowConfidence
        );
        assert_eq!(
            gate_for_output(&output(&[("a", 0.60)])),
            ConfidenceGate::AdoptWithLowConfidence
        );
        assert_eq!(
            gate_for_output(&output(&[("a", 0.599)])),
            ConfidenceGate::BothViews
        );
    }

    fn classify_config(source: &str) -> crate::config::ResolvedConfig {
        crate::config::parse_config(
            &format!(
                "models:
  llm:
    source: {source}
    base_url: http://127.0.0.1:8090/v1
    model: demo
    serves: [classify]
"
            ),
            "test.yaml",
        )
        .expect("配置应当解析成功")
    }

    fn classify_input() -> ClassifyInput {
        ClassifyInput {
            text: "一段构建日志".to_owned(),
            labels: vec!["has_error".to_owned(), "is_binary".to_owned()],
        }
    }

    /// §3.8：classify 槽位未绑定模型时返回 NotBound。
    #[tokio::test]
    async fn classify_without_binding_reports_not_bound() {
        let cfg = crate::config::parse_config("", "test.yaml").unwrap();
        let client = SlotClient::new(cfg);
        match client.classify(&classify_input()).await {
            Err(SlotCallError::NotBound { slot }) => assert_eq!(slot, SlotKind::Classify),
            other => panic!("应当是 NotBound：{other:?}"),
        }
    }

    /// §3.10 准入：systemone 的 choice 映射已落，classify 不再因「受限」被拒；
    /// 默认构建只到 feature 边界（§19.6）。
    #[cfg(not(feature = "external-protocols"))]
    #[tokio::test]
    async fn classify_with_systemone_source_reports_missing_feature() {
        let client = SlotClient::new(classify_config("systemone"));
        match client.classify(&classify_input()).await {
            Err(SlotCallError::ClientUnavailable { slot, reason }) => {
                assert_eq!(slot, SlotKind::Classify);
                assert!(reason.contains("external-protocols"), "{reason}");
                assert!(!reason.contains("limited"), "{reason}");
            }
            other => panic!("应当是 ClientUnavailable：{other:?}"),
        }
    }

    /// feature 构建：systemone 的 classify 分流到 /v1/systemone，不在准入处被拒。
    #[cfg(feature = "external-protocols")]
    #[tokio::test]
    async fn classify_with_systemone_source_reaches_http() {
        let mut cfg = classify_config("systemone");
        cfg.models[0].config.base_url = Some("http://127.0.0.1:1".to_owned());
        let client = SlotClient::new(cfg);
        match client.classify(&classify_input()).await {
            Err(SlotCallError::Transport { slot, .. }) => assert_eq!(slot, SlotKind::Classify),
            other => panic!("应当走到 HTTP 发送阶段：{other:?}"),
        }
        let health = client.health();
        let classify_health = health
            .iter()
            .find(|(kind, _)| *kind == SlotKind::Classify)
            .unwrap();
        assert_eq!(classify_health.1.failure_count, 1);
    }

    /// §19.6：默认构建不含外部协议客户端，classify 走降级。
    #[cfg(not(feature = "external-protocols"))]
    #[tokio::test]
    async fn classify_without_feature_reports_client_unavailable() {
        let client = SlotClient::new(classify_config("openai"));
        match client.classify(&classify_input()).await {
            Err(SlotCallError::ClientUnavailable { slot, reason }) => {
                assert_eq!(slot, SlotKind::Classify);
                assert!(reason.contains("external-protocols"), "{reason}");
            }
            other => panic!("应当是 ClientUnavailable：{other:?}"),
        }
    }

    fn summarize_config(source: &str) -> crate::config::ResolvedConfig {
        crate::config::parse_config(
            &format!(
                "models:
  llm:
    source: {source}
    base_url: http://127.0.0.1:8090/v1
    model: demo
    serves: [summarize]
"
            ),
            "test.yaml",
        )
        .expect("配置应当解析成功")
    }

    /// §3.8：summarize 槽位未绑定模型时返回 NotBound。
    #[tokio::test]
    async fn summarize_without_binding_reports_not_bound() {
        let cfg = crate::config::parse_config("", "test.yaml").unwrap();
        let client = SlotClient::new(cfg);
        let input = SummarizeInput {
            text: "一段日志".to_owned(),
            schema: None,
            max_tokens: None,
        };
        match client.summarize(&input).await {
            Err(SlotCallError::NotBound { slot }) => assert_eq!(slot, SlotKind::Summarize),
            other => panic!("应当是 NotBound：{other:?}"),
        }
    }

    /// §3.10 准入：systemone 只做判定、不生成文本，summarize 不可用。
    #[tokio::test]
    async fn summarize_with_systemone_source_is_rejected() {
        let client = SlotClient::new(summarize_config("systemone"));
        let input = SummarizeInput {
            text: "一段日志".to_owned(),
            schema: None,
            max_tokens: None,
        };
        match client.summarize(&input).await {
            Err(SlotCallError::ClientUnavailable { slot, reason }) => {
                assert_eq!(slot, SlotKind::Summarize);
                assert!(reason.contains("unavailable"), "{reason}");
            }
            other => panic!("应当是 ClientUnavailable：{other:?}"),
        }
    }

    /// §19.6：默认构建不含外部协议客户端，summarize 走降级。
    #[cfg(not(feature = "external-protocols"))]
    #[tokio::test]
    async fn summarize_without_feature_reports_client_unavailable() {
        let client = SlotClient::new(summarize_config("openai"));
        let input = SummarizeInput {
            text: "一段日志".to_owned(),
            schema: None,
            max_tokens: None,
        };
        match client.summarize(&input).await {
            Err(SlotCallError::ClientUnavailable { slot, reason }) => {
                assert_eq!(slot, SlotKind::Summarize);
                assert!(reason.contains("external-protocols"), "{reason}");
            }
            other => panic!("应当是 ClientUnavailable：{other:?}"),
        }
    }

    fn rerank_config(source: &str) -> crate::config::ResolvedConfig {
        crate::config::parse_config(
            &format!(
                "models:
  llm:
    source: {source}
    base_url: http://127.0.0.1:8090/v1
    model: demo
    serves: [rerank]
"
            ),
            "test.yaml",
        )
        .expect("配置应当解析成功")
    }

    fn rerank_input() -> RerankInput {
        RerankInput {
            query: "超时".to_owned(),
            documents: vec!["a.rs:1:timeout".to_owned(), "b.rs:3:error".to_owned()],
            top_n: None,
        }
    }

    /// §3.8：rerank 槽位未绑定模型时返回 NotBound。
    #[tokio::test]
    async fn rerank_without_binding_reports_not_bound() {
        let cfg = crate::config::parse_config("", "test.yaml").unwrap();
        let client = SlotClient::new(cfg);
        match client.rerank(&rerank_input()).await {
            Err(SlotCallError::NotBound { slot }) => assert_eq!(slot, SlotKind::Rerank),
            other => panic!("应当是 NotBound：{other:?}"),
        }
    }

    /// §3.10 准入：systemone 无排序接口，rerank 不可用。
    #[tokio::test]
    async fn rerank_with_systemone_source_is_rejected() {
        let client = SlotClient::new(rerank_config("systemone"));
        match client.rerank(&rerank_input()).await {
            Err(SlotCallError::ClientUnavailable { slot, reason }) => {
                assert_eq!(slot, SlotKind::Rerank);
                assert!(reason.contains("unavailable"), "{reason}");
            }
            other => panic!("应当是 ClientUnavailable：{other:?}"),
        }
    }

    /// §19.6：默认构建不含外部协议客户端，rerank 走降级。
    #[cfg(not(feature = "external-protocols"))]
    #[tokio::test]
    async fn rerank_without_feature_reports_client_unavailable() {
        let client = SlotClient::new(rerank_config("openai"));
        match client.rerank(&rerank_input()).await {
            Err(SlotCallError::ClientUnavailable { slot, reason }) => {
                assert_eq!(slot, SlotKind::Rerank);
                assert!(reason.contains("external-protocols"), "{reason}");
            }
            other => panic!("应当是 ClientUnavailable：{other:?}"),
        }
    }

    fn vision_config(source: &str) -> crate::config::ResolvedConfig {
        crate::config::parse_config(
            &format!(
                "models:
  llm:
    source: {source}
    base_url: http://127.0.0.1:8090/v1
    model: demo
    path: /tmp/model
    serves: [vision]
"
            ),
            "test.yaml",
        )
        .expect("配置应当解析成功")
    }

    fn vision_input() -> VisionInput {
        VisionInput {
            image: serde_json::json!({
                "type": "image_url",
                "image_url": { "url": "data:image/png;base64,AA" }
            }),
            task: crate::slots::VisionTask::Describe,
            query: None,
        }
    }

    /// §3.8：vision 槽位未绑定模型时返回 NotBound。
    #[tokio::test]
    async fn vision_task_not_declared_is_rejected_before_http() {
        // §3.11：模型声明 vision_tasks 时，未声明的 task 在发请求前就拒绝——
        // 纯 OCR 模型被叫 describe 不该静默返回空。
        let mut cfg = vision_config("openai");
        if let Some(m) = cfg.models.first_mut() {
            m.config.vision_tasks = Some(vec!["ocr".to_owned()]);
        }
        let client = SlotClient::new(cfg);
        let mut input = vision_input();
        input.task = crate::slots::VisionTask::Describe;
        match client.vision(&input).await {
            Err(SlotCallError::ClientUnavailable { reason, .. }) => {
                assert!(reason.contains("vision_tasks"), "reason={reason}");
                assert!(reason.contains("describe") && reason.contains("ocr"));
            }
            other => panic!("应被拒绝，实际：{other:?}"),
        }
    }

    #[tokio::test]
    async fn vision_without_binding_reports_not_bound() {
        let cfg = crate::config::parse_config("", "test.yaml").unwrap();
        let client = SlotClient::new(cfg);
        match client.vision(&vision_input()).await {
            Err(SlotCallError::NotBound { slot }) => assert_eq!(slot, SlotKind::Vision),
            other => panic!("应当是 NotBound：{other:?}"),
        }
    }

    /// §3.10 准入：local 来源的 embedded 后端未实现，vision 不可用。
    #[tokio::test]
    async fn vision_with_local_source_is_rejected() {
        let client = SlotClient::new(vision_config("local"));
        match client.vision(&vision_input()).await {
            Err(SlotCallError::ClientUnavailable { slot, reason }) => {
                assert_eq!(slot, SlotKind::Vision);
                assert!(reason.contains("unspecified"), "{reason}");
            }
            other => panic!("应当是 ClientUnavailable：{other:?}"),
        }
    }

    /// §19.6：默认构建不含外部协议客户端，vision 走降级。
    #[cfg(not(feature = "external-protocols"))]
    #[tokio::test]
    async fn vision_without_feature_reports_client_unavailable() {
        let client = SlotClient::new(vision_config("systemone"));
        match client.vision(&vision_input()).await {
            Err(SlotCallError::ClientUnavailable { slot, reason }) => {
                assert_eq!(slot, SlotKind::Vision);
                assert!(reason.contains("external-protocols"), "{reason}");
            }
            other => panic!("应当是 ClientUnavailable：{other:?}"),
        }
    }

    /// 槽位未绑定模型时返回 NotBound（§3.8）。
    #[tokio::test]
    async fn decide_without_binding_reports_not_bound() {
        let mut cfg = systemone_config();
        cfg.bindings[0].model_id = None;
        let client = SlotClient::new(cfg);
        let input = DecideInput {
            state: json!("一段日志"),
            images: None,
            questions: vec!["有错吗".to_owned()],
        };
        match client.decide(&input).await {
            Err(SlotCallError::NotBound { slot }) => assert_eq!(slot, SlotKind::Decide),
            other => panic!("应当是 NotBound：{other:?}"),
        }
    }

    /// §3.10：通用 LLM + json 适配器可用（受限但可转）；默认构建只到 feature 边界。
    #[cfg(not(feature = "external-protocols"))]
    #[tokio::test]
    async fn decide_with_openai_json_adapter_reports_missing_feature() {
        let mut cfg = systemone_config();
        cfg.bindings[0].source = Some(ModelSource::Openai);
        cfg.bindings[0].adapter = Some(Adapter::Json);
        let client = SlotClient::new(cfg);
        let input = DecideInput {
            state: json!("一段日志"),
            images: None,
            questions: vec!["有错吗".to_owned()],
        };
        match client.decide(&input).await {
            Err(SlotCallError::ClientUnavailable { slot, reason }) => {
                assert_eq!(slot, SlotKind::Decide);
                assert!(reason.contains("external-protocols"), "{reason}");
            }
            other => panic!("应当是 ClientUnavailable：{other:?}"),
        }
    }

    /// §3.10：不支持的 adapter 组合 fail loud，并给可行动下一步。
    #[tokio::test]
    async fn decide_with_unsupported_adapter_combo_is_rejected() {
        let mut cfg = systemone_config();
        cfg.bindings[0].source = Some(ModelSource::Openai);
        cfg.bindings[0].adapter = Some(Adapter::Native);
        let client = SlotClient::new(cfg);
        let input = DecideInput {
            state: json!("一段日志"),
            images: None,
            questions: vec!["有错吗".to_owned()],
        };
        match client.decide(&input).await {
            Err(SlotCallError::ClientUnavailable { slot, reason }) => {
                assert_eq!(slot, SlotKind::Decide);
                assert!(reason.contains("native"), "{reason}");
                assert!(reason.contains("json"), "{reason}");
            }
            other => panic!("应当是 ClientUnavailable：{other:?}"),
        }
    }

    /// 默认构建不含外部协议客户端：decide 返回 ClientUnavailable（§19.6）。
    #[cfg(not(feature = "external-protocols"))]
    #[tokio::test]
    async fn decide_without_feature_reports_client_unavailable() {
        let client = SlotClient::new(systemone_config());
        let input = DecideInput {
            state: json!("一段日志"),
            images: None,
            questions: vec!["有错吗".to_owned()],
        };
        match client.decide(&input).await {
            Err(SlotCallError::ClientUnavailable { slot, reason }) => {
                assert_eq!(slot, SlotKind::Decide);
                assert!(reason.contains("external-protocols"), "{reason}");
            }
            other => panic!("应当是 ClientUnavailable：{other:?}"),
        }
    }

    /// 开启 feature 时也不该在真实网络前失败——这里只验证编排能走到发送阶段之前的错误分支。
    #[cfg(feature = "external-protocols")]
    #[tokio::test]
    async fn decide_over_http_reports_transport_error_for_dead_endpoint() {
        let mut cfg = systemone_config();
        // 指向本机必然连不通的端口（不发真实请求到模型服务）。
        cfg.models[0].config.base_url = Some("http://127.0.0.1:1".to_owned());
        let client = SlotClient::new(cfg);
        let input = DecideInput {
            state: json!("一段日志"),
            images: None,
            questions: vec!["有错吗".to_owned()],
        };
        match client.decide(&input).await {
            Err(SlotCallError::Transport { slot, .. }) => assert_eq!(slot, SlotKind::Decide),
            other => panic!("应当是 Transport：{other:?}"),
        }
        // 传输失败计入连续失败计数（§3.11）。
        let health = client.health();
        let decide_health = health
            .iter()
            .find(|(kind, _)| *kind == SlotKind::Decide)
            .unwrap();
        assert_eq!(decide_health.1.failure_count, 1);
    }
}
