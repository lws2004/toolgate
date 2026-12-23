//! `ocr-rusto-core` 到 toolgate-core OCR 契约的唯一适配层（§19.6 可选层）。
//!
//! 算法、切块、去重与低置信判定都在 `ocr-rusto-core`；这里只做结果形状转换。

use ocr_rusto_core::{OcrLine as CoreOcrLine, RecognizedText, RustoEngine};
use toolgate_core::media::ocr::{OcrEngine, OcrLine, OcrOutcome};

pub struct RustoOcrEngine {
    inner: RustoEngine,
}

impl RustoOcrEngine {
    /// 初始化共享 OCR 引擎；模型缺失时由 `ocr-rusto-core` 自动下载。
    pub fn new() -> Option<Self> {
        RustoEngine::new().map(|inner| Self { inner })
    }
}

fn to_core_line(line: CoreOcrLine) -> OcrLine {
    let [x, y, w, h] = line.bbox_xywh();
    OcrLine {
        text: line.text,
        score: line.score,
        bbox: [x, y, w, h],
    }
}

impl OcrEngine for RustoOcrEngine {
    fn recognize(&self, bytes: &[u8]) -> Option<OcrOutcome> {
        let RecognizedText {
            text,
            lines,
            chunks,
            elapsed_ms,
            needs_cross_check,
            cross_check_reason,
            low_confidence_lines,
            ..
        } = ocr_rusto_core::recognize_bytes(&self.inner, bytes)?;
        Some(OcrOutcome {
            text,
            lines: lines.into_iter().map(to_core_line).collect(),
            chunks,
            elapsed_ms,
            needs_cross_check,
            needs_cross_check_reason: cross_check_reason,
            cross_checked: false,
            cross_check_failed: false,
            cross_check_error: None,
            low_confidence_lines,
            table_structured: false,
            table_via: None,
        })
    }
}
