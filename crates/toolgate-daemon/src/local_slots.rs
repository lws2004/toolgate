//! 本地 SLM 槽位后端（§3.8 降级链第一档）：把同步 LocalSlots 回调桥接到异步 SlotClient。
//!
//! daemon 的 route 在 tokio 任务内同步执行，不能在 runtime 内直接 block_on（会 panic）。
//! 故持一份专属 Runtime，方法在独立 OS 线程上 block_on 该 Runtime 的 future。

use std::cmp::Ordering;
use std::future::Future;
use std::sync::Arc;

use serde_json::{Value, json};
use toolgate_core::capability::SlotBlocker;
use toolgate_core::govern::LocalSlots;
use toolgate_core::slm::SlotClient;
use toolgate_core::slots::{
    ClassifyInput, DecideInput, EmbeddingInput, RerankInput, RerankResult, SlotKind,
    SummarizeInput, VisionInput, VisionTask,
};

/// 上游 /v1/rerank 单请求文档上限（jina 服务 --rerank-max-documents 实测 1000）。
const RERANK_BATCH_DOCUMENTS: usize = 1000;
/// embedding 契约单请求文本上限（slots.rs validate 约束 1..=32）。
const EMBEDDING_BATCH: usize = 32;

/// 本地 OCR 引擎（§19.6 可选层 `vision-native`，默认关闭）。
/// 引擎只做检测 + 识别；切块 / 复核 / 降级由 `toolgate_core::media::ocr` 编排。
#[cfg(feature = "vision-native")]
mod native_ocr {
    use std::sync::Mutex;

    use rusto::DetectTextBuilderExt;
    use toolgate_core::media::ocr::{OcrEngine, OcrLine};

    pub struct RustoEngine {
        inner: Mutex<rusto::RustO>,
    }

    impl RustoEngine {
        /// 初始化引擎；模型缺失时按 `parse_config_with_auto_download` 自动下载。
        /// 失败返回 None（调用方降级到 HTTP VLM，§3.8）。
        pub fn new() -> Option<Self> {
            rusto::init();
            let cfg = rusto::download::parse_config_with_auto_download(
                r#"{"model":"ppocrv6-tiny"}"#,
            )
            .ok()?;
            let engine = rusto::RustO::initialize(cfg).ok()?;
            Some(Self {
                inner: Mutex::new(engine),
            })
        }
    }

    impl OcrEngine for RustoEngine {
        fn recognize(&self, bytes: &[u8]) -> Option<Vec<OcrLine>> {
            let mut guard = self.inner.lock().ok()?;
            let result = guard
                .detect_text_builder(rusto::ImageSource::Bytes(bytes.to_vec()))
                .run()
                .ok()?;
            match result {
                rusto::DetectTextResult::Structured(lines) => Some(
                    lines
                        .into_iter()
                        .map(|l| {
                            let xs: Vec<f32> = l.box_points.iter().map(|p| p.0).collect();
                            let ys: Vec<f32> = l.box_points.iter().map(|p| p.1).collect();
                            let x0 = xs.iter().copied().fold(f32::MAX, f32::min);
                            let x1 = xs.iter().copied().fold(f32::MIN, f32::max);
                            let y0 = ys.iter().copied().fold(f32::MAX, f32::min);
                            let y1 = ys.iter().copied().fold(f32::MIN, f32::max);
                            OcrLine {
                                text: l.text,
                                score: l.score,
                                bbox: [x0, y0, x1 - x0, y1 - y0],
                            }
                        })
                        .collect(),
                ),
                _ => None,
            }
        }
    }
}

/// 表格结构 worker 的代理（§19.6 可选层 `vision-native-table`，方案：子进程 worker）。
///
/// 主 daemon **不含** oar-ocr / ONNX Runtime，默认构建仍是纯 Rust 单二进制（§19.3）；
/// worker 是独立二进制，ORT 的 native 崩溃只死子进程，daemon 存活并降级（§18.1）。
/// 首次用到时按需 spawn，缺失则尝试下载（只付一次），任何失败都返回 None 降级。
#[cfg(feature = "vision-native-table")]
mod native_table {
    use std::io::{BufRead, BufReader, Write};
    use std::path::PathBuf;
    use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
    use std::sync::Mutex;

    use base64::Engine as _;
    use serde_json::{Value, json};
    use toolgate_core::media::ocr::TableEngine;

    pub struct WorkerTableEngine {
        _child: Mutex<Child>,
        stdin: Mutex<ChildStdin>,
        stdout: Mutex<BufReader<ChildStdout>>,
    }

    impl WorkerTableEngine {
        /// 按需 spawn worker；二进制缺失且下载失败时返回 None（调用方降级）。
        pub fn new() -> Option<Self> {
            let path = ensure_worker()?;
            let mut child = Command::new(path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .ok()?;
            let stdin = child.stdin.take()?;
            let stdout = BufReader::new(child.stdout.take()?);
            Some(Self {
                _child: Mutex::new(child),
                stdin: Mutex::new(stdin),
                stdout: Mutex::new(stdout),
            })
        }
    }

    impl TableEngine for WorkerTableEngine {
        fn recognize_structure(&self, bytes: &[u8]) -> Option<String> {
            let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
            let line = json!({ "image": b64 }).to_string();
            {
                let mut sin = self.stdin.lock().ok()?;
                writeln!(sin, "{line}").ok()?;
                sin.flush().ok()?;
            }
            let mut out = String::new();
            {
                let mut sout = self.stdout.lock().ok()?;
                sout.read_line(&mut out).ok()?;
            }
            let v: Value = serde_json::from_str(&out).ok()?;
            if v.get("ok").and_then(Value::as_bool) == Some(true) {
                v.get("markdown").and_then(Value::as_str).map(str::to_owned)
            } else {
                None
            }
        }
    }

    /// worker 二进制路径：`~/.toolgate/bin/toolgate-table`。
    fn worker_path() -> Option<PathBuf> {
        let home = std::env::var_os("HOME")?;
        Some(PathBuf::from(home).join(".toolgate/bin/toolgate-table"))
    }

    /// 确保 worker 存在：已装直接用；缺失时尝试下载（失败返回 None 降级）。
    fn ensure_worker() -> Option<PathBuf> {
        let path = worker_path()?;
        if path.is_file() {
            return Some(path);
        }
        download_worker(&path).then_some(path)
    }

    /// 下载 worker（用户只付一次）；开发阶段无 release 时返回 false。
    fn download_worker(dest: &std::path::Path) -> bool {
        let Some(url) = worker_download_url() else {
            return false;
        };
        let Some(dir) = dest.parent() else {
            return false;
        };
        if std::fs::create_dir_all(dir).is_err() {
            return false;
        }
        let ok = Command::new("curl")
            .args(["-fsSL", "--max-time", "120", "-o"])
            .arg(dest)
            .arg(&url)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            let _ = std::fs::remove_file(dest);
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(dest) {
                let mut perm = meta.permissions();
                perm.set_mode(0o755);
                let _ = std::fs::set_permissions(dest, perm);
            }
        }
        true
    }

    /// release 下载地址；`TOOLGATE_TABLE_WORKER_URL` 可覆盖（测试 / 私有分发）。
    fn worker_download_url() -> Option<String> {
        if let Ok(u) = std::env::var("TOOLGATE_TABLE_WORKER_URL")
            && !u.trim().is_empty()
        {
            return Some(u);
        }
        let version = env!("CARGO_PKG_VERSION");
        let target = format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS);
        Some(format!(
            "https://github.com/lws2004/toolgate/releases/download/v{version}/toolgate-table-{target}"
        ))
    }
}

/// 本地槽位后端：持 SlotClient 与专属 Runtime。
pub struct LocalSlotBackend {
    client: Arc<SlotClient>,
    rt: Arc<tokio::runtime::Runtime>,
    /// 懒加载的本地 OCR 引擎（§19.6 可选层）：首次 vision 调用才初始化，
    /// 不阻塞 daemon 启动；None 表示不可用，降级到 HTTP VLM。
    #[cfg(feature = "vision-native")]
    ocr: Arc<std::sync::OnceLock<Option<Arc<native_ocr::RustoEngine>>>>,
    /// 懒加载的表格结构引擎（§19.6 可选层）：首次遇到像表格的文本才初始化。
    #[cfg(feature = "vision-native-table")]
    table: Arc<std::sync::OnceLock<Option<Arc<native_table::WorkerTableEngine>>>>,
}

impl LocalSlotBackend {
    pub fn new(client: Arc<SlotClient>) -> Option<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .ok()?;
        Some(Self {
            client,
            rt: Arc::new(rt),
            #[cfg(feature = "vision-native")]
            ocr: Arc::new(std::sync::OnceLock::new()),
            #[cfg(feature = "vision-native-table")]
            table: Arc::new(std::sync::OnceLock::new()),
        })
    }

    /// 预热 summarize 模型：冷启可能 20s 级，daemon 启动后后台调用一次。
    /// 只送极短样本暖「连通 + 权重加载」；不送大样本——实测大样本会占用 GPU、
    /// 与紧随其后的首个真实大请求串行竞争，反而抬高冷启（ADR 0009 P2 实测证伪）。
    pub fn prewarm(&self) {
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.rt);
        std::thread::spawn(move || {
            let input = SummarizeInput {
                text: "预热".to_owned(),
                schema: None,
                max_tokens: Some(8),
            };
            let _ = rt.block_on(async move { client.summarize(&input).await.ok() });
        });
    }

    /// 在独立线程上 block_on 给定 future，规避「runtime 内 block_on」panic。
    /// 返回值再摊平一层 Option（future 内已 .ok() 成 Option）。
    fn run<F, T>(&self, fut: F) -> Option<T>
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let rt = Arc::clone(&self.rt);
        std::thread::spawn(move || rt.block_on(fut)).join().ok()
    }
}

impl LocalSlotBackend {
    /// HTTP VLM 槽位（如 PaddleOCR-VL）转录：表格场景的高精度档（§4.0a ⑧）。
    fn http_vlm_text(&self, image: &Value, task: VisionTask, strict_table: bool) -> Option<String> {
        // native OCR 在本地引擎跑（不经 client，无冷却意义）；只有 HTTP VLM 档需查槽位准入。
        if !self.client.can_call(SlotKind::Vision) {
            return None;
        }
        // 字符画表格需要特化指令：VLM 默认会丢列/合并列（实测 4 列变 3 列）。
        let query = strict_table.then(|| {
            "这是一张用 | 和 - 画出的表格：请原样保留每一行的 | 分隔符与单元格内容，不要合并列、不要丢弃空单元格。".to_owned()
        });
        let input = VisionInput {
            image: image.clone(),
            task,
            query,
        };
        let client = Arc::clone(&self.client);
        let r = self.run(async move { client.vision(&input).await });
        match &r {
            Some(Ok(_)) => {}
            Some(Err(e)) => tracing::warn!("http_vlm_text failed: {e:?}"),
            None => tracing::warn!("http_vlm_text: run() returned None"),
        }
        r.and_then(|res| res.ok())
            .and_then(|outcome| outcome.output.text)
            .filter(|t| !t.trim().is_empty())
    }
}

impl LocalSlots for LocalSlotBackend {
    fn summarize(&self, text: &str) -> Option<String> {
        // §3.11 高效：禁用槽位直接短路，不 spawn 线程再快速失败。
        if !self.client.can_call(SlotKind::Summarize) {
            return None;
        }
        let input = SummarizeInput {
            text: text.to_owned(),
            schema: None,
            max_tokens: Some(512),
        };
        let client = Arc::clone(&self.client);
        self.run(async move { client.summarize(&input).await.ok() })
            .flatten()
            .and_then(|outcome| outcome.output.text)
    }

    fn classify_shape(&self, text: &str) -> Option<String> {
        if !self.client.can_call(SlotKind::Classify) {
            return None;
        }
        let sample: String = text.chars().take(2000).collect();
        let input = ClassifyInput {
            text: sample,
            labels: vec![
                "long_text".to_owned(),
                "listing".to_owned(),
                "error".to_owned(),
                "pass_through".to_owned(),
            ],
        };
        let client = Arc::clone(&self.client);
        let scores = self
            .run(async move { client.classify(&input).await.ok() })
            .flatten()?
            .output
            .scores;
        let (label, score) = scores
            .iter()
            .max_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))?;
        if *score >= 0.5 {
            Some(label.clone())
        } else {
            None
        }
    }

    fn rerank(&self, query: &str, text: &str, limit: usize) -> Option<String> {
        if !self.client.can_call(SlotKind::Rerank) {
            return None;
        }
        let documents: Vec<String> = text.lines().map(str::to_owned).collect();
        if documents.is_empty() {
            return None;
        }
        // §18.7：用请求携带的自然语言 query 打分；空串退回 core 的默认意图串。
        let query_owned = if query.trim().is_empty() {
            toolgate_core::govern::DEFAULT_RERANK_QUERY.to_owned()
        } else {
            query.to_owned()
        };
        // §6.4 输入有界：按上游单请求文档上限分片，逐批取回分数后全局合并排序。
        let mut batches: Vec<(usize, Vec<RerankResult>)> = Vec::new();
        for (offset, chunk) in documents.chunks(RERANK_BATCH_DOCUMENTS).enumerate() {
            let input = RerankInput {
                query: query_owned.clone(),
                documents: chunk.to_vec(),
                top_n: None,
            };
            let client = Arc::clone(&self.client);
            let out = self
                .run(async move { client.rerank(&input).await.ok() })
                .flatten()?;
            batches.push((offset * RERANK_BATCH_DOCUMENTS, out.output.results));
        }
        let ranked = merge_ranked(&batches, limit);
        let mut picked: Vec<&str> = Vec::new();
        for index in ranked {
            if let Some(doc) = documents.get(index) {
                picked.push(doc.as_str());
            }
        }
        if picked.is_empty() {
            None
        } else {
            Some(picked.join("\n"))
        }
    }

    /// embedding 槽位：按契约上限分批取向量；任一批失败或维度不齐按不可用返回。
    fn embed(&self, texts: &[String]) -> Option<Vec<Vec<f64>>> {
        if texts.is_empty() || !self.client.can_call(SlotKind::Embedding) {
            return None;
        }
        let mut vectors: Vec<Vec<f64>> = Vec::new();
        for chunk in texts.chunks(EMBEDDING_BATCH) {
            let input = EmbeddingInput {
                texts: chunk.to_vec(),
            };
            let client = Arc::clone(&self.client);
            let out = self
                .run(async move { client.embedding(&input).await.ok() })
                .flatten()?;
            vectors.extend(out.output.vectors);
        }
        if vectors.len() != texts.len() {
            return None;
        }
        // 维度不一致时 cosine 会退化为 0（等于没去重），按不可用处理让调用方保留精确去重。
        let dim = vectors.first()?.len();
        if vectors.iter().any(|vector| vector.len() != dim) {
            return None;
        }
        Some(vectors)
    }

    /// 错误归因（§4.0a）：按命名问题向本地 decide 槽位要概率。
    /// 只送有界样本，避免把整段错误栈塞进 prompt；概率形状不符按不可用降级。
    fn decide_error(&self, text: &str) -> Option<Value> {
        if !self.client.can_call(SlotKind::Decide) {
            return None;
        }
        let sample: String = text.chars().take(2000).collect();
        let input = DecideInput {
            state: json!(sample),
            images: None,
            questions: toolgate_core::govern::ERROR_DECIDE_QUESTIONS
                .iter()
                .map(|q| (*q).to_owned())
                .collect(),
        };
        let client = Arc::clone(&self.client);
        let outcome = self
            .run(async move { client.decide(&input).await.ok() })
            .flatten()?;
        let answers = outcome.output.answers;
        if answers.len() != toolgate_core::govern::ERROR_DECIDE_QUESTIONS.len() {
            return None;
        }
        let mut scores = serde_json::Map::new();
        for (question, answer) in answers {
            if !answer.probability.is_finite()
                || !(0.0..=1.0).contains(&answer.probability)
            {
                return None;
            }
            scores.insert(question, json!(answer.probability));
        }
        Some(Value::Object(scores))
    }

    /// 本地视觉识别（§4.0a ⑦）：image content part 由请求携带（data URI），daemon 不主动取字节。
    ///
    /// 顺序（§4.0a ②④）：本地 OCR 引擎（切块 + 复核 + 表格编排）→ HTTP VLM `task=describe`。
    /// 返回带元信息的结果（`tableStructured` / `tableVia`），供 govern 填 structuredContent。
    fn vision_meta(&self, image: &Value) -> Option<Value> {
        #[cfg(feature = "vision-native")]
        if let Some(bytes) = toolgate_core::media::ocr::decode_data_uri(image) {
            let cell = Arc::clone(&self.ocr);
            #[cfg(feature = "vision-native-table")]
            let table_cell = Arc::clone(&self.table);
            let local = self
                .run(async move {
                    let engine = cell
                        .get_or_init(|| native_ocr::RustoEngine::new().map(Arc::new))
                        .clone()?;
                    #[cfg(feature = "vision-native-table")]
                    let table = table_cell
                        .get_or_init(|| native_table::WorkerTableEngine::new().map(Arc::new))
                        .clone();
                    tokio::task::spawn_blocking(move || {
                        #[cfg(feature = "vision-native-table")]
                        {
                            toolgate_core::media::ocr::run_ocr_with_table(
                                &*engine,
                                table.as_deref().map(|t| t as &dyn toolgate_core::media::ocr::TableEngine),
                                &bytes,
                            )
                        }
                        #[cfg(not(feature = "vision-native-table"))]
                        {
                            toolgate_core::media::ocr::run_ocr(&*engine, &bytes)
                        }
                    })
                    .await
                    .ok()
                    .flatten()
                })
                .flatten();
            if let Some(out) = local {
                let dense = out.text.trim().chars().count() >= 20 || out.lines.len() >= 3;
                let is_table = matches!(
                    out.table_via.as_deref(),
                    Some("bbox") | Some("char_markdown")
                );
                // ① 表格 → VLM 的 OCR 档（字符画加 strict 指令）。
                if is_table
                    && let Some(vlm) = self.http_vlm_text(
                        image,
                        VisionTask::Ocr,
                        out.table_via.as_deref() == Some("char_markdown"),
                    )
                    && toolgate_core::media::ocr::is_char_table(&vlm)
                {
                    let md = toolgate_core::media::ocr::normalize_markdown_table(&vlm);
                    return Some(json!({
                        "text": md,
                        "tableStructured": true,
                        "tableVia": "vlm",
                    }));
                }
                // ② 文本密集 → 本地 OCR 结果（已够准，省一次往返）。
                if dense {
                    return Some(json!({
                        "text": out.text,
                        "tableStructured": out.table_structured,
                        "tableVia": out.table_via,
                    }));
                }
                // ③ 文本稀疏（照片 / 图表）→ 返回 None，交给 govern 走反向委派：
                //    图片描述默认由宿主会话模型做（更强），本地 VLM 只擅长 OCR。
            }
        }
        // 本地无结果（照片 / 纯图形）：也交给 govern 的反向委派，不在此处做本地描述。
        None
    }

    fn vision(&self, image: &Value) -> Option<String> {
        self.vision_meta(image)
            .and_then(|v| v.get("text").and_then(Value::as_str).map(str::to_owned))
    }

    /// 六槽位可用性快照（§7.3 四态）：阻塞判定解出 ready / degraded / unavailable。
    fn slot_status(&self) -> Option<Value> {
        let mut map = serde_json::Map::new();
        for slot in SlotKind::ALL {
            let state = match self.client.slot_blocker(slot) {
                None => "ready",
                Some(SlotBlocker::Disabled) => "degraded",
                Some(_) => "unavailable",
            };
            map.insert(slot.as_str().to_owned(), json!(state));
        }
        Some(Value::Object(map))
    }
}

impl LocalSlotBackend {
    /// 六槽位能力诊断（§18.7）：原因与下一步直接取 SlotBlocker，不另算判定；
    /// 细粒度 state / failureCount / cooldownRemainingMs 取自 SlotHealth（§3.11）。
    pub fn slot_details(&self) -> Vec<Value> {
        SlotKind::ALL
            .iter()
            .map(|slot| {
                let name = slot.as_str();
                let health = self.client.slot_health(*slot);
                let state = health.state.as_str();
                let failure_count = health.failure_count;
                let cooldown_ms = self.client.cooldown_remaining_ms(*slot);
                let mut v = match self.client.slot_blocker(*slot) {
                    None => {
                        let mut v = json!({ "slot": name, "status": "ready" });
                        // vision 槽位额外展示模型声明的 task 能力（纯 OCR 模型只报 ocr）。
                        if *slot == SlotKind::Vision
                            && let Some(tasks) = self.client.declared_vision_tasks()
                        {
                            v["visionTasks"] = json!(tasks);
                        }
                        v
                    }
                    Some(blocker) => json!({
                        "slot": name,
                        "status": if blocker == SlotBlocker::Disabled { "degraded" } else { "unavailable" },
                        "reason": blocker.as_str(),
                        "nextSteps": blocker.next_steps(),
                    }),
                };
                v["state"] = json!(state);
                v["failureCount"] = json!(failure_count);
                if let Some(ms) = cooldown_ms {
                    v["cooldownRemainingMs"] = json!(ms);
                }
                v
            })
            .collect()
    }

    /// §18.7 显式验证：经专属 Runtime 执行真实调用，结果写回进程内健康态。
    pub fn verify(&self, slots: &[SlotKind]) -> Vec<Value> {
        let client = Arc::clone(&self.client);
        let slots = slots.to_vec();
        let outcomes = self.run(async move {
            let mut out = Vec::new();
            for slot in slots {
                out.push(client.verify_slot(slot).await);
            }
            out
        });
        outcomes
            .unwrap_or_default()
            .into_iter()
            .map(|v| {
                let mut result = json!({
                    "slot": v.slot.as_str(),
                    "outcome": v.outcome,
                    "state": v.state,
                });
                if let Some(reason) = v.reason {
                    result["reason"] = json!(reason);
                }
                result
            })
            .collect()
    }
}

/// 把各批的局部 index 加回全局偏移，按分数降序（同分按原 index 升序）取前 limit 个。
fn merge_ranked(batches: &[(usize, Vec<RerankResult>)], limit: usize) -> Vec<usize> {
    let mut all: Vec<(usize, f64)> = Vec::new();
    for (base, results) in batches {
        for result in results {
            all.push((base.saturating_add(result.index), result.score));
        }
    }
    all.sort_by(
        |a, b| match b.1.partial_cmp(&a.1).unwrap_or(Ordering::Equal) {
            Ordering::Equal => a.0.cmp(&b.0),
            ordering => ordering,
        },
    );
    all.into_iter()
        .take(limit)
        .map(|(index, _)| index)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(index: usize, score: f64) -> RerankResult {
        RerankResult { index, score }
    }

    #[test]
    fn merge_ranked_offsets_and_orders_globally() {
        let batches = vec![
            (0, vec![result(0, 0.2), result(1, 0.9)]),
            (1000, vec![result(0, 0.5), result(1, 0.1)]),
        ];
        assert_eq!(merge_ranked(&batches, 3), vec![1, 1000, 0]);
    }

    #[test]
    fn merge_ranked_caps_at_limit_and_breaks_ties_by_index() {
        let batches = vec![(0, vec![result(1, 0.4), result(0, 0.4)])];
        assert_eq!(merge_ranked(&batches, 1), vec![0]);
    }
}
