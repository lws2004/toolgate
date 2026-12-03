//! read：带行号与锚点的读取器。
//!
//! 治理规则与 pi 一致：超过 2000 行或 50KB 时头部截断，并提示用
//! offset 续读；**不落盘**——文件本身就在磁盘上，指针没有意义。
//!
//! 例外是单行超长（压缩 JSON、minified 代码，§9.1）：这种行 offset 续读
//! 无能为力，故截断该行、把整行落盘并给 pointer，告知按 §4.4b 的 TRUNCATED。

use std::path::Path;

use serde_json::{Value, json};

use super::{
    Content, ToolContext, ToolResponse, ToolSpec, optional_bool, optional_usize, required_str,
    round2,
};
use crate::ToolError;
use crate::compat::{CompatConfig, resolve_intent};
use crate::decision::Intent;
use crate::hashline::render_anchored;
use crate::locale::{tf, tformat};
use crate::media;
use crate::media::image_pipeline;
use crate::notice::Notice;
use crate::notice::TruncUnit;
use crate::notice::budgeted_notices;
use crate::read_path::{
    FileKind, ImageFacts, ImageOutcome, ImagePlan, TextFacts, TextMode, TextPlan, display_path,
    image_decide_questions, merge_image_answers, merge_text_answers, metadata_facts, metadata_text,
    plan_image, plan_text, text_decide_questions_for, text_summarize_schema,
};
use crate::slots::{DecideInput, SlotKind, SummarizeInput, VisionInput, VisionTask};
use crate::truncate::{TruncationOptions, format_size, truncate_head, truncate_line_head};

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: "read",
        description: "能做什么：读文本（行号 / 锚点）或图片，超 2000 行或 50KB 截断、可 offset 续读。不能做什么：不解析网页 JS、不跟随符号链接。什么时候用别的工具：查找 search、局部改 edit、重写 write。",
        description_en: "Can: read text (line numbers / anchors) or images; truncates past 2000 lines or 50KB, resume with offset. Cannot: run page JS, follow symlinks. Use instead: search to find, edit for local changes, write for rewrite.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "文件路径" },
                "offset": { "type": "integer", "description": "默认 1", "minimum": 1 },
                "limit": { "type": "integer", "description": "默认读到底", "minimum": 1 },
                "anchor": { "type": "boolean", "description": "edit 锚点用，默认 false" },
                "intent": { "type": "string", "enum": ["raw", "summary", "structured", "visual", "auto"], "description": "输出形态 §4.2" }
            },
            "required": ["path"]
        }),
    }
}

pub async fn run(args: &Value, ctx: &ToolContext) -> Result<ToolResponse, ToolError> {
    let (path, meta) = resolve_and_validate_path(args, ctx).await?;

    // 图片分支：§10.1 前置判断 → 协商 → 槽位全空时给可行动的元信息。
    if let Some(resp) = handle_image(args, &path, &meta, ctx).await? {
        return Ok(resp);
    }

    // §5.3 文本路径：先按 intent 预判预热，再解码、判定与截断治理。
    let intent = resolve_intent(args, &CompatConfig::default()).map_err(ToolError::bad_argument)?;
    let payload = read_text(&path, &meta, intent, ctx).await?;

    let (mut text_plan, text_ruling, summarized) =
        prepare_text_plan(&path, &payload.text, intent, ctx).await?;
    if let Some(resp) = summarized {
        return Ok(resp);
    }

    build_text_response(
        args,
        &path,
        &payload,
        &mut text_plan,
        text_ruling.as_ref(),
        ctx,
    )
}

/// 解析并校验读取路径：先过根校验（§17.2），再确认是文件而非目录。
async fn resolve_and_validate_path(
    args: &Value,
    ctx: &ToolContext,
) -> Result<(std::path::PathBuf, std::fs::Metadata), ToolError> {
    let path = ctx.resolve_file(required_str(args, "path")?)?;
    let meta = tokio::fs::metadata(&path).await.map_err(|e| {
        ToolError::failed_with(
            crate::error::ErrorCode::PathNotFound,
            format!("无法访问 {}：{e}", path.display()),
        )
    })?;
    if meta.is_dir() {
        return Err(ToolError::BadArgument {
            code: crate::error::ErrorCode::BadArgument,
            message: format!("{} 是目录，不是文件", path.display()),
            next_steps: vec![
                "用 search 的 files 模式列出目录内容".to_owned(),
                "确认 path 指向要读的文件后重试".to_owned(),
            ],
        });
    }
    Ok((path, meta))
}

/// 图片分支：判定 → 协商 → 槽位全空时给可行动的元信息。非图片返回 None。
async fn handle_image(
    args: &Value,
    path: &Path,
    meta: &std::fs::Metadata,
    ctx: &ToolContext,
) -> Result<Option<ToolResponse>, ToolError> {
    let Some(mime) = media::detect_image_mime(path).await? else {
        return Ok(None);
    };
    // §22.3：同一张图只读一次——判定、组装、压缩共用这份字节与尺寸，
    // 此前 image_ruling 与 image_response 各读一遍（MB 级图片每次多付两次 IO）。
    let bytes = tokio::fs::read(path).await?;
    let dims = image_pipeline::dimensions(&bytes);
    let image_input = ImageInput {
        path,
        bytes: &bytes,
        dims,
        mime: &mime,
        meta,
    };
    let intent = resolve_intent(args, &CompatConfig::default()).map_err(ToolError::bad_argument)?;
    // §3.10：槽位可用性按绑定 + 能力矩阵真实判定，不硬编码（§7.3 状态要真实）。
    let vision_available = ctx.slm.as_ref().is_some_and(|client| {
        client.is_bound(SlotKind::Vision)
            && client
                .source_for_slot(SlotKind::Vision)
                .map(|source| crate::capability::source_slot_usable(source, SlotKind::Vision))
                .unwrap_or(true)
    });
    let decide_available = ctx.slm.as_ref().is_some_and(|client| {
        client.is_bound(SlotKind::Decide)
            && client
                .source_for_slot(SlotKind::Decide)
                .map(|source| {
                    // 图片判定需要多模态 decide：systemone 的 images 可用；
                    // 通用 LLM 的 json 适配器不接收 images（§3.10），不能用于这里。
                    crate::capability::source_slot_at(
                        source,
                        SlotKind::Decide,
                        crate::capability::CapabilityGrade::Available,
                    )
                })
                .unwrap_or(true)
    });
    // §5.3 图片路径 L1：auto / structured / summary 需要 image_kind 与 need_pixels。
    let ruling = if decide_available
        && matches!(intent, Intent::Auto | Intent::Structured | Intent::Summary)
    {
        image_ruling(&image_input, ctx, intent).await
    } else {
        None
    };
    let mut plan = plan_image(
        intent,
        ctx.upstream_vision,
        vision_available,
        ruling.as_ref().map(|r| &r.facts),
    );
    // §3.11：模型声明了 vision_tasks 却不含本次 task（如纯 OCR 模型被要求 describe）时，
    // 按「能力不匹配」直接降级——不发必然失败的请求，也不把原因误报成 call_failed。
    // 只对「真会调 vision」的计划生效；task 缺省时实际会退 Describe（见下方
    // `plan.task.unwrap_or(VisionTask::Describe)`），所以按**实际会用**的 task 判断。
    if matches!(
        plan.outcome,
        crate::read_path::ImageOutcome::TextUnderstanding | crate::read_path::ImageOutcome::Both
    ) && let Some(tasks) = ctx.slm.as_ref().and_then(|c| c.declared_vision_tasks())
        && !tasks
            .iter()
            .any(|t| t == plan.task.unwrap_or(VisionTask::Describe).as_str())
    {
        let fallback = if ctx.upstream_vision {
            crate::notice::SlotFallback::Mechanical
        } else {
            crate::notice::SlotFallback::Metadata
        };
        plan.outcome = if ctx.upstream_vision {
            crate::read_path::ImageOutcome::Original
        } else {
            crate::read_path::ImageOutcome::Metadata
        };
        plan.task = None;
        plan.need_pixels = None;
        plan.notices.push(Notice::SlotUnavailable {
            slot: "vision".to_owned(),
            fallback,
            reason: Some(crate::capability::SlotBlocker::TaskNotSupported),
        });
    }
    // §7.3：绑定了 decide 却拿不到判定（构建未含协议客户端或调用失败）时如实告知；
    // 「判定缺失」与「判定为 unknown」是两回事，调用方需要能区分（§4.6 诚实）。
    // plan_image 在判定缺位时已产 decide 告知，这里只补原因、不重复同一条。
    fill_slot_unavailable_reasons(&mut plan.notices, ctx.slm.as_deref());
    if ruling.is_none()
        && matches!(intent, Intent::Auto | Intent::Structured | Intent::Summary)
        && !plan
            .notices
            .iter()
            .any(|n| matches!(n, Notice::SlotUnavailable { slot, .. } if slot == "decide"))
    {
        plan.notices.push(Notice::SlotUnavailable {
            slot: "decide".to_owned(),
            fallback: crate::notice::SlotFallback::Mechanical,
            reason: slot_unavailable_reason(ctx.slm.as_deref(), "decide"),
        });
    }
    Ok(Some(
        image_response(&image_input, &plan, ctx, ruling.as_ref()).await?,
    ))
}

/// 文本读取结果：编码与解码症状随正文一起流转，避免响应构造堆参数。
struct TextPayload {
    text: String,
    encoding_name: &'static str,
    had_decode_errors: bool,
    total_lines: usize,
}

/// 文本读取：按 intent 预热、解码，拦下非 UTF-16 的二进制文件。
async fn read_text(
    path: &Path,
    meta: &std::fs::Metadata,
    intent: Intent,
    ctx: &ToolContext,
) -> Result<TextPayload, ToolError> {
    // §22：按 intent 的确定性预判决定要不要预热；缓存可丢弃，
    // 命中只省 IO 与解码，不改变任何返回内容（§22.6）。
    let warm_key = crate::warm::FileKey::of(meta.modified().ok(), meta.len());
    let warm_enabled = crate::warm::predict("read", intent) == crate::warm::PreheatAction::Full
        && crate::warm::should_warm(meta.len());
    let cached = if warm_enabled {
        ctx.warm.get(path, warm_key)
    } else {
        None
    };

    let (bytes, encoding_name, text, had_decode_errors) = if let Some(w) = cached {
        (w.bytes, w.encoding_name, w.text, w.had_decode_errors)
    } else {
        let bytes = tokio::fs::read(path).await?;
        let encoding = crate::encoding::FileEncoding::detect(&bytes);
        let (text, had) = encoding.decode(&bytes);
        if warm_enabled {
            ctx.warm.put(
                path.to_path_buf(),
                crate::warm::WarmText {
                    key: warm_key,
                    bytes: bytes.clone(),
                    text: text.clone(),
                    encoding_name: encoding.name(),
                    had_decode_errors: had,
                },
            );
        }
        (bytes, encoding.name(), text, had)
    };

    // 先认编码：UTF-16 文件天然含 NUL 字节，不能按「有 NUL 即二进制」拦下。
    let is_wide = encoding_name.starts_with("UTF-16");
    if !is_wide && media::looks_binary(&bytes) {
        return Err(ToolError::BadArgument {
            code: crate::error::ErrorCode::BadArgument,
            message: format!(
                "{} 是二进制文件（{} 字节），不能按文本读取",
                path.display(),
                format_size(bytes.len())
            ),
            next_steps: vec![
                "若需处理二进制内容，用 bash 调用对应的专用工具".to_owned(),
                "确认 path 指向文本文件后重试".to_owned(),
            ],
        });
    }
    // had_decode_errors 为真说明有字节无法在该编码下解释，
    // 此时显示内容里的替换字符不是原文，必须告知调用方。
    let total_lines = text.lines().count();
    Ok(TextPayload {
        text,
        encoding_name,
        had_decode_errors,
        total_lines,
    })
}

/// 文本判定与摘要编排：规划后若摘要成功即返回响应，否则降级原文。
/// 返回 (降级后的 plan, 判定结果, 摘要响应)。
async fn prepare_text_plan(
    path: &Path,
    text: &str,
    intent: Intent,
    ctx: &ToolContext,
) -> Result<(TextPlan, Option<TextRuling>, Option<ToolResponse>), ToolError> {
    // §5.3 文本路径：L1 判定 + L2 协商；raw 不触发判定（不白烧一次模型调用）。
    let summarize_available = ctx.slm.as_ref().is_some_and(|client| {
        client.is_bound(SlotKind::Summarize)
            && client
                .source_for_slot(SlotKind::Summarize)
                .map(|source| crate::capability::source_slot_usable(source, SlotKind::Summarize))
                .unwrap_or(true)
    });
    // 文本判定不要求多模态：systemone 的 native 与通用 LLM 的 json 适配器都可用。
    let text_decide_available = ctx.slm.as_ref().is_some_and(|client| {
        client.is_bound(SlotKind::Decide)
            && client
                .source_for_slot(SlotKind::Decide)
                .map(|source| crate::capability::source_slot_usable(source, SlotKind::Decide))
                .unwrap_or(true)
    });
    let text_ruling = if matches!(intent, Intent::Auto | Intent::Summary | Intent::Structured)
        && text_decide_available
        && crate::bash_path::estimate_tokens(text) >= crate::bash_path::AUTO_SUMMARY_TOKENS
    {
        text_ruling(text, intent, ctx).await
    } else {
        None
    };
    let mut text_plan = plan_text(
        intent,
        text_ruling.as_ref().map(|ruling| &ruling.facts),
        summarize_available,
    );
    if text_plan.mode != TextMode::Raw {
        if let Some(resp) =
            text_summarize_response(path, text, ctx, &text_plan, text_ruling.as_ref()).await
        {
            return Ok((text_plan, text_ruling, Some(resp)));
        }
        // summarize 不可用 / 调用失败：按 §3.8 退编号行原文 + 告知，不编造结构化结果。
        text_plan = TextPlan {
            mode: TextMode::Raw,
            notices: vec![crate::notice::Notice::SlotUnavailable {
                slot: "summarize".to_owned(),
                fallback: crate::notice::SlotFallback::Text,
                reason: None,
            }],
        };
    }
    Ok((text_plan, text_ruling, None))
}

/// 文本响应构造：切窗口、截断治理、拼告知与 meta。
fn build_text_response(
    args: &Value,
    path: &Path,
    payload: &TextPayload,
    text_plan: &mut TextPlan,
    text_ruling: Option<&TextRuling>,
    ctx: &ToolContext,
) -> Result<ToolResponse, ToolError> {
    let lang = ctx.language;
    let text = &payload.text;
    let total_lines = payload.total_lines;
    let encoding_name = payload.encoding_name;
    let had_decode_errors = payload.had_decode_errors;
    let offset = optional_usize(args, "offset").unwrap_or(1).max(1);
    let limit = optional_usize(args, "limit");
    let with_anchor = optional_bool(args, "anchor").unwrap_or(false);

    // 先按 offset/limit 切出窗口，再对窗口做截断治理。
    let window: Vec<&str> = text
        .lines()
        .skip(offset - 1)
        .take(limit.unwrap_or(usize::MAX))
        .collect();

    if window.is_empty() {
        return Ok(
            ToolResponse::text(format!("起始行 {offset} 超过文件总行数 {total_lines}。"))
                .with_meta(json!({ "totalLines": total_lines, "offset": offset })),
        );
    }

    // §9.1：窗口首行自身超过字节上限（压缩 JSON、minified 代码）时，
    // offset 续读无能为力——截断该行，把整行落盘，pointer 进 TRUNCATED 告知。
    let single_line = if window[0].len() > ctx.limits.max_bytes {
        let line = window[0];
        let kept = truncate_line_head(line, ctx.limits.max_bytes);
        Some((kept, ctx.spill.persist("read", line)?))
    } else {
        None
    };

    let window_text = window.join("\n");
    let truncation = truncate_head(&window_text, ctx.limits);

    let shown: Vec<&str> = match &single_line {
        Some((kept, _)) => vec![*kept],
        None => truncation.content.lines().collect(),
    };
    let body = if with_anchor {
        render_anchored(&shown, offset)
    } else {
        render_numbered(&shown, offset)
    };

    let mut out = body;
    if had_decode_errors {
        out.push_str(&format!(
            "\n[警告：此文件按 {} 解码时出现无法解释的字节，\
             显示内容里的问号方块（U+FFFD）是替换字符，不是原文。]",
            encoding_name
        ));
    }
    if let Some((kept, spill)) = &single_line {
        // §4.4b：单行超长的告知带 pointer；这条路径没有可用的续读 offset。
        text_plan.notices.push(Notice::Truncated {
            kept: kept.len() as u64,
            total: window[0].len() as u64,
            unit: TruncUnit::Bytes,
            pointer: Some(spill.path.display().to_string()),
        });
    } else if truncation.truncated {
        let next = offset + shown.len();
        let reason = match truncation.truncated_by {
            Some(crate::truncate::TruncatedBy::Bytes) => tformat(
                lang,
                "已截断到 {}（字节上限）",
                &[format_size(truncation.output_bytes)],
            ),
            _ => tformat(
                lang,
                "已截断到 {} 行（行数上限）",
                &[shown.len().to_string()],
            ),
        };
        out.push_str(&tf(
            lang,
            "\n[{reason}。用 offset={next} 继续读取，文件共 {total_lines} 行。]",
            &[
                ("reason", reason),
                ("next", next.to_string()),
                ("total_lines", total_lines.to_string()),
            ],
        ));
    }

    let mut out_meta = json!({
        "path": path.display().to_string(),
        "totalLines": total_lines,
        "offset": offset,
        "shownLines": shown.len(),
        "truncated": truncation.truncated,
        "anchored": with_anchor,
        "encoding": encoding_name,
        "decodeErrors": had_decode_errors,
    });
    if let Some((_, spill)) = &single_line {
        out_meta["spill"] = json!({
            "path": spill.path.display().to_string(),
            "bytes": spill.bytes,
            "lines": spill.lines,
        });
    }
    if let Some(ruling) = text_ruling {
        out_meta["fileKind"] = json!(ruling.facts.file_kind.as_str());
        out_meta["sensitivity"] = json!(ruling.facts.sensitivity.as_str());
        if let Some(view) = ruling.facts.best_view {
            out_meta["bestView"] = json!(view.as_str());
        }
        out_meta["confidence"] = json!(round2(ruling.confidence));
        if !ruling.calibrated {
            text_plan.notices.push(Notice::Uncalibrated {
                slot: "decide".to_owned(),
                adapter: crate::notice::AdapterKind::Json,
            });
        }
    }
    fill_slot_unavailable_reasons(&mut text_plan.notices, ctx.slm.as_deref());
    if !text_plan.notices.is_empty() {
        attach_text_notices(&mut out, &mut out_meta, text_plan.notices.clone());
    }
    Ok(ToolResponse::text(out).with_meta(out_meta))
}

/// decide 对图片的 L1 判定结果（§5.3 / §7.3）。
struct ImageRuling {
    facts: ImageFacts,
    /// 本次被采纳结论所依赖的问题概率（§7.3）。
    confidence: f64,
    /// systemone 的 noul 是校准概率；外部 JSON 适配器为自报值（§3.10）。
    calibrated: bool,
}

/// 图片分支的输入快照（§22.3：同一张图只读一次，判定、组装与压缩共用这份字节）。
struct ImageInput<'a> {
    path: &'a Path,
    bytes: &'a [u8],
    dims: Option<(u32, u32)>,
    mime: &'a str,
    meta: &'a std::fs::Metadata,
}

/// 调 decide 槽位做图片 L1 判定（§5.3 七问）。任何失败返回 None，由调用方走保守路径。
async fn image_ruling(
    input: &ImageInput<'_>,
    ctx: &ToolContext,
    intent: Intent,
) -> Option<ImageRuling> {
    let client = ctx.slm.as_ref()?;
    let prepared = image_pipeline::prepare(input.bytes, input.mime, input.path).ok()?;
    let (mime_type, data_base64) = prepared.content.iter().find_map(|c| match c {
        Content::Image {
            mime_type,
            data_base64,
            ..
        } => Some((mime_type.clone(), data_base64.clone())),
        _ => None,
    })?;
    let (width, height) = match input.dims {
        Some((w, h)) => (Some(w), Some(h)),
        None => (None, None),
    };
    let decide_input = DecideInput {
        state: json!({
            "mime": input.mime,
            "size": input.meta.len(),
            "width": width,
            "height": height,
        }),
        images: Some(vec![json!(format!(
            "data:{mime_type};base64,{data_base64}"
        ))]),
        questions: image_decide_questions(),
    };
    let outcome = client.decide(&decide_input).await.ok()?;
    let facts = merge_image_answers(&outcome.output.answers)?;
    // §7.3：confidence = 本次被采纳结论所依赖的问题概率的最小值，不是全部问题的最小值。
    // auto 的结论由 need_pixels 决定；structured / summary 的结论由 image_kind 决定。
    let confidence = match intent {
        Intent::Auto => facts.need_pixels as f64,
        Intent::Structured | Intent::Summary => facts.kind_confidence as f64,
        Intent::Raw | Intent::Visual => return None,
    };
    // §15.2 判定日志：confidence 按 §7.3 口径，在归并结论后传入。
    let _ = crate::decision_log::append(
        "read",
        Some(confidence),
        client.decide_model_name().as_deref(),
        &decide_input,
        &outcome,
    )
    .await;
    Some(ImageRuling {
        facts,
        confidence,
        calibrated: outcome.calibrated,
    })
}

/// decide 对文本路径的 L1 判定结果（§5.3）。
struct TextRuling {
    facts: TextFacts,
    /// min(被选中的 file_kind 概率, 被选中的 best_view 概率)；sensitivity 只标注不参与。
    confidence: f64,
    /// systemone 的 noul 是校准概率；外部 JSON 适配器为自报值（§3.10）。
    calibrated: bool,
}

/// §5.3 / §6.4 判定样本有界：头 2000 字符 + 尾 200 字符（日志的失败信息常在尾部），
/// 中段用省略标记。判定只看这段；摘要输入仍用各自的 8000 字符窗口。
fn bounded_ruling_sample(text: &str) -> String {
    const HEAD: usize = 2000;
    const TAIL: usize = 200;
    let total = text.chars().count();
    if total <= HEAD + TAIL {
        return text.to_owned();
    }
    let head: String = text.chars().take(HEAD).collect();
    let tail: String = text.chars().skip(total - TAIL).collect();
    format!(
        "{head}
…
{tail}"
    )
}

/// 调 decide 槽位做文本路径 L1 判定（§5.3）。任何失败返回 None，调用方走原文。
/// 判定样本与问题集都按 §6.4 有界化：样本见 bounded_ruling_sample，问题集按 intent 分级。
async fn text_ruling(text: &str, intent: Intent, ctx: &ToolContext) -> Option<TextRuling> {
    let client = ctx.slm.as_ref()?;
    let bounded = bounded_ruling_sample(text);
    let input = DecideInput {
        state: json!(bounded),
        images: None,
        questions: text_decide_questions_for(intent),
    };
    let outcome = client.decide(&input).await.ok()?;
    let facts = merge_text_answers(&outcome.output.answers)?;
    // §7.3：confidence = 被采纳结论所依赖问题概率的最小值；best_view 未判定时只取 kind。
    let view_confidence = facts.view_confidence.unwrap_or(facts.kind_confidence);
    let confidence = facts.kind_confidence.min(view_confidence) as f64;
    let _ = crate::decision_log::append(
        "read",
        Some(confidence),
        client.decide_model_name().as_deref(),
        &input,
        &outcome,
    )
    .await;
    Some(TextRuling {
        facts,
        confidence,
        calibrated: outcome.calibrated,
    })
}

/// §5.3 文本路径 L2：summarize 结构化 / 摘要；失败返回 None 由调用方降级原文。
async fn text_summarize_response(
    path: &Path,
    text: &str,
    ctx: &ToolContext,
    plan: &TextPlan,
    ruling: Option<&TextRuling>,
) -> Option<ToolResponse> {
    let client = ctx.slm.as_ref()?;
    let bounded: String = text.chars().take(8000).collect();
    let mut dedup_meta = Value::Null;
    let input_text = match crate::semantic_dedup::dedup_all(ctx, &bounded).await {
        Some(dedup) => {
            dedup_meta = json!({
                "inputLines": dedup.stats.input_lines,
                "outputLines": dedup.stats.output_lines,
                "batches": dedup.stats.batches,
            });
            dedup.text
        }
        None => bounded,
    };
    let kind = ruling
        .map(|r| r.facts.file_kind)
        .unwrap_or(FileKind::Unknown);
    let schema = (plan.mode == TextMode::Structured).then(|| text_summarize_schema(kind));
    let input = SummarizeInput {
        text: input_text,
        schema,
        max_tokens: Some(600),
    };
    let outcome = client.summarize(&input).await.ok()?;
    let content = match plan.mode {
        TextMode::Structured => outcome
            .output
            .data
            .as_ref()
            .map(|data| serde_json::to_string_pretty(data).unwrap_or_default())?,
        TextMode::Summary => outcome.output.text.clone()?,
        TextMode::Raw => return None,
    };
    let mut notices = plan.notices.clone();
    let mut meta = json!({
        "path": path.display().to_string(),
        "totalLines": text.lines().count(),
        "structured": plan.mode == TextMode::Structured,
    });
    if !dedup_meta.is_null() {
        meta["dedup"] = dedup_meta;
    }
    if let Some(ruling) = ruling {
        meta["fileKind"] = json!(ruling.facts.file_kind.as_str());
        meta["sensitivity"] = json!(ruling.facts.sensitivity.as_str());
        if let Some(view) = ruling.facts.best_view {
            meta["bestView"] = json!(view.as_str());
        }
        meta["confidence"] = json!(round2(ruling.confidence));
        if !ruling.calibrated {
            notices.push(Notice::Uncalibrated {
                slot: "decide".to_owned(),
                adapter: crate::notice::AdapterKind::Json,
            });
        }
    }
    let mut body = content;
    attach_text_notices(&mut body, &mut meta, notices);
    Some(ToolResponse::text(body).with_meta(meta))
}

/// 文本路径的告知合并（content 追加 + structuredContent 同源）。
fn attach_text_notices(body: &mut String, meta: &mut Value, notices: Vec<Notice>) {
    if notices.is_empty() {
        return;
    }
    let channels = budgeted_notices(notices);
    body.push('\n');
    body.push_str(&channels.text);
    meta["notices"] = channels.structured;
    meta["noticeOverflow"] = json!(channels.overflow);
}

/// 图片分支的返回组装（§10.1 / §3.8 / §4.4b 两个通道）。
/// 一个槽位告知缺失原因时的补因规则（§4.4b）：
/// 槽位本身不可用由 `SlotBlocker` 给出；可用但本次调用失败则记 `call_failed`，
/// 不能留空——reason 是调用方的下一步判据。
fn slot_unavailable_reason(
    slm: Option<&crate::slm::SlotClient>,
    slot: &str,
) -> Option<crate::capability::SlotBlocker> {
    use crate::capability::SlotBlocker;
    let kind = match slot {
        "classify" => SlotKind::Classify,
        "rerank" => SlotKind::Rerank,
        "decide" => SlotKind::Decide,
        "summarize" => SlotKind::Summarize,
        "vision" => SlotKind::Vision,
        "embedding" => SlotKind::Embedding,
        _ => return None,
    };
    match slm {
        Some(client) => client.slot_blocker(kind).or(Some(SlotBlocker::CallFailed)),
        None => Some(SlotBlocker::Unbound),
    }
}

fn fill_slot_unavailable_reasons(notices: &mut [Notice], slm: Option<&crate::slm::SlotClient>) {
    for notice in notices.iter_mut() {
        if let Notice::SlotUnavailable { slot, reason, .. } = notice
            && reason.is_none()
        {
            *reason = slot_unavailable_reason(slm, slot);
        }
    }
}

async fn image_response(
    input: &ImageInput<'_>,
    plan: &ImagePlan,
    ctx: &ToolContext,
    ruling: Option<&ImageRuling>,
) -> Result<ToolResponse, ToolError> {
    let ImageInput {
        path,
        bytes,
        dims,
        mime,
        meta,
    } = *input;
    // 非校准概率必须标注（§3.10 / §4.4b）：decide 走外部 JSON 适配器时追加 UNCALIBRATED。
    let mut effective = plan.clone();
    if let Some(ruling) = ruling
        && !ruling.calibrated
    {
        effective.notices.push(Notice::Uncalibrated {
            slot: "decide".to_owned(),
            adapter: crate::notice::AdapterKind::Json,
        });
    }
    let plan = &effective;

    let (width, height) = match dims {
        Some((w, h)) => (Some(w), Some(h)),
        None => (None, None),
    };

    let mut resp = match plan.outcome {
        ImageOutcome::Original => {
            let mut resp = image_pipeline::prepare(bytes, mime, path)?;
            attach_notices(&mut resp, plan.notices.clone(), true);
            resp
        }
        ImageOutcome::Metadata => {
            metadata_response(path, mime, meta, width, height, plan.notices.clone(), ctx)
        }
        ImageOutcome::TextUnderstanding => {
            text_understanding_response(path, mime, meta, dims, plan, ctx, bytes).await?
        }
        // §10.1 中间区间：结构化在前、原图在后。
        ImageOutcome::Both => {
            // §4.8 并发模型：两个未依赖的动作并发提交——vision 理解（网络）与压缩
            // 原图（本地 CPU）。并发只影响延迟、不改变结果（§16.3）：下面仍按
            // 「vision 失败已退回原图则不重复追加」的同一判据组装。
            let (text_resp, original) = tokio::join!(
                text_understanding_response(path, mime, meta, dims, plan, ctx, bytes),
                async { image_pipeline::prepare(bytes, mime, path) },
            );
            let mut resp = text_resp?;
            // vision 失败时 text_understanding_response 已退回原图，不要重复追加。
            if !resp
                .content
                .iter()
                .any(|c| matches!(c, Content::Image { .. }))
            {
                resp.content.extend(original?.content);
            }
            resp
        }
    };

    if let Some(ruling) = ruling {
        resp.meta["imageKind"] = json!(ruling.facts.kind.as_str());
        resp.meta["hasText"] = json!(ruling.facts.has_text);
        if let Some(need_pixels) = plan.need_pixels {
            resp.meta["needPixels"] = json!(need_pixels.as_str());
        }
        resp.meta["confidence"] = json!(round2(ruling.confidence));
    }
    Ok(resp)
}

/// §10.1:143-162 的元信息降级页；统一走一次预算合并（§4.4b 一个事实源）。
fn metadata_response(
    path: &Path,
    mime: &str,
    meta: &std::fs::Metadata,
    width: Option<u32>,
    height: Option<u32>,
    notices: Vec<Notice>,
    ctx: &ToolContext,
) -> ToolResponse {
    let display = display_path(path, &ctx.cwd, ctx.expose_absolute);
    let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("image");
    let channels = budgeted_notices(notices);
    let facts = metadata_facts(mime, meta.len(), width, height, &display);
    let text = metadata_text(
        ctx.language,
        &channels.notices,
        file_name,
        mime,
        meta.len(),
        width.zip(height),
        &display,
    );
    let mut out_meta = facts;
    if !channels.notices.is_empty() {
        out_meta["notices"] = channels.structured;
        out_meta["noticeOverflow"] = json!(channels.overflow);
    }
    ToolResponse::text(text).with_meta(out_meta)
}

/// §10.1:114-116 / §5.3：vision 槽位做本地文本理解。
/// 图片先走压缩流水线（§10.2d），再把压缩后的 image part 交给 vision。
/// 调用失败按上游是否收图降级：收图退压缩后原图，不收图退元信息（§3.8）。
async fn text_understanding_response(
    path: &Path,
    mime: &str,
    meta: &std::fs::Metadata,
    dims: Option<(u32, u32)>,
    plan: &ImagePlan,
    ctx: &ToolContext,
    bytes: &[u8],
) -> Result<ToolResponse, ToolError> {
    let display = display_path(path, &ctx.cwd, ctx.expose_absolute);
    let (width, height) = match dims {
        Some((w, h)) => (Some(w), Some(h)),
        None => (None, None),
    };
    let prepared = image_pipeline::prepare(bytes, mime, path)?;
    let image_part = prepared.content.iter().find_map(|c| match c {
        Content::Image {
            mime_type,
            data_base64,
            ..
        } => Some((mime_type.clone(), data_base64.clone())),
        _ => None,
    });
    let Some((mime_type, data_base64)) = image_part else {
        // 压缩熔断：返回压缩器的省略说明，并附上原有告知。
        let mut resp = prepared;
        attach_notices(&mut resp, plan.notices.clone(), true);
        return Ok(resp);
    };

    let task = plan.task.unwrap_or(VisionTask::Describe);
    let input = VisionInput {
        image: json!({
            "type": "image_url",
            "image_url": { "url": format!("data:{mime_type};base64,{data_base64}") }
        }),
        task,
        query: None,
    };
    let called = match ctx.slm.as_ref() {
        Some(client) => client.vision(&input).await,
        None => Err(crate::slm::SlotCallError::NotBound {
            slot: SlotKind::Vision,
        }),
    };

    match called {
        Ok(outcome) => {
            let text = match (&outcome.output.text, &outcome.output.boxes) {
                (Some(text), _) => text.clone(),
                (None, Some(boxes)) => serde_json::to_string(boxes).unwrap_or_default(),
                (None, None) => String::new(),
            };
            let channels = budgeted_notices(plan.notices.clone());
            let mut body = String::new();
            if !channels.notices.is_empty() {
                body.push_str(&channels.text);
                body.push('\n');
            }
            body.push_str(&text);
            let mut out_meta = metadata_facts(mime, meta.len(), width, height, &display);
            out_meta["vision"] = json!({
                "task": json!(task),
                "compressedWidth": prepared.meta["width"],
                "compressedHeight": prepared.meta["height"],
                "originalWidth": prepared.meta["originalWidth"],
                "originalHeight": prepared.meta["originalHeight"],
            });
            if !channels.notices.is_empty() {
                out_meta["notices"] = channels.structured;
                out_meta["noticeOverflow"] = json!(channels.overflow);
            }
            Ok(ToolResponse::text(body).with_meta(out_meta))
        }
        Err(_) => {
            let mut notices = plan.notices.clone();
            if !notices
                .iter()
                .any(|n| matches!(n, Notice::SlotUnavailable { slot, .. } if slot == "vision"))
            {
                notices.push(Notice::SlotUnavailable {
                    slot: "vision".to_owned(),
                    fallback: if ctx.upstream_vision {
                        crate::notice::SlotFallback::Mechanical
                    } else {
                        crate::notice::SlotFallback::Metadata
                    },
                    reason: slot_unavailable_reason(ctx.slm.as_deref(), "vision"),
                });
            }
            if ctx.upstream_vision {
                let mut resp = prepared;
                attach_notices(&mut resp, notices, true);
                Ok(resp)
            } else {
                Ok(metadata_response(
                    path, mime, meta, width, height, notices, ctx,
                ))
            }
        }
    }
}

/// 把告知合并进一次返回；prepend_text 为 true 时把告知文本插到 content 首位。
fn attach_notices(resp: &mut ToolResponse, notices: Vec<Notice>, prepend_text: bool) {
    let channels = budgeted_notices(notices);
    if channels.notices.is_empty() {
        return;
    }
    if prepend_text {
        resp.content.insert(0, Content::Text(channels.text));
    }
    resp.meta["notices"] = channels.structured;
    resp.meta["noticeOverflow"] = json!(channels.overflow);
}

/// 渲染成 行号│内容 的形式，行号右对齐到 6 位。
fn render_numbered(lines: &[&str], start: usize) -> String {
    let mut out = String::with_capacity(lines.len() * 40);
    for (idx, line) in lines.iter().enumerate() {
        out.push_str(&format!("{:>6}\u{2502}{line}\n", start + idx));
    }
    out
}

/// 供测试与上层复用的截断选项构造。
pub fn limits(max_lines: usize, max_bytes: usize) -> TruncationOptions {
    TruncationOptions::new(max_lines, max_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn warm_dir(suffix: &str) -> (ToolContext, std::path::PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("tg-read-warm-{}-{suffix}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("a.txt"), "alpha\nbeta\ngamma\n").expect("write");
        let ctx = ToolContext::new(&dir).expect("ctx");
        (ctx, dir)
    }

    /// §22.6：预热只省 IO/解码，命中缓存与丢弃缓存后返回必须逐字一致。
    #[tokio::test]
    async fn warm_cache_does_not_change_return() {
        let (ctx, dir) = warm_dir("hit");
        let args = json!({ "path": "a.txt", "intent": "raw" });
        let first = run(&args, &ctx).await.expect("first read");
        assert_eq!(ctx.warm.len(), 1, "read + raw 应预热");
        let second = run(&args, &ctx).await.expect("second read");
        assert_eq!(
            format!("{:?}", first.content),
            format!("{:?}", second.content)
        );
        ctx.warm.clear();
        let third = run(&args, &ctx).await.expect("read after cache drop");
        assert_eq!(
            format!("{:?}", first.content),
            format!("{:?}", third.content)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// §22.4：read + summary 不预热。
    #[tokio::test]
    async fn summary_intent_does_not_warm() {
        let (ctx, dir) = warm_dir("summary");
        let _ = run(&json!({ "path": "a.txt", "intent": "summary" }), &ctx)
            .await
            .expect("summary read");
        assert!(ctx.warm.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
    use crate::tools::Content;
    use std::io::Write;

    fn ctx_with_file(name: &str, content: &str) -> (ToolContext, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("tg-read-{}-{}", std::process::id(), name));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let file = dir.join("f.txt");
        let mut f = std::fs::File::create(&file).expect("create");
        f.write_all(content.as_bytes()).expect("write");
        (ToolContext::new(&dir).expect("ctx"), file)
    }

    #[tokio::test]
    async fn reads_with_line_numbers() {
        let (ctx, file) = ctx_with_file("a", "alpha\nbeta\n");
        let resp = run(&json!({ "path": file.to_str().unwrap() }), &ctx)
            .await
            .expect("read ok");
        let Content::Text(body) = &resp.content[0] else {
            panic!("应返回文本")
        };
        assert!(body.contains("alpha"));
        assert!(body.contains('\u{2502}'));
        let _ = std::fs::remove_dir_all(ctx.cwd);
    }

    #[tokio::test]
    async fn honours_offset_and_limit() {
        let (ctx, file) = ctx_with_file("b", "1\n2\n3\n4\n5\n");
        let resp = run(
            &json!({ "path": file.to_str().unwrap(), "offset": 2, "limit": 2 }),
            &ctx,
        )
        .await
        .expect("read ok");
        let Content::Text(body) = &resp.content[0] else {
            panic!()
        };
        assert!(body.contains('2'));
        assert!(body.contains('3'));
        assert!(!body.contains('5'));
        let _ = std::fs::remove_dir_all(ctx.cwd);
    }

    #[tokio::test]
    async fn missing_file_is_error() {
        let (ctx, _f) = ctx_with_file("c", "x");
        let err = run(&json!({ "path": "/nonexistent/nope.txt" }), &ctx).await;
        assert!(err.is_err());
        let _ = std::fs::remove_dir_all(ctx.cwd);
    }

    /// §17.2：read 的路径参数走根校验，根外路径返回 ISOLATION_REFUSED。
    #[tokio::test]
    async fn path_outside_allowed_roots_is_refused() {
        let (ctx, _f) = ctx_with_file("guard", "x");
        let err = run(&json!({ "path": "/etc/hosts" }), &ctx)
            .await
            .unwrap_err();
        assert_eq!(crate::error::govern_error(&err).code, "ISOLATION_REFUSED");
        let _ = std::fs::remove_dir_all(ctx.cwd);
    }

    fn ctx_with_png(name: &str) -> (ToolContext, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("tg-read-img-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let file = dir.join("shot.png");
        let img = image::RgbImage::from_fn(32, 16, |x, y| image::Rgb([x as u8, y as u8, 0]));
        let mut buf = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
            .expect("png");
        std::fs::write(&file, &buf).expect("write");
        (ToolContext::new(&dir).expect("ctx"), file)
    }

    #[tokio::test]
    async fn image_without_upstream_vision_returns_actionable_metadata() {
        let (ctx, file) = ctx_with_png("meta");
        let resp = run(&json!({ "path": file.to_str().unwrap() }), &ctx)
            .await
            .expect("read ok");
        let Content::Text(body) = &resp.content[0] else {
            panic!("应为文本")
        };
        assert!(body.contains("[SLOT_UNAVAILABLE]"));
        assert!(body.contains("[图片文件] shot.png"));
        // 模型可见文案只给模型能做的；运维动作（配置槽位）不进模型上下文。
        assert!(body.contains("若你能直接查看该文件"));
        assert!(!body.contains("配置 vision 槽位后重试"));
        assert!(!body.contains("/Users/"));
        assert!(resp.content.iter().all(|c| matches!(c, Content::Text(_))));
        assert_eq!(resp.meta["kind"], json!("image"));
        assert_eq!(resp.meta["mime"], json!("image/png"));
        assert!(
            resp.meta["path"]
                .as_str()
                .unwrap()
                .starts_with("<workspace>")
        );
        assert_eq!(resp.meta["width"], json!(32));
        let _ = std::fs::remove_dir_all(ctx.cwd);
    }

    #[tokio::test]
    async fn image_with_upstream_vision_returns_original_block() {
        let (mut ctx, file) = ctx_with_png("original");
        ctx.upstream_vision = true;
        let resp = run(
            &json!({ "path": file.to_str().unwrap(), "intent": "visual" }),
            &ctx,
        )
        .await
        .expect("read ok");
        assert!(
            resp.content
                .iter()
                .any(|c| matches!(c, Content::Image { .. }))
        );
        assert!(resp.meta.get("notices").is_none());
        let _ = std::fs::remove_dir_all(ctx.cwd);
    }

    #[tokio::test]
    async fn image_structured_with_upstream_vision_degrades_with_notice() {
        let (mut ctx, file) = ctx_with_png("structured");
        ctx.upstream_vision = true;
        let resp = run(
            &json!({ "path": file.to_str().unwrap(), "intent": "structured" }),
            &ctx,
        )
        .await
        .expect("read ok");
        assert!(
            resp.content
                .iter()
                .any(|c| matches!(c, Content::Image { .. }))
        );
        let Content::Text(notice) = &resp.content[0] else {
            panic!("首块应为告知文本")
        };
        assert!(notice.contains("[SLOT_UNAVAILABLE]"));
        // §7.3：structured 需要理解结果，vision 与 decide 都不可用 → 两个缺口都如实告知。
        assert_eq!(resp.meta["notices"].as_array().unwrap().len(), 2);
        let structured_notices = resp.meta["notices"].to_string();
        assert!(
            structured_notices.contains("vision"),
            "{structured_notices}"
        );
        assert!(
            structured_notices.contains("decide"),
            "{structured_notices}"
        );
        let _ = std::fs::remove_dir_all(ctx.cwd);
    }

    #[cfg(feature = "external-protocols")]
    #[tokio::test]
    async fn image_task_not_supported_degrades_with_task_not_supported_reason() {
        // 模型声明 vision_tasks: [ocr]，但本次需要 describe（无 decide → 缺省 Describe）。
        // 必须按「能力不匹配」降级并给出 task_not_supported，而不是发起必然失败的请求、
        // 再把原因误报成 call_failed（§3.11 / §1.4.5）。
        let (mut ctx, file) = ctx_with_png("task-not-supported");
        ctx.upstream_vision = true;
        let cfg = crate::config::parse_config(
            "models:\n  llm:\n    source: openai\n    base_url: http://127.0.0.1:8090/v1\n    model: ocr-only\n    path: /tmp/model\n    serves: [vision]\n    vision_tasks: [ocr]\n",
            "test.yaml",
        )
        .expect("配置应当解析成功");
        ctx.slm = Some(std::sync::Arc::new(crate::slm::SlotClient::new(cfg)));
        let resp = run(
            &json!({ "path": file.to_str().unwrap(), "intent": "structured" }),
            &ctx,
        )
        .await
        .expect("read ok");
        // 上游收图 → 退原图，并如实告知。
        assert!(
            resp.content
                .iter()
                .any(|c| matches!(c, Content::Image { .. }))
        );
        let notices = resp.meta["notices"].to_string();
        assert!(
            notices.contains("task_not_supported"),
            "应报 task_not_supported，实际：{notices}"
        );
        assert!(
            !notices.contains("call_failed"),
            "不应把能力不匹配误报为调用失败：{notices}"
        );
        let _ = std::fs::remove_dir_all(ctx.cwd);
    }

    /// 给上下文注入一个 vision 槽位客户端（默认构建没有 external-protocols，
    /// 真实调用会返回 ClientUnavailable；这里只验证编排与降级）。
    fn set_vision_client(ctx: &mut ToolContext, source: &str) {
        let cfg = crate::config::parse_config(
            &format!(
                "models:\n  llm:\n    source: {source}\n    base_url: http://127.0.0.1:8090/v1\n    model: demo\n    path: /tmp/model\n    serves: [vision]\n"
            ),
            "test.yaml",
        )
        .expect("配置应当解析成功");
        ctx.slm = Some(std::sync::Arc::new(crate::slm::SlotClient::new(cfg)));
    }

    /// 同时绑定 decide（systemone）与 vision（openai）的上下文；
    /// 默认构建下两次真实调用都会降级，用于验证编排与保守路径。
    #[cfg(not(feature = "external-protocols"))]
    fn set_decide_and_vision_slots(ctx: &mut ToolContext) {
        let cfg = crate::config::parse_config(
            "models:\n  llm:\n    source: openai\n    base_url: http://127.0.0.1:8090/v1\n    model: demo\n    path: /tmp/model\n    serves: [vision]\n  jev:\n    source: systemone\n    base_url: http://127.0.0.1:8090/v1\n    model: demo\n    serves: [decide]\n",
            "test.yaml",
        )
        .expect("配置应当解析成功");
        ctx.slm = Some(std::sync::Arc::new(crate::slm::SlotClient::new(cfg)));
    }

    fn text_blocks(resp: &ToolResponse) -> Vec<&str> {
        resp.content
            .iter()
            .filter_map(|c| match c {
                Content::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect()
    }

    /// §10.1:114-116：上游不收图 + vision 已绑定 → 尝试本地理解；
    /// 调用失败按 §3.8 退元信息，并如实告知 vision 缺口。
    /// （raw 不触发判定，decide 不参与，因此这里不要求 decide 告知。）
    #[tokio::test]
    async fn image_without_upstream_vision_and_vision_slot_falls_back_to_metadata() {
        let (mut ctx, file) = ctx_with_png("meta-vision");
        set_vision_client(&mut ctx, "openai");
        let resp = run(&json!({ "path": file.to_str().unwrap() }), &ctx)
            .await
            .expect("read ok");
        assert!(
            resp.content.iter().all(|c| matches!(c, Content::Text(_))),
            "上游不收图时不应返回 image block"
        );
        let body = text_blocks(&resp).join("\n");
        assert!(body.contains("slot=vision"), "{body}");
        assert!(body.contains("fallback=metadata"), "{body}");
        let _ = std::fs::remove_dir_all(ctx.cwd);
    }

    /// §5.3 协商表：structured 请求 + 上游收图 + vision 已绑定 → 本地理解；
    /// 调用失败退压缩后原图（不是元信息），并告知 vision 降级。
    #[tokio::test]
    async fn image_structured_with_upstream_vision_and_vision_slot_falls_back_to_original() {
        let (mut ctx, file) = ctx_with_png("structured-fallback");
        ctx.upstream_vision = true;
        set_vision_client(&mut ctx, "openai");
        let resp = run(
            &json!({ "path": file.to_str().unwrap(), "intent": "structured" }),
            &ctx,
        )
        .await
        .expect("read ok");
        assert!(
            resp.content
                .iter()
                .any(|c| matches!(c, Content::Image { .. })),
            "上游收图时 vision 失败应退回原图"
        );
        let body = text_blocks(&resp).join("\n");
        assert!(body.contains("slot=vision"), "{body}");
        assert!(body.contains("fallback=mechanical"), "{body}");
        let _ = std::fs::remove_dir_all(ctx.cwd);
    }

    /// §10.1：auto 的 need_pixels 依赖 decide；decide 未接入时保守给原图，
    /// 告知缺的是 decide，而不是谎报 vision 不可用。
    #[tokio::test]
    async fn image_auto_with_upstream_vision_and_vision_slot_keeps_original_with_decide_notice() {
        let (mut ctx, file) = ctx_with_png("auto-decide");
        ctx.upstream_vision = true;
        set_vision_client(&mut ctx, "openai");
        let resp = run(
            &json!({ "path": file.to_str().unwrap(), "intent": "auto" }),
            &ctx,
        )
        .await
        .expect("read ok");
        assert!(
            resp.content
                .iter()
                .any(|c| matches!(c, Content::Image { .. })),
            "auto 在 need_pixels 未判定时应给原图"
        );
        let body = text_blocks(&resp).join("\n");
        assert!(body.contains("slot=decide"), "{body}");
        assert!(body.contains("fallback=mechanical"), "{body}");
        let _ = std::fs::remove_dir_all(ctx.cwd);
    }

    /// 同时绑定 decide 与 vision：默认构建下两次外部调用都不可用，
    /// auto 必须优雅降级为原图，且不伪造 imageKind / confidence。
    ///
    /// 启用 `external-protocols` 后这条路径会真实发起 HTTP 调用，单测不再覆盖
    /// （真实链路见 §14 的实测记录）。
    #[cfg(not(feature = "external-protocols"))]
    #[tokio::test]
    async fn image_auto_with_decide_and_vision_slots_degrades_to_original() {
        let (mut ctx, file) = ctx_with_png("auto-both-slots");
        ctx.upstream_vision = true;
        set_decide_and_vision_slots(&mut ctx);
        let resp = run(
            &json!({ "path": file.to_str().unwrap(), "intent": "auto" }),
            &ctx,
        )
        .await
        .expect("read ok");
        assert!(
            resp.content
                .iter()
                .any(|c| matches!(c, Content::Image { .. })),
            "判定不可用时 auto 应给原图"
        );
        assert!(
            resp.meta.get("imageKind").is_none(),
            "判定失败不应伪造 imageKind"
        );
        let body = text_blocks(&resp).join("\n");
        assert!(body.contains("slot=decide"), "{body}");
        let _ = std::fs::remove_dir_all(ctx.cwd);
    }

    /// §10.1 中间区间（Both）：结构化在前、原图在后；vision 失败时退回原图，
    /// 但决定判定产出的 meta 仍要如实写入。
    #[tokio::test]
    async fn image_both_plan_returns_original_with_ruling_meta() {
        let (mut ctx, file) = ctx_with_png("both-plan");
        ctx.upstream_vision = true;
        set_vision_client(&mut ctx, "openai");
        let facts = ImageFacts {
            kind: crate::read_path::ImageKind::Chart,
            kind_confidence: 0.8,
            has_text: true,
            need_pixels: 0.7084,
        };
        let plan = plan_image(Intent::Auto, true, true, Some(&facts));
        assert_eq!(plan.outcome, ImageOutcome::Both);
        let ruling = ImageRuling {
            facts,
            confidence: 0.7769,
            calibrated: true,
        };
        let meta = std::fs::metadata(&file).expect("meta");
        let bytes = std::fs::read(&file).expect("bytes");
        let dims = image_pipeline::dimensions(&bytes);
        let input = ImageInput {
            path: &file,
            bytes: &bytes,
            dims,
            mime: "image/png",
            meta: &meta,
        };
        let resp = image_response(&input, &plan, &ctx, Some(&ruling))
            .await
            .expect("image response");
        assert!(
            resp.content
                .iter()
                .any(|c| matches!(c, Content::Image { .. })),
            "vision 失败时 Both 应退回原图"
        );
        assert_eq!(resp.meta["imageKind"], json!("chart"));
        // needPixels 输出决策档位，confidence 只保留两位小数（§4.7 输出密度）。
        assert_eq!(resp.meta["needPixels"], json!("both"));
        assert_eq!(resp.meta["confidence"], json!(0.78));
        let _ = std::fs::remove_dir_all(ctx.cwd);
    }

    /// §9.1：单行超长（压缩 JSON / minified 代码）——截断该行、整行落盘、给 pointer。
    #[tokio::test]
    async fn single_line_over_byte_limit_is_truncated_and_spilled() {
        let long = "x".repeat(500);
        let (mut ctx, file) = ctx_with_file("single-line", &format!("{long}\n"));
        ctx.limits = limits(2000, 100);
        let resp = run(
            &json!({ "path": file.to_str().unwrap(), "intent": "raw" }),
            &ctx,
        )
        .await
        .expect("read ok");
        let Content::Text(body) = &resp.content[0] else {
            panic!("应为文本")
        };
        assert!(
            body.contains(&format!("     1\u{2502}{}", "x".repeat(100))),
            "应保留字节上限内的前缀：{body}"
        );
        assert!(
            !body.contains(&"x".repeat(101)),
            "超限部分不应出现在 content：{body}"
        );
        assert!(
            !body.contains("offset="),
            "单行超长没有可用的续读 offset：{body}"
        );
        assert!(body.contains("[TRUNCATED]"), "{body}");
        assert!(body.contains("kept=100"), "{body}");
        assert!(body.contains("total=500"), "{body}");
        assert!(body.contains("unit=bytes"), "{body}");
        assert_eq!(resp.meta["truncated"], json!(true));
        assert_eq!(resp.meta["shownLines"], json!(1));
        let spill_path = resp.meta["spill"]["path"].as_str().expect("spill 指针");
        assert!(body.contains(&format!("pointer={spill_path}")), "{body}");
        assert_eq!(resp.meta["spill"]["bytes"], json!(500));
        let spilled = std::fs::read_to_string(spill_path).expect("读回落盘文件");
        assert_eq!(spilled, long, "落盘的应是整行，不是截断后的片段");
        let _ = std::fs::remove_dir_all(ctx.cwd);
    }

    /// §9.1：普通多行文件仍走 offset 续读，不落盘。
    #[tokio::test]
    async fn multi_line_truncation_keeps_offset_hint_without_spill() {
        let text = (1..=10)
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (mut ctx, file) = ctx_with_file("multi-line", &format!("{text}\n"));
        ctx.limits = limits(3, 1024);
        let resp = run(
            &json!({ "path": file.to_str().unwrap(), "intent": "raw" }),
            &ctx,
        )
        .await
        .expect("read ok");
        let Content::Text(body) = &resp.content[0] else {
            panic!("应为文本")
        };
        assert!(body.contains("line3"), "{body}");
        assert!(!body.contains("line4"), "行数上限外不应出现：{body}");
        assert!(
            body.contains("offset=4"),
            "多行截断应给 offset 续读提示：{body}"
        );
        assert!(!body.contains("[TRUNCATED]"), "{body}");
        assert!(resp.meta.get("spill").is_none(), "多行截断不落盘（§9.1）");
        assert_eq!(resp.meta["truncated"], json!(true));
        let _ = std::fs::remove_dir_all(ctx.cwd);
    }

    /// §9.1：单行未超阈值不受影响。
    #[tokio::test]
    async fn short_single_line_is_untouched() {
        let line = "y".repeat(50);
        let (mut ctx, file) = ctx_with_file("short-line", &format!("{line}\n"));
        ctx.limits = limits(2000, 100);
        let resp = run(
            &json!({ "path": file.to_str().unwrap(), "intent": "raw" }),
            &ctx,
        )
        .await
        .expect("read ok");
        let Content::Text(body) = &resp.content[0] else {
            panic!("应为文本")
        };
        assert!(body.contains(&line), "未超阈值应原样返回：{body}");
        assert!(!body.contains("[TRUNCATED]"), "{body}");
        assert!(resp.meta.get("spill").is_none());
        assert_eq!(resp.meta["truncated"], json!(false));
        let _ = std::fs::remove_dir_all(ctx.cwd);
    }
}
