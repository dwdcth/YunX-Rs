use std::collections::HashMap;
use std::process::{Child, Command};
use std::time::Duration;

use yunx_core::CoreClient;

const SHARE_DOMAINS: &[&str] = &[
    "pan.quark.cn",
    "drive.uc.cn",
    "pan.baidu.com",
    "yun.139.com",
    "www.123pan.cn",
    "115.com",
    "guangyapan.com",
    "ilanzou.com",
    "pan.xunlei.com",
    "lanzou",
    "bilibili.com",
    "b23.tv",
    "douyin.com",
    "xiaohongshu.com",
    "xhslink.com",
];

/// Background watcher: holds `systemd-inhibit` while downloading on Linux, and emits completion
/// notifications when a task transitions from downloading (`1`) to completed (`3`).
pub fn start_keep_awake_watcher(
    core: CoreClient,
    on_completed: impl Fn(String) + Send + Sync + 'static,
) {
    let has_inhibit = cfg!(target_os = "linux")
        && crate::hostenv::find_in_path("systemd-inhibit").is_some();

    let _ = std::thread::Builder::new()
        .name("yunx-keepawake".to_string())
        .spawn(move || {
            let mut inhibit: Option<Child> = None;
            let mut last_status: HashMap<i64, i32> = HashMap::new();
            loop {
                std::thread::sleep(Duration::from_secs(5));
                if core.gate().is_armed() {
                    continue;
                }
                let Ok(list) = core.download_list() else {
                    continue;
                };
                if !list.ok {
                    continue;
                }
                let settings = core.settings_list().ok();
                let keep_awake = settings
                    .as_ref()
                    .map(|s| s.keep_awake_while_downloading)
                    .unwrap_or(true);
                let notify_enabled = settings
                    .as_ref()
                    .map(|s| s.notification_show_speed)
                    .unwrap_or(true);

                let active = list.tasks.iter().any(|t| t.status == 1);
                if has_inhibit {
                    if active && keep_awake && inhibit.is_none() {
                        inhibit = Command::new("systemd-inhibit")
                            .args([
                                "--what=sleep:idle",
                                "--who=YunX",
                                "--why=下载任务进行中",
                                "sleep",
                                "infinity",
                            ])
                            .spawn()
                            .ok();
                    } else if (!active || !keep_awake)
                        && let Some(mut c) = inhibit.take()
                    {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                }

                let mut seen = std::collections::HashSet::new();
                for t in &list.tasks {
                    seen.insert(t.task_id);
                    let prev = last_status.insert(t.task_id, t.status);
                    if prev == Some(1) && t.status == 3 && notify_enabled {
                        on_completed(t.file_name.clone());
                    }
                }
                last_status.retain(|id, _| seen.contains(id));
            }
        });
}

pub fn extract_share_link(text: &str) -> Option<String> {
    if text.len() > 4096 {
        return None;
    }
    let trimmed = text.trim();
    let lower_trim = trimmed.to_ascii_lowercase();
    for scheme in [
        "magnet:?",
        "ed2k://",
        "thunder://",
        "flashget://",
        "qqdl://",
        "sftp://",
        "ftp://",
        "ftps://",
    ] {
        if lower_trim.starts_with(scheme) {
            return Some(trimmed.split_whitespace().next()?.to_string());
        }
    }
    for token in trimmed.split_whitespace() {
        if let Some(pos) = token.find("http://").or_else(|| token.find("https://")) {
            let url = &token[pos..];
            let lower = url.to_ascii_lowercase();
            if SHARE_DOMAINS.iter().any(|d| lower.contains(d)) {
                return Some(
                    url.trim_end_matches([',', '。', '，', ')', '）', '"', '\''])
                        .to_string(),
                );
            }
        }
    }
    None
}

/// Background clipboard watcher: prefers `arboard` singleton, falls back to `wl-paste`/`xclip`.
pub fn start_clipboard_watcher(
    core: CoreClient,
    on_link: impl Fn(String) + Send + Sync + 'static,
) {
    let _ = std::thread::Builder::new()
        .name("yunx-clipboard".to_string())
        .spawn(move || {
            let mut clip = arboard::Clipboard::new().ok();
            let mut last = String::new();
            loop {
                std::thread::sleep(Duration::from_secs(2));
                if core.gate().is_armed() {
                    continue;
                }
                let text = read_clipboard(&mut clip);
                let trimmed = text.trim();
                if trimmed.is_empty() || trimmed == last {
                    continue;
                }
                last = trimmed.to_string();
                if let Some(link) = extract_share_link(trimmed) {
                    let enabled = core
                        .settings_list()
                        .map(|s| s.clipboard_link_detection)
                        .unwrap_or(true);
                    if enabled {
                        on_link(link);
                    }
                }
            }
        });
}

fn read_clipboard(clip: &mut Option<arboard::Clipboard>) -> String {
    if let Some(c) = clip.as_mut()
        && let Ok(t) = c.get_text()
    {
        return t;
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(o) = Command::new("wl-paste").arg("--no-newline").output()
            && o.status.success()
        {
            return String::from_utf8_lossy(&o.stdout).into_owned();
        }
        if let Ok(o) = Command::new("xclip")
            .args(["-o", "-selection", "clipboard"])
            .output()
            && o.status.success()
        {
            return String::from_utf8_lossy(&o.stdout).into_owned();
        }
    }
    String::new()
}
