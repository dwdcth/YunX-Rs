use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

use crate::cookies::CookieEntry;

pub struct CdpClient {
    ws: WebSocket<MaybeTlsStream<TcpStream>>,
    next_id: u64,
}

impl CdpClient {
    pub fn connect(ws_url: &str) -> Result<Self, String> {
        let (ws, _) =
            tungstenite::connect(ws_url).map_err(|e| format!("连接 CDP WebSocket 失败: {e}"))?;
        if let MaybeTlsStream::Plain(sock) = ws.get_ref() {
            let _ = sock.set_read_timeout(Some(Duration::from_secs(10)));
            let _ = sock.set_write_timeout(Some(Duration::from_secs(5)));
        }
        Ok(Self { ws, next_id: 1 })
    }

    /// Connect to the first `"page"` target exposed by `http://127.0.0.1:<port>/json/list`
    /// using raw TCP HTTP/1.0 (zero extra HTTP client dependency).
    pub fn connect_first_page(port: u16, timeout: Duration) -> Result<Self, String> {
        let deadline = Instant::now() + timeout;
        loop {
            let err = match fetch_first_page_ws(port) {
                Ok(ws_url) => return Self::connect(&ws_url),
                Err(e) => e,
            };
            if Instant::now() >= deadline {
                return Err(format!("获取 CDP page target 超时（port={port}, last={err}）"));
            }
            std::thread::sleep(Duration::from_millis(80));
        }
    }

    pub fn send(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let payload = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        self.ws
            .send(Message::Text(payload.to_string().into()))
            .map_err(|e| format!("CDP 发送 {method} 失败: {e}"))?;

        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let msg = self
                .ws
                .read()
                .map_err(|e| format!("CDP 读取 {method} 响应失败: {e}"))?;
            match msg {
                Message::Text(text) => {
                    let Ok(v) = serde_json::from_str::<Value>(text.as_str()) else {
                        continue;
                    };
                    if v.get("id").and_then(Value::as_u64) == Some(id) {
                        if let Some(err) = v.get("error") {
                            return Err(format!("CDP {method} 错误: {err}"));
                        }
                        return Ok(v.get("result").cloned().unwrap_or_else(|| json!({})));
                    }
                }
                Message::Ping(data) => {
                    let _ = self.ws.send(Message::Pong(data));
                }
                Message::Close(_) => {
                    return Err("CDP 连接已关闭".to_string());
                }
                _ => {}
            }
            if Instant::now() >= deadline {
                return Err(format!("CDP {method} 响应超时"));
            }
        }
    }

    pub fn get_all_cookies(&mut self) -> Result<Vec<CookieEntry>, String> {
        let res = self.send("Network.getAllCookies", json!({}))?;
        let arr = res.get("cookies").cloned().unwrap_or_else(|| json!([]));
        serde_json::from_value(arr).map_err(|e| format!("解析 Cookies 失败: {e}"))
    }

    pub fn evaluate(&mut self, expression: &str) -> Result<Value, String> {
        let res = self.send(
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": true,
            }),
        )?;
        if res.get("exceptionDetails").is_some() {
            return Err(format!("JS 异常: {}", res["exceptionDetails"]));
        }
        Ok(res
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    pub fn close(mut self) {
        let _ = self.ws.close(None);
    }
}

fn fetch_first_page_ws(port: u16) -> Result<String, String> {
    let addr = ("127.0.0.1", port)
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .next()
        .ok_or_else(|| "无法解析 127.0.0.1".to_string())?;
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(2)).map_err(|e| e.to_string())?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let req = format!(
        "GET /json/list HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b)
        .unwrap_or(&text)
        .trim();
    if body.is_empty() {
        return Err("CDP /json/list 响应为空".to_string());
    }
    let targets: Vec<Value> = serde_json::from_str(body)
        .map_err(|e| format!("解析 /json/list 失败: {e} ({})", &body[..body.len().min(120)]))?;
    targets
        .iter()
        .find(|t| t.get("type").and_then(Value::as_str) == Some("page"))
        .or_else(|| targets.first())
        .and_then(|t| t.get("webSocketDebuggerUrl").and_then(Value::as_str))
        .map(ToOwned::to_owned)
        .ok_or_else(|| "未找到可用 page target".to_string())
}
