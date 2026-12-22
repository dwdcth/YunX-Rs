use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use reqwest::blocking::Client;
use yunx_core::{CoreClient, ShareFile};

use crate::hostenv::ffplay_auto;

struct PreviewTarget {
    url: String,
    headers: HashMap<String, String>,
    at: Instant,
}

struct PreviewProxy {
    base: String,
    entries: Mutex<HashMap<String, PreviewTarget>>,
    next: Mutex<u64>,
}

fn proxy_instance() -> Option<&'static Arc<PreviewProxy>> {
    static INST: OnceLock<Option<Arc<PreviewProxy>>> = OnceLock::new();
    INST.get_or_init(|| {
        for port in 37100..=37130 {
            let Ok(listener) = TcpListener::bind(("127.0.0.1", port)) else {
                continue;
            };
            let inst = Arc::new(PreviewProxy {
                base: format!("http://127.0.0.1:{port}/p"),
                entries: Mutex::new(HashMap::new()),
                next: Mutex::new(0),
            });
            let inst_srv = inst.clone();
            let _ = std::thread::Builder::new()
                .name("yunx-preview-proxy".to_string())
                .spawn(move || serve_proxy(listener, inst_srv));
            return Some(inst);
        }
        None
    })
    .as_ref()
}

impl PreviewProxy {
    fn register(&self, url: String, headers: HashMap<String, String>) -> String {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|_, v| v.at.elapsed() < Duration::from_secs(30 * 60));
        for (k, t) in entries.iter() {
            if t.url == url && t.at.elapsed() < Duration::from_secs(10 * 60) {
                return format!("{}?k={k}", self.base);
            }
        }
        let mut n = self.next.lock().unwrap_or_else(|e| e.into_inner());
        *n += 1;
        let k = format!("{:x}", *n);
        entries.insert(
            k.clone(),
            PreviewTarget {
                url,
                headers,
                at: Instant::now(),
            },
        );
        format!("{}?k={k}", self.base)
    }
}

fn serve_proxy(listener: TcpListener, inst: Arc<PreviewProxy>) {
    for stream in listener.incoming().flatten() {
        let inst_c = inst.clone();
        std::thread::spawn(move || {
            let mut s = stream;
            let mut buf = [0u8; 4096];
            let Ok(n) = s.read(&mut buf) else { return };
            let req_text = String::from_utf8_lossy(&buf[..n]);
            let first_line = req_text.lines().next().unwrap_or_default();
            let path = first_line.split_whitespace().nth(1).unwrap_or_default();
            let key = path
                .split_once("k=")
                .map(|(_, r)| r.split('&').next().unwrap_or(r))
                .unwrap_or_default();
            let target = {
                let entries = inst_c.entries.lock().unwrap_or_else(|e| e.into_inner());
                entries.get(key).map(|t| (t.url.clone(), t.headers.clone()))
            };
            let Some((url, headers)) = target else {
                let _ = s.write_all(b"HTTP/1.1 410 Gone\r\nContent-Length: 0\r\n\r\n");
                return;
            };
            let client = Client::builder()
                .danger_accept_invalid_certs(crate::hostenv::ignore_ssl_cert())
                .build()
                .unwrap_or_else(|_| Client::new());
            let mut req = client.get(&url);
            for (hk, hv) in &headers {
                if !hk.eq_ignore_ascii_case("host") && !hk.eq_ignore_ascii_case("accept-encoding") {
                    req = req.header(hk, hv);
                }
            }
            for line in req_text.lines().skip(1) {
                if let Some((k, v)) = line.split_once(':')
                    && k.trim().eq_ignore_ascii_case("range")
                {
                    req = req.header("Range", v.trim());
                }
            }
            let Ok(mut resp) = req.send() else {
                let _ = s.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n");
                return;
            };
            let status = resp.status().as_u16();
            let mut hdr = format!("HTTP/1.1 {status} OK\r\nConnection: close\r\n");
            for h in ["content-type", "content-length", "content-range", "accept-ranges"] {
                if let Some(v) = resp.headers().get(h).and_then(|v| v.to_str().ok()) {
                    hdr.push_str(&format!("{h}: {v}\r\n"));
                }
            }
            hdr.push_str("\r\n");
            if s.write_all(hdr.as_bytes()).is_err() {
                return;
            }
            let _ = std::io::copy(&mut resp, &mut s);
        });
    }
}

pub fn cloud_preview_url(core: &CoreClient, platform: &str, f: &ShareFile) -> Result<String, String> {
    let link = core.cloud_link(platform, f).map_err(|e| e.to_string())?;
    if !link.ok || link.url.is_empty() {
        return Err(link.error.unwrap_or_else(|| "取直链失败".to_string()));
    }
    if let Some(proxy) = proxy_instance() {
        Ok(proxy.register(link.url, link.headers))
    } else {
        Ok(link.url)
    }
}

pub fn preview_proxy_url(url: &str, referer: &str) -> Result<String, String> {
    if url.is_empty() {
        return Err("url 为空".to_string());
    }
    let mut headers = HashMap::new();
    headers.insert(
        "User-Agent".to_string(),
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36".to_string(),
    );
    if !referer.is_empty() {
        headers.insert("Referer".to_string(), referer.to_string());
    }
    if let Some(proxy) = proxy_instance() {
        Ok(proxy.register(url.to_string(), headers))
    } else {
        Ok(url.to_string())
    }
}

pub fn cloud_preview_play(core: &CoreClient, platform: &str, f: &ShareFile) -> Result<String, String> {
    let exe = ffplay_auto();
    if exe.is_empty() {
        return Err("未找到 ffplay".to_string());
    }
    let res = core
        .cloud_stream_start(platform, f)
        .map_err(|e| e.to_string())?;
    let relay_url = res
        .get("url")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("取流中继失败: {res}"))?;
    let mut child = Command::new(&exe)
        .args([
            "-hide_banner",
            "-loglevel",
            "info",
            "-stats",
            "-autoexit",
            "-window_title",
            &f.fname,
            relay_url,
        ])
        .spawn()
        .map_err(|e| format!("启动 ffplay 失败: {e}"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok("ffplay-relay".to_string())
}

pub fn preview_play_url(url: &str, referer: &str, title: &str) -> Result<String, String> {
    let exe = ffplay_auto();
    if exe.is_empty() {
        return Err("未找到 ffplay".to_string());
    }
    let mut cmd = Command::new(&exe);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "info",
        "-stats",
        "-autoexit",
        "-window_title",
        title,
    ]);
    if !referer.is_empty() {
        cmd.args(["-referer", referer]);
    }
    cmd.arg(url);
    let mut child = cmd.spawn().map_err(|e| format!("启动 ffplay 失败: {e}"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok("ffplay".to_string())
}
