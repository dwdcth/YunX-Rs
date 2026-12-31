use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use reqwest::blocking::Client;
use yunx_core::{CoreClient, ShareFile};

use crate::hostenv::{ffplay_effective, try_acquire_conn};

const DEFAULT_BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// 预览异步失败回调：当 ffplay 在启动缓冲窗口之后（例如慢网络 403/断流/初始化失败）
/// 未曾成功出帧便退出时，由后台监控线程回调通知 UI 弹出明确错误。
pub type PreviewErrorCallback = Arc<dyn Fn(String) + Send + Sync + 'static>;

/// 视频解析媒体预览请求（携带直链、合轨预览链、HLS 标记与完整请求头）。
#[derive(Debug, Clone, Default)]
pub struct MediaPreviewRequest {
    pub url: String,
    pub preview_url: String,
    pub audio_url: String,
    pub is_hls: bool,
    pub title: String,
    pub headers: HashMap<String, String>,
}

struct PreviewTarget {
    url: String,
    headers: HashMap<String, String>,
    at: Instant,
}

struct PreviewProxy {
    port: u16,
    entries: Mutex<HashMap<String, PreviewTarget>>,
    next: Mutex<u64>,
}

/// 预览代理并发连接计数（accept 线程抢槽，超限快速 503 关连接不 spawn 线程）。
static PREVIEW_CONN_ACTIVE: AtomicUsize = AtomicUsize::new(0);

type ProxyClientKey = (Option<(String, u16)>, bool);

/// 预览转发复用客户端：按 `(代理配置, ignore_ssl)` 缓存连接池，
/// 代理或忽略证书设置变化时自动重建，避免每次预览重建 TLS 栈。
fn proxy_client() -> Client {
    static CACHE: OnceLock<RwLock<Option<(ProxyClientKey, Client)>>> = OnceLock::new();
    let (proxy, core_ignore_ssl) = yunx_core::http::current_proxy_and_ssl();
    let ignore_ssl = core_ignore_ssl || crate::hostenv::ignore_ssl_cert();
    let key: ProxyClientKey = (proxy.clone(), ignore_ssl);
    let cell = CACHE.get_or_init(|| RwLock::new(None));
    if let Ok(guard) = cell.read()
        && let Some((cached_key, client)) = guard.as_ref()
        && *cached_key == key
    {
        return client.clone();
    }
    let client = build_proxy_client(proxy.as_ref(), ignore_ssl);
    if let Ok(mut guard) = cell.write() {
        *guard = Some((key, client.clone()));
    }
    client
}

fn build_proxy_client(proxy: Option<&(String, u16)>, ignore_ssl: bool) -> Client {
    let mut builder = Client::builder()
        .danger_accept_invalid_certs(ignore_ssl)
        // 只设连接/池超时，不设整体 timeout：流式转发长视频会被总超时腰斩
        // （下游卡死由代理 socket 的读写超时兜底回收）
        .connect_timeout(Duration::from_secs(15))
        .pool_max_idle_per_host(16)
        .pool_idle_timeout(Duration::from_secs(90));
    match proxy {
        Some((host, port)) if !host.is_empty() && *port > 0 => {
            if let Ok(p) = reqwest::Proxy::all(format!("http://{host}:{port}")) {
                builder = builder.proxy(p);
            }
        }
        _ => {
            builder = builder.no_proxy();
        }
    }
    builder.build().unwrap_or_else(|_| Client::new())
}

fn proxy_instance() -> Option<&'static Arc<PreviewProxy>> {
    static INST: OnceLock<Option<Arc<PreviewProxy>>> = OnceLock::new();
    INST.get_or_init(|| {
        for port in 37100..=37130 {
            let Ok(listener) = TcpListener::bind(("127.0.0.1", port)) else {
                continue;
            };
            let inst = Arc::new(PreviewProxy {
                port,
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

fn safe_proxy_name(hint: &str) -> String {
    let base = hint.trim().rsplit(['/', '\\']).next().unwrap_or("").trim();
    if base.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(base.len().min(64));
    for b in base.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_') {
            out.push(b as char);
        }
    }
    if out.len() > 80 {
        if let Some(dot) = out.rfind('.') {
            let ext = &out[dot..];
            if ext.len() <= 10 {
                return format!("media{ext}");
            }
        }
        return "media".to_string();
    }
    out
}

impl PreviewProxy {
    fn register(&self, url: String, headers: HashMap<String, String>, name_hint: &str) -> String {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|_, v| v.at.elapsed() < Duration::from_secs(30 * 60));
        let suffix = safe_proxy_name(name_hint);
        let format_url = |k: &str| {
            if suffix.is_empty() {
                format!("http://127.0.0.1:{}/p?k={k}", self.port)
            } else {
                format!("http://127.0.0.1:{}/p/{suffix}?k={k}", self.port)
            }
        };
        for (k, t) in entries.iter() {
            if t.url == url && t.headers == headers && t.at.elapsed() < Duration::from_secs(10 * 60)
            {
                return format_url(k);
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
        format_url(&k)
    }
}

fn serve_proxy(listener: TcpListener, inst: Arc<PreviewProxy>) {
    for stream in listener.incoming().flatten() {
        // 抢并发槽在 accept 线程内完成：超限连接不 spawn 线程，直接 503 关连接
        let Some(guard) = try_acquire_conn(&PREVIEW_CONN_ACTIVE) else {
            crate::hostenv::reject_over_limit(stream);
            continue;
        };
        let inst_c = inst.clone();
        std::thread::spawn(move || {
            // RAII：连接处理完（含出错提前 return）自动归还并发槽
            let _guard = guard;
            handle_proxy_conn(stream, inst_c);
        });
    }
}

fn read_http_head(s: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let n = s.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.ends_with(b"\n\n") {
            break;
        }
        if buf.len() > 64 * 1024 {
            return None;
        }
    }
    if buf.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn apply_proxy_headers(
    mut req: reqwest::blocking::RequestBuilder,
    headers: &HashMap<String, String>,
    range: Option<&str>,
) -> reqwest::blocking::RequestBuilder {
    for (hk, hv) in headers {
        let key = hk.trim();
        if key.is_empty()
            || key.eq_ignore_ascii_case("host")
            || key.eq_ignore_ascii_case("range")
            || key.eq_ignore_ascii_case("accept-encoding")
            || key.eq_ignore_ascii_case("connection")
            || key.eq_ignore_ascii_case("content-length")
            || key.eq_ignore_ascii_case("transfer-encoding")
        {
            continue;
        }
        let cleaned = hv.replace(['\r', '\n'], "").trim().to_string();
        if !cleaned.is_empty() {
            req = req.header(key, cleaned);
        }
    }
    req = req.header(reqwest::header::ACCEPT_ENCODING, "identity");
    if let Some(r) = range.filter(|r| !r.trim().is_empty()) {
        req = req.header(reqwest::header::RANGE, r.trim());
    }
    req
}

fn handle_proxy_conn(mut s: TcpStream, inst_c: Arc<PreviewProxy>) {
    // socket 读写超时：防死客户端无限占住线程与并发槽
    let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(60)));
    let Some(req_text) = read_http_head(&mut s) else {
        return;
    };
    let first_line = req_text.lines().next().unwrap_or_default();
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let path = parts.next().unwrap_or_default();
    let is_head = method.eq_ignore_ascii_case("HEAD");
    let key = path
        .split_once("k=")
        .map(|(_, r)| r.split('&').next().unwrap_or(r))
        .unwrap_or_default();
    let target = {
        let entries = inst_c.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.get(key).map(|t| (t.url.clone(), t.headers.clone()))
    };
    let Some((url, headers)) = target else {
        let _ = s.write_all(b"HTTP/1.1 410 Gone\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let _ = s.shutdown(Shutdown::Both);
        return;
    };
    let range = req_text
        .lines()
        .skip(1)
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.trim().eq_ignore_ascii_case("range").then(|| v.trim().to_string())
        });

    let client = proxy_client();
    let resp_res = if is_head {
        match apply_proxy_headers(client.head(&url), &headers, range.as_deref()).send() {
            Ok(r) if !matches!(r.status().as_u16(), 403 | 405 | 501) => Ok(r),
            _ => apply_proxy_headers(
                client.get(&url),
                &headers,
                range.as_deref().or(Some("bytes=0-0")),
            )
            .send(),
        }
    } else {
        apply_proxy_headers(client.get(&url), &headers, range.as_deref()).send()
    };

    let mut resp = match resp_res {
        Ok(r) => r,
        Err(e) => {
            let detail = redact_preview_log(&format!("upstream error: {e}"));
            let msg = format!(
                "HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                detail.len(),
                detail
            );
            let _ = s.write_all(msg.as_bytes());
            let _ = s.shutdown(Shutdown::Both);
            return;
        }
    };
    let status = resp.status().as_u16();
    let reason = resp.status().canonical_reason().unwrap_or("OK");
    let mut hdr = format!("HTTP/1.1 {status} {reason}\r\nConnection: close\r\n");
    let mut has_accept_ranges = false;
    let mut has_content_range = false;
    for h in ["content-type", "content-length", "content-range", "accept-ranges"] {
        if let Some(v) = resp.headers().get(h).and_then(|v| v.to_str().ok()) {
            if h == "accept-ranges" {
                has_accept_ranges = true;
            } else if h == "content-range" {
                has_content_range = true;
            }
            hdr.push_str(&format!("{h}: {v}\r\n"));
        }
    }
    if !has_accept_ranges && (status == 206 || has_content_range) {
        hdr.push_str("accept-ranges: bytes\r\n");
    }
    hdr.push_str("\r\n");
    if s.write_all(hdr.as_bytes()).is_err() {
        return;
    }
    if !is_head {
        let _ = std::io::copy(&mut resp, &mut s);
    }
    let _ = s.shutdown(Shutdown::Both);
}

pub fn cloud_preview_url(core: &CoreClient, platform: &str, f: &ShareFile) -> Result<String, String> {
    let link = core.cloud_link(platform, f).map_err(|e| e.to_string())?;
    if !link.ok || link.url.is_empty() {
        return Err(link.error.unwrap_or_else(|| "取直链失败".to_string()));
    }
    if let Some(proxy) = proxy_instance() {
        Ok(proxy.register(link.url, link.headers, &f.fname))
    } else {
        Ok(link.url)
    }
}

pub fn preview_proxy_url(url: &str, referer: &str) -> Result<String, String> {
    if url.is_empty() {
        return Err("url 为空".to_string());
    }
    let mut headers = HashMap::new();
    headers.insert("User-Agent".to_string(), DEFAULT_BROWSER_UA.to_string());
    if !referer.is_empty() {
        headers.insert("Referer".to_string(), referer.to_string());
    }
    if let Some(proxy) = proxy_instance() {
        Ok(proxy.register(url.to_string(), headers, ""))
    } else {
        Ok(url.to_string())
    }
}

pub fn cloud_preview_play(core: &CoreClient, platform: &str, f: &ShareFile) -> Result<String, String> {
    cloud_preview_play_with_callback(core, platform, f, None)
}

pub fn cloud_preview_play_with_callback(
    core: &CoreClient,
    platform: &str,
    f: &ShareFile,
    on_error: Option<PreviewErrorCallback>,
) -> Result<String, String> {
    let exe = ffplay_effective(Some(core));
    if exe.is_empty() {
        return Err("未找到 ffplay，请在「设置 → 外部工具路径」中指定 ffplay 路径或安装 ffmpeg".to_string());
    }
    let res = core
        .cloud_stream_start(platform, f)
        .map_err(|e| e.to_string())?;
    let relay_url = res
        .get("url")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("取流中继失败: {res}"))?;
    launch_ffplay(
        &exe,
        relay_url,
        &f.fname,
        &HashMap::new(),
        true,
        on_error,
    )
}

pub fn preview_play_url(url: &str, referer: &str, title: &str) -> Result<String, String> {
    let mut headers = HashMap::new();
    if !referer.trim().is_empty() {
        headers.insert("Referer".to_string(), referer.trim().to_string());
    }
    let req = MediaPreviewRequest {
        url: url.to_string(),
        title: title.to_string(),
        headers,
        ..Default::default()
    };
    preview_play_media(None, &req, None)
}

/// 预览视频解析结果中的一条媒体：
/// - 优先使用合好的 `preview_url`（如 B 站 DASH 的单文件 mp4）；
/// - 补全浏览器 User-Agent（避免 ffplay 默认 `Lavf/...` 触发 CDN 403）；
/// - 非 HLS HTTP(S) 走本地 PreviewProxy（统一复用 reqwest TLS / 代理 / 忽略证书 / Cookie/Referer）；
/// - HLS (.m3u8) 直接交给 ffplay 原生 HLS 解复用，并透传 `-user_agent` / `-headers` / `-http_proxy`。
pub fn preview_play_media(
    core: Option<&CoreClient>,
    req: &MediaPreviewRequest,
    on_error: Option<PreviewErrorCallback>,
) -> Result<String, String> {
    let exe = ffplay_effective(core);
    if exe.is_empty() {
        return Err("未找到 ffplay，请在「设置 → 外部工具路径」中指定 ffplay 路径或安装 ffmpeg".to_string());
    }
    let (play_url, is_hls) = select_playable_url(req)?;
    let mut headers = req.headers.clone();
    if !headers.keys().any(|k| k.eq_ignore_ascii_case("user-agent")) {
        headers.insert("User-Agent".to_string(), DEFAULT_BROWSER_UA.to_string());
    }

    let is_http = play_url.starts_with("http://") || play_url.starts_with("https://");
    if is_http && !is_hls {
        if let Some(proxy) = proxy_instance() {
            let name_hint = url_filename_hint(&play_url, &req.title);
            let proxied = proxy.register(play_url, headers, &name_hint);
            return launch_ffplay(&exe, &proxied, &req.title, &HashMap::new(), true, on_error);
        }
    }
    launch_ffplay(&exe, &play_url, &req.title, &headers, false, on_error)
}

fn is_hls_url(url: &str) -> bool {
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    without_query.to_ascii_lowercase().ends_with(".m3u8")
}

fn select_playable_url(req: &MediaPreviewRequest) -> Result<(String, bool), String> {
    if !req.preview_url.trim().is_empty() {
        let u = req.preview_url.trim().to_string();
        let hls = is_hls_url(&u);
        return Ok((u, hls));
    }
    let u = req.url.trim();
    if u.is_empty() {
        return Err("媒体链接为空，无法预览".to_string());
    }
    let hls = req.is_hls || is_hls_url(u);
    Ok((u.to_string(), hls))
}

fn url_filename_hint(url: &str, title: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    if let Some(seg) = path.rsplit('/').next()
        && seg.contains('.')
    {
        return seg.to_string();
    }
    if title.contains('.') {
        return title.to_string();
    }
    "video.mp4".to_string()
}

// ---------------------------------------------------------------------------
// ffplay 进程启动、stderr 实时消费、首帧/早退判定与后台错误监控
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FfplayLogState {
    seen_playback: bool,
    seen_input: bool,
    eof: bool,
    last_error: Option<String>,
    tail_lines: VecDeque<String>,
}

const STARTUP_WAIT_MAX: Duration = Duration::from_millis(1200);
const STARTUP_POLL_STEP: Duration = Duration::from_millis(50);

fn build_ffplay_command(
    exe: &str,
    target_url: &str,
    title: &str,
    headers: &HashMap<String, String>,
    is_local_relay: bool,
) -> Command {
    // CREATE_NO_WINDOW 审计：ffplay 是带播放器窗口的交互程序，**刻意不加**该标志
    // （它不是无界面 CLI 探测；加标志无益且违背弹窗播放的本意）。工程红线只约束
    // reg/shutdown/plutil 这类无界面命令。
    let mut cmd = Command::new(exe);
    let safe_title = if title.trim().is_empty() {
        "YunX 预览"
    } else {
        title.trim()
    };
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "info",
        "-stats",
        "-autoexit",
        "-window_title",
        safe_title,
    ]);

    let is_http = target_url.starts_with("http://") || target_url.starts_with("https://");
    if is_http {
        cmd.args([
            "-reconnect",
            "1",
            "-reconnect_streamed",
            "1",
            "-reconnect_delay_max",
            "5",
        ]);
    }

    if !is_local_relay && is_http {
        let mut ua: Option<String> = None;
        let mut extra_headers = String::new();
        for (k, v) in headers {
            let key = k.trim();
            let val = v.replace(['\r', '\n'], "").trim().to_string();
            if key.is_empty() || val.is_empty() {
                continue;
            }
            if key.eq_ignore_ascii_case("user-agent") {
                ua = Some(val);
            } else if key.eq_ignore_ascii_case("host")
                || key.eq_ignore_ascii_case("range")
                || key.eq_ignore_ascii_case("accept-encoding")
                || key.eq_ignore_ascii_case("connection")
            {
                continue;
            } else {
                // 统一走 -headers（每行以 \r\n 结尾），避免 ffplay -cookies 要求 Netscape path/domain 属性而静默丢 Cookie
                extra_headers.push_str(&format!("{key}: {val}\r\n"));
            }
        }
        cmd.args(["-user_agent", ua.as_deref().unwrap_or(DEFAULT_BROWSER_UA)]);
        if !extra_headers.is_empty() {
            cmd.args(["-headers", &extra_headers]);
        }
        let (proxy, _) = yunx_core::http::current_proxy_and_ssl();
        if let Some((host, port)) = proxy
            && !host.is_empty()
            && port > 0
        {
            cmd.args(["-http_proxy", &format!("http://{host}:{port}")]);
        } else {
            clear_proxy_env(&mut cmd);
        }
    } else if is_local_relay {
        // 访问本机 127.0.0.1 中继时必须清除代理环境变量，防止 Clash/Surge 等劫持本地回环流量
        clear_proxy_env(&mut cmd);
        cmd.env("no_proxy", "127.0.0.1,localhost");
        cmd.env("NO_PROXY", "127.0.0.1,localhost");
    }

    // macOS .app 从 Finder 启动时 PATH 缺少 /opt/homebrew/bin，把 exe 所在目录补入子进程 PATH
    augment_child_path(&mut cmd, exe);

    cmd.args(["-i", target_url]);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    cmd
}

fn clear_proxy_env(cmd: &mut Command) {
    for k in [
        "http_proxy",
        "HTTP_PROXY",
        "https_proxy",
        "HTTPS_PROXY",
        "all_proxy",
        "ALL_PROXY",
    ] {
        cmd.env_remove(k);
    }
}

fn augment_child_path(cmd: &mut Command, exe: &str) {
    let mut paths: Vec<std::path::PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    let mut push_unique = |dir: std::path::PathBuf| {
        if !paths.iter().any(|p| p == &dir) {
            paths.push(dir);
        }
    };
    if let Some(parent) = Path::new(exe).parent()
        && !parent.as_os_str().is_empty()
    {
        push_unique(parent.to_path_buf());
    }
    #[cfg(target_os = "macos")]
    {
        push_unique(std::path::PathBuf::from("/opt/homebrew/bin"));
        push_unique(std::path::PathBuf::from("/usr/local/bin"));
    }
    if let Ok(joined) = std::env::join_paths(paths) {
        cmd.env("PATH", joined);
    }
}

fn launch_ffplay(
    exe: &str,
    target_url: &str,
    title: &str,
    headers: &HashMap<String, String>,
    is_local_relay: bool,
    on_error: Option<PreviewErrorCallback>,
) -> Result<String, String> {
    let mut cmd = build_ffplay_command(exe, target_url, title, headers, is_local_relay);
    let child = cmd.spawn().map_err(|e| format!("启动 ffplay 失败: {e}"))?;
    monitor_ffplay_child(child, STARTUP_WAIT_MAX, on_error)
}

fn monitor_ffplay_child(
    mut child: Child,
    startup_wait: Duration,
    on_error: Option<PreviewErrorCallback>,
) -> Result<String, String> {
    let shared = Arc::new((Mutex::new(FfplayLogState::default()), Condvar::new()));
    let stderr = child.stderr.take();
    let shared_reader = shared.clone();
    // 必须持续排空 stderr：ffplay -stats 高频写状态行，若管道 64KB 写满会直接死锁播放器
    let reader_handle = std::thread::Builder::new()
        .name("yunx-ffplay-stderr".to_string())
        .spawn(move || {
            if let Some(err_stream) = stderr {
                drain_ffplay_stderr(err_stream, &shared_reader);
            }
            let (lock, cv) = &*shared_reader;
            if let Ok(mut st) = lock.lock() {
                st.eof = true;
            }
            cv.notify_all();
        })
        .ok();

    let deadline = Instant::now() + startup_wait;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            // 等待 stderr 读线程收集完最后几行报错（最多 400ms）
            wait_stderr_eof(&shared, Duration::from_millis(400));
            if let Some(h) = reader_handle {
                let _ = h.join();
            }
            let st = shared.0.lock().unwrap_or_else(|e| e.into_inner());
            // 注意：ffplay 在连接失败/403/SDL 音频打开失败时往往也以退出码 0 退出！
            // 因此「未曾进入播放状态」一律判定为启动失败并把真实报错透给用户。
            if !st.seen_playback || !status.success() {
                return Err(format_ffplay_failure(status, &st));
            }
            return Ok("ffplay-playing".to_string());
        }

        let seen = {
            let st = shared.0.lock().unwrap_or_else(|e| e.into_inner());
            st.seen_playback
        };
        if seen {
            spawn_exit_watcher(child, reader_handle, shared, on_error);
            return Ok("ffplay-playing".to_string());
        }

        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let step = STARTUP_POLL_STEP.min(deadline.saturating_duration_since(now));
        let (lock, cv) = &*shared;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let _ = cv.wait_timeout(guard, step);
    }

    // 超过启动探测窗口仍在运行（如大文件/慢 CDN 正在建连与探测流）：
    // 先返回 buffering 状态，由后台线程继续盯到进程退出；若最终没出帧就退出，回传错误通知。
    spawn_exit_watcher(child, reader_handle, shared, on_error);
    Ok("ffplay-buffering".to_string())
}

fn spawn_exit_watcher(
    mut child: Child,
    reader_handle: Option<std::thread::JoinHandle<()>>,
    shared: Arc<(Mutex<FfplayLogState>, Condvar)>,
    on_error: Option<PreviewErrorCallback>,
) {
    let _ = std::thread::Builder::new()
        .name("yunx-ffplay-watch".to_string())
        .spawn(move || {
            let status = child.wait().ok();
            if let Some(h) = reader_handle {
                let _ = h.join();
            }
            let Some(cb) = on_error else {
                return;
            };
            let st = shared.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(status) = status
                && (!st.seen_playback || (!status.success() && st.last_error.is_some()))
            {
                cb(format_ffplay_failure(status, &st));
            }
        });
}

fn wait_stderr_eof(shared: &Arc<(Mutex<FfplayLogState>, Condvar)>, max_wait: Duration) {
    let deadline = Instant::now() + max_wait;
    let (lock, cv) = &**shared;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    while !guard.eof {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let Ok((g, _)) = cv.wait_timeout(guard, deadline.saturating_duration_since(now)) else {
            break;
        };
        guard = g;
    }
}

fn drain_ffplay_stderr<R: Read>(mut reader: R, shared: &Arc<(Mutex<FfplayLogState>, Condvar)>) {
    let mut buf = [0u8; 2048];
    let mut line_buf: Vec<u8> = Vec::with_capacity(256);
    loop {
        let Ok(n) = reader.read(&mut buf) else {
            break;
        };
        if n == 0 {
            break;
        }
        for &b in &buf[..n] {
            if b == b'\n' || b == b'\r' {
                if !line_buf.is_empty() {
                    let line = String::from_utf8_lossy(&line_buf).into_owned();
                    line_buf.clear();
                    process_ffplay_line(&line, shared);
                }
            } else if line_buf.len() < 4096 {
                line_buf.push(b);
            }
        }
    }
    if !line_buf.is_empty() {
        let line = String::from_utf8_lossy(&line_buf).into_owned();
        process_ffplay_line(&line, shared);
    }
}

fn process_ffplay_line(raw: &str, shared: &Arc<(Mutex<FfplayLogState>, Condvar)>) {
    let stripped = strip_ansi(raw);
    let trimmed = stripped.trim();
    if trimmed.is_empty() {
        return;
    }
    let playback = is_playback_status_line(trimmed);
    let stats = is_stats_line(trimmed);
    let input = trimmed.starts_with("Input #");
    let err = !stats && is_ffplay_error_line(trimmed);
    let safe_line = if err || !stats {
        redact_preview_log(trimmed)
    } else {
        String::new()
    };

    let (lock, cv) = &**shared;
    let mut notify = false;
    if let Ok(mut st) = lock.lock() {
        if input {
            st.seen_input = true;
        }
        if playback && !st.seen_playback {
            st.seen_playback = true;
            notify = true;
        }
        if err {
            st.last_error = Some(safe_line.clone());
        }
        if !stats && !safe_line.is_empty() {
            if st.tail_lines.len() >= 8 {
                st.tail_lines.pop_front();
            }
            st.tail_lines.push_back(safe_line);
        }
    }
    if notify {
        cv.notify_all();
    }
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for nc in chars.by_ref() {
                if nc.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn is_stats_line(line: &str) -> bool {
    line.contains("fd=") && line.contains("aq=") && line.contains("vq=")
}

/// 匹配 ffplay 真正开始播放后的进度状态行（如 `0.12 A-V:` / `1.05 M-V:` / `-0.01 M-A:` / `0.20 V-V:`）；
/// `nan : 0.000` / `nan M-A: nan` 不会命中。
fn is_playback_status_line(line: &str) -> bool {
    for tag in ["A-V:", "M-V:", "M-A:", "V-V:"] {
        if let Some(pos) = line.find(tag) {
            let prefix = line[..pos].trim();
            if let Some(tok) = prefix.split_whitespace().last()
                && let Ok(val) = tok.parse::<f64>()
                && val.is_finite()
            {
                return true;
            }
        }
    }
    false
}

fn is_ffplay_error_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "http error",
        "server returned",
        "failed to open",
        "invalid data found",
        "connection refused",
        "connection timed out",
        "connection reset",
        "operation timed out",
        "end of file",
        "could not initialize sdl",
        "sdl_",
        "audio open failed",
        "no such file",
        "permission denied",
        "protocol not found",
        "unrecognized option",
        "option not found",
        "error opening input",
        "403 forbidden",
        "401 unauthorized",
        "404 not found",
        "410 gone",
        "412 precondition",
        "500 internal",
        "502 bad gateway",
        "503 service",
        "dyld",
        "library not loaded",
        "image not found",
        "operation not permitted",
        "could not find codec",
        "unknown format",
        "couldn't open",
        "unable to open",
        "broken pipe",
        "certificate",
        "tls",
    ];
    PATTERNS.iter().any(|p| lower.contains(p))
}

/// 脱敏预览错误日志：严禁泄露 Cookie / BDUSS / Token / 直链签名参数（工程红线）。
fn redact_preview_log(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    // 先剥离 URL 中的查询串（直链往往带 sign=/auth_key=/token=/bduss=）
    while let Some(http_idx) = rest.find("http://").or_else(|| rest.find("https://")) {
        out.push_str(&rest[..http_idx]);
        let after = &rest[http_idx..];
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | ')' | ']'))
            .unwrap_or(after.len());
        let url_part = &after[..end];
        if let Some(q) = url_part.find('?') {
            out.push_str(&url_part[..q]);
            out.push_str("?<redacted>");
        } else {
            out.push_str(url_part);
        }
        rest = &after[end..];
    }
    out.push_str(rest);

    // 对可能出现的敏感头/键值对做掩码（连同 Bearer/Basic/token 认证方案与凭证一起遮蔽 #331）
    let lower = out.to_ascii_lowercase();
    for secret in [
        "cookie:",
        "cookie=",
        "authorization:",
        "authorization=",
        "bduss=",
        "__puus=",
        "__pus=",
        "stoken=",
        "access_token=",
        "refresh_token=",
        "captcha_token=",
        "rmkey=",
        "signature=",
        "sign=",
        "token=",
    ] {
        if let Some(pos) = lower.find(secret) {
            let prefix = &out[..pos + secret.len()];
            return format!("{prefix}<redacted>");
        }
    }
    truncate_chars(&out, 220)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars).collect();
    out.push('…');
    out
}

fn format_ffplay_failure(status: ExitStatus, st: &FfplayLogState) -> String {
    if let Some(err) = &st.last_error {
        return err.clone();
    }
    if let Some(last) = st.tail_lines.back() {
        return last.clone();
    }
    match status.code() {
        Some(code) if code != 0 => format!("ffplay 异常退出（退出码 {code}）"),
        Some(_) => "ffplay 启动后未输出画面便退出（请检查直链是否过期或终端单独运行 ffplay 排查）".to_string(),
        None => "ffplay 进程被异常终止".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_status_line_distinguishes_nan_from_real_clock() {
        assert!(!is_playback_status_line(
            "    nan    :  0.000 fd=   0 aq=    0KB vq=    0KB sq=    0B f=0/0"
        ));
        assert!(!is_playback_status_line(
            "    nan M-A:    nan fd=   0 aq=    2KB vq=    0KB sq=    0B f=0/0"
        ));
        assert!(is_playback_status_line(
            "   0.01 M-A:  0.000 fd=   0 aq=    1KB vq=    0KB sq=    0B f=0/0"
        ));
        assert!(is_playback_status_line(
            "   1.23 A-V: -0.002 fd=   0 aq=   32KB vq=  210KB sq=    0B f=0/0"
        ));
        assert!(is_playback_status_line(
            "  -0.02 M-V:  0.000 fd=   0 aq=    0KB vq=   10KB sq=    0B f=0/0"
        ));
    }

    #[test]
    fn ansi_strip_and_secret_redaction_work() {
        let raw = "\x1b[31mServer returned 403 Forbidden: https://cdn.example.com/a.mp4?sign=SECRET123&token=XYZ\x1b[0m";
        let clean = redact_preview_log(&strip_ansi(raw));
        assert!(clean.contains("403 Forbidden"), "应保留错误原因: {clean}");
        assert!(!clean.contains("SECRET123"), "不应泄露签名参数: {clean}");
        assert!(!clean.contains("XYZ"), "不应泄露 token: {clean}");

        let cookie_line = "Header Cookie: BDUSS=supersecret; __puus=abc";
        let masked = redact_preview_log(cookie_line);
        assert!(!masked.contains("supersecret"), "不应泄露 Cookie: {masked}");

        let bearer_line = "Authorization: Bearer secret123";
        let masked_b = redact_preview_log(bearer_line);
        assert!(!masked_b.contains("secret123") && !masked_b.contains("Bearer"));

        let basic_line = "authorization=Basic dXNlcjpwYXNz refresh_token=tok9";
        let masked_basic = redact_preview_log(basic_line);
        assert!(!masked_basic.contains("dXNlcjpwYXNz") && !masked_basic.contains("Basic"));

        let refresh_line = "payload refresh_token=tok999";
        assert!(!redact_preview_log(refresh_line).contains("tok999"));

        let tok_line = "param token=abc123";
        assert!(!redact_preview_log(tok_line).contains("abc123"));
    }

    #[test]
    fn select_playable_url_prefers_merged_preview_url() {
        let req = MediaPreviewRequest {
            url: "https://upos.bilivideo.com/dash_video.m4s".into(),
            preview_url: "https://upos.bilivideo.com/merged.mp4".into(),
            audio_url: "https://upos.bilivideo.com/dash_audio.m4s".into(),
            is_hls: false,
            title: "demo".into(),
            headers: HashMap::new(),
        };
        let (u, hls) = select_playable_url(&req).unwrap();
        assert_eq!(u, "https://upos.bilivideo.com/merged.mp4");
        assert!(!hls);

        let hls_req = MediaPreviewRequest {
            url: "https://cdn.acfun.cn/live/index.m3u8?auth=1".into(),
            is_hls: false,
            ..Default::default()
        };
        let (_, hls2) = select_playable_url(&hls_req).unwrap();
        assert!(hls2);
    }

    #[cfg(unix)]
    #[test]
    fn monitor_reports_error_even_when_ffplay_exits_zero_without_playback() {
        // 复现 ffplay 真实行为：打印 HTTP 403 后以退出码 0 退出
        let child = Command::new("sh")
            .args([
                "-c",
                "echo '    nan    :  0.000 fd=   0 aq=    0KB vq=    0KB sq=    0B f=0/0' >&2; \
                 echo '[https @ 0x1] HTTP error 403 Forbidden' >&2; \
                 exit 0",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let err = monitor_ffplay_child(child, Duration::from_secs(2), None)
            .expect_err("未出帧即退出应返回明确错误");
        assert!(err.contains("403 Forbidden"), "应透传真实错误原因: {err}");
    }

    #[cfg(unix)]
    #[test]
    fn monitor_succeeds_quickly_when_playback_clock_appears() {
        let child = Command::new("sh")
            .args([
                "-c",
                "echo 'Input #0, mov,mp4, from stream:' >&2; \
                 echo '   0.15 A-V:  0.000 fd=   0 aq=   12KB vq=   48KB sq=    0B f=0/0' >&2; \
                 sleep 0.2",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let res = monitor_ffplay_child(child, Duration::from_secs(2), None).unwrap();
        assert_eq!(res, "ffplay-playing");
    }

    #[cfg(unix)]
    #[test]
    fn monitor_invokes_late_error_callback_when_buffering_fails_later() {
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let cb: PreviewErrorCallback = Arc::new(move |msg| {
            let _ = tx.send(msg);
        });
        let child = Command::new("sh")
            .args([
                "-c",
                "sleep 0.25; echo 'http://127.0.0.1:9/v.mp4: Connection refused' >&2; exit 0",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let res = monitor_ffplay_child(child, Duration::from_millis(80), Some(cb)).unwrap();
        assert_eq!(res, "ffplay-buffering");
        let late_err = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(
            late_err.contains("Connection refused"),
            "延迟失败应通过回调通知 UI: {late_err}"
        );
    }

    #[test]
    fn proxy_forwards_head_and_range_with_identity_encoding() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let up_port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut sock in listener.incoming().flatten().take(2) {
                let Some(req) = read_http_head(&mut sock) else {
                    continue;
                };
                assert!(
                    req.to_ascii_lowercase().contains("accept-encoding: identity"),
                    "应发送 Accept-Encoding: identity:\n{req}"
                );
                assert!(
                    req.to_ascii_lowercase()
                        .contains("referer: https://www.bilibili.com/"),
                    "应转发自定义 Referer:\n{req}"
                );
                if req.starts_with("HEAD ") {
                    let _ = sock.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 16\r\nAccept-Ranges: bytes\r\n\r\n",
                    );
                } else {
                    let _ = sock.write_all(
                        b"HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nContent-Length: 4\r\nContent-Range: bytes 2-5/16\r\n\r\n2345",
                    );
                }
            }
        });

        let proxy = proxy_instance().unwrap();
        let mut hdrs = HashMap::new();
        hdrs.insert("Referer".into(), "https://www.bilibili.com/".into());
        let local = proxy.register(
            format!("http://127.0.0.1:{up_port}/clip.mp4"),
            hdrs,
            "clip.mp4",
        );
        assert!(local.contains("/p/clip.mp4?k="), "代理 URL 应保留文件名提示: {local}");

        let client = Client::builder().no_proxy().build().unwrap();
        let h = client.head(&local).send().unwrap();
        assert_eq!(h.status().as_u16(), 200);
        assert_eq!(h.headers().get("content-length").unwrap(), "16");

        let g = client.get(&local).header("Range", "bytes=2-5").send().unwrap();
        assert_eq!(g.status().as_u16(), 206);
        assert_eq!(g.headers().get("accept-ranges").unwrap(), "bytes");
        assert_eq!(g.bytes().unwrap().as_ref(), b"2345");
    }
}
