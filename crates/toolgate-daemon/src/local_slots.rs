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
    ClassifyInput, EmbeddingInput, RerankInput, RerankResult, SlotKind, SummarizeInput,
};

/// 上游 /v1/rerank 单请求文档上限（jina 服务 --rerank-max-documents 实测 1000）。
const RERANK_BATCH_DOCUMENTS: usize = 1000;
/// embedding 契约单请求文本上限（slots.rs validate 约束 1..=32）。
const EMBEDDING_BATCH: usize = 32;

/// 本地槽位后端：持 SlotClient 与专属 Runtime。
pub struct LocalSlotBackend {
    client: Arc<SlotClient>,
    rt: Arc<tokio::runtime::Runtime>,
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

impl LocalSlots for LocalSlotBackend {
    fn summarize(&self, text: &str) -> Option<String> {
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
        if texts.is_empty() {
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
    /// 六槽位能力诊断（§18.7）：原因与下一步直接取 SlotBlocker，不另算判定。
    pub fn slot_details(&self) -> Vec<Value> {
        SlotKind::ALL
            .iter()
            .map(|slot| {
                let name = slot.as_str();
                match self.client.slot_blocker(*slot) {
                    None => json!({ "slot": name, "status": "ready" }),
                    Some(blocker) => json!({
                        "slot": name,
                        "status": if blocker == SlotBlocker::Disabled { "degraded" } else { "unavailable" },
                        "reason": blocker.as_str(),
                        "nextSteps": blocker.next_steps(),
                    }),
                }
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
