//! 本地 OCR 编排层（§4.0a 视觉处理器 ②③④⑤ / §5.3 引擎编排）。
//!
//! 引擎只负责检测与识别；本模块负责长图切块、低置信复核判定、结果拼接与
//! 如实映射所需的观测值。引擎本身（如 `rusto-rs`）属可选层，由调用方以
//! [`OcrEngine`] 实现注入——core 不依赖任何推理后端（§19.6）。

use serde_json::{Value, json};

/// 长图切块阈值（§4.0a ②）：高度超过即切块，否则整图直送会被等比缩放失真。
pub const LONG_IMAGE_HEIGHT: u32 = 3000;
/// 目标块高：切点在目标边界附近搜索，避免块过大再次触发缩放。
pub const CHUNK_TARGET_HEIGHT: u32 = 1600;
/// 相邻块重叠像素，降低切点落在文字行中间的概率。
pub const CHUNK_OVERLAP: u32 = 40;

/// 单行识别结果。
#[derive(Debug, Clone, PartialEq)]
pub struct OcrLine {
    pub text: String,
    pub score: f32,
    /// 轴对齐包围盒 `[x, y, w, h]`，原图像素坐标。
    pub bbox: [f32; 4],
}

/// 一次 OCR 的产物，字段对应 §4.0a ⑤「输出如实映射」的观测值。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OcrOutcome {
    pub text: String,
    pub lines: Vec<OcrLine>,
    /// 实际识别块数（1 表示未切块）。
    pub chunks: usize,
    pub elapsed_ms: u128,
    /// 是否需要第二引擎复核（§4.0a ③）。
    pub needs_cross_check: bool,
    pub cross_check_reason: Option<String>,
    /// 文本是否已按表格形态产出。
    pub table_structured: bool,
    /// 表格来源：`char_markdown`（字符画表格直接规整）/ `model`（结构引擎）/ None。
    pub table_via: Option<String>,
}

impl OcrOutcome {
    /// 供 `structuredContent` / `notices` 使用的观测值（§4.0a ⑤）。
    pub fn to_meta(&self) -> Value {
        json!({
            "chunks": self.chunks,
            "elapsedMs": self.elapsed_ms,
            "lines": self.lines.len(),
            "crossChecked": self.needs_cross_check,
            "crossCheckReason": self.cross_check_reason,
            "lowConfidenceLines": self.lines.iter().filter(|l| l.score < LOW_SCORE).count(),
            "tableStructured": self.table_structured,
            "tableVia": self.table_via,
        })
    }
}

/// 低于此置信度视为低置信行（§4.0a ⑤）。
pub const LOW_SCORE: f32 = 0.60;

/// OCR 引擎抽象：实现方负责检测 + 识别，返回逐行结果。
///
/// 引擎不做切块、不复核、不降级——这些由本模块的 [`run_ocr`] 编排。
pub trait OcrEngine: Send + Sync {
    /// 识别单张图片字节；None 表示引擎不可用或识别失败（调用方降级）。
    fn recognize(&self, bytes: &[u8]) -> Option<Vec<OcrLine>>;
}

/// 表格 / 文档结构引擎抽象（§19.6 可选层 `vision-native-table`）。
///
/// 实现方负责版面分析 + 表格结构识别，返回 Markdown（表格用 HTML 表）；
/// None 表示无表格或引擎不可用（调用方保留纯文本）。
pub trait TableEngine: Send + Sync {
    fn recognize_structure(&self, bytes: &[u8]) -> Option<String>;
}

/// 是否为「字符画表格」：≥2 行各含 ≥2 个 `|`。
///
/// 这类表格的 OCR 文本本身就是 Markdown 表格，**不该送结构引擎**——SLANet 看到的是
/// 「一堆竖线字符」，反而会把正确结构推断坏（实测 4 列被识别成 2 列）。直接规整即可。
pub fn is_char_table(text: &str) -> bool {
    text.lines()
        .filter(|l| l.matches('|').count() >= 2)
        .count()
        >= 2
}

/// 是否为「空白对齐表格」：≥4 行有相同列数（≥2 列），且不是字符画表格。
///
/// 真实文档表格 OCR 后常只留空白对齐、没有竖线；这类才需要结构引擎（实测效果好）。
pub fn looks_like_aligned_table(text: &str) -> bool {
    if is_char_table(text) {
        return false;
    }
    let counts: Vec<usize> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(column_count)
        .filter(|&c| c >= 2)
        .collect();
    if counts.len() < 4 {
        return false;
    }
    let mut freq = std::collections::HashMap::new();
    for c in counts {
        *freq.entry(c).or_insert(0usize) += 1;
    }
    freq.values().any(|&n| n >= 4)
}

/// 按 bbox 的 y 中心把 OCR 行聚成「视觉行」。rusto 这类引擎会把空白对齐表格的
/// 单元格识别成独立行，纯文本会丢失列结构，必须用位置信息还原。
fn group_rows(lines: &[OcrLine]) -> Vec<Vec<&OcrLine>> {
    let mut sorted: Vec<&OcrLine> = lines.iter().collect();
    sorted.sort_by(|a, b| {
        a.bbox[1]
            .partial_cmp(&b.bbox[1])
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut rows: Vec<Vec<&OcrLine>> = Vec::new();
    for l in sorted {
        let cy = l.bbox[1] + l.bbox[3] / 2.0;
        let tol = l.bbox[3].max(1.0) * 0.5;
        if let Some(last) = rows.last_mut() {
            let prev = last[0];
            let prev_cy = prev.bbox[1] + prev.bbox[3] / 2.0;
            if (cy - prev_cy).abs() <= tol {
                last.push(l);
                continue;
            }
        }
        rows.push(vec![l]);
    }
    rows
}

/// 基于 OCR 行位置判断「空白对齐表格」：≥3 个视觉行各有 ≥2 个单元格，且列数模式一致。
///
/// 比纯文本列数可靠——空白对齐表格的单元格常被识别成独立行，文本里看不出列。
pub fn looks_like_aligned_table_lines(lines: &[OcrLine]) -> bool {
    let rows = group_rows(lines);
    let counts: Vec<usize> = rows
        .iter()
        .map(|r| r.len())
        .filter(|&c| c >= 2)
        .collect();
    if counts.len() < 3 {
        return false;
    }
    let mut freq = std::collections::HashMap::new();
    for c in counts {
        *freq.entry(c).or_insert(0usize) += 1;
    }
    freq.values().any(|&n| n >= 3)
}

/// 用 OCR 行的 bbox 位置重建表格（Markdown）。有线/空白对齐表格都适用。
///
/// 这绕开了 PP-StructureV3 的 RT-DETR 有线单元格检测——PaddleOCR 官方 issue #16570
/// 承认该模型「有线表格漏检严重」，而引擎自己的逐行 bbox 位置其实很准（实测 4×5 表格
/// 行列全对）。返回 None 表示行/列数不足，交给调用方兜底。
pub fn rebuild_table_from_lines(lines: &[OcrLine]) -> Option<String> {
    let rows = group_rows(lines);
    if rows.len() < 2 {
        return None;
    }
    // 列数：取每行 line 数的众数（≥2），比「按 x 间距聚类」稳健——后者在空白对齐
    // 图里会因字符宽度差异多切出空列（实测 4 列被切成 5 列）。
    let mut freq = std::collections::HashMap::new();
    for r in &rows {
        if r.len() >= 2 {
            *freq.entry(r.len()).or_insert(0usize) += 1;
        }
    }
    let ncols = freq
        .into_iter()
        .max_by_key(|(n, c)| (*c, *n))
        .map(|(n, _)| n)
        .unwrap_or(0);
    if ncols < 2 {
        return None;
    }
    // 1D K-means 求列中心：初始中心取 x 的等距分位点，迭代 8 次。
    let mut xs: Vec<f32> = lines.iter().map(|l| l.bbox[0]).collect();
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    if xs.len() < ncols {
        return None;
    }
    let mut cols: Vec<f32> = (0..ncols)
        .map(|i| xs[i * (xs.len() - 1) / (ncols - 1).max(1)])
        .collect();
    for _ in 0..8 {
        let mut sums = vec![0f32; ncols];
        let mut counts = vec![0usize; ncols];
        for &x in &xs {
            let ci = (0..ncols)
                .min_by(|&a, &b| {
                    (x - cols[a])
                        .abs()
                        .partial_cmp(&(x - cols[b]).abs())
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .unwrap_or(0);
            sums[ci] += x;
            counts[ci] += 1;
        }
        for i in 0..ncols {
            if counts[i] > 0 {
                cols[i] = sums[i] / counts[i] as f32;
            }
        }
        cols.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    }
    // 每行的 line 落到最近的列。
    let mut table: Vec<Vec<String>> = vec![vec![String::new(); cols.len()]; rows.len()];
    for (ri, row) in rows.iter().enumerate() {
        for l in row {
            let ci = cols
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| {
                    (l.bbox[0] - **a)
                        .abs()
                        .partial_cmp(&(l.bbox[0] - **b).abs())
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .map(|(i, _)| i)
                .unwrap_or(0);
            let cell = &mut table[ri][ci];
            if !cell.is_empty() {
                cell.push(' ');
            }
            cell.push_str(&l.text);
        }
    }
    // 输出 Markdown；首行后加分隔行。
    let mut out = String::new();
    for (i, row) in table.iter().enumerate() {
        out.push('|');
        for c in row {
            out.push(' ');
            out.push_str(c);
            out.push_str(" |");
        }
        out.push('\n');
        if i == 0 {
            out.push('|');
            for _ in row {
                out.push_str("---|");
            }
            out.push('\n');
        }
    }
    Some(out)
}

/// 兼容旧名：任一表格形态（字符画或多列对齐）。
pub fn looks_like_table(text: &str) -> bool {
    is_char_table(text) || looks_like_aligned_table(text)
}

/// 把字符画表格的 OCR 文本规整为 Markdown 表格：过滤分隔行、按 `|` 切列、补齐列数。
///
/// OCR 对 `---` 分隔行常读错（如 `十1`、`|-|-|-|`），这里按「整行只含分隔符字符且
/// 至少一个含 `-`/`=`」识别并丢弃。无有效行时原样返回。
pub fn normalize_markdown_table(text: &str) -> String {
    let mut rows: Vec<Vec<String>> = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() || !t.contains('|') {
            continue;
        }
        let cells: Vec<String> = t
            .trim_matches('|')
            .split('|')
            .map(|c| c.trim().to_owned())
            .collect();
        if cells.iter().all(|c| c.is_empty()) || is_separator_row(&cells) {
            continue;
        }
        rows.push(cells);
    }
    if rows.is_empty() {
        return text.to_owned();
    }
    // 列数取众数，补空/截断使各行等宽。
    let mut freq = std::collections::HashMap::new();
    for r in &rows {
        *freq.entry(r.len()).or_insert(0usize) += 1;
    }
    let ncols = freq
        .into_iter()
        .max_by_key(|(n, c)| (*c, *n))
        .map(|(n, _)| n)
        .unwrap_or(1)
        .max(1);
    // 行超列数且首单元格为空：删掉该空单元格（VLM 偶尔在行首多给 `| |`，
    // 如 `| | 键盘 | 2 |`，而该列在其他行有值，不能按「全空列」删）。
    for r in rows.iter_mut() {
        if r.len() > ncols && r.first().is_some_and(|c| c.trim().is_empty()) {
            r.remove(0);
        }
    }
    // 删除全空列（VLM 偶尔多给一列空单元格，如 `| | 键盘 | 2 |`）。
    let keep: Vec<usize> = (0..ncols)
        .filter(|&c| rows.iter().any(|r| r.get(c).is_some_and(|v| !v.trim().is_empty())))
        .collect();
    let ncols = keep.len().max(1);
    let mut out = String::new();
    for (i, r) in rows.into_iter().enumerate() {
        let mut r: Vec<String> = keep
            .iter()
            .map(|&c| r.get(c).cloned().unwrap_or_default())
            .collect();
        r.resize(ncols, String::new());
        out.push('|');
        for c in &r {
            out.push(' ');
            out.push_str(c);
            out.push_str(" |");
        }
        out.push('\n');
        if i == 0 {
            out.push('|');
            for _ in 0..ncols {
                out.push_str("---|");
            }
            out.push('\n');
        }
    }
    out
}

/// 分隔行：整行只含分隔符字符，且至少一个单元格含 `-`/`=`（避免误删数据行）。
fn is_separator_row(cells: &[String]) -> bool {
    let has_dash = cells
        .iter()
        .any(|c| c.contains('-') || c.contains('=') || c.contains('—'));
    has_dash
        && cells.iter().all(|c| {
            c.is_empty()
                || c.chars()
                    .all(|ch| matches!(ch, '-' | '=' | '+' | ' ' | '—' | '|' | '十' | '1'))
        })
}

/// 送结构引擎前把小图放大 2x：有线表格的细线/小字在低分辨率下检测失败（实测）。
/// 已是较大图则原样返回 None。
fn upscale_for_ocr(bytes: &[u8]) -> Option<Vec<u8>> {
    let img = image::load_from_memory(bytes).ok()?;
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 || (w >= 1200 && h >= 800) {
        return None;
    }
    let scaled = img.resize(w * 2, h * 2, image::imageops::FilterType::Lanczos3);
    let mut buf = Vec::new();
    scaled
        .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
        .ok()?;
    Some(buf)
}

/// 按 2+ 连续空格或 Tab 切列，返回列数（至少 1）。
fn column_count(line: &str) -> usize {
    let mut cols = 1usize;
    let mut spaces = 0usize;
    for ch in line.chars() {
        match ch {
            ' ' => spaces += 1,
            '\t' => {
                cols += 1;
                spaces = 0;
            }
            _ => {
                if spaces >= 2 {
                    cols += 1;
                }
                spaces = 0;
            }
        }
    }
    cols
}

/// 结构引擎产物是否真的含表格：防止误触发把好文本换成垃圾（§4.0a ⑤ 不假装成功）。
fn is_structured_table(md: &str) -> bool {
    md.contains("<table")
        || md.lines()
            .filter(|l| l.matches('|').count() >= 2)
            .count()
            >= 2
}

/// 把长图按空白带切成多块（§4.0a ② / §5.3）。
///
/// 切点选法：逐行计算相邻像素差的能量，在每个目标边界附近的搜索窗内取能量最低
/// （最接近空白带）的行。返回 None 表示高度未超阈值或解码失败——调用方应整图直送。
pub fn chunk_long_image(bytes: &[u8]) -> Option<Vec<Vec<u8>>> {
    let img = image::load_from_memory(bytes).ok()?;
    let (w, h) = (img.width(), img.height());
    if h <= LONG_IMAGE_HEIGHT || w == 0 {
        return None;
    }
    let gray = img.to_luma8();
    // 每行能量：相邻像素差的绝对值之和，越低越接近空白带。
    let energy: Vec<u64> = (0..h)
        .map(|y| {
            (1..w)
                .map(|x| {
                    let a = gray.get_pixel(x - 1, y)[0] as i32;
                    let b = gray.get_pixel(x, y)[0] as i32;
                    (a - b).unsigned_abs() as u64
                })
                .sum()
        })
        .collect();

    let cuts = pick_cuts(&energy, h);
    let mut parts = Vec::with_capacity(cuts.len() + 1);
    let mut start = 0u32;
    for cut in cuts.iter().copied().chain(std::iter::once(h)) {
        if cut <= start {
            continue;
        }
        let end = cut.min(h);
        let piece = img.crop_imm(0, start, w, end - start);
        let mut buf = Vec::new();
        let mut cursor = std::io::Cursor::new(&mut buf);
        piece.write_to(&mut cursor, image::ImageFormat::Png).ok()?;
        parts.push(buf);
        // 下一块从切点回退 overlap，避免切点切在文字行中间。
        start = end.saturating_sub(CHUNK_OVERLAP).max(start + 1);
    }
    if parts.len() <= 1 { None } else { Some(parts) }
}

/// 在能量序列上选切点：目标块高 `CHUNK_TARGET_HEIGHT`，搜索窗 ±target/2。
fn pick_cuts(energy: &[u64], height: u32) -> Vec<u32> {
    let target = CHUNK_TARGET_HEIGHT;
    let half_win = target / 2;
    let mut cuts = Vec::new();
    let mut pos = target;
    while pos + half_win < height {
        let lo = pos.saturating_sub(half_win).max(1);
        let hi = (pos + half_win).min(height - 1);
        if lo >= hi {
            break;
        }
        // 取搜索窗内能量最低的行作切点。
        let best = (lo..=hi)
            .min_by_key(|&y| energy.get(y as usize).copied().unwrap_or(u64::MAX))
            .unwrap_or(pos);
        if cuts.last().is_none_or(|&prev| best > prev + half_win) {
            cuts.push(best);
        }
        pos = best + target;
    }
    cuts
}

/// 低置信 / 易混短文本的复核判定（§4.0a ③）。
///
/// 触发条件（任一）：短文本含「数字夹字母」或「全大写缩写」这类易被图标污染的
/// token，或存在低于 [`LOW_SCORE`] 的行。返回复核原因。
pub fn needs_cross_check(lines: &[OcrLine]) -> Option<String> {
    if lines.is_empty() {
        return None;
    }
    if lines.iter().any(|l| l.score < LOW_SCORE) {
        return Some("low_score".to_owned());
    }
    let total_chars: usize = lines.iter().map(|l| l.text.chars().count()).sum();
    let short = lines.len() <= 3 && total_chars <= 60;
    if !short {
        return None;
    }
    let text: String = lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join(" ");
    if has_digit_letter_mix(&text) {
        return Some("digit_letter_mix".to_owned());
    }
    if has_all_caps_token(&text) {
        return Some("all_caps_token".to_owned());
    }
    None
}

/// 数字与字母相邻（如 `6PTC`、`SN1001`）。
fn has_digit_letter_mix(s: &str) -> bool {
    let chars: Vec<char> = s.chars().collect();
    chars.windows(2).any(|w| {
        (w[0].is_ascii_digit() && w[1].is_ascii_alphabetic())
            || (w[0].is_ascii_alphabetic() && w[1].is_ascii_digit())
    })
}

/// 连续 ≥2 个大写字母的 token（如 `PTC`、`GB`）。
fn has_all_caps_token(s: &str) -> bool {
    s.split(|c: char| !c.is_ascii_uppercase())
        .any(|tok| tok.len() >= 2)
}

/// 编排一次 OCR：切块（如需）→ 逐块识别 → 去重拼接 → 复核判定。
///
/// 返回 None 表示引擎不可用或所有块都无文字（调用方按 §3.8 降级）。
pub fn run_ocr(engine: &dyn OcrEngine, bytes: &[u8]) -> Option<OcrOutcome> {
    let start = std::time::Instant::now();
    let mut lines: Vec<OcrLine> = Vec::new();
    let mut chunks = 0usize;

    match chunk_long_image(bytes) {
        Some(parts) => {
            for part in &parts {
                chunks += 1;
                if let Some(mut ls) = engine.recognize(part) {
                    lines.append(&mut ls);
                }
            }
        }
        None => {
            chunks = 1;
            lines = engine.recognize(bytes)?;
        }
    }

    if lines.is_empty() {
        return None;
    }
    let lines = dedup_overlap(lines);
    let text = lines
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let cross = needs_cross_check(&lines);
    Some(OcrOutcome {
        text,
        lines,
        chunks,
        elapsed_ms: start.elapsed().as_millis(),
        needs_cross_check: cross.is_some(),
        cross_check_reason: cross,
        table_structured: false,
        table_via: None,
    })
}

/// 编排一次「OCR + 可选表格结构」：先 OCR，若结果像表格且表格引擎可用，
/// 则用结构引擎重建为 Markdown（含 HTML 表格）。
///
/// 表格引擎不可用或失败时保留 OCR 纯文本（§3.8 降级），并在 `notices` 侧
/// 由调用方据 `table_structured=false` 如实映射（§4.0a ⑤）。
pub fn run_ocr_with_table(
    ocr: &dyn OcrEngine,
    table: Option<&dyn TableEngine>,
    bytes: &[u8],
) -> Option<OcrOutcome> {
    let mut out = run_ocr(ocr, bytes)?;

    // ① 字符画表格：OCR 文本已是 Markdown，直接规整，不送结构引擎（送了反而更差）。
    if is_char_table(&out.text) {
        let md = normalize_markdown_table(&out.text);
        if is_structured_table(&md) {
            out.text = md;
            out.table_structured = true;
            out.table_via = Some("char_markdown".to_owned());
        }
        return Some(out);
    }

    // ② 有线 / 空白对齐表格：先用 bbox 位置重建（快、纯 Rust，绕开 RT-DETR 有线检测缺陷）。
    if (looks_like_aligned_table(&out.text) || looks_like_aligned_table_lines(&out.lines))
        && let Some(md) = rebuild_table_from_lines(&out.lines)
    {
        out.text = md;
        out.table_structured = true;
        out.table_via = Some("bbox".to_owned());
        return Some(out);
    }

    // ③ 兜底：复杂表格交结构引擎；小图先放大提升细线/小字检测。
    if let Some(engine) = table
        && (looks_like_aligned_table(&out.text) || looks_like_aligned_table_lines(&out.lines))
        && let Some(md) = engine.recognize_structure(&upscale_for_ocr(bytes).unwrap_or_else(|| bytes.to_vec()))
        && is_structured_table(&md)
    {
        out.text = md;
        out.table_structured = true;
        out.table_via = Some("model".to_owned());
    }
    Some(out)
}

/// 去掉切块重叠造成的相邻重复行。
fn dedup_overlap(lines: Vec<OcrLine>) -> Vec<OcrLine> {
    let mut out: Vec<OcrLine> = Vec::with_capacity(lines.len());
    for line in lines {
        let dup = out
            .last()
            .is_some_and(|prev| prev.text.trim() == line.text.trim() && !line.text.trim().is_empty());
        if !dup {
            out.push(line);
        }
    }
    out
}

/// 从 image content part（data URI）解出图片字节。
///
/// 支持 `{"type":"image_url","image_url":{"url":"data:image/png;base64,..."}}`
/// 与直接 `data:` 字符串两种形状；非 data URI（如远端 URL）返回 None——
/// daemon 不主动取字节（§4.0a ⑦ / §18.7）。
pub fn decode_data_uri(image: &Value) -> Option<Vec<u8>> {
    use base64::Engine as _;
    let raw = image
        .get("image_url")
        .and_then(|v| v.get("url"))
        .or_else(|| image.get("url"))
        .and_then(Value::as_str)
        .or_else(|| image.as_str())?;
    let (_, payload) = raw.split_once("base64,")?;
    base64::engine::general_purpose::STANDARD
        .decode(payload.trim())
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str, score: f32) -> OcrLine {
        OcrLine {
            text: text.to_owned(),
            score,
            bbox: [0.0, 0.0, 10.0, 10.0],
        }
    }

    struct Fake(Vec<OcrLine>);
    impl OcrEngine for Fake {
        fn recognize(&self, _bytes: &[u8]) -> Option<Vec<OcrLine>> {
            Some(self.0.clone())
        }
    }

    #[test]
    fn decodes_data_uri_bytes() {
        let img = image::RgbImage::from_pixel(2, 2, image::Rgb([1, 2, 3]));
        let mut buf = Vec::new();
        img.write_to(
            &mut std::io::Cursor::new(&mut buf),
            image::ImageFormat::Png,
        )
        .unwrap();
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&buf);
        let v = json!({ "type": "image_url", "image_url": { "url": format!("data:image/png;base64,{b64}") } });
        assert_eq!(decode_data_uri(&v), Some(buf));
    }

    #[test]
    fn rejects_non_data_uri() {
        let v = json!({ "image_url": { "url": "https://example.com/a.png" } });
        assert_eq!(decode_data_uri(&v), None);
    }

    #[test]
    fn short_image_is_not_chunked() {
        // 1x1 PNG：未超长图阈值，返回 None（整图直送）。
        let mut buf = Vec::new();
        let img = image::RgbImage::from_pixel(2, 2, image::Rgb([0, 0, 0]));
        img.write_to(
            &mut std::io::Cursor::new(&mut buf),
            image::ImageFormat::Png,
        )
        .unwrap();
        assert!(chunk_long_image(&buf).is_none());
    }

    #[test]
    fn long_image_is_chunked() {
        let img = image::RgbImage::from_fn(8, LONG_IMAGE_HEIGHT + 200, |x, y| {
            image::Rgb([(x * 30) as u8, (y % 256) as u8, 128])
        });
        let mut buf = Vec::new();
        img.write_to(
            &mut std::io::Cursor::new(&mut buf),
            image::ImageFormat::Png,
        )
        .unwrap();
        let parts = chunk_long_image(&buf).expect("长图应被切块");
        assert!(parts.len() >= 2);
    }

    #[test]
    fn low_score_triggers_cross_check() {
        assert_eq!(
            needs_cross_check(&[line("hello", 0.3)]).as_deref(),
            Some("low_score")
        );
    }

    #[test]
    fn digit_letter_mix_triggers_cross_check() {
        assert_eq!(
            needs_cross_check(&[line("验证码 6PTC", 0.99)]).as_deref(),
            Some("digit_letter_mix")
        );
    }

    #[test]
    fn all_caps_short_token_triggers_cross_check() {
        assert_eq!(
            needs_cross_check(&[line("GB", 0.95)]).as_deref(),
            Some("all_caps_token")
        );
    }

    #[test]
    fn plain_long_text_does_not_trigger() {
        let ls = vec![
            line("这是一段普通的中文段落，不包含易混 token。", 0.98),
            line("第二行同样是普通文本内容。", 0.97),
            line("第三行也是。", 0.96),
            line("第四行让总行数超过三行。", 0.95),
        ];
        assert_eq!(needs_cross_check(&ls), None);
    }

    #[test]
    fn run_ocr_joins_and_flags() {
        let engine = Fake(vec![line("第一行", 0.99), line("第二行", 0.99)]);
        let out = run_ocr(&engine, b"not-an-image").expect("引擎有结果");
        assert_eq!(out.text, "第一行\n第二行");
        assert_eq!(out.chunks, 1);
        assert!(!out.needs_cross_check);
    }

    #[test]
    fn run_ocr_dedups_overlap() {
        let engine = Fake(vec![line("重复行", 0.9), line("重复行", 0.9)]);
        let out = run_ocr(&engine, b"x").expect("引擎有结果");
        assert_eq!(out.lines.len(), 1);
    }

    #[test]
    fn meta_reports_low_confidence_count() {
        let out = OcrOutcome {
            text: "a\nb".to_owned(),
            lines: vec![line("a", 0.3), line("b", 0.9)],
            chunks: 1,
            elapsed_ms: 5,
            needs_cross_check: true,
            cross_check_reason: Some("low_score".to_owned()),
            table_structured: false,
            table_via: None,
        };
        let meta = out.to_meta();
        assert_eq!(meta["lowConfidenceLines"], json!(1));
        assert_eq!(meta["crossChecked"], json!(true));
    }

    #[test]
    fn detects_table_like_text() {
        assert!(looks_like_table("| 项目 | 数量 |\n| 键盘 | 2 |"));
        assert!(!looks_like_table("普通文本\n没有竖线"));
        assert!(!looks_like_table("只有一行 | 带竖线 | 但只有一行"));
    }

    #[test]
    fn detects_whitespace_aligned_table() {
        // 真实表格 OCR 后常只剩空白对齐，没有竖线。
        let t = "项目    数量    单价\n键盘    2       399.00\n显示器  1       2499.00\n数据线  5       29.90";
        assert!(looks_like_table(t));
    }

    #[test]
    fn plain_paragraph_is_not_table() {
        let t = "这是一段普通中文段落，没有任何表格特征。\n第二行同样是普通文本内容，不应当触发表格引擎。\n第三行也是普通文本。\n第四行仍然是普通文本。";
        assert!(!looks_like_table(t));
    }

    #[test]
    fn rejects_non_table_structure_output() {
        assert!(is_structured_table("<table><tr><td>a</td></tr></table>"));
        assert!(is_structured_table("| a | b |\n| c | d |"));
        assert!(!is_structured_table("引擎没识别出表格，只回了普通文字"));
    }

    #[test]
    fn table_engine_result_must_be_structured() {
        struct Junk;
        impl TableEngine for Junk {
            fn recognize_structure(&self, _b: &[u8]) -> Option<String> {
                Some("垃圾输出".to_owned())
            }
        }
        let ocr = Fake(vec![
            line("项目    数量    单价", 0.9),
            line("键盘    2       399.00", 0.9),
            line("显示器  1       2499.00", 0.9),
            line("数据线  5       29.90", 0.9),
        ]);
        let out = run_ocr_with_table(&ocr, Some(&Junk), b"x").unwrap();
        // 结构引擎没给出真表格 → 保留原 OCR 文本。
        assert!(out.text.starts_with("项目"));
        assert!(!out.table_structured);
        assert_eq!(out.table_via, None);
    }

    struct FakeTable(&'static str);
    impl TableEngine for FakeTable {
        fn recognize_structure(&self, _bytes: &[u8]) -> Option<String> {
            Some(self.0.to_owned())
        }
    }

    #[test]
    fn char_table_is_normalized_without_engine() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Counting(AtomicUsize);
        impl TableEngine for Counting {
            fn recognize_structure(&self, _b: &[u8]) -> Option<String> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Some("<table>不该被调用</table>".to_owned())
            }
        }
        let engine = Counting(AtomicUsize::new(0));
        let ocr = Fake(vec![
            line("| 项目 | 数量 |", 0.9),
            line("|---||---|", 0.9),
            line("| 键盘 | 2 |", 0.9),
        ]);
        let out = run_ocr_with_table(&ocr, Some(&engine), b"x").unwrap();
        assert_eq!(engine.0.load(Ordering::SeqCst), 0, "字符画表格不应调结构引擎");
        assert_eq!(out.table_via.as_deref(), Some("char_markdown"));
        assert!(out.text.starts_with("| 项目 | 数量 |"));
        assert!(out.text.contains("| 键盘 | 2 |"));
        assert!(!out.text.contains("---||---|"), "分隔行应被过滤");
    }

    #[test]
    fn aligned_table_uses_engine() {
        let ocr = Fake(vec![
            line("项目    数量    单价", 0.9),
            line("键盘    2       399.00", 0.9),
            line("显示器  1       2499.00", 0.9),
            line("数据线  5       29.90", 0.9),
        ]);
        let table = FakeTable("<table>重建</table>");
        let out = run_ocr_with_table(&ocr, Some(&table), b"x").unwrap();
        assert_eq!(out.text, "<table>重建</table>");
        assert_eq!(out.table_via.as_deref(), Some("model"));
    }

    #[test]
    fn table_engine_skipped_for_plain_text() {
        let ocr = Fake(vec![line("普通段落", 0.9), line("第二行", 0.9)]);
        let table = FakeTable("<table>不应使用</table>");
        let out = run_ocr_with_table(&ocr, Some(&table), b"x").unwrap();
        assert_eq!(out.text, "普通段落\n第二行");
        assert!(!out.table_structured);
    }
}
