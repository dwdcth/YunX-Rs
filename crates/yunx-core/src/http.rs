//! 全局 HTTP 客户端管理（HttpClients.kt 的 Rust 移植，reqwest 异步版）+ CloudStreamRelay。
//!
//! - `api_client()`：平台 API（登录/解析/直链）、HLS 下载、更新检查共用，超时宽松；
//! - `download_client()`：分片下载专用，长读超时。
//! - 所有客户端共用同一代理 / HTTP-2 / 忽略证书开关；配置变更后清空缓存、下次获取时重建。

use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use serde_json::json;
use tokio::io::AsyncWriteExt;

#[derive(Clone, Default)]
struct HttpConfig {
    proxy_host: Option<String>,
    proxy_port: u16,
    http2_enabled: bool,
    ignore_ssl: bool,
}

static CONFIG: OnceLock<RwLock<HttpConfig>> = OnceLock::new();
static API_CACHE: OnceLock<RwLock<Option<reqwest::Client>>> = OnceLock::new();
static DOWNLOAD_CACHE: OnceLock<RwLock<Option<reqwest::Client>>> = OnceLock::new();
static NO_REDIRECT_CACHE: OnceLock<RwLock<Option<reqwest::Client>>> = OnceLock::new();
static NO_REDIRECT_DOWNLOAD_CACHE: OnceLock<RwLock<Option<reqwest::Client>>> = OnceLock::new();

fn config() -> &'static RwLock<HttpConfig> {
    CONFIG.get_or_init(|| RwLock::new(HttpConfig::default()))
}

fn api_cache() -> &'static RwLock<Option<reqwest::Client>> {
    API_CACHE.get_or_init(|| RwLock::new(None))
}

fn download_cache() -> &'static RwLock<Option<reqwest::Client>> {
    DOWNLOAD_CACHE.get_or_init(|| RwLock::new(None))
}

fn no_redirect_cache() -> &'static RwLock<Option<reqwest::Client>> {
    NO_REDIRECT_CACHE.get_or_init(|| RwLock::new(None))
}

fn no_redirect_download_cache() -> &'static RwLock<Option<reqwest::Client>> {
    NO_REDIRECT_DOWNLOAD_CACHE.get_or_init(|| RwLock::new(None))
}

fn invalidate_caches() {
    for cell in [api_cache(), download_cache(), no_redirect_cache(), no_redirect_download_cache()] {
        if let Ok(mut g) = cell.write() {
            *g = None;
        }
    }
}

/// 配置全局 HTTP 代理。host 为 None 或端口为 0 时视为直连。调用后立即生效。
pub fn set_proxy(host: Option<&str>, port: i32) {
    if let Ok(mut cfg) = config().write() {
        cfg.proxy_host = host.filter(|h| !h.trim().is_empty()).map(|h| h.to_string());
        cfg.proxy_port = if cfg.proxy_host.is_some() && (1..=65535).contains(&port) {
            port as u16
        } else {
            0
        };
    }
    invalidate_caches();
}

/// 配置是否启用 HTTP/2。默认关闭（仅 HTTP/1.1）；开启后允许 ALPN 协商到 h2。
pub fn set_http2_enabled(enabled: bool) {
    if let Ok(mut cfg) = config().write() {
        cfg.http2_enabled = enabled;
    }
    invalidate_caches();
}

/// 忽略 SSL 证书校验（抓包调试用；对齐 Kotlin `ignoreSslCert` 设置）。
pub fn set_ignore_ssl(enabled: bool) {
    if let Ok(mut cfg) = config().write() {
        cfg.ignore_ssl = enabled;
    }
    invalidate_caches();
}

/// 读取当前生效的代理与证书忽略状态（供 `yunx-baidupcs` 等子客户端保持一致）。
pub fn current_proxy_and_ssl() -> (Option<(String, u16)>, bool) {
    let cfg = config().read().map(|c| c.clone()).unwrap_or_default();
    let proxy = match (cfg.proxy_host, cfg.proxy_port) {
        (Some(h), p) if !h.is_empty() && p > 0 => Some((h, p)),
        _ => None,
    };
    (proxy, cfg.ignore_ssl)
}

fn build_client(download: bool, no_redirect: bool) -> reqwest::Client {
    let cfg = config().read().map(|c| c.clone()).unwrap_or_default();
    let mut builder = reqwest::Client::builder()
        .user_agent(concat!("yunx-core/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        // 禁用 Nagle：下载分片是小包高频写，算法积压会人为增加延迟
        .tcp_nodelay(true)
        .tcp_keepalive(Some(Duration::from_secs(60)));
    if download {
        // 下载型客户端：默认 32 下载线程 × 多任务并发，空闲连接池必须够大，
        // 否则分片反复重建 TCP/TLS（握手成本远高于保活）
        builder = builder
            .pool_max_idle_per_host(128)
            .pool_idle_timeout(Duration::from_secs(90))
            .read_timeout(Duration::from_secs(60));
        if cfg.http2_enabled {
            builder = builder
                .http2_adaptive_window(true)
                .http2_initial_stream_window_size(Some(2 * 1024 * 1024))
                .http2_initial_connection_window_size(Some(4 * 1024 * 1024));
        }
    } else {
        // API 型客户端：平台 API 并发度低（登录/解析/配额），小池足够
        builder = builder
            .pool_max_idle_per_host(16)
            .pool_idle_timeout(Duration::from_secs(60))
            .read_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(45));
    }
    if no_redirect {
        builder = builder.redirect(reqwest::redirect::Policy::none());
    }
    if !cfg.http2_enabled {
        builder = builder.http1_only();
    }
    if cfg.ignore_ssl {
        builder = builder.danger_accept_invalid_certs(true);
    }
    match (&cfg.proxy_host, cfg.proxy_port) {
        (Some(host), port) if !host.is_empty() && port > 0 => {
            if let Ok(proxy) = reqwest::Proxy::all(format!("http://{host}:{port}")) {
                builder = builder.proxy(proxy);
            }
        }
        // 直连模式显式禁用代理：不受 HTTP_PROXY/HTTPS_PROXY 等环境变量劫持
        _ => {
            builder = builder.no_proxy();
        }
    }
    builder.build().unwrap_or_else(|_| reqwest::Client::new())
}

/// 普通 API 客户端（各平台 API、HLS、更新检查）。
pub async fn api_client() -> reqwest::Client {
    if let Ok(guard) = api_cache().read()
        && let Some(c) = guard.as_ref()
    {
        return c.clone();
    }
    let client = build_client(false, false);
    if let Ok(mut guard) = api_cache().write() {
        guard.get_or_insert_with(|| client.clone());
    }
    client
}

/// 下载专用客户端：长读超时（真实并发由 DownloadManager 的在飞上限约束）。
pub async fn download_client() -> reqwest::Client {
    if let Ok(guard) = download_cache().read()
        && let Some(c) = guard.as_ref()
    {
        return c.clone();
    }
    let client = build_client(true, false);
    if let Ok(mut guard) = download_cache().write() {
        guard.get_or_insert_with(|| client.clone());
    }
    client
}

/// 不跟随重定向的下载型客户端（HLS 分片拉取用）：长读超时 60s、无 45s 总超时，
/// 其余代理 / HTTP-2 / 忽略证书配置与全局共用，配置变更后一起重建。
pub async fn no_redirect_download_client() -> reqwest::Client {
    if let Ok(guard) = no_redirect_download_cache().read()
        && let Some(c) = guard.as_ref()
    {
        return c.clone();
    }
    let client = build_client(true, true);
    if let Ok(mut guard) = no_redirect_download_cache().write() {
        guard.get_or_insert_with(|| client.clone());
    }
    client
}

/// 不跟随重定向的客户端（短链展开「只取 Location」用）。
/// 与 api_client 共用同一份代理 / HTTP-2 / 忽略证书配置，配置变更后一起重建。
pub async fn no_redirect_client() -> reqwest::Client {
    if let Ok(guard) = no_redirect_cache().read()
        && let Some(c) = guard.as_ref()
    {
        return c.clone();
    }
    let client = build_client(false, true);
    if let Ok(mut guard) = no_redirect_cache().write() {
        guard.get_or_insert_with(|| client.clone());
    }
    client
}

// ---------------------------------------------------------------------------
// Cookie 清理（宿主注入；默认 no-op —— Rust 宿主各管各的浏览器 Cookie）
// ---------------------------------------------------------------------------

pub type CookieCleaner = Arc<dyn Fn(&[String]) + Send + Sync + 'static>;

static COOKIE_CLEANER: OnceLock<RwLock<Option<CookieCleaner>>> = OnceLock::new();

/// 注册宿主 Cookie 清理回调（退出登录时清掉内嵌浏览器里的会话 Cookie）。
pub fn register_cookie_cleaner(cleaner: CookieCleaner) {
    let cell = COOKIE_CLEANER.get_or_init(|| RwLock::new(None));
    if let Ok(mut guard) = cell.write() {
        *guard = Some(cleaner);
    }
}

pub fn clear_cookies_for_domains(domains: &[String]) {
    if let Some(cell) = COOKIE_CLEANER.get()
        && let Ok(guard) = cell.read()
        && let Some(cleaner) = guard.as_ref()
    {
        cleaner(domains);
    }
}

// ---------------------------------------------------------------------------
// CloudStreamRelay（云盘直链 → 核心本地流中继）
// ---------------------------------------------------------------------------

/// 启动一个本地 HTTP 流中继：外部播放器（ffplay/<video>）访问返回的 `http://127.0.0.1:<port>/...`，
/// 核心用 reqwest 带 TLS 的下载客户端回源拉流并原样转发。夸克/百度等 CDN 做 TLS 指纹或请求头校验，
/// 外部播放器直连易 403，必须由核心代拉。
pub async fn start_stream_relay(url: &str, headers: std::collections::HashMap<String, String>) -> Result<String, String> {
    start_stream_relay_named(url, headers, "").await
}

/// 带文件名后缀提示的本地 HTTP 流中继（例如 `http://127.0.0.1:<port>/stream/demo.mp4`），
/// 便于 ffplay/FFmpeg 在探测容器时利用扩展名提示；空闲超过 30 分钟自动关闭监听避免端口泄漏。
pub async fn start_stream_relay_named(
    url: &str,
    headers: std::collections::HashMap<String, String>,
    file_name: &str,
) -> Result<String, String> {
    use tokio::net::TcpListener;

    const RELAY_IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

    let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let upstream = url.to_string();
    let suffix = relay_path_suffix(file_name);
    tokio::spawn(async move {
        loop {
            match tokio::time::timeout(RELAY_IDLE_TIMEOUT, listener.accept()).await {
                Ok(Ok((mut socket, _))) => {
                    let upstream = upstream.clone();
                    let headers = headers.clone();
                    tokio::spawn(async move {
                        let _ = relay_one(&mut socket, &upstream, &headers).await;
                    });
                }
                // 监听错误或空闲超时：退出循环释放端口
                _ => return,
            }
        }
    });
    Ok(format!("http://127.0.0.1:{port}{suffix}"))
}

fn relay_path_suffix(file_name: &str) -> String {
    let base = file_name
        .trim()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim();
    if base.is_empty() {
        return "/".to_string();
    }
    // 保留安全 ASCII 字符，其余字节做百分号编码；截断时尽量保住扩展名
    let mut safe = String::with_capacity(base.len().min(96));
    for b in base.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_') {
            safe.push(b as char);
        } else if b == b' ' {
            safe.push_str("%20");
        } else {
            safe.push_str(&format!("%{b:02X}"));
        }
    }
    if safe.len() > 160 {
        if let Some(dot) = base.rfind('.') {
            let ext = &base[dot..];
            if ext.len() <= 12 && ext.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.') {
                return format!("/stream/media{ext}");
            }
        }
        return "/stream/media".to_string();
    }
    format!("/stream/{safe}")
}

fn apply_relay_headers(
    mut req: reqwest::RequestBuilder,
    headers: &std::collections::HashMap<String, String>,
    range: Option<&str>,
) -> reqwest::RequestBuilder {
    for (k, v) in headers {
        let key = k.trim();
        if key.is_empty()
            || key.eq_ignore_ascii_case("range")
            || key.eq_ignore_ascii_case("host")
            || key.eq_ignore_ascii_case("accept-encoding")
            || key.eq_ignore_ascii_case("connection")
            || key.eq_ignore_ascii_case("content-length")
            || key.eq_ignore_ascii_case("transfer-encoding")
        {
            continue;
        }
        // 清理首尾空白与嵌入换行，避免脏 Cookie/Header 触发 reqwest invalid header value
        let cleaned = v.replace(['\r', '\n'], "").trim().to_string();
        if !cleaned.is_empty() {
            req = req.header(key, cleaned);
        }
    }
    // 强制禁用透明压缩，避免 reqwest gzip 自动解压与 Content-Length / Range 语义冲突
    req = req.header(reqwest::header::ACCEPT_ENCODING, "identity");
    if let Some(range) = range.filter(|r| !r.trim().is_empty()) {
        req = req.header(reqwest::header::RANGE, range.trim());
    }
    req
}

async fn write_relay_error(socket: &mut tokio::net::TcpStream, status: u16, reason: &str, detail: &str) {
    let body = detail.as_bytes();
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = socket.write_all(head.as_bytes()).await;
    if !body.is_empty() {
        let _ = socket.write_all(body).await;
    }
    let _ = socket.shutdown().await;
}

async fn relay_one(
    socket: &mut tokio::net::TcpStream,
    upstream: &str,
    headers: &std::collections::HashMap<String, String>,
) -> Result<(), String> {
    use tokio::io::AsyncReadExt;

    // 读掉请求头（直到空行；不带 body 的 GET/HEAD），带 30s 读超时防死连接占槽
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let n = match tokio::time::timeout(Duration::from_secs(30), socket.read(&mut chunk)).await {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(e.to_string()),
            Err(_) => {
                write_relay_error(socket, 408, "Request Timeout", "request header timeout").await;
                return Err("读取请求头超时".into());
            }
        };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.ends_with(b"\n\n") {
            break;
        }
        if buf.len() > 64 * 1024 {
            write_relay_error(socket, 431, "Request Header Fields Too Large", "headers too large").await;
            return Err("请求头过大".into());
        }
    }
    if buf.is_empty() {
        return Ok(());
    }
    let request_text = String::from_utf8_lossy(&buf).to_string();
    let method = request_text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().next())
        .unwrap_or("GET");
    let is_head = method.eq_ignore_ascii_case("HEAD");
    // 透传 Range 头（拖动进度条 / MP4 moov 探测靠它）
    let range = request_text
        .lines()
        .skip(1)
        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
        .and_then(|l| l.split_once(':'))
        .map(|(_, v)| v.trim().to_string());

    // 必须使用 download_client：api_client 带 45s 总超时，会把长视频直接腰斩
    let client = download_client().await;
    let mut resp = if is_head {
        let head_resp = apply_relay_headers(client.head(upstream), headers, range.as_deref())
            .send()
            .await;
        match head_resp {
            Ok(r) if !matches!(r.status().as_u16(), 403 | 405 | 501) => r,
            // 部分网盘 CDN 禁止 HEAD，回退 GET（不转发 body）取响应头
            _ => match apply_relay_headers(
                client.get(upstream),
                headers,
                range.as_deref().or(Some("bytes=0-0")),
            )
            .send()
            .await
            {
                Ok(r) => r,
                Err(e) => {
                    write_relay_error(socket, 502, "Bad Gateway", &format!("upstream connect failed: {e}")).await;
                    return Err(e.to_string());
                }
            },
        }
    } else {
        match apply_relay_headers(client.get(upstream), headers, range.as_deref())
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                write_relay_error(socket, 502, "Bad Gateway", &format!("upstream connect failed: {e}")).await;
                return Err(e.to_string());
            }
        }
    };

    let status = resp.status().as_u16();
    let reason = resp.status().canonical_reason().unwrap_or("OK");
    let mut head = format!("HTTP/1.1 {status} {reason}\r\n");
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream");
    let content_length = resp
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let content_range = resp
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let accept_ranges = resp
        .headers()
        .get(reqwest::header::ACCEPT_RANGES)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .or_else(|| {
            if status == 206 || content_range.is_some() {
                Some("bytes".to_string())
            } else {
                None
            }
        });
    head.push_str(&format!("Content-Type: {content_type}\r\n"));
    if let Some(len) = content_length {
        head.push_str(&format!("Content-Length: {len}\r\n"));
    }
    if let Some(cr) = content_range {
        head.push_str(&format!("Content-Range: {cr}\r\n"));
    }
    if let Some(ar) = accept_ranges {
        head.push_str(&format!("Accept-Ranges: {ar}\r\n"));
    }
    head.push_str("Connection: close\r\n\r\n");
    socket.write_all(head.as_bytes()).await.map_err(|e| e.to_string())?;
    if !is_head {
        while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
            socket.write_all(&chunk).await.map_err(|e| e.to_string())?;
        }
    }
    let _ = socket.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn relay_serves_range_from_upstream() {
        // 起一个本地回源服务器（模拟 CDN）
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let data: Vec<u8> = (0..1024u32).map(|i| (i % 251) as u8).collect();
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let data = data.clone();
                tokio::spawn(async move {
                    let mut req = vec![0u8; 4096];
                    let n = sock.read(&mut req).await.unwrap_or(0);
                    let text = String::from_utf8_lossy(&req[..n]).to_string();
                    let start = text
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|l| l.split('=').nth(1))
                        .and_then(|s| s.trim().split('-').next())
                        .and_then(|s| s.parse::<usize>().ok())
                        .unwrap_or(0);
                    let end: usize = text
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|l| l.split('=').nth(1))
                        .and_then(|s| s.trim().split('-').nth(1))
                        .and_then(|s| s.parse::<usize>().ok())
                        .unwrap_or(usize::MAX);
                    let end = end.min(data.len().saturating_sub(1));
                    let slice = &data[start..=end];
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\n\r\n",
                        slice.len(),
                        start,
                        end,
                        data.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(slice).await;
                });
            }
        });
        let relay_url = start_stream_relay(
            &format!("http://127.0.0.1:{upstream_port}/file.bin"),
            std::collections::HashMap::new(),
        )
        .await
        .unwrap();
        // 经中继请求一个 Range
        let client = reqwest::Client::new();
        let resp = client
            .get(&relay_url)
            .header("Range", "bytes=100-199")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 206);
        assert_eq!(resp.headers().get("content-range").unwrap(), "bytes 100-199/1024");
        let body = resp.bytes().await.unwrap();
        assert_eq!(body.len(), 100);
        assert_eq!(body[0], 100u8 % 251);
    }

    #[tokio::test]
    async fn relay_handles_head_without_body_and_named_path() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut req = vec![0u8; 4096];
                    let n = sock.read(&mut req).await.unwrap_or(0);
                    let text = String::from_utf8_lossy(&req[..n]).to_string();
                    assert!(
                        text.to_ascii_lowercase().contains("accept-encoding: identity"),
                        "中继应强制发送 Accept-Encoding: identity，实际:\n{text}"
                    );
                    let is_head = text.starts_with("HEAD ");
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 5\r\nAccept-Ranges: bytes\r\n\r\n";
                    let _ = sock.write_all(head.as_bytes()).await;
                    if !is_head {
                        let _ = sock.write_all(b"hello").await;
                    }
                });
            }
        });
        let relay_url = start_stream_relay_named(
            &format!("http://127.0.0.1:{upstream_port}/v.mp4"),
            std::collections::HashMap::new(),
            "我的 视频.mp4",
        )
        .await
        .unwrap();
        assert!(relay_url.contains("/stream/"), "应包含文件名后缀路径: {relay_url}");
        assert!(relay_url.ends_with(".mp4"), "应保留扩展名提示: {relay_url}");

        let client = reqwest::Client::new();
        let head_resp = client.head(&relay_url).send().await.unwrap();
        assert_eq!(head_resp.status().as_u16(), 200);
        assert_eq!(head_resp.headers().get("content-length").unwrap(), "5");
        assert!(head_resp.bytes().await.unwrap().is_empty());

        let get_resp = client.get(&relay_url).send().await.unwrap();
        assert_eq!(get_resp.status().as_u16(), 200);
        assert_eq!(get_resp.bytes().await.unwrap().as_ref(), b"hello");
    }

    #[tokio::test]
    async fn relay_returns_502_on_upstream_connect_failure() {
        // 绑定后立即释放端口确保连接被拒
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_port = probe.local_addr().unwrap().port();
        drop(probe);

        let relay_url = start_stream_relay_named(
            &format!("http://127.0.0.1:{dead_port}/dead.mp4"),
            std::collections::HashMap::new(),
            "dead.mp4",
        )
        .await
        .unwrap();
        let resp = reqwest::Client::new().get(&relay_url).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 502);
    }

    #[test]
    fn proxy_config_roundtrip() {
        set_proxy(Some("127.0.0.1"), 7890);
        let cfg = config().read().unwrap().clone();
        assert_eq!(cfg.proxy_host.as_deref(), Some("127.0.0.1"));
        assert_eq!(cfg.proxy_port, 7890);
        set_proxy(None, 0);
        let cfg = config().read().unwrap().clone();
        assert!(cfg.proxy_host.is_none());
    }
}

/// 供 engine 序列化诊断用。
pub fn config_snapshot_json() -> serde_json::Value {
    let cfg = config().read().map(|c| c.clone()).unwrap_or_default();
    json!({
        "proxy": cfg.proxy_host,
        "proxyPort": cfg.proxy_port,
        "http2": cfg.http2_enabled,
        "ignoreSsl": cfg.ignore_ssl,
    })
}
