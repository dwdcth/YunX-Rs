use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::browser::{CdpBrowser, LaunchOptions};
use crate::cdp::CdpClient;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeadlessExtractRequest {
    pub url: String,
    #[serde(default)]
    pub user_agent: String,
    #[serde(default)]
    pub ready_check_js: String,
    #[serde(default)]
    pub extract_js: String,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_poll_ms")]
    pub poll_interval_ms: u64,
    #[serde(default)]
    pub extra_document_start_js: Vec<String>,
}

fn default_timeout_ms() -> u64 {
    25_000
}
fn default_poll_ms() -> u64 {
    120
}

fn is_truthy(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0 && !f.is_nan()).unwrap_or(false),
        Value::String(s) => !s.is_empty() && s != "false" && s != "0",
        Value::Array(a) => !a.is_empty(),
        Value::Object(_) => true,
        Value::Null => false,
    }
}

/// Run a single headless Chromium (`--headless=new`) extraction session.
pub fn headless_extract(
    browser_path: Option<PathBuf>,
    req: &HeadlessExtractRequest,
) -> Result<String, String> {
    let mut extra_args = Vec::new();
    if let Ok(parsed) = url::Url::parse(&req.url)
        && matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "::1" | "[::1]"))
    {
        // Loopback targets must bypass system PAC/WPAD/proxy resolution (which can stall in headless mode).
        extra_args.push("--no-proxy-server".to_string());
    }
    let mut browser = CdpBrowser::launch(&LaunchOptions {
        browser_path,
        initial_url: "about:blank".to_string(),
        headless: true,
        app_mode: false,
        window_size: (1280, 900),
        user_agent: if req.user_agent.is_empty() {
            None
        } else {
            Some(req.user_agent.clone())
        },
        extra_args,
    })?;

    let mut client = CdpClient::connect_first_page(browser.debug_port(), Duration::from_secs(12))?;
    let _ = client.send("Page.enable", json!({}));
    let _ = client.send("Runtime.enable", json!({}));

    if !req.user_agent.is_empty() {
        let _ = client.send(
            "Network.setUserAgentOverride",
            json!({ "userAgent": req.user_agent }),
        );
    }

    for script in &req.extra_document_start_js {
        if !script.trim().is_empty() {
            let _ = client.send(
                "Page.addScriptToEvaluateOnNewDocument",
                json!({ "source": script }),
            );
        }
    }

    client.send("Page.navigate", json!({ "url": req.url }))?;

    let timeout = Duration::from_millis(req.timeout_ms.clamp(2_000, 90_000));
    let poll = Duration::from_millis(req.poll_interval_ms.clamp(50, 2_000));
    let deadline = Instant::now() + timeout;

    if !req.ready_check_js.trim().is_empty() {
        loop {
            if let Ok(val) = client.evaluate(&req.ready_check_js)
                && is_truthy(&val)
            {
                break;
            }
            if Instant::now() >= deadline {
                client.close();
                browser.close();
                return Err("无头页面等待就绪超时".to_string());
            }
            std::thread::sleep(poll);
        }
    }

    let extracted = client.evaluate(&req.extract_js)?;
    client.close();
    browser.close();

    match extracted {
        Value::String(s) => Ok(s),
        Value::Null => Err("提取脚本返回 null".to_string()),
        other => Ok(other.to_string()),
    }
}

/// JSON wrapper matching `NativeExports.invokeHeadlessWeb` contract:
/// returns `{"ok":true,"result":"..."}` or `{"ok":false,"error":"..."}`.
pub fn headless_extract_json(browser_path: Option<PathBuf>, req_json: &str) -> String {
    let req: HeadlessExtractRequest = match serde_json::from_str(req_json) {
        Ok(r) => r,
        Err(e) => {
            return json!({"ok": false, "error": format!("无效请求 JSON: {e}")}).to_string();
        }
    };
    match headless_extract(browser_path, &req) {
        Ok(result) => json!({"ok": true, "result": result}).to_string(),
        Err(error) => json!({"ok": false, "error": error}).to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn real_chromium_headless_extract_with_doc_start_hook() {
        if crate::browser::find_chromium(None).is_none() {
            eprintln!("skipping CDP test: no chromium found");
            return;
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done_srv = done.clone();
        let server = std::thread::spawn(move || {
            let body = r#"<!doctype html><html><head><title>CDP Test</title></head><body><div id="out">pending</div><script>setTimeout(function(){document.getElementById('out').textContent='ready:'+(window.__HOOKED||'no');},120);</script></body></html>"#;
            while !done_srv.load(std::sync::atomic::Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 2048];
                        let n = s.read(&mut buf).unwrap_or(0);
                        let req_line = String::from_utf8_lossy(&buf[..n]);
                        let (ct, payload) = if req_line.contains("/favicon") {
                            ("image/x-icon", "")
                        } else {
                            ("text/html; charset=utf-8", body)
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            payload.len(),
                            payload
                        );
                        let _ = s.write_all(resp.as_bytes());
                        let _ = s.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => break,
                }
            }
        });

        let req = HeadlessExtractRequest {
            url: format!("http://127.0.0.1:{port}/"),
            user_agent: "YunX-CDP-Test/1.0".to_string(),
            ready_check_js: "document.getElementById('out') && document.getElementById('out').textContent.indexOf('ready:') === 0".to_string(),
            extract_js: "JSON.stringify({text: document.getElementById('out').textContent, ua: navigator.userAgent})".to_string(),
            timeout_ms: 15_000,
            poll_interval_ms: 80,
            extra_document_start_js: vec!["window.__HOOKED = 'yes';".to_string()],
        };
        let res = headless_extract(None, &req);
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = server.join();
        let res = res.expect("headless extract should succeed");
        let parsed: Value = serde_json::from_str(&res).expect("extract result should be json");
        assert_eq!(parsed["text"], "ready:yes");
        assert_eq!(parsed["ua"], "YunX-CDP-Test/1.0");
    }
}
