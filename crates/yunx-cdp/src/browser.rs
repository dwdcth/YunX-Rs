use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use tempfile::TempDir;

#[derive(Debug, Clone)]
pub struct LaunchOptions {
    pub browser_path: Option<PathBuf>,
    pub initial_url: String,
    pub headless: bool,
    pub app_mode: bool,
    pub window_size: (u32, u32),
    pub user_agent: Option<String>,
    pub extra_args: Vec<String>,
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self {
            browser_path: None,
            initial_url: "about:blank".to_string(),
            headless: false,
            app_mode: false,
            window_size: (1100, 820),
            user_agent: None,
            extra_args: Vec::new(),
        }
    }
}

/// Locate a system Chromium-based browser binary (Chrome / Chromium / Edge / Brave / Vivaldi).
/// Priority: explicit override -> `YUNX_BROWSER_BIN` -> PATH -> common platform install paths.
pub fn find_chromium(override_path: Option<&str>) -> Option<PathBuf> {
    if let Some(p) = override_path.filter(|s| !s.trim().is_empty()) {
        let pb = PathBuf::from(p.trim());
        if pb.is_file() {
            return Some(pb);
        }
    }
    if let Ok(env_p) = std::env::var("YUNX_BROWSER_BIN")
        && !env_p.trim().is_empty()
    {
        let pb = PathBuf::from(env_p.trim());
        if pb.is_file() {
            return Some(pb);
        }
    }

    #[cfg(target_os = "linux")]
    const NAMES: &[&str] = &[
        "chromium",
        "chromium-browser",
        "google-chrome",
        "google-chrome-stable",
        "microsoft-edge",
        "microsoft-edge-stable",
        "brave-browser",
        "vivaldi",
    ];
    #[cfg(target_os = "windows")]
    const NAMES: &[&str] = &["msedge.exe", "chrome.exe", "brave.exe", "chromium.exe"];
    #[cfg(target_os = "macos")]
    const NAMES: &[&str] = &[];

    if let Some(found) = find_in_path(NAMES) {
        return Some(found);
    }

    #[cfg(target_os = "windows")]
    {
        let mut cands = Vec::new();
        for env_key in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            if let Ok(base) = std::env::var(env_key) {
                let b = PathBuf::from(base);
                cands.push(b.join(r"Microsoft\Edge\Application\msedge.exe"));
                cands.push(b.join(r"Google\Chrome\Application\chrome.exe"));
                cands.push(b.join(r"BraveSoftware\Brave-Browser\Application\brave.exe"));
            }
        }
        return cands.into_iter().find(|p| p.is_file());
    }

    #[cfg(target_os = "macos")]
    {
        let cands = [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        ];
        return cands.iter().map(PathBuf::from).find(|p| p.is_file());
    }

    #[cfg(target_os = "linux")]
    {
        let cands = [
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/usr/bin/google-chrome",
            "/usr/bin/google-chrome-stable",
            "/usr/bin/microsoft-edge",
            "/usr/bin/brave-browser",
            "/snap/bin/chromium",
        ];
        cands.iter().map(PathBuf::from).find(|p| p.is_file())
    }
}

fn find_in_path(names: &[&str]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for name in names {
            let cand = dir.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

pub struct CdpBrowser {
    child: Child,
    _profile: TempDir,
    ws_url: String,
    port: u16,
}

impl CdpBrowser {
    pub fn launch(opts: &LaunchOptions) -> Result<Self, String> {
        let bin = match &opts.browser_path {
            Some(p) if p.is_file() => p.clone(),
            _ => find_chromium(None)
                .ok_or_else(|| "未检测到系统 Chromium/Chrome/Edge 浏览器，请在设置中指定路径".to_string())?,
        };
        let profile = TempDir::new().map_err(|e| format!("创建临时浏览器配置目录失败: {e}"))?;

        let mut cmd = Command::new(&bin);
        cmd.arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", profile.path().display()))
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-default-apps")
            .arg("--disable-sync")
            .arg("--disable-background-networking")
            .arg("--disable-extensions")
            .arg("--disable-component-update")
            .arg("--disable-features=TranslateUI")
            // Linux 下隔离 --user-data-dir 时 OSCrypt 会等待 GNOME Keyring / KWallet D-Bus 超时并阻塞网络栈，
            // 同时避免每次 CDP 登录弹出系统密钥环授权框
            .arg("--password-store=basic")
            .arg("--use-mock-keychain")
            .arg(format!(
                "--window-size={},{}",
                opts.window_size.0, opts.window_size.1
            ));

        if opts.headless {
            cmd.arg("--headless=new")
                .arg("--disable-gpu")
                .arg("--disable-blink-features=AutomationControlled");
            #[cfg(target_os = "linux")]
            {
                cmd.arg("--disable-dev-shm-usage");
                if is_root_user() || is_ci_or_container() {
                    cmd.arg("--no-sandbox");
                }
            }
        }
        if let Some(ua) = opts.user_agent.as_deref().filter(|s| !s.is_empty()) {
            cmd.arg(format!("--user-agent={ua}"));
        }
        for arg in &opts.extra_args {
            cmd.arg(arg);
        }
        if opts.app_mode && !opts.headless {
            cmd.arg(format!("--app={}", opts.initial_url));
        } else {
            cmd.arg(&opts.initial_url);
        }

        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("启动浏览器 {} 失败: {e}", bin.display()))?;

        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "无法读取浏览器 stderr".to_string())?;
        let (ws_tx, ws_rx) = mpsc::channel::<String>();
        let recent_stderr: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let recent_stderr_reader = recent_stderr.clone();
        std::thread::Builder::new()
            .name("yunx-cdp-stderr".to_string())
            .spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        let mut buf = recent_stderr_reader
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if buf.len() >= 12 {
                            buf.remove(0);
                        }
                        buf.push(trimmed.to_string());
                    }
                    if let Some(idx) = line.find("DevTools listening on ") {
                        let url = line[idx + "DevTools listening on ".len()..].trim().to_string();
                        if url.starts_with("ws://") {
                            let _ = ws_tx.send(url);
                        }
                    }
                }
            })
            .map_err(|e| format!("创建 stderr 读取线程失败: {e}"))?;

        let deadline = Instant::now() + Duration::from_secs(15);
        let ws_url = loop {
            if let Ok(u) = ws_rx.try_recv() {
                break u;
            }
            if let Some(u) = read_devtools_active_port(profile.path()) {
                break u;
            }
            if let Ok(Some(status)) = child.try_wait() {
                let tail = format_stderr_tail(&recent_stderr.lock().unwrap_or_else(|e| e.into_inner()));
                return Err(if tail.is_empty() {
                    format!("浏览器提前退出（{status}）")
                } else {
                    format!("浏览器提前退出（{status}）：{tail}")
                });
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                let tail = format_stderr_tail(&recent_stderr.lock().unwrap_or_else(|e| e.into_inner()));
                return Err(if tail.is_empty() {
                    "等待浏览器 DevTools 端口超时（15 秒）".to_string()
                } else {
                    format!("等待浏览器 DevTools 端口超时（15 秒）：{tail}")
                });
            }
            std::thread::sleep(Duration::from_millis(50));
        };

        let port = url::Url::parse(&ws_url)
            .ok()
            .and_then(|u| u.port())
            .unwrap_or(0);

        Ok(Self {
            child,
            _profile: profile,
            ws_url,
            port,
        })
    }

    pub fn browser_ws_url(&self) -> &str {
        &self.ws_url
    }

    pub fn debug_port(&self) -> u16 {
        self.port
    }

    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub fn close(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for CdpBrowser {
    fn drop(&mut self) {
        self.close();
    }
}

fn read_devtools_active_port(profile_dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(profile_dir.join("DevToolsActivePort")).ok()?;
    let mut lines = text.lines();
    let port: u16 = lines.next()?.trim().parse().ok()?;
    let path = lines.next()?.trim();
    if path.starts_with('/') {
        Some(format!("ws://127.0.0.1:{port}{path}"))
    } else {
        None
    }
}

fn format_stderr_tail(lines: &[String]) -> String {
    let joined = lines
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" | ");
    const MAX_CHARS: usize = 600;
    if joined.chars().count() <= MAX_CHARS {
        joined
    } else {
        let mut out: String = joined.chars().take(MAX_CHARS).collect();
        out.push('…');
        out
    }
}

#[cfg(target_os = "linux")]
fn is_ci_or_container() -> bool {
    std::env::var_os("CI").is_some()
        || std::env::var_os("GITHUB_ACTIONS").is_some()
        || Path::new("/.dockerenv").exists()
}

#[cfg(target_os = "linux")]
fn is_root_user() -> bool {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Uid:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .map(|uid| uid == "0")
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_stderr_tail_handles_empty_whitespace_and_long_input() {
        assert_eq!(format_stderr_tail(&[]), "");
        assert_eq!(
            format_stderr_tail(&["  ".into(), "line1 ".into(), " line2".into()]),
            "line1 | line2"
        );
        let long = vec!["字".repeat(400), "a".repeat(400)];
        let truncated = format_stderr_tail(&long);
        assert!(truncated.ends_with('…'));
        assert_eq!(truncated.chars().count(), 601);
    }
}
