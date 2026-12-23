use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{OnceLock, RwLock};
use std::time::{Duration, Instant};

static IGNORE_SSL_CERT: AtomicBool = AtomicBool::new(false);

pub fn set_ignore_ssl_cert(ignore: bool) {
    IGNORE_SSL_CERT.store(ignore, Ordering::Relaxed);
}

pub fn ignore_ssl_cert() -> bool {
    IGNORE_SSL_CERT.load(Ordering::Relaxed)
}

/// 外部探测缓存 TTL：host_status() 高频调用不再反复 fork 系统代理探测（gsettings/reg query）
/// 与全 PATH 扫 ffmpeg/chromium；设置变更（保存工具路径/手动刷新）经
/// invalidate_host_status_cache() 立即生效，未显式失效时最迟 30s 后自然过期。
const PROBE_CACHE_TTL: Duration = Duration::from_secs(30);

/// 进程级 TTL 探测缓存：(值, 采样时间)。OnceLock 惰性建锁 + RwLock 并发读；
/// 值为 Option/空串的"未找到"负结果同样缓存，避免无工具机器上每次都全 PATH 扫描。
struct TtlCache<T>(OnceLock<RwLock<Option<(T, Instant)>>>);

impl<T: Clone> TtlCache<T> {
    const fn new() -> Self {
        Self(OnceLock::new())
    }

    /// TTL 内命中返回缓存副本；未初始化/已过期/已失效返回 None
    fn read(&self, ttl: Duration) -> Option<T> {
        let g = self.0.get()?.read().unwrap_or_else(|e| e.into_inner());
        let (v, at) = g.as_ref()?;
        (at.elapsed() < ttl).then(|| v.clone())
    }

    /// 写入新采样值（刷新采样时间）
    fn write(&self, v: T) {
        let mut g = self
            .0
            .get_or_init(|| RwLock::new(None))
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *g = Some((v, Instant::now()));
    }

    /// 失效缓存（下次读取必未命中）
    fn invalidate(&self) {
        if let Some(lock) = self.0.get()
            && let Ok(mut g) = lock.write()
        {
            *g = None;
        }
    }

    /// 仅测试：把采样时间倒拨过 TTL，模拟 30s 过期
    #[cfg(test)]
    fn force_expire(&self) {
        if let Some(lock) = self.0.get()
            && let Ok(mut g) = lock.write()
            && let Some((_, at)) = g.as_mut()
        {
            *at = Instant::now() - PROBE_CACHE_TTL - Duration::from_millis(50);
        }
    }
}

/// 命中缓存直接返回；未命中执行真实探测并回填。探测以闭包注入，便于单测计数/替换。
fn cached_probe<T: Clone>(cache: &TtlCache<T>, probe: impl FnOnce() -> T) -> T {
    if let Some(v) = cache.read(PROBE_CACHE_TTL) {
        return v;
    }
    let v = probe();
    cache.write(v.clone());
    v
}

static SYSTEM_PROXY_CACHE: TtlCache<Option<(String, i32)>> = TtlCache::new();
static FFMPEG_CACHE: TtlCache<String> = TtlCache::new();
static FFPLAY_CACHE: TtlCache<String> = TtlCache::new();
static CHROMIUM_CACHE: TtlCache<Option<String>> = TtlCache::new();
static CUSTOM_FFMPEG_PATH: OnceLock<RwLock<String>> = OnceLock::new();
static CUSTOM_FFPLAY_PATH: OnceLock<RwLock<String>> = OnceLock::new();

fn set_custom_slot(slot: &OnceLock<RwLock<String>>, val: &str) {
    let lock = slot.get_or_init(|| RwLock::new(String::new()));
    if let Ok(mut g) = lock.write() {
        *g = val.trim().to_string();
    }
}

fn get_custom_slot(slot: &OnceLock<RwLock<String>>) -> String {
    slot.get()
        .and_then(|l| l.read().ok().map(|g| g.clone()))
        .unwrap_or_default()
}

/// 失效全部 host_status 外部探测缓存（系统代理 / ffmpeg / ffplay / 浏览器自动探测）。
/// 保存工具路径设置或手动点刷新时由调用方调用，确保设置变更立即生效（不被 30s TTL 拖住）。
pub fn invalidate_host_status_cache() {
    SYSTEM_PROXY_CACHE.invalidate();
    FFMPEG_CACHE.invalidate();
    FFPLAY_CACHE.invalidate();
    CHROMIUM_CACHE.invalidate();
}

// ---------------------------------------------------------------------------
// 每连接一线程的有界并发守卫（预览代理 / 扩展桥共用）
// ---------------------------------------------------------------------------

/// 单个「每 TCP 连接一个 OS 线程」服务允许的最大并发连接数。
/// 超限连接在 accept 线程内直接 503 关闭、不 spawn 线程——防异常客户端风暴打爆线程数。
pub(crate) const MAX_SERVICE_CONNS: usize = 32;

/// 并发槽 RAII 守卫：持有期间占用计数，Drop 时自动归还（无界线程禁令的守卫形态）。
pub(crate) struct ConnSlotGuard {
    counter: &'static AtomicUsize,
}

/// 原子计数版并发槽获取：当前活跃数已达 MAX_SERVICE_CONNS 时返回 None（调用方快速降级）。
pub(crate) fn try_acquire_conn(counter: &'static AtomicUsize) -> Option<ConnSlotGuard> {
    let prev = counter.fetch_add(1, Ordering::AcqRel);
    if prev >= MAX_SERVICE_CONNS {
        // 抢过头：立即归还本次多加的计数
        counter.fetch_sub(1, Ordering::Release);
        return None;
    }
    Some(ConnSlotGuard { counter })
}

impl Drop for ConnSlotGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::Release);
    }
}

/// 并发超限的快速降级：写 `503 Service Unavailable` 并立即半关连接（preview/bridge 共用）。
pub(crate) fn reject_over_limit(mut stream: std::net::TcpStream) {
    use std::io::Write as _;
    use std::net::Shutdown;
    let _ = stream.write_all(
        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    );
    let _ = stream.shutdown(Shutdown::Both);
}

/// Windows 下无界面 CLI 子进程（reg query / shutdown 等纯命令行探测与操作）统一入口：
/// 加 CREATE_NO_WINDOW（0x0800_0000）防弹出控制台黑框（工程红线）。
/// 注意：ffplay（要弹播放器窗口）与交互式 `--app` 浏览器等带界面的程序**绝不**走此入口。
#[cfg(target_os = "windows")]
fn headless_command(program: &str) -> Command {
    use std::os::windows::process::CommandExt;
    let mut cmd = Command::new(program);
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

use reqwest::blocking::Client;
use serde_json::{Value, json};
use yunx_core::CoreClient;

pub fn default_data_dir() -> PathBuf {
    if let Ok(v) = std::env::var("YUNX_DESKTOP_DATA_DIR")
        && !v.trim().is_empty()
    {
        return PathBuf::from(v.trim());
    }
    if let Some(home) = dirs::home_dir() {
        return home.join(".yunx-wails");
    }
    PathBuf::from(".yunx-wails")
}

/// Set `YUNX_DESKTOP_DATA_DIR` before touching any core/lock files (matches Go `setDefaultDataDir`).
pub fn set_default_data_dir_env() {
    if std::env::var_os("YUNX_DESKTOP_DATA_DIR")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        return;
    }
    if let Some(home) = dirs::home_dir() {
        // SAFETY: Called once at process startup before spawning background threads.
        unsafe {
            std::env::set_var("YUNX_DESKTOP_DATA_DIR", home.join(".yunx-wails"));
        }
    }
}

/// Detect system HTTP proxy (env vars -> GNOME gsettings on Linux -> Windows registry).
/// 带 30s TTL 缓存：高频 host_status()/system 代理应用不再每次 fork gsettings / reg query。
pub fn resolve_system_proxy() -> Option<(String, i32)> {
    resolve_system_proxy_with(resolve_system_proxy_probe)
}

/// 注入探测闭包的缓存版（供单测计数/替换），语义与 resolve_system_proxy 一致。
fn resolve_system_proxy_with(probe: impl Fn() -> Option<(String, i32)>) -> Option<(String, i32)> {
    cached_probe(&SYSTEM_PROXY_CACHE, probe)
}

/// 真实系统代理探测（无缓存）。
fn resolve_system_proxy_probe() -> Option<(String, i32)> {
    for key in [
        "https_proxy",
        "HTTPS_PROXY",
        "http_proxy",
        "HTTP_PROXY",
        "all_proxy",
        "ALL_PROXY",
    ] {
        if let Ok(v) = std::env::var(key)
            && let Some(parsed) = parse_proxy(&v)
        {
            return Some(parsed);
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Ok(out) = Command::new("gsettings")
            .args(["get", "org.gnome.system.proxy", "mode"])
            .output()
            && String::from_utf8_lossy(&out.stdout).trim() == "'manual'"
        {
            let h = gsettings_get("org.gnome.system.proxy.http", "host");
            let p = gsettings_get("org.gnome.system.proxy.http", "port");
            let host = h.trim_matches('\'').to_string();
            if !host.is_empty()
                && let Ok(port) = p.trim_matches('\'').parse::<i32>()
                && port > 0
            {
                return Some((host, port));
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        // reg query 为无界面 CLI 探测：走 headless_command（CREATE_NO_WINDOW 防黑框）
        if let Ok(out) = headless_command("reg")
            .args([
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
                "/v",
                "ProxyEnable",
            ])
            .output()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            if text.contains("0x1")
                && let Ok(srv) = headless_command("reg")
                    .args([
                        "query",
                        r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
                        "/v",
                        "ProxyServer",
                    ])
                    .output()
            {
                let srv_text = String::from_utf8_lossy(&srv.stdout);
                for line in srv_text.lines() {
                    if let Some(idx) = line.find("REG_SZ") {
                        let val = line[idx + 6..].trim();
                        if let Some(parsed) = parse_proxy(val) {
                            return Some(parsed);
                        }
                    }
                }
            }
        }
    }

    None
}

#[cfg(target_os = "linux")]
fn gsettings_get(schema: &str, key: &str) -> String {
    Command::new("gsettings")
        .args(["get", schema, key])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

fn parse_proxy(raw: &str) -> Option<(String, i32)> {
    let s = raw.trim();
    if s.is_empty() || s.to_ascii_lowercase().starts_with("socks") {
        return None;
    }
    let hp = s.split_once("://").map(|(_, r)| r).unwrap_or(s);
    let hp = hp.split('/').next().unwrap_or(hp);
    let (host, port_str) = hp.rsplit_once(':')?;
    let host = host.trim_matches(['[', ']']).to_string();
    let port: i32 = port_str.parse().ok()?;
    if host.is_empty() || port <= 0 {
        None
    } else {
        Some((host, port))
    }
}

/// Machine identifier matching core `DbKeyStore` standard tier.
pub fn machine_id() -> String {
    #[cfg(target_os = "windows")]
    {
        // reg query 为无界面 CLI 探测：CREATE_NO_WINDOW 防控制台黑框
        if let Ok(out) = headless_command("reg")
            .args([
                "query",
                r"HKLM\SOFTWARE\Microsoft\Cryptography",
                "/v",
                "MachineGuid",
            ])
            .output()
        {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                if let Some(idx) = line.find("REG_SZ") {
                    let v = line[idx + 6..].trim();
                    if !v.is_empty() {
                        return v.to_string();
                    }
                }
            }
        }
        return String::new();
    }
    #[cfg(target_os = "linux")]
    {
        for p in ["/etc/machine-id", "/var/lib/dbus/machine-id"] {
            if let Ok(s) = std::fs::read_to_string(p) {
                let v = s.trim();
                if !v.is_empty() {
                    return v.to_string();
                }
            }
        }
        String::new()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        String::new()
    }
}

/// 自动探测 PATH 中的 ffmpeg（带 30s TTL 缓存，含"未找到"负结果缓存）。
/// 配置自定义路径的优先级逻辑在 host_status/set_ffmpeg 的调用侧，不受此缓存影响。
pub fn ffmpeg_auto() -> String {
    ffmpeg_auto_with(|| find_in_path("ffmpeg").unwrap_or_default())
}

/// 注入探测闭包的缓存版（供单测计数/替换），语义与 ffmpeg_auto 一致。
fn ffmpeg_auto_with(probe: impl Fn() -> String) -> String {
    cached_probe(&FFMPEG_CACHE, probe)
}

/// 根据给定的 ffmpeg 可执行文件路径查找同目录下的 ffplay / ffplay.exe。
fn ffplay_sibling_of(ffmpeg_path: &str) -> Option<String> {
    let trimmed = ffmpeg_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let dir = Path::new(trimmed).parent()?;
    let p = dir.join(if cfg!(target_os = "windows") {
        "ffplay.exe"
    } else {
        "ffplay"
    });
    p.is_file().then(|| p.to_string_lossy().into_owned())
}

/// 自动探测 ffplay（带 30s TTL 缓存，含"未找到"负结果缓存）：
/// 1) 自动探测到的 ffmpeg 同目录；2) core locate_ffmpeg 同目录；3) PATH 及系统常见目录（含 macOS Homebrew）。
pub fn ffplay_auto() -> String {
    cached_probe(&FFPLAY_CACHE, || {
        if let Some(p) = ffplay_sibling_of(&ffmpeg_auto()) {
            return p;
        }
        if let Some(core_ff) = yunx_core::download::ffmpeg_muxer::locate_ffmpeg()
            && let Some(p) = ffplay_sibling_of(&core_ff.to_string_lossy())
        {
            return p;
        }
        find_in_path("ffplay").unwrap_or_default()
    })
}

/// 按优先级解析有效 ffplay 路径：
/// 1) 用户显式配置的 `settings.ffplayPath`；
/// 2) 用户显式配置的 `settings.ffmpegPath` 同级目录；
/// 3) 自动探测（`ffplay_auto()`，含 macOS `/opt/homebrew/bin`、`/usr/local/bin` 等）。
pub fn ffplay_effective(core: Option<&CoreClient>) -> String {
    let custom_ffplay = core
        .and_then(|c| c.kv_get("settings.ffplayPath"))
        .unwrap_or_else(|| get_custom_slot(&CUSTOM_FFPLAY_PATH));
    let custom_ffmpeg = core
        .and_then(|c| c.kv_get("settings.ffmpegPath"))
        .unwrap_or_else(|| get_custom_slot(&CUSTOM_FFMPEG_PATH));
    resolve_ffplay_path(&custom_ffplay, &custom_ffmpeg, ffplay_auto)
}

fn resolve_ffplay_path(
    custom_ffplay: &str,
    custom_ffmpeg: &str,
    auto_probe: impl FnOnce() -> String,
) -> String {
    let fp = custom_ffplay.trim();
    if !fp.is_empty() && Path::new(fp).is_file() {
        return fp.to_string();
    }
    if let Some(sib) = ffplay_sibling_of(custom_ffmpeg) {
        return sib;
    }
    auto_probe()
}

/// 平台常见外部工具目录兜底：macOS 从 Finder 启动 `.app` 时 `PATH` 往往只有 `/usr/bin:/bin`，
/// 缺少 Homebrew (`/opt/homebrew/bin`、`/usr/local/bin`) 与 MacPorts (`/opt/local/bin`)。
fn extra_bin_dirs() -> Vec<PathBuf> {
    let mut dirs_out = Vec::new();
    #[cfg(target_os = "macos")]
    {
        for d in ["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin"] {
            dirs_out.push(PathBuf::from(d));
        }
        if let Some(home) = dirs::home_dir() {
            dirs_out.push(home.join(".local").join("bin"));
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(home) = dirs::home_dir() {
            dirs_out.push(home.join(".local").join("bin"));
        }
        for d in ["/usr/local/bin", "/usr/bin"] {
            dirs_out.push(PathBuf::from(d));
        }
    }
    #[cfg(target_os = "windows")]
    {
        dirs_out.push(PathBuf::from(r"C:\ffmpeg\bin"));
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            dirs_out.push(PathBuf::from(local).join("Microsoft").join("WinGet").join("Links"));
        }
        if let Some(home) = dirs::home_dir() {
            dirs_out.push(home.join("scoop").join("shims"));
        }
    }
    dirs_out
}

pub fn find_in_path(name: &str) -> Option<String> {
    let probe_dir = |dir: &Path| -> Option<String> {
        let p = dir.join(name);
        if p.is_file() {
            return Some(p.to_string_lossy().into_owned());
        }
        #[cfg(target_os = "windows")]
        {
            let pe = dir.join(format!("{name}.exe"));
            if pe.is_file() {
                return Some(pe.to_string_lossy().into_owned());
            }
        }
        None
    };
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if let Some(found) = probe_dir(&dir) {
                return Some(found);
            }
        }
    }
    for dir in extra_bin_dirs() {
        if let Some(found) = probe_dir(&dir) {
            return Some(found);
        }
    }
    None
}

/// Inject machine id, proxy, and ffmpeg directly into the just-initialized core isolate.
pub fn apply_host_defaults(core: &CoreClient) {
    let id = core
        .kv_get_direct("settings.machineId")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(machine_id);
    if !id.is_empty() {
        let _ = core.host_set_machine_id_direct(&id);
    }

    let settings = core
        .call_direct_json(json!({"cmd": "settings_list"}))
        .ok()
        .and_then(|v| v.get("settings").cloned())
        .unwrap_or_else(|| json!({}));
    let mode = settings
        .get("proxyMode")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("direct");
    let host = settings
        .get("proxyHost")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let port = settings
        .get("proxyPort")
        .and_then(Value::as_i64)
        .unwrap_or(0) as i32;
    let _ = apply_proxy_direct(core, mode, host, port);

    if let Some(ff) = core
        .kv_get_direct("settings.ffmpegPath")
        .filter(|s| !s.is_empty())
    {
        set_custom_slot(&CUSTOM_FFMPEG_PATH, &ff);
        let _ = core.host_set_ffmpeg_direct(&ff);
    }
    if let Some(fp) = core
        .kv_get_direct("settings.ffplayPath")
        .filter(|s| !s.is_empty())
    {
        set_custom_slot(&CUSTOM_FFPLAY_PATH, &fp);
    }
}

fn apply_proxy_direct(core: &CoreClient, mode: &str, host: &str, port: i32) -> Result<Value, String> {
    let (applied_host, applied_port) = match mode {
        "manual" => {
            if host.is_empty() || port <= 0 {
                return Err("manual 代理需要 host 与 port".to_string());
            }
            (Some(host), port)
        }
        "system" => match resolve_system_proxy() {
            Some((h, p)) => {
                let res = core
                    .host_set_proxy_direct(Some(&h), p)
                    .map_err(|e| e.to_string())?;
                persist_proxy(core, mode, host, port)?;
                return Ok(res);
            }
            None => (None, 0),
        },
        "direct" => (None, 0),
        _ => return Err(format!("未知代理模式：{mode}")),
    };
    let res = core
        .host_set_proxy_direct(applied_host, applied_port)
        .map_err(|e| e.to_string())?;
    persist_proxy(core, mode, host, port)?;
    Ok(res)
}

fn persist_proxy(core: &CoreClient, mode: &str, host: &str, port: i32) -> Result<(), String> {
    for (k, v) in [
        ("proxyMode", mode.to_string()),
        ("proxyHost", host.to_string()),
        ("proxyPort", port.to_string()),
    ] {
        let _ = core.call_direct_json(json!({"cmd": "settings_set", "key": k, "value": v}));
    }
    Ok(())
}

pub fn set_proxy(core: &CoreClient, mode: &str, host: &str, port: i32) -> Result<Value, String> {
    core.ensure_open().map_err(|e| e.to_string())?;
    apply_proxy_direct(core, mode, host, port)
}

pub fn set_ffmpeg(core: &CoreClient, path: &str) -> Result<Value, String> {
    core.ensure_open().map_err(|e| e.to_string())?;
    let trimmed = path.trim();
    let effective = if trimmed.is_empty() {
        ffmpeg_auto()
    } else {
        trimmed.to_string()
    };
    let res = core
        .host_set_ffmpeg_direct(&effective)
        .map_err(|e| e.to_string())?;
    set_custom_slot(&CUSTOM_FFMPEG_PATH, trimmed);
    let _ = core.kv_put("settings.ffmpegPath", &effective);
    Ok(res)
}

pub fn set_ffplay(core: &CoreClient, path: &str) -> Result<String, String> {
    core.ensure_open().map_err(|e| e.to_string())?;
    let trimmed = path.trim();
    if !trimmed.is_empty() && !Path::new(trimmed).is_file() {
        return Err(format!("指定的 ffplay 文件不存在：{trimmed}"));
    }
    set_custom_slot(&CUSTOM_FFPLAY_PATH, trimmed);
    core.kv_put("settings.ffplayPath", trimmed)
        .map_err(|e| e.to_string())?;
    invalidate_host_status_cache();
    Ok(ffplay_effective(Some(core)))
}

/// 浏览器探测（带 30s TTL 缓存）：配置的自定义路径（settings.browserPath）优先于缓存探测结果，
/// 自定义路径缺失/无效时才走 yunx-cdp 自动探测（缓存含"未找到"负结果）。
fn detect_browser_cached(custom_path: &str) -> Option<String> {
    if !custom_path.trim().is_empty() {
        let pb = PathBuf::from(custom_path.trim());
        if pb.is_file() {
            return Some(pb.to_string_lossy().into_owned());
        }
    }
    cached_probe(&CHROMIUM_CACHE, || {
        yunx_cdp::find_chromium(None).map(|p| p.to_string_lossy().into_owned())
    })
}

pub fn host_status(core: &CoreClient) -> Value {
    let sys = resolve_system_proxy();
    let ffmpeg = core.kv_get("settings.ffmpegPath").unwrap_or_default();
    let ffmpeg_auto_path = ffmpeg_auto();
    let ffmpeg_detected = if !ffmpeg.trim().is_empty() && Path::new(ffmpeg.trim()).is_file() {
        ffmpeg.trim().to_string()
    } else if !ffmpeg_auto_path.is_empty() && Path::new(&ffmpeg_auto_path).is_file() {
        ffmpeg_auto_path.clone()
    } else {
        yunx_core::download::ffmpeg_muxer::locate_ffmpeg()
            .filter(|p| p.is_file())
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let ffplay_custom = core.kv_get("settings.ffplayPath").unwrap_or_default();
    let ffplay_auto_path = ffplay_auto();
    let ffplay_detected = resolve_ffplay_path(&ffplay_custom, &ffmpeg_detected, || {
        ffplay_auto_path.clone()
    });
    let browser = detect_browser_cached(&core.kv_get("settings.browserPath").unwrap_or_default());
    json!({
        "systemProxyHost": sys.as_ref().map(|s| s.0.as_str()).unwrap_or(""),
        "systemProxyPort": sys.as_ref().map(|s| s.1).unwrap_or(0),
        "ffmpegPath": ffmpeg,
        "ffmpegAuto": ffmpeg_auto_path,
        "ffmpegDetected": ffmpeg_detected,
        "ffmpegFound": !ffmpeg_detected.is_empty(),
        "ffplayPath": ffplay_custom,
        "ffplayAuto": ffplay_auto_path,
        "ffplayDetected": ffplay_detected,
        "ffplayFound": !ffplay_detected.is_empty(),
        "browserPath": browser.unwrap_or_default(),
        "machineIdAvailable": !machine_id().is_empty(),
    })
}

pub fn open_file(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("路径为空".to_string());
    }
    open::that_detached(path).map_err(|e| format!("打开文件失败: {e}"))
}

pub fn open_directory(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("路径为空".to_string());
    }
    let p = Path::new(path);
    let target = if p.is_dir() {
        p
    } else {
        p.parent().unwrap_or(p)
    };
    open::that_detached(target).map_err(|e| format!("打开目录失败: {e}"))
}

pub fn shutdown_system() -> Result<(), String> {
    // Windows 下 shutdown.exe 为无界面 CLI：CREATE_NO_WINDOW 防控制台黑框一闪而过
    #[cfg(target_os = "windows")]
    let res = headless_command("shutdown").args(["/s", "/t", "0"]).spawn();
    #[cfg(target_os = "macos")]
    let res = Command::new("osascript")
        .args(["-e", "tell app \"System Events\" to shut down"])
        .spawn();
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let res = Command::new("systemctl").arg("poweroff").spawn();
    res.map(|_| ()).map_err(|e| format!("关机失败: {e}"))
}

pub fn fetch_url(url: &str) -> Result<String, String> {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err("仅支持 http(s) URL".to_string());
    }
    let client = Client::builder()
        .timeout(Duration::from_secs(15))
        .danger_accept_invalid_certs(ignore_ssl_cert())
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .get(url)
        .header(
            "User-Agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36",
        )
        .send()
        .map_err(|e| format!("请求失败: {e}"))?;
    let bytes = resp.bytes().map_err(|e| format!("读取失败: {e}"))?;
    let slice = &bytes[..bytes.len().min(512 << 10)];
    Ok(String::from_utf8_lossy(slice).into_owned())
}

/// 查询路径所在磁盘的剩余可用字节数（普通用户可写额度）。
/// 跨平台：Unix 用 `statvfs`（`f_bavail × f_frsize`），Windows 用 `GetDiskFreeSpaceExW`；
/// 目录尚不存在时向上回退到最近的存在祖先。查询失败返回 None。
pub fn disk_free_bytes(path: &std::path::Path) -> Option<u64> {
    // 向上回退到存在的祖先（目标目录可能尚未创建）
    let mut probe = path.to_path_buf();
    loop {
        if probe.exists() {
            break;
        }
        probe = probe.parent()?.to_path_buf();
    }
    disk_free_bytes_at(&probe)
}

#[cfg(unix)]
fn disk_free_bytes_at(path: &std::path::Path) -> Option<u64> {
    let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c.as_ptr(), &mut stat) };
    if rc != 0 {
        return None;
    }
    // f_bavail：非 root 用户可用块数；f_frsize：块字节数。
    // 个别 FUSE/网络盘会报 f_frsize == 0：回退 f_bsize，且用饱和乘防溢出。
    let bsize = if stat.f_frsize > 0 { stat.f_frsize as u64 } else { stat.f_bsize as u64 };
    Some((stat.f_bavail as u64).saturating_mul(bsize))
}

#[cfg(windows)]
fn disk_free_bytes_at(path: &std::path::Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    // GetDiskFreeSpaceExW 原生支持任意已存在目录路径（含 NTFS 挂载卷/目录联接），
    // 直接传探测目录即可（调用方 disk_free_bytes 已向上回退到存在祖先）。
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    #[repr(C)]
    struct FreeBytes {
        available: i64,
        total: i64,
        free: i64,
    }
    let mut out = FreeBytes { available: 0, total: 0, free: 0 };
    // kernel32 GetDiskFreeSpaceExW：零额外 crate。
    // edition 2024：extern 块必须 unsafe extern 并显式 link 库名，否则 Windows 编译失败。
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            directoryname: *const u16,
            freebytesavailable: *mut i64,
            totalnumberofbytes: *mut i64,
            totalnumberoffreebytes: *mut i64,
        ) -> i32;
    }
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut out.available, &mut out.total, &mut out.free) };
    (ok != 0).then(|| out.available.max(0) as u64)
}

#[cfg(test)]
mod disk_free_tests {
    use super::disk_free_bytes;

    #[test]
    fn returns_some_for_existing_dir() {
        // /tmp 所在磁盘必然可查（Linux/macOS/Windows 临时盘）
        let dir = std::env::temp_dir();
        let free = disk_free_bytes(&dir);
        assert!(free.is_some(), "临时目录磁盘剩余空间应可查询");
        assert!(free.unwrap() > 0, "临时盘剩余空间应为正数");
    }

    #[test]
    fn returns_some_positive_for_created_tempdir() {
        // 真实创建的临时目录（非仅依赖系统 /tmp 存在）：Some 且 > 0
        let dir = tempfile::tempdir().unwrap();
        let free = disk_free_bytes(dir.path());
        assert!(free.is_some(), "tempdir 所在磁盘剩余空间应可查询");
        assert!(free.unwrap() > 0, "tempdir 磁盘剩余空间应为正数");
    }

    #[test]
    fn falls_back_to_existing_ancestor_for_missing_path() {
        let dir = std::env::temp_dir();
        // 深层不存在子目录：应回退到存在的祖先并成功查询
        let deep = dir.join("yunx-disk-free-test/a/b/c");
        assert!(disk_free_bytes(&deep).is_some(), "不存在路径应回退到祖先");
    }

    #[test]
    fn relative_path_without_existing_ancestor_is_none() {
        // 极端路径安全：相对路径连同其全部祖先都不存在（"" 也不存在，
        // 且 "" 无 parent）→ 函数应返回 None 而非 panic/死循环
        let free = disk_free_bytes(std::path::Path::new("yunx-no-such-ancestor/child/a"));
        assert!(free.is_none(), "无任何存在祖先的相对路径应安全返回 None");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    /// 触碰进程级真实 static 缓存的测试共用一把锁，避免 cargo test 并行线程互相踩缓存
    static SHARED_STATIC_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn cached_probe_hits_within_ttl_and_reprobes_after_expiry() {
        // 函数局部 static：每个测试独享缓存实例，天然隔离
        static CACHE: TtlCache<u32> = TtlCache::new();
        let count = AtomicUsize::new(0);
        // 首次调用：真实探测一次
        assert_eq!(cached_probe(&CACHE, || { count.fetch_add(1, Ordering::SeqCst); 7 }), 7);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        // TTL 内再调：命中缓存，零探测、返回旧值
        assert_eq!(cached_probe(&CACHE, || { count.fetch_add(1, Ordering::SeqCst); 8 }), 7);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        // 30s 过期（倒拨采样时间模拟）：重探拿新值
        CACHE.force_expire();
        assert_eq!(cached_probe(&CACHE, || { count.fetch_add(1, Ordering::SeqCst); 9 }), 9);
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn cached_probe_caches_negative_results_and_invalidate_reprobes() {
        static CACHE: TtlCache<Option<u32>> = TtlCache::new();
        let count = AtomicUsize::new(0);
        let probe = || {
            count.fetch_add(1, Ordering::SeqCst);
            None
        };
        assert_eq!(cached_probe(&CACHE, probe), None);
        assert_eq!(cached_probe(&CACHE, probe), None);
        assert_eq!(count.load(Ordering::SeqCst), 1, "None 负结果也应缓存（无工具机器不反复全扫）");
        CACHE.invalidate();
        assert_eq!(cached_probe(&CACHE, probe), None);
        assert_eq!(count.load(Ordering::SeqCst), 2, "invalidate 后应立即重探");
    }

    #[test]
    fn ffmpeg_auto_with_injected_probe_cache_hit_and_invalidate() {
        let _g = SHARED_STATIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let count = AtomicUsize::new(0);
        let probe = || {
            count.fetch_add(1, Ordering::SeqCst);
            "/usr/bin/ffmpeg".to_string()
        };
        assert_eq!(ffmpeg_auto_with(probe), "/usr/bin/ffmpeg");
        assert_eq!(count.load(Ordering::SeqCst), 1);
        // 二次调用命中缓存：注入闭包零二次执行
        assert_eq!(ffmpeg_auto_with(probe), "/usr/bin/ffmpeg");
        assert_eq!(count.load(Ordering::SeqCst), 1);
        // 过期重探
        FFMPEG_CACHE.force_expire();
        assert_eq!(
            ffmpeg_auto_with(|| {
                count.fetch_add(1, Ordering::SeqCst);
                "/new/ffmpeg".to_string()
            }),
            "/new/ffmpeg"
        );
        assert_eq!(count.load(Ordering::SeqCst), 2);
        // invalidate 后立即重探
        invalidate_host_status_cache();
        assert_eq!(
            ffmpeg_auto_with(|| {
                count.fetch_add(1, Ordering::SeqCst);
                "/after/invalidate".to_string()
            }),
            "/after/invalidate"
        );
        assert_eq!(count.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn resolve_system_proxy_with_injected_probe_cache_hit() {
        let _g = SHARED_STATIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let count = AtomicUsize::new(0);
        let probe = || {
            count.fetch_add(1, Ordering::SeqCst);
            Some(("127.0.0.1".to_string(), 7890))
        };
        assert_eq!(
            resolve_system_proxy_with(probe),
            Some(("127.0.0.1".to_string(), 7890))
        );
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(
            resolve_system_proxy_with(probe),
            Some(("127.0.0.1".to_string(), 7890)),
            "TTL 内命中缓存，探测闭包不再执行"
        );
        assert_eq!(count.load(Ordering::SeqCst), 1);
        invalidate_host_status_cache();
    }

    #[test]
    fn custom_browser_path_precedes_cached_auto_detection() {
        let _g = SHARED_STATIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let custom = tmp.path().join("my-chrome");
        std::fs::write(&custom, b"stub").unwrap();
        // 预热缓存成另一个值：自定义路径仍应优先
        CHROMIUM_CACHE.write(Some("/cached/chromium".to_string()));
        let got = detect_browser_cached(custom.to_str().unwrap());
        assert_eq!(got.as_deref(), Some(custom.to_str().unwrap()));
        // 自定义路径为空 → 走缓存探测值
        assert_eq!(
            detect_browser_cached("").as_deref(),
            Some("/cached/chromium"),
            "无自定义路径时应命中自动探测缓存"
        );
        CHROMIUM_CACHE.invalidate();
    }

    #[test]
    fn invalidate_host_status_cache_clears_all_probe_caches() {
        let _g = SHARED_STATIC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        SYSTEM_PROXY_CACHE.write(Some(("127.0.0.1".to_string(), 7890)));
        FFMPEG_CACHE.write("/x/ffmpeg".to_string());
        CHROMIUM_CACHE.write(Some("/x/chromium".to_string()));
        assert!(SYSTEM_PROXY_CACHE.read(PROBE_CACHE_TTL).is_some());
        assert!(FFMPEG_CACHE.read(PROBE_CACHE_TTL).is_some());
        assert!(CHROMIUM_CACHE.read(PROBE_CACHE_TTL).is_some());
        invalidate_host_status_cache();
        assert!(SYSTEM_PROXY_CACHE.read(PROBE_CACHE_TTL).is_none());
        assert!(FFMPEG_CACHE.read(PROBE_CACHE_TTL).is_none());
        assert!(CHROMIUM_CACHE.read(PROBE_CACHE_TTL).is_none());
    }

    #[test]
    fn conn_guard_enforces_limit_and_releases_on_drop() {
        static C: AtomicUsize = AtomicUsize::new(0);
        // 逐个获取直到上限
        let guards: Vec<_> = (0..MAX_SERVICE_CONNS)
            .map(|_| try_acquire_conn(&C))
            .collect::<Option<Vec<_>>>()
            .expect("未达上限前应全部获取成功");
        assert_eq!(C.load(Ordering::SeqCst), MAX_SERVICE_CONNS);
        // 超限：快速拒绝且不污染计数（抢过头的 add 已被归还）
        assert!(try_acquire_conn(&C).is_none(), "达到上限后应返回 None");
        assert!(try_acquire_conn(&C).is_none());
        assert_eq!(C.load(Ordering::SeqCst), MAX_SERVICE_CONNS);
        // RAII：Drop 逐个归还
        for g in guards {
            drop(g);
        }
        assert_eq!(C.load(Ordering::SeqCst), 0, "全部 Drop 后计数应归零");
        let again = try_acquire_conn(&C);
        assert!(again.is_some(), "归还后可再次获取");
        assert_eq!(C.load(Ordering::SeqCst), 1);
        drop(again);
        assert_eq!(C.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn over_limit_connection_gets_fast_503_via_tcp_listener() {
        use std::io::Read;
        use std::net::TcpListener;

        static C: AtomicUsize = AtomicUsize::new(0);
        // 本地 TcpListener 模拟 accept 循环：与 preview/bridge 生产路径共用
        // try_acquire_conn / reject_over_limit，验证超限连接的 503 快速降级
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = stop.clone();
        let srv = std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if stop_srv.load(Ordering::Relaxed) {
                    break;
                }
                match try_acquire_conn(&C) {
                    // 模拟短连接：guard 获取后立即 Drop 归还
                    Some(_guard) => {}
                    None => reject_over_limit(stream),
                }
            }
        });

        // 测试线程直接占满并发槽（与 accept 线程共享同一原子计数）
        let holders: Vec<_> = (0..MAX_SERVICE_CONNS)
            .map(|_| try_acquire_conn(&C))
            .collect::<Option<Vec<_>>>()
            .expect("占满并发槽");
        let mut over = std::net::TcpStream::connect(addr).unwrap();
        over.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut resp = String::new();
        over.read_to_string(&mut resp).unwrap();
        assert!(
            resp.starts_with("HTTP/1.1 503 Service Unavailable\r\n"),
            "超限连接应收到 503，实际: {resp}"
        );
        assert!(resp.contains("Content-Length: 0"), "503 应带空 body 声明");
        assert!(resp.contains("Connection: close"), "503 应声明关闭连接");

        drop(holders);
        stop.store(true, Ordering::Relaxed);
        // 唤醒阻塞在 accept 上的服务线程使其退出
        let _ = std::net::TcpStream::connect(addr);
        srv.join().unwrap();
    }

    #[test]
    fn ffplay_resolution_prefers_custom_then_ffmpeg_sibling_then_auto() {
        let dir = tempfile::tempdir().unwrap();
        let ffplay_name = if cfg!(target_os = "windows") { "ffplay.exe" } else { "ffplay" };
        let ffmpeg_name = if cfg!(target_os = "windows") { "ffmpeg.exe" } else { "ffmpeg" };

        let sib_dir = dir.path().join("brew");
        let custom_dir = dir.path().join("custom");
        std::fs::create_dir_all(&sib_dir).unwrap();
        std::fs::create_dir_all(&custom_dir).unwrap();
        let sib_ffmpeg = sib_dir.join(ffmpeg_name);
        let sib_ffplay = sib_dir.join(ffplay_name);
        let custom_ffplay = custom_dir.join(ffplay_name);
        std::fs::write(&sib_ffmpeg, b"").unwrap();
        std::fs::write(&sib_ffplay, b"").unwrap();
        std::fs::write(&custom_ffplay, b"").unwrap();

        // 1. 显式自定义 ffplay 优先
        let got = resolve_ffplay_path(
            &custom_ffplay.to_string_lossy(),
            &sib_ffmpeg.to_string_lossy(),
            || "/auto/ffplay".into(),
        );
        assert_eq!(got, custom_ffplay.to_string_lossy());

        // 2. 自定义 ffplay 为空或不存在时，回退到自定义 ffmpeg 同级目录
        let got = resolve_ffplay_path("", &sib_ffmpeg.to_string_lossy(), || "/auto/ffplay".into());
        assert_eq!(got, sib_ffplay.to_string_lossy());

        // 3. 均未配置时，走自动探测回退
        let got = resolve_ffplay_path("", "", || "/auto/ffplay".into());
        assert_eq!(got, "/auto/ffplay");
    }
}
