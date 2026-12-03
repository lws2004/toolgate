//! daemon 接缝集成测试：走真实 Unix socket + 手写 HTTP，验证 govern / pre / health。

use std::time::Duration;

use std::io::{Read, Write};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

fn socket_path(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("toolgate-daemon-{tag}-{}.sock", std::process::id()))
}

async fn connect(socket: &std::path::Path) -> UnixStream {
    for _ in 0..100 {
        if let Ok(s) = UnixStream::connect(socket).await {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("连接 daemon 超时");
}

async fn request(socket: &std::path::Path, method: &str, path: &str, body: &str) -> String {
    let mut s = connect(socket).await;
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = String::new();
    s.read_to_string(&mut buf).await.unwrap();
    buf
}

fn body_of(resp: &str) -> &str {
    resp.split("\r\n\r\n").nth(1).unwrap_or("")
}

#[tokio::test]
async fn health_govern_and_pre_over_socket() {
    let socket = socket_path("it");
    let _ = std::fs::remove_file(&socket);
    let sock = socket.clone();
    tokio::spawn(async move {
        let _ = toolgate_daemon::serve(&sock).await;
    });

    // health
    let resp = request(&socket, "GET", "/health", "").await;
    assert!(resp.starts_with("HTTP/1.1 200"), "resp={resp}");
    assert!(body_of(&resp).contains("\"ok\":true"));

    // govern: 短文本 → pass_through
    let gov =
        r#"{"source":{"kind":"tool","tool":"read"},"content":[{"type":"text","text":"hello"}]}"#;
    let resp = request(&socket, "POST", "/govern", gov).await;
    assert!(resp.starts_with("HTTP/1.1 200"), "resp={resp}");
    assert!(body_of(&resp).contains("pass_through"));

    // pre: 新文件无指纹 → allow
    let dir = std::env::temp_dir().join(format!("toolgate-daemon-pre-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let target = dir.join("new.txt");
    let pre_body = format!(
        r#"{{"ops":[{{"op":"write","path":{},"payload":"x"}}]}}"#,
        serde_json::to_string(&target.display().to_string()).unwrap()
    );
    let resp = request(&socket, "POST", "/pre", &pre_body).await;
    assert!(resp.starts_with("HTTP/1.1 200"), "resp={resp}");
    assert!(
        body_of(&resp).contains("\"decision\":\"allow\""),
        "resp={resp}"
    );

    let _ = std::fs::remove_file(&socket);
}

/// 假委派服务：收一次 POST，回固定 ok 文本（独立 OS 线程，避免与阻塞客户端争运行时线程）。
fn spawn_fake_delegate(path: std::path::PathBuf) {
    let _ = std::fs::remove_file(&path);
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let mut s = match conn {
                Ok(v) => v,
                // accept 可能被信号中断（EINTR）；不能因此关闭整个假服务，否则客户端会立刻连接失败。
                Err(_) => continue,
            };
            let mut tmp = [0u8; 8192];
            let _ = s.read(&mut tmp);
            let body = br#"{"ok":true,"text":"OCR: hi","model":"m1"}"#;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(head.as_bytes());
            let _ = s.write_all(body);
            let _ = s.flush();
        }
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn govern_delegates_vision_over_socket() {
    let del_sock = socket_path("delegate");
    spawn_fake_delegate(del_sock.clone());

    let socket = socket_path("it-del");
    let _ = std::fs::remove_file(&socket);
    let sock = socket.clone();
    tokio::spawn(async move {
        let _ = toolgate_daemon::serve(&sock).await;
    });

    let endpoint = format!("unix:{}", del_sock.display());
    let gov = format!(
        r#"{{"source":{{"kind":"tool","tool":"web_fetch"}},"content":[{{"type":"image","mimeType":"image/png","attachmentId":"abc","bytes":100,"width":10,"height":10}}],"intent":"summary","policy":{{"delegate":{{"endpoint":{},"token":"tok"}}}}}}"#,
        serde_json::to_string(&endpoint).unwrap()
    );
    let resp = request(&socket, "POST", "/govern", &gov).await;
    assert!(resp.starts_with("HTTP/1.1 200"), "resp={resp}");
    let body = body_of(&resp);
    assert!(body.contains("OCR: hi"), "body={body}");
    assert!(body.contains("\"delegated\":true"), "body={body}");
    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&del_sock);
}

/// /stats 是只读聚合计数（§18.7）：不改变 govern 行为，只记录形状、字节、估算 token、耗时与降级。
#[tokio::test]
async fn stats_reports_totals_shapes_and_degradations() {
    let socket = socket_path("stats");
    let _ = std::fs::remove_file(&socket);
    let sock = socket.clone();
    tokio::spawn(async move {
        let _ = toolgate_daemon::serve(&sock).await;
    });

    // 空统计：尚未有请求。
    let resp = request(&socket, "GET", "/stats", "").await;
    assert!(resp.starts_with("HTTP/1.1 200"), "resp={resp}");
    let v: serde_json::Value = serde_json::from_str(body_of(&resp)).unwrap();
    assert_eq!(v["totals"]["requests"], 0, "stats={v}");
    assert_eq!(v["totals"]["avgLatencyMs"], 0, "stats={v}");
    assert_eq!(v["totals"]["estTokensIn"], 0, "stats={v}");
    assert_eq!(v["totals"]["estTokensOut"], 0, "stats={v}");
    assert_eq!(v["totals"]["estSavedTokens"], 0, "stats={v}");
    assert_eq!(v["totals"]["p95LatencyMs"], 0, "stats={v}");

    // 一次 pass_through。
    let gov = r#"{"source":{"kind":"tool","tool":"read"},"content":[{"type":"text","text":"hello"}]}"#;
    let resp = request(&socket, "POST", "/govern", gov).await;
    assert!(resp.starts_with("HTTP/1.1 200"), "resp={resp}");

    // 一次 listing：1500 行超过候选上限 → rerank 走确定性兜底（SLOT_UNAVAILABLE）。
    let lines: Vec<String> = (0..1500)
        .map(|i| format!("- item {i} src/lib.rs:{i}:1: note"))
        .collect();
    let gov = serde_json::json!({
        "source": {"kind": "tool", "tool": "grep"},
        "content": [{"type": "text", "text": lines.join("\n")}]
    });
    let resp = request(&socket, "POST", "/govern", &gov.to_string()).await;
    assert!(resp.starts_with("HTTP/1.1 200"), "resp={resp}");
    assert!(body_of(&resp).contains("listing"), "resp={resp}");

    let resp = request(&socket, "GET", "/stats", "").await;
    let v: serde_json::Value = serde_json::from_str(body_of(&resp)).unwrap();
    assert_eq!(v["totals"]["requests"], 2, "stats={v}");
    assert!(v["totals"]["bytesIn"].as_u64().unwrap() > 0, "stats={v}");
    // §18.7：4 B/token 折算，估算 token 与字节同源；清单压缩后 estSavedTokens 应为正。
    assert_eq!(
        v["totals"]["estTokensIn"],
        v["totals"]["bytesIn"].as_u64().unwrap() / 4,
        "stats={v}"
    );
    assert_eq!(
        v["totals"]["estTokensOut"],
        v["totals"]["bytesOut"].as_u64().unwrap() / 4,
        "stats={v}"
    );
    // 净省符号取决于样本（短文本返回的 meta 可能大于请求），只校验字段为数值且等式成立。
    let saved = v["totals"]["estSavedTokens"].as_i64().unwrap();
    assert_eq!(
        saved,
        v["totals"]["estTokensIn"].as_u64().unwrap() as i64
            - v["totals"]["estTokensOut"].as_u64().unwrap() as i64,
        "stats={v}"
    );
    // 有 2 个样本时 P95 取较大者；字段须为数值（延迟可能不足 1ms 而为 0）。
    assert!(v["totals"]["p95LatencyMs"].is_u64(), "stats={v}");
    assert!(
        v["byShape"]["listing"]["requests"].as_u64().unwrap() >= 1,
        "stats={v}"
    );
    assert!(
        v["byShape"]["listing"]["estTokensIn"].as_u64().unwrap() > 0,
        "stats={v}"
    );
    assert!(
        v["degradations"]["SLOT_UNAVAILABLE:rerank"]
            .as_u64()
            .unwrap()
            >= 1,
        "stats={v}"
    );
    // §7.3 状态真实性：未参与本次治理的槽位报「绑定态」（ready / unavailable 视配置而定），
    // 不再一律记 unavailable，故这里只断言六键结构完整且 rerank 未被误标为实际调用。
    for key in ["classify", "decide", "embedding", "rerank", "summarize", "vision"] {
        assert!(v["slots"][key].is_object(), "stats={v}");
    }
    assert_eq!(v["slots"]["rerank"]["local"], 0, "stats={v}");
    assert_eq!(v["slots"]["rerank"]["delegated"], 0, "stats={v}");

    let _ = std::fs::remove_file(&socket);
}

/// §18.7：能力诊断是只读面，六槽位必齐，缺失项带可执行下一步。
#[tokio::test]
async fn capabilities_reports_all_six_slots_over_socket() {
    let socket = socket_path("capabilities");
    let _ = std::fs::remove_file(&socket);
    let sock = socket.clone();
    tokio::spawn(async move {
        let _ = toolgate_daemon::serve(&sock).await;
    });

    let resp = request(&socket, "GET", "/capabilities", "").await;
    assert!(resp.starts_with("HTTP/1.1 200"), "resp={resp}");
    let v: serde_json::Value = serde_json::from_str(body_of(&resp)).unwrap();
    assert_eq!(v["ok"], true, "v={v}");
    assert_eq!(v["configReload"], "restart-required", "v={v}");
    let available = v["available"].as_array().expect("available 数组");
    let missing = v["missing"].as_array().expect("missing 数组");
    assert_eq!(available.len() + missing.len(), 6, "v={v}");
    for item in missing {
        assert!(
            item.get("reason").and_then(|r| r.as_str()).is_some_and(|s| !s.is_empty()),
            "missing 项缺 reason: {item}"
        );
        assert!(
            item.get("nextSteps")
                .and_then(|n| n.as_array())
                .is_some_and(|a| !a.is_empty()),
            "missing 项缺 nextSteps: {item}"
        );
    }

    let _ = std::fs::remove_file(&socket);
}

/// §18.7 显式验证端点：响应形状固定（三态 outcome），不报错。
#[tokio::test]
async fn capabilities_verify_reports_fixed_shape() {
    let socket = socket_path("capabilities-verify");
    let _ = std::fs::remove_file(&socket);
    let sock = socket.clone();
    tokio::spawn(async move {
        let _ = toolgate_daemon::serve(&sock).await;
    });

    let resp = request(&socket, "POST", "/capabilities/verify", r#"{"slots":["decide"]}"#).await;
    assert!(resp.starts_with("HTTP/1.1 200"), "resp={resp}");
    let v: serde_json::Value = serde_json::from_str(body_of(&resp)).unwrap();
    assert_eq!(v["ok"], true, "v={v}");
    let results = v["results"].as_array().expect("results 数组");
    assert_eq!(results.len(), 1, "v={v}");
    assert_eq!(results[0]["slot"], "decide", "v={v}");
    let outcome = results[0]["outcome"].as_str().expect("outcome 字符串");
    assert!(matches!(outcome, "verified" | "failed" | "skipped"), "v={v}");
    assert!(results[0]["state"].as_str().is_some_and(|s| !s.is_empty()), "v={v}");
    // failed / skipped 必须带可行动原因；verified 可不带。
    if outcome != "verified" {
        assert!(results[0]["reason"].as_str().is_some_and(|s| !s.is_empty()), "v={v}");
    }

    let _ = std::fs::remove_file(&socket);
}
