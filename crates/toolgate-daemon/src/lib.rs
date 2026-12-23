//! toolgate daemon：常驻进程外的感知治理层（§0–§2、§18.2 三形态之主路径）。
//!
//! 传输层手写极简 HTTP/1.1（禁止层不含 Web 框架，故不引入 axum/hyper）：在 Unix
//! socket 上监听，暴露两个**非 MCP** 接缝——读侧 POST /govern、写侧 POST /pre、
//! 以及 GET /health。薄适配器（独立仓，一期 pi/dsh）把宿主内置工具的
//! 输入输出搬运到这里，再搬回宿主上下文。核心仓零框架依赖由本 crate 承接。

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Instant;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

use toolgate_core::govern::{GovernRequest, GovernResponse, LocalSlots, govern_with_policy};

mod delegate;
mod local_slots;
#[cfg(feature = "vision-native")]
pub mod native_ocr;

use delegate::HttpDelegate;
use toolgate_core::capability::SlotBlocker;
use toolgate_core::config::{IsolationConfig, default_config_path, load_config};
use toolgate_core::precheck::{PreRequest, pre};
use toolgate_core::slm::SlotClient;
use toolgate_core::slots::SlotKind;
use toolgate_core::spill::SpillStore;

/// 服务端共享状态：快照/落盘存储、工作目录与只读聚合计数。
struct ServerCtx {
    spill: SpillStore,
    cwd: PathBuf,
    /// 隔离策略（§8 / 附录 D）：启动时按配置注入，govern 入口按它算输出硬顶。
    isolation: IsolationConfig,
    /// 本地 SLM 槽位后端（§3.8 降级链第一档）；None 时降级反向委派 / L0。
    local: Option<Arc<dyn LocalSlots>>,
    /// 具体后端（§18.7）：GET /capabilities 从同一份 SlotClient 读六槽位原因，不另算判定。
    local_backend: Option<Arc<local_slots::LocalSlotBackend>>,
    stats: Stats,
}

/// token 折算口径（§18.7）：4 B/token 估算，不是真实 tokenizer 计数。
const BYTES_PER_TOKEN: u64 = 4;
/// P95 延迟的有界样本上限（§18.7）：最近 1024 次，内存态可丢弃。
const LATENCY_SAMPLE_LIMIT: usize = 1024;

fn est_tokens(bytes: usize) -> u64 {
    (bytes as u64) / BYTES_PER_TOKEN
}

/// 最近样本的第 95 百分位；空样本返回 0。索引取 ceil(n*0.95)-1。
fn p95_latency(samples: &VecDeque<u64>) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    let mut sorted: Vec<u64> = samples.iter().copied().collect();
    sorted.sort_unstable();
    let idx = (sorted.len() * 95).div_ceil(100) - 1;
    sorted[idx.min(sorted.len() - 1)]
}

/// 只读聚合计数（§18.7）：进程内存态、可随时丢弃，不参与治理决策、无会话状态。
#[derive(Default)]
struct Stats {
    inner: Mutex<StatsInner>,
}

#[derive(Default)]
struct StatsInner {
    requests: u64,
    bytes_in: u64,
    bytes_out: u64,
    latency_ms: u64,
    latency_samples: VecDeque<u64>,
    by_shape: BTreeMap<String, ShapeCounts>,
    slots: BTreeMap<String, SlotCounts>,
    degradations: BTreeMap<String, u64>,
}

#[derive(Default, Clone, Copy)]
struct ShapeCounts {
    requests: u64,
    bytes_in: u64,
    bytes_out: u64,
    est_tokens_in: u64,
    est_tokens_out: u64,
    latency_ms: u64,
}

#[derive(Default, Clone, Copy)]
struct SlotCounts {
    local: u64,
    delegated: u64,
    unavailable: u64,
}

impl Stats {
    /// 记录一次 /govern：聚合计数 + 追加一行结构化日志（日志失败不阻断请求）。
    fn record_govern(
        &self,
        bytes_in: usize,
        bytes_out: usize,
        latency_ms: u64,
        resp: &GovernResponse,
    ) {
        let shape = resp
            .structured_content
            .get("shape")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_owned();
        let mut degraded: Vec<String> = Vec::new();
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.requests += 1;
            inner.bytes_in += bytes_in as u64;
            inner.bytes_out += bytes_out as u64;
            inner.latency_ms += latency_ms;
            inner.latency_samples.push_back(latency_ms);
            while inner.latency_samples.len() > LATENCY_SAMPLE_LIMIT {
                inner.latency_samples.pop_front();
            }

            let counts = inner.by_shape.entry(shape.clone()).or_default();
            counts.requests += 1;
            counts.bytes_in += bytes_in as u64;
            counts.bytes_out += bytes_out as u64;
            counts.est_tokens_in += est_tokens(bytes_in);
            counts.est_tokens_out += est_tokens(bytes_out);
            counts.latency_ms += latency_ms;

            if let Some(status) = resp.meta.get("slmStatus").and_then(|v| v.as_object()) {
                for (slot, state) in status {
                    let counts = inner.slots.entry(slot.clone()).or_default();
                    match state.as_str() {
                        Some("local") => counts.local += 1,
                        Some("delegated") => counts.delegated += 1,
                        Some("unavailable") => counts.unavailable += 1,
                        _ => {}
                    }
                }
            }

            // 降级按 notice code 与槽位聚合（§18.7）：notice 是「治理做过的妥协」唯一事实源。
            if let Some(notices) = resp
                .structured_content
                .get("notices")
                .and_then(|v| v.as_array())
            {
                for notice in notices {
                    let code = notice
                        .get("code")
                        .and_then(|v| v.as_str())
                        .unwrap_or("UNKNOWN");
                    let slot = notice
                        .get("params")
                        .and_then(|p| p.get("slot"))
                        .and_then(|v| v.as_str());
                    let key = match slot {
                        Some(s) => format!("{code}:{s}"),
                        None => code.to_owned(),
                    };
                    *inner.degradations.entry(key.clone()).or_default() += 1;
                    degraded.push(key);
                }
            }
        }
        tracing::info!(
            "[toolgate-daemon] govern {}",
            serde_json::json!({
                "shape": shape,
                "bytesIn": bytes_in,
                "bytesOut": bytes_out,
                "estTokensIn": est_tokens(bytes_in),
                "estTokensOut": est_tokens(bytes_out),
                "latencyMs": latency_ms,
                "slots": resp.meta.get("slmStatus").cloned().unwrap_or(serde_json::Value::Null),
                "degraded": degraded,
            })
        );
    }

    fn snapshot(&self) -> serde_json::Value {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut by_shape = serde_json::Map::new();
        for (shape, c) in &inner.by_shape {
            by_shape.insert(
                shape.clone(),
                serde_json::json!({
                    "requests": c.requests,
                    "bytesIn": c.bytes_in,
                    "bytesOut": c.bytes_out,
                    "estTokensIn": c.est_tokens_in,
                    "estTokensOut": c.est_tokens_out,
                    "estSavedTokens": c.est_tokens_in as i64 - c.est_tokens_out as i64,
                    "latencyMs": c.latency_ms,
                }),
            );
        }
        let mut slots = serde_json::Map::new();
        for (slot, c) in &inner.slots {
            slots.insert(
                slot.clone(),
                serde_json::json!({
                    "local": c.local,
                    "delegated": c.delegated,
                    "unavailable": c.unavailable,
                }),
            );
        }
        let avg = inner.latency_ms.checked_div(inner.requests).unwrap_or(0);
        let est_tokens_in = inner.bytes_in / BYTES_PER_TOKEN;
        let est_tokens_out = inner.bytes_out / BYTES_PER_TOKEN;
        serde_json::json!({
            "ok": true,
            "totals": {
                "requests": inner.requests,
                "bytesIn": inner.bytes_in,
                "bytesOut": inner.bytes_out,
                "estTokensIn": est_tokens_in,
                "estTokensOut": est_tokens_out,
                "estSavedTokens": est_tokens_in as i64 - est_tokens_out as i64,
                "latencyMs": inner.latency_ms,
                "avgLatencyMs": avg,
                "p95LatencyMs": p95_latency(&inner.latency_samples),
            },
            "byShape": by_shape,
            "slots": slots,
            "degradations": inner.degradations,
        })
    }
}

/// 构建本地 SLM 槽位后端（§3.8）。配置缺失或构建未编入 HTTP 客户端时返回 None，
/// 让 govern 自动降级到反向委派 / L0。
fn build_local_slots() -> Option<Arc<local_slots::LocalSlotBackend>> {
    let path = default_config_path();
    match load_config(&path) {
        Ok(Some(cfg)) => {
            let client = Arc::new(SlotClient::new(cfg));
            local_slots::LocalSlotBackend::new(client).map(|backend| {
                // 冷启可能 20s 级：后台预热 summarize（仅暖连通/权重，不送大样本——见 ADR 0009 P2），不阻塞 daemon 开始监听。
                backend.prewarm();
                Arc::new(backend)
            })
        }
        _ => None,
    }
}

/// 加载隔离策略（§8 / 附录 D）：配置文件缺失或解析失败时退回内置默认（保守可运行）。
fn load_isolation() -> IsolationConfig {
    match load_config(&default_config_path()) {
        Ok(Some(cfg)) => cfg.isolation,
        _ => IsolationConfig::default(),
    }
}

/// 启动 daemon，监听 Unix socket 直至进程被终止。
pub async fn serve(socket_path: impl AsRef<Path>) -> anyhow::Result<()> {
    let socket_path = socket_path.as_ref().to_path_buf();
    // 清理陈旧 socket，避免重新绑定时 EADDRINUSE。
    if socket_path.exists() {
        let _ = std::fs::remove_file(&socket_path);
    }
    if let Some(parent) = socket_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let listener = UnixListener::bind(&socket_path)?;

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let spill = SpillStore::with_default_dir()?;
    let local_backend = build_local_slots();
    let local = local_backend.clone().map(|b| b as Arc<dyn LocalSlots>);
    let isolation = load_isolation();
    let ctx = Arc::new(ServerCtx {
        spill,
        cwd,
        isolation,
        local,
        local_backend,
        stats: Stats::default(),
    });

    loop {
        match listener.accept().await {
            Ok((stream, _addr)) => {
                let ctx = Arc::clone(&ctx);
                tokio::spawn(async move {
                    if let Err(err) = handle_conn(stream, ctx).await {
                        tracing::error!("[toolgate-daemon] 连接处理失败：{err}");
                    }
                });
            }
            Err(err) => {
                tracing::error!("[toolgate-daemon] accept 失败：{err}");
            }
        }
    }
}

async fn handle_conn(mut stream: UnixStream, ctx: Arc<ServerCtx>) -> anyhow::Result<()> {
    let (method, path, body) = read_request(&mut stream).await?;

    let (status, payload) = route(&method, &path, &body, &ctx);

    write_response(&mut stream, status, &payload).await?;
    Ok(())
}

fn route(method: &str, path: &str, body: &[u8], ctx: &ServerCtx) -> (u16, serde_json::Value) {
    if method == "GET" && (path == "/health" || path == "/") {
        return (
            200,
            serde_json::json!({ "ok": true, "service": "toolgate-daemon" }),
        );
    }
    if method == "GET" && path == "/stats" {
        return (200, ctx.stats.snapshot());
    }
    if method == "GET" && path == "/capabilities" {
        return (200, capabilities_snapshot(ctx));
    }
    if method == "POST" && path == "/capabilities/verify" {
        let req = serde_json::from_slice::<VerifyRequest>(body)
            .unwrap_or(VerifyRequest { slots: Vec::new() });
        let slots = parse_verify_slots(&req.slots);
        let results = match ctx.local_backend.as_deref() {
            Some(backend) => backend.verify(&slots),
            None => slots
                .iter()
                .map(|slot| {
                    serde_json::json!({
                        "slot": slot.as_str(),
                        "outcome": "skipped",
                        "state": "declared",
                        "reason": "未配置本地槽位客户端，无法执行验证",
                    })
                })
                .collect(),
        };
        return (200, serde_json::json!({ "ok": true, "results": results }));
    }
    if method != "POST" {
        return (
            405,
            serde_json::json!({ "error": { "code": "METHOD_NOT_ALLOWED", "message": "仅支持 POST /govern、POST /pre、POST /capabilities/verify 与 GET /stats、GET /capabilities" } }),
        );
    }
    match path {
        "/govern" => match serde_json::from_slice::<GovernRequest>(body) {
            Ok(req) => {
                let started = Instant::now();
                let resp = govern_with_policy(
                    &req,
                    &ctx.spill,
                    ctx.local.as_deref(),
                    Some(&HttpDelegate),
                    &ctx.isolation,
                );
                let payload =
                    serde_json::to_value(&resp).unwrap_or_else(|e| bad_req(&e.to_string()));
                let out_bytes = serde_json::to_vec(&payload).map(|v| v.len()).unwrap_or(0);
                ctx.stats.record_govern(
                    body.len(),
                    out_bytes,
                    started.elapsed().as_millis() as u64,
                    &resp,
                );
                (200, payload)
            }
            Err(e) => (400, bad_req(&format!("govern 请求解析失败：{e}"))),
        },
        "/pre" => match serde_json::from_slice::<PreRequest>(body) {
            Ok(req) => {
                let resp = pre(&req, &ctx.spill, &ctx.cwd);
                (
                    200,
                    serde_json::to_value(resp).unwrap_or_else(|e| bad_req(&e.to_string())),
                )
            }
            Err(e) => (400, bad_req(&format!("pre 请求解析失败：{e}"))),
        },
        _ => (
            404,
            serde_json::json!({ "error": { "code": "NOT_FOUND", "message": format!("未知路径：{path}") } }),
        ),
    }
}

/// §18.7：把槽位明细分成 available / missing，六槽位必齐。
/// 纯函数便于单测；daemon 侧只读一次 SlotClient，不在插件侧重算。
fn partition_capabilities(details: Vec<serde_json::Value>) -> serde_json::Value {
    let mut available = Vec::new();
    let mut missing = Vec::new();
    for detail in details {
        if detail.get("status").and_then(|v| v.as_str()) == Some("ready") {
            available.push(
                detail
                    .get("slot")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
            );
        } else {
            missing.push(detail);
        }
    }
    serde_json::json!({
        "ok": true,
        "configReload": "restart-required",
        "available": available,
        "missing": missing,
    })
}

/// §18.7 显式验证请求：slots 省略 / 空 = 六个已绑定槽位全验。
#[derive(serde::Deserialize)]
struct VerifyRequest {
    #[serde(default)]
    slots: Vec<String>,
}

/// 把 slots 字符串映射为 SlotKind；未知名字忽略（返回里不出现），不报错。
fn parse_verify_slots(names: &[String]) -> Vec<SlotKind> {
    SlotKind::ALL
        .iter()
        .filter(|slot| names.is_empty() || names.iter().any(|n| n == slot.as_str()))
        .copied()
        .collect()
}

/// §18.7：只读能力诊断。无本地槽位客户端时六槽位全 missing，
/// 原因与下一步仍取 SlotBlocker，不以「没配置」冒充就绪。
fn capabilities_snapshot(ctx: &ServerCtx) -> serde_json::Value {
    let details = match ctx.local_backend.as_deref() {
        Some(backend) => backend.slot_details(),
        None => SlotKind::ALL
            .iter()
            .map(|slot| {
                serde_json::json!({
                    "slot": slot.as_str(),
                    "status": "unavailable",
                    "reason": SlotBlocker::Unbound.as_str(),
                    "nextSteps": SlotBlocker::Unbound.next_steps(),
                })
            })
            .collect(),
    };
    partition_capabilities(details)
}

fn bad_req(msg: &str) -> serde_json::Value {
    serde_json::json!({ "error": { "code": "BAD_REQUEST", "message": msg } })
}

/// 读一个 HTTP 请求：解析起始行 + Content-Length，读满 body。
async fn read_request(stream: &mut UnixStream) -> anyhow::Result<(String, String, Vec<u8>)> {
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 8192];
    loop {
        if let Some(header_end) = find_header_end(&buf) {
            let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
            let mut lines = head.lines();
            let request_line = lines.next().unwrap_or("");
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or("").to_owned();
            let path = parts.next().unwrap_or("/").to_owned();
            let content_length = parse_content_length(&head);
            let body_start = header_end + 4;
            while buf.len() < body_start + content_length {
                let n = stream.read(&mut tmp).await?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            let body = buf[body_start..].to_vec();
            return Ok((method, path, body));
        }
        if buf.len() > 64 * 1024 * 1024 {
            anyhow::bail!("请求头过大");
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            anyhow::bail!("连接在请求头读全前关闭");
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_content_length(head: &str) -> usize {
    for line in head.lines() {
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("content-length:")
            && let Ok(v) = rest.trim().parse::<usize>()
        {
            return v;
        }
    }
    0
}

async fn write_response(
    stream: &mut UnixStream,
    status: u16,
    payload: &serde_json::Value,
) -> anyhow::Result<()> {
    let body = serde_json::to_vec(payload)?;
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "OK",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&body).await?;
    stream.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn est_tokens_uses_four_bytes_per_token() {
        assert_eq!(est_tokens(0), 0);
        assert_eq!(est_tokens(3), 0);
        assert_eq!(est_tokens(4), 1);
        assert_eq!(est_tokens(9), 2);
    }

    #[test]
    fn p95_of_empty_samples_is_zero() {
        assert_eq!(p95_latency(&VecDeque::new()), 0);
    }

    #[test]
    fn p95_picks_nearest_rank_at_95_percent() {
        let samples: VecDeque<u64> = (1..=100).collect();
        assert_eq!(p95_latency(&samples), 95);
    }

    #[test]
    fn capabilities_partition_keeps_reason_and_next_steps() {
        let v = partition_capabilities(vec![
            serde_json::json!({ "slot": "decide", "status": "ready" }),
            serde_json::json!({
                "slot": "rerank",
                "status": "unavailable",
                "reason": "unbound",
                "nextSteps": ["绑定模型"],
            }),
        ]);
        assert_eq!(v["configReload"], "restart-required");
        assert_eq!(v["available"], serde_json::json!(["decide"]));
        assert_eq!(v["missing"][0]["slot"], "rerank");
        assert_eq!(v["missing"][0]["reason"], "unbound");
        assert_eq!(v["missing"][0]["nextSteps"][0], "绑定模型");
    }

    #[test]
    fn capabilities_degraded_counts_as_missing() {
        let v = partition_capabilities(vec![serde_json::json!({
            "slot": "summarize",
            "status": "degraded",
            "reason": "disabled",
            "nextSteps": ["检查模型后端"],
        })]);
        assert!(v["available"].as_array().unwrap().is_empty());
        assert_eq!(v["missing"][0]["status"], "degraded");
    }

    #[test]
    fn p95_uses_only_the_bounded_recent_window() {
        // 1024 个小值 + 2 个极端值 → 旧值被挤出，极端值只占 2/1024，P95 仍落在小值区。
        let mut samples: VecDeque<u64> = (0..LATENCY_SAMPLE_LIMIT).map(|_| 5).collect();
        samples.push_back(10);
        samples.push_back(900_000);
        while samples.len() > LATENCY_SAMPLE_LIMIT {
            samples.pop_front();
        }
        assert_eq!(samples.len(), LATENCY_SAMPLE_LIMIT);
        assert_eq!(p95_latency(&samples), 5);
    }
}
