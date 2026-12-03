//! 本地 OCR 引擎实测探针（§19.6 可选层 `vision-native`）。
//!
//! 用法：`cargo run -p toolgate-daemon --features vision-native --example ocr_probe -- <图片> [<图片>...]`
//!
//! 走与 daemon 相同的编排（切块 → 识别 → 复核判定），输出文字与观测值，
//! 供 §4.0a / E.8 的实测复现。

use std::sync::Mutex;

use rusto::DetectTextBuilderExt;
use toolgate_core::media::ocr::{OcrEngine, OcrLine, run_ocr};

struct RustoEngine {
    inner: Mutex<rusto::RustO>,
}

impl RustoEngine {
    fn new() -> Option<Self> {
        rusto::init();
        let cfg =
            rusto::download::parse_config_with_auto_download(r#"{"model":"ppocrv6-tiny"}"#).ok()?;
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

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--layout") {
        for p in &args[1..] {
            layout_probe(p);
        }
        return;
    }
    if args.first().map(String::as_str) == Some("--bbox") {
        for p in &args[1..] {
            let bytes = std::fs::read(p).unwrap();
            let eng = RustoEngine::new().unwrap();
            if let Some(lines) = eng.recognize(&bytes) {
                for l in &lines {
                    println!("x={:6.1} y={:6.1} w={:5.1} h={:4.1} | {}", l.bbox[0], l.bbox[1], l.bbox[2], l.bbox[3], l.text);
                }
            }
        }
        return;
    }
    let paths: Vec<String> = args;
    if paths.is_empty() {
        eprintln!("用法: ocr_probe <图片> [<图片>...]");
        std::process::exit(2);
    }
    let engine = RustoEngine::new().expect("OCR 引擎初始化失败（模型下载失败？）");
    for path in &paths {
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) => {
                println!("== {path} == 读取失败: {e}");
                continue;
            }
        };
        let started = std::time::Instant::now();
        match run_ocr(&engine, &bytes) {
            Some(out) => {
                println!("== {path} ==");
                println!("{}", out.text);
                println!(
                    "-- meta: {} （wall {}ms）",
                    out.to_meta(),
                    started.elapsed().as_millis()
                );
            }
            None => println!("== {path} == 无文字 / 引擎失败"),
        }
    }
}

// ---- layout 实测（表格区域检测，§5.3 引擎编排）----
// 用法：ocr_probe --layout <图片>
// 单独实现以验证 rusto 的 PicoDet layout 是否可用（表格结构识别后处理为桩，
// 见 rusto-core table.rs 的 postprocess_rtdetr/postprocess_slanet）。
#[allow(dead_code)]
fn layout_probe(path: &str) {
    use rusto::DetectTextBuilderExt;
    rusto::init();
    let cfg = match rusto::download::parse_config_with_auto_download(
        r#"{"model":"ppocrv6-tiny","use_layout":true,"layoutVariant":"cdla"}"#,
    ) {
        Ok(c) => c,
        Err(e) => {
            println!("layout 配置失败: {e}");
            return;
        }
    };
    let mut engine = match rusto::RustO::initialize(cfg) {
        Ok(e) => e,
        Err(e) => {
            println!("layout 引擎初始化失败: {e}");
            return;
        }
    };
    let started = std::time::Instant::now();
    match engine
        .detect_text_builder(rusto::ImageSource::Path(path.into()))
        .with_layout_reading(true)
        .run_blocks()
    {
        Ok(blocks) => {
            println!("== {path} == layout blocks={} （{}ms）", blocks.len(), started.elapsed().as_millis());
            for b in &blocks {
                println!("[{:?}] {}", b.layout_type, b.text().replace('\n', " / "));
            }
        }
        Err(e) => println!("layout 识别失败: {e}"),
    }
}
