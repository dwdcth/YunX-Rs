use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static IGNORE_SSL_CERT: AtomicBool = AtomicBool::new(false);

pub fn set_ignore_ssl_cert(ignore: bool) {
    IGNORE_SSL_CERT.store(ignore, Ordering::Relaxed);
}

pub fn ignore_ssl_cert() -> bool {
    IGNORE_SSL_CERT.load(Ordering::Relaxed)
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
pub fn resolve_system_proxy() -> Option<(String, i32)> {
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

pub fn ffmpeg_auto() -> String {
    find_in_path("ffmpeg").unwrap_or_default()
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
    let browser = yunx_cdp::find_chromium(core.kv_get("settings.browserPath").as_deref());
    json!({
        "systemProxyHost": sys.as_ref().map(|s| s.0.as_str()).unwrap_or(""),
        "systemProxyPort": sys.as_ref().map(|s| s.1).unwrap_or(0),
        "ffmpegPath": ffmpeg,
        "ffmpegAuto": ffmpeg_auto_path,
        "ffmpegDetected": ffmpeg_detected,
        "ffmpegFound": !ffmpeg_detected.is_empty(),
        "ffplayAuto": ffplay_auto(),
        "browserPath": browser.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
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
