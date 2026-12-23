use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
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
static CHROMIUM_CACHE: TtlCache<Option<String>> = TtlCache::new();

/// 失效全部 host_status 外部探测缓存（系统代理 / ffmpeg / 浏览器自动探测）。
/// 保存工具路径设置或手动点刷新时由调用方调用，确保设置变更立即生效（不被 30s TTL 拖住）。
pub fn invalidate_host_status_cache() {
    SYSTEM_PROXY_CACHE.invalidate();
    FFMPEG_CACHE.invalidate();
    CHROMIUM_CACHE.invalidate();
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
        if let Ok(out) = Command::new("reg")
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
                && let Ok(srv) = Command::new("reg")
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
        if let Ok(out) = Command::new("reg")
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

pub fn ffplay_auto() -> String {
    let ff = ffmpeg_auto();
    if !ff.is_empty()
        && let Some(dir) = Path::new(&ff).parent()
    {
        let p = dir.join(if cfg!(target_os = "windows") {
            "ffplay.exe"
        } else {
            "ffplay"
        });
        if p.is_file() {
            return p.to_string_lossy().into_owned();
        }
    }
    find_in_path("ffplay").unwrap_or_default()
}

pub fn find_in_path(name: &str) -> Option<String> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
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
        let _ = core.host_set_ffmpeg_direct(&ff);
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
    let effective = if path.trim().is_empty() {
        ffmpeg_auto()
    } else {
        path.trim().to_string()
    };
    let res = core
        .host_set_ffmpeg_direct(&effective)
        .map_err(|e| e.to_string())?;
    let _ = core.kv_put("settings.ffmpegPath", &effective);
    Ok(res)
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
    let browser = detect_browser_cached(&core.kv_get("settings.browserPath").unwrap_or_default());
    json!({
        "systemProxyHost": sys.as_ref().map(|s| s.0.as_str()).unwrap_or(""),
        "systemProxyPort": sys.as_ref().map(|s| s.1).unwrap_or(0),
        "ffmpegPath": ffmpeg,
        "ffmpegAuto": ffmpeg_auto_path,
        "ffmpegDetected": ffmpeg_detected,
        "ffmpegFound": !ffmpeg_detected.is_empty(),
        "ffplayAuto": ffplay_auto(),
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
    #[cfg(target_os = "windows")]
    let res = Command::new("shutdown").args(["/s", "/t", "0"]).spawn();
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

#[cfg(test)]
mod tests {
    use super::*;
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
}
