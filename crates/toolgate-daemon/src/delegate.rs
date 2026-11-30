//! 反向委派客户端（§18.7）：把单条内容回投宿主会话模型。
//!
//! core 只定义 `Delegate` trait，本文件给出 daemon 侧实现：支持
//! `unix:/abs.sock` 与 `http://127.0.0.1:port` 两种回环端点；同步阻塞 + 超时，
//! 失败即返回 Err，让 core 降级到 L0（§3.8 / §4.6）。

use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use serde_json::{Value, json};
use toolgate_core::govern::Delegate;

/// 单次委派的超时与输出预算（由 daemon 决定，宿主不得无上限）。
/// 超时取 50s：会话模型对被采样到 32 KiB 的长文摘要波动较大（700 行实测 12–29 s），
/// 28 s 会偶发超时降级；intent=summary 在适配器侧走 120 s 档（不受长文档 30 s 限制），故放宽到 50 s。
/// 输出 8192 token：推理模型即使强制最低档 low 仍消耗思考预算；512/1024 空返回、4096 对较长样本
/// 仍偶发空返回或超时，8192 稳定（700/1200 行实测 12–29 s，摘要 2–2.5 KB）。
const TIMEOUT: Duration = Duration::from_secs(50);
const MAX_OUTPUT_TOKENS: u32 = 8192;

/// 默认委派实现：按 `policy.delegate.endpoint` 建立回环连接，POST /delegate。
pub struct HttpDelegate;

impl Delegate for HttpDelegate {
    fn call(
        &self,
        endpoint: &str,
        task: &str,
        token: Option<&str>,
        input: Value,
    ) -> Result<Value, String> {
        // toolgate 使用模型一律关闭思考：让宿主适配器不要继承会话推理档，
        // 避免思考 token 占满输出预算导致长文摘要空返回（§18.7）。
        let payload = json!({
            "task": task,
            "token": token,
            "input": input,
            "bounds": { "maxOutputTokens": MAX_OUTPUT_TOKENS, "timeoutMs": TIMEOUT.as_millis() as u64 },
            "options": { "noThinking": true },
        });
        let body = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
        let response = post(endpoint, "/delegate", &body)?;
        serde_json::from_slice::<Value>(&response).map_err(|e| format!("委派响应非 JSON：{e}"))
    }
}

/// 发送一个极简 HTTP/1.1 POST，返回响应体。
fn post(endpoint: &str, path: &str, body: &[u8]) -> Result<Vec<u8>, String> {
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    if let Some(sock) = endpoint.strip_prefix("unix:") {
        let mut stream =
            UnixStream::connect(sock).map_err(|e| format!("连接委派 socket 失败：{e}"))?;
        stream.set_read_timeout(Some(TIMEOUT)).ok();
        stream.set_write_timeout(Some(TIMEOUT)).ok();
        exchange(&mut stream, &head, body)
    } else if let Some(rest) = endpoint.strip_prefix("http://") {
        let authority = rest.split('/').next().unwrap_or(rest);
        let mut stream =
            TcpStream::connect(authority).map_err(|e| format!("连接委派端口失败：{e}"))?;
        stream.set_read_timeout(Some(TIMEOUT)).ok();
        stream.set_write_timeout(Some(TIMEOUT)).ok();
        exchange(&mut stream, &head, body)
    } else {
        Err(format!("不支持的委派端点：{endpoint}"))
    }
}

fn exchange<S: Read + Write>(stream: &mut S, head: &str, body: &[u8]) -> Result<Vec<u8>, String> {
    stream
        .write_all(head.as_bytes())
        .map_err(|e| format!("写委派请求头失败：{e}"))?;
    stream
        .write_all(body)
        .map_err(|e| format!("写委派请求体失败：{e}"))?;
    stream.flush().ok();
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("读委派响应失败：{e}"))?;
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "委派响应缺少头体分隔".to_owned())?;
    decode_http_body(&raw[..split], &raw[split + 4..])
}

/// 按 RFC 7230 解码分块传输体；响应头未声明 chunked 时原样返回。
/// Node 的 http.Server 对未设置 Content-Length 的响应默认使用
/// Transfer-Encoding: chunked，若不解析会把块长度/边界混入 JSON，导致反序列化失败
/// 进而委派静默降级为 L0 截断（§18.7 委派链路空返回的真因之一）。
fn decode_http_body(head: &[u8], body: &[u8]) -> Result<Vec<u8>, String> {
    let head_lc = String::from_utf8_lossy(head).to_ascii_lowercase();
    if !head_lc.contains("transfer-encoding: chunked") {
        return Ok(body.to_vec());
    }
    let mut out = Vec::with_capacity(body.len());
    let mut rest = body;
    loop {
        let line_end = rest
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| "分块体缺少块长度行".to_owned())?;
        let size_line =
            std::str::from_utf8(&rest[..line_end]).map_err(|e| format!("分块长度非 UTF-8：{e}"))?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let size =
            usize::from_str_radix(size_hex, 16).map_err(|e| format!("分块长度非法：{e}"))?;
        rest = &rest[line_end + 2..];
        if size == 0 {
            break;
        }
        if rest.len() < size {
            return Err("分块体长度不足".to_owned());
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size..];
        if rest.starts_with(b"\r\n") {
            rest = &rest[2..];
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::decode_http_body;

    #[test]
    fn passthrough_when_not_chunked() {
        let head = b"HTTP/1.1 200 OK\r\nContent-Length: 2";
        assert_eq!(decode_http_body(head, b"hi").unwrap(), b"hi");
    }

    #[test]
    fn decodes_single_chunk() {
        let head = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked";
        let body = b"10\r\n0123456789abcdef\r\n0\r\n\r\n";
        assert_eq!(decode_http_body(head, body).unwrap(), b"0123456789abcdef");
    }

    #[test]
    fn decodes_multi_chunk_with_ext() {
        let head = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked";
        let body = b"5;foo=bar\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(decode_http_body(head, body).unwrap(), b"hello world");
    }

    #[test]
    fn errors_on_truncated_chunk() {
        let head = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked";
        assert!(decode_http_body(head, b"10\r\nshort").is_err());
    }
}
