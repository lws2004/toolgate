//! 表格结构识别 worker（§4.0a 视觉处理器 / §19.6 可选层 `vision-native-table`）。
//!
//! 独立二进制，由 daemon 按需 spawn（方案：子进程 worker）。主 daemon 不含
//! oar-ocr / ONNX Runtime，默认构建仍是纯 Rust 单二进制（§19.3）；ORT 的
//! native 崩溃只死本进程，daemon 存活并降级（§18.1）。
//!
//! 协议：stdin 每行一个 JSON 请求 `{"image":"<base64>"}`，
//! stdout 每行一个 JSON 响应 `{"ok":true,"markdown":"..."}` 或
//! `{"ok":false,"error":"..."}`。模型只加载一次，进程常驻复用。

use std::io::{BufRead, Write};

use base64::Engine as _;
use oar_ocr::prelude::{OARStructure, OARStructureBuilder};
use serde_json::{Value, json};

fn main() {
    // 模型只加载一次；失败直接退出，daemon 据非零退出码降级。
    let structure = match build_structure() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("toolgate-table: 初始化失败: {e}");
            std::process::exit(1);
        }
    };

    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let resp = handle(&structure, &line);
        if writeln!(stdout, "{resp}").is_err() || stdout.flush().is_err() {
            break;
        }
    }
}

/// 构建 PP-StructureV3 栈。`TOOLGATE_TABLE_FORCE=wired` 强制有线表格路径（绕过分类）。
fn build_structure() -> Result<OARStructure, oar_ocr::core::OCRError> {
    if std::env::var("TOOLGATE_TABLE_FORCE").as_deref() == Ok("wired") {
        return OARStructureBuilder::new("pp-doclayoutv3.onnx")
            .layout_model_name("PP-DocLayoutV3")
            .with_ocr(
                "pp-ocrv6_tiny_det.onnx",
                "pp-ocrv6_tiny_rec.onnx",
                "ppocrv6_tiny_dict.txt",
            )
            .with_table_classification("pp-lcnet_x1_0_table_cls.onnx")
            .with_table_cell_detection("rt-detr-l_wired_table_cell_det.onnx", "wired")
            .with_table_structure_recognition("slanext_wired.onnx", "wired")
            .table_structure_dict_path("table_structure_dict_ch.txt")
            .build();
    }
    OARStructureBuilder::pp_structurev3().build()
}

/// 按 `TOOLGATE_TABLE_SCALE` 放大图片（默认 1.0，用于验证小图/细线是否影响检测）。
fn maybe_scale(bytes: &[u8], scale: f64) -> Vec<u8> {
    if scale <= 1.0 {
        return bytes.to_vec();
    }
    let Ok(img) = image::load_from_memory(bytes) else {
        return bytes.to_vec();
    };
    let (w, h) = (img.width(), img.height());
    let scaled = img.resize(
        (w as f64 * scale) as u32,
        (h as f64 * scale) as u32,
        image::imageops::FilterType::Lanczos3,
    );
    let mut buf = Vec::new();
    if scaled
        .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
        .is_ok()
    {
        buf
    } else {
        bytes.to_vec()
    }
}

fn handle(structure: &OARStructure, line: &str) -> Value {
    let req: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => return json!({ "ok": false, "error": format!("bad json: {e}") }),
    };
    let Some(b64) = req.get("image").and_then(Value::as_str) else {
        return json!({ "ok": false, "error": "missing image" });
    };
    let bytes = match base64::engine::general_purpose::STANDARD.decode(b64) {
        Ok(b) => b,
        Err(e) => return json!({ "ok": false, "error": format!("bad base64: {e}") }),
    };
    let scale = std::env::var("TOOLGATE_TABLE_SCALE")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(1.0);
    let bytes = maybe_scale(&bytes, scale);
    let img = match oar_ocr::utils::image::load_image_from_memory(&bytes) {
        Ok(i) => i,
        Err(e) => return json!({ "ok": false, "error": format!("decode: {e}") }),
    };
    match structure.predict_image(img) {
        Ok(r) => json!({ "ok": true, "markdown": r.to_markdown() }),
        Err(e) => json!({ "ok": false, "error": format!("predict: {e}") }),
    }
}
