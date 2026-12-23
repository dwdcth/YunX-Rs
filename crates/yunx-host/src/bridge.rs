use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use yunx_core::CoreClient;

use crate::hostenv::{reject_over_limit, try_acquire_conn};

/// 扩展桥并发连接计数（accept 线程抢槽，超限快速 503 关连接不 spawn 线程）。
static BRIDGE_CONN_ACTIVE: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeDecision {
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub save_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threads: Option<i32>,
}

#[derive(Debug, Clone)]
pub struct HookRequest {
    pub id: String,
    pub url: String,
    pub file_name: String,
    pub payload_raw: String,
}

pub struct BrowserBridge {
    token: String,
    port: u16,
    pending: Mutex<HashMap<String, mpsc::Sender<BridgeDecision>>>,
    seq: AtomicU64,
}

impl BrowserBridge {
    /// Start the browser extension HTTP bridge on `127.0.0.1:37021..=37030`.
    pub fn start(
        core: CoreClient,
        on_hook: impl Fn(HookRequest) + Send + Sync + 'static,
    ) -> Option<Arc<Self>> {
        let mut listener = None;
        let mut bound_port = 0u16;
        for port in 37021..=37030 {
            if let Ok(l) = TcpListener::bind(("127.0.0.1", port)) {
                bound_port = port;
                listener = Some(l);
                break;
            }
        }
        let listener = listener?;
        let mut tok = [0u8; 16];
        rand::rng().fill_bytes(&mut tok);
        let bridge = Arc::new(Self {
            token: hex::encode(tok),
            port: bound_port,
            pending: Mutex::new(HashMap::new()),
            seq: AtomicU64::new(0),
        });
        let b_srv = bridge.clone();
        let on_hook = Arc::new(on_hook);
        let _ = std::thread::Builder::new()
            .name("yunx-bridge".to_string())
            .spawn(move || {
                for stream in listener.incoming().flatten() {
                    // 抢并发槽在 accept 线程内完成：超限连接不 spawn 线程，直接 503 关连接
                    let Some(guard) = try_acquire_conn(&BRIDGE_CONN_ACTIVE) else {
                        reject_over_limit(stream);
                        continue;
                    };
                    let b = b_srv.clone();
                    let core = core.clone();
                    let cb = on_hook.clone();
                    std::thread::spawn(move || {
                        // RAII：连接处理完（含 /hook 120s 等待超时）自动归还并发槽
                        let _guard = guard;
                        handle_conn(stream, b, core, cb);
                    });
                }
            });
        Some(bridge)
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn decide(&self, id: &str, action: &str, save_dir: Option<String>) -> bool {
        let tx = self
            .pending
            .lock()
            .ok()
            .and_then(|mut m| m.remove(id));
        let Some(tx) = tx else { return false };
        let norm = match action {
            "accept" | "cancel" | "return" => action,
            _ => "return",
        };
        tx.send(BridgeDecision {
            action: norm.to_string(),
            save_dir,
            threads: None,
        })
        .is_ok()
    }
}

fn extension_origin_ok(origin: &str) -> bool {
    origin.starts_with("chrome-extension://")
        || origin.starts_with("moz-extension://")
        || origin.starts_with("safari-extension://")
}

fn read_http_request(stream: &mut TcpStream) -> Option<(String, String, HashMap<String, String>, Vec<u8>)> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end;
    loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
        if buf.len() > 64 * 1024 {
            return None;
        }
    }
    let header_text = String::from_utf8_lossy(&buf[..header_end - 4]);
    let mut lines = header_text.lines();
    let start = lines.next()?;
    let mut parts = start.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.split('?').next()?.to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let content_len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
        .min(1 << 20);
    while buf.len() - header_end < content_len {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = buf[header_end..(header_end + content_len).min(buf.len())].to_vec();
    Some((method, path, headers, body))
}

fn write_json(stream: &mut TcpStream, status: u16, origin: &str, body: &str) {
    let mut resp = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if !origin.is_empty() {
        resp.push_str(&format!("Access-Control-Allow-Origin: {origin}\r\nVary: Origin\r\n"));
    }
    resp.push_str("\r\n");
    resp.push_str(body);
    let _ = stream.write_all(resp.as_bytes());
}

fn handle_conn(
    mut stream: TcpStream,
    bridge: Arc<BrowserBridge>,
    core: CoreClient,
    on_hook: Arc<dyn Fn(HookRequest) + Send + Sync>,
) {
    let Some((method, path, headers, body)) = read_http_request(&mut stream) else {
        return;
    };
    let origin = headers.get("origin").cloned().unwrap_or_default();

    if method == "OPTIONS" {
        let mut resp = String::from(
            "HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Headers: Content-Type, X-YunX-Token\r\nAccess-Control-Allow-Methods: GET, POST\r\nConnection: close\r\n",
        );
        if !origin.is_empty() {
            resp.push_str(&format!("Access-Control-Allow-Origin: {origin}\r\nVary: Origin\r\n"));
        }
        resp.push_str("\r\n");
        let _ = stream.write_all(resp.as_bytes());
        return;
    }

    match path.as_str() {
        "/ping" => {
            if !extension_origin_ok(&origin) {
                write_json(&mut stream, 403, &origin, r#"{"error":"forbidden origin"}"#);
                return;
            }
            // Includes `"app":"yunx"` as expected by upstream browser-extension/background.js.
            let body = json!({ "app": "yunx", "token": bridge.token }).to_string();
            write_json(&mut stream, 200, &origin, &body);
        }
        "/hook" => {
            if headers.get("x-yunx-token").map(String::as_str) != Some(bridge.token.as_str()) {
                write_json(&mut stream, 401, &origin, r#"{"error":"bad token"}"#);
                return;
            }
            let payload_raw = String::from_utf8_lossy(&body).into_owned();
            let parsed: Value = serde_json::from_str(&payload_raw).unwrap_or_else(|_| json!({}));
            let url = parsed
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let file_name = parsed
                .get("fileName")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| {
                    url.rsplit('/')
                        .next()
                        .unwrap_or("下载")
                        .to_string()
                });
            let seq = bridge.seq.fetch_add(1, Ordering::Relaxed) + 1;
            let ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let id = format!("{ms}-{seq}");
            let (tx, rx) = mpsc::channel();
            if let Ok(mut m) = bridge.pending.lock() {
                m.insert(id.clone(), tx);
            }
            on_hook(HookRequest {
                id: id.clone(),
                url,
                file_name,
                payload_raw,
            });
            let decision = rx
                .recv_timeout(Duration::from_secs(120))
                .unwrap_or(BridgeDecision {
                    action: "return".to_string(),
                    save_dir: None,
                    threads: None,
                });
            if let Ok(mut m) = bridge.pending.lock() {
                m.remove(&id);
            }
            let body = serde_json::to_string(&decision)
                .unwrap_or_else(|_| r#"{"action":"return"}"#.to_string());
            write_json(&mut stream, 200, &origin, &body);
        }
        "/bili" | "/video" => {
            if headers.get("x-yunx-token").map(String::as_str) != Some(bridge.token.as_str()) {
                write_json(&mut stream, 401, &origin, r#"{"ok":false,"error":"bad token"}"#);
                return;
            }
            let req: Value = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => {
                    write_json(
                        &mut stream,
                        200,
                        &origin,
                        &json!({"ok": false, "error": format!("请求不是合法 JSON: {e}")}).to_string(),
                    );
                    return;
                }
            };
            let mut url = req
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if url.is_empty() {
                url = req
                    .get("pageUrl")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
            }
            if url.is_empty()
                && let Some(bvid) = req.get("bvid").and_then(Value::as_str).filter(|s| !s.is_empty())
            {
                url = format!("https://www.bilibili.com/video/{bvid}/");
            }
            if url.is_empty() {
                write_json(
                    &mut stream,
                    200,
                    &origin,
                    r#"{"ok":false,"error":"缺少视频地址"}"#,
                );
                return;
            }
            let qn = req
                .get("quality")
                .or_else(|| req.get("qn"))
                .and_then(|v| {
                    v.as_i64()
                        .map(|n| n.to_string())
                        .or_else(|| v.as_str().map(ToOwned::to_owned))
                })
                .filter(|s| !s.is_empty() && s != "0")
                .unwrap_or_default();
            let mode = req
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or_default();
            match core.video_download(&url, &qn, "", mode) {
                Ok(v) if v.get("ok").and_then(Value::as_bool) == Some(true) => {
                    write_json(&mut stream, 200, &origin, r#"{"ok":true}"#);
                }
                Ok(v) => {
                    write_json(
                        &mut stream,
                        200,
                        &origin,
                        &json!({"ok": false, "error": format!("视频下载入队失败: {v}")}).to_string(),
                    );
                }
                Err(e) => {
                    write_json(
                        &mut stream,
                        200,
                        &origin,
                        &json!({"ok": false, "error": format!("视频下载入队失败: {e}")}).to_string(),
                    );
                }
            }
        }
        _ => {
            write_json(&mut stream, 404, &origin, r#"{"error":"not found"}"#);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ping_checks_extension_origin_and_returns_app_name() {
        let core = CoreClient::default();
        let Some(bridge) = BrowserBridge::start(core, |_| {}) else {
            return;
        };
        let port = bridge.port();
        // Rejected origin
        let mut s1 = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s1.write_all(
            format!("GET /ping HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://evil.test\r\nConnection: close\r\n\r\n").as_bytes(),
        ).unwrap();
        let mut r1 = String::new();
        s1.read_to_string(&mut r1).unwrap();
        assert!(r1.contains("403"));

        // Accepted extension origin
        let mut s2 = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s2.write_all(
            format!("GET /ping HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: chrome-extension://abcdef\r\nConnection: close\r\n\r\n").as_bytes(),
        ).unwrap();
        let mut r2 = String::new();
        s2.read_to_string(&mut r2).unwrap();
        assert!(r2.contains(r#""app":"yunx""#));
        assert!(r2.contains(r#""token":"#));
    }
}
