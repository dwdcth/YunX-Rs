use std::collections::HashMap;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use yunx_core::CoreClient;

/// 设置项缓存 TTL：轮询线程不再每 5s 反序列化整份 settings_list
const SETTINGS_TTL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy)]
struct WatchSettings {
    keep_awake: bool,
    notify_speed: bool,
}

/// settings_list 结果的短 TTL 缓存（settings_list 是昂贵的 JSON 命令）。
/// 仅在有活动下载 / 持有防休眠锁 / 出现完成切换时才刷新；下载活动状态变化时强制失效。
#[derive(Default)]
struct SettingsCache {
    values: Option<WatchSettings>,
    at: Option<Instant>,
}

impl SettingsCache {
    fn fresh(&self) -> bool {
        self.at.is_some_and(|t| t.elapsed() < SETTINGS_TTL)
    }

    fn get(&mut self, fetch: impl FnOnce() -> Option<WatchSettings>, force: bool) -> WatchSettings {
        if force || !self.fresh() {
            if let Some(v) = fetch() {
                self.values = Some(v);
                self.at = Some(Instant::now());
            } else if self.values.is_none() {
                // 拉取失败且无历史值：沿用旧行为默认开启（不写 at，下个周期重试）
                self.values = Some(WatchSettings {
                    keep_awake: true,
                    notify_speed: true,
                });
            }
        }
        self.values
            .unwrap_or(WatchSettings {
                keep_awake: true,
                notify_speed: true,
            })
    }
}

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
            let mut settings = SettingsCache::default();
            let mut prev_active = false;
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
                let active = list.tasks.iter().any(|t| t.status == 1);

                // 完成切换（1→3）先收集，稍后按通知开关决定是否回调
                let mut completed: Vec<String> = Vec::new();
                let mut seen = std::collections::HashSet::new();
                for t in &list.tasks {
                    seen.insert(t.task_id);
                    if last_status.insert(t.task_id, t.status) == Some(1) && t.status == 3 {
                        completed.push(t.file_name.clone());
                    }
                }
                last_status.retain(|id, _| seen.contains(id));

                // 空闲且未持锁且无完成切换：完全跳过昂贵的 settings_list
                if !active && inhibit.is_none() && completed.is_empty() {
                    prev_active = active;
                    continue;
                }
                // 下载活动状态变化时强制刷新缓存，保证防休眠开关及时生效
                let force = active != prev_active;
                prev_active = active;
                let s = settings.get(
                    || {
                        core.settings_list().ok().map(|v| WatchSettings {
                            keep_awake: v.keep_awake_while_downloading,
                            notify_speed: v.notification_show_speed,
                        })
                    },
                    force,
                );

                if has_inhibit {
                    if active && s.keep_awake && inhibit.is_none() {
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
                    } else if (!active || !s.keep_awake)
                        && let Some(mut c) = inhibit.take()
                    {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                }

                if s.notify_speed {
                    for name in completed {
                        on_completed(name);
                    }
                }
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
    // 启动时一次性探测：arboard 可用性 + 外部回退工具（优先 wl-paste，其次 xclip）
    let mut clip = arboard::Clipboard::new().ok();
    let ext_tool = probe_clipboard_tool();
    if clip.is_none() && ext_tool.is_none() {
        // 无头/无显示环境：arboard 初始化失败且找不到外部工具，直接停止轮询
        eprintln!("[yunx-clipboard] arboard 不可用且未找到 wl-paste/xclip，停止剪贴板监听");
        return;
    }
    let _ = std::thread::Builder::new()
        .name("yunx-clipboard".to_string())
        .spawn(move || {
            let mut last = String::new();
            let mut enabled_cache: Option<(bool, Instant)> = None;
            loop {
                std::thread::sleep(Duration::from_secs(2));
                if core.gate().is_armed() {
                    continue;
                }
                // 先检测开关（带 TTL 缓存）：用户关闭剪贴板链接检测时跳过读取，不 fork 子进程
                let enabled = match enabled_cache {
                    Some((v, at)) if at.elapsed() < SETTINGS_TTL => v,
                    _ => {
                        let v = core
                            .settings_list()
                            .map(|s| s.clipboard_link_detection)
                            .unwrap_or(true);
                        enabled_cache = Some((v, Instant::now()));
                        v
                    }
                };
                if !enabled {
                    continue;
                }
                let text = read_clipboard(&mut clip, ext_tool);
                let trimmed = text.trim();
                if trimmed.is_empty() || trimmed == last {
                    continue;
                }
                last = trimmed.to_string();
                if let Some(link) = extract_share_link(trimmed) {
                    on_link(link);
                }
            }
        });
}

/// 探测外部剪贴板回退工具：仅 Linux 需要 wl-paste / xclip，其余平台返回 None
fn probe_clipboard_tool() -> Option<&'static str> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    if crate::hostenv::find_in_path("wl-paste").is_some() {
        Some("wl-paste")
    } else if crate::hostenv::find_in_path("xclip").is_some() {
        Some("xclip")
    } else {
        None
    }
}

fn read_clipboard(clip: &mut Option<arboard::Clipboard>, ext_tool: Option<&'static str>) -> String {
    if let Some(c) = clip.as_mut()
        && let Ok(t) = c.get_text()
    {
        return t;
    }
    // arboard 读取失败（如剪贴板为空/非文本）时回退到启动时探测好的外部工具；
    // 非 Linux 平台 ext_tool 恒为 None，不会 fork 任何子进程
    if let Some(tool) = ext_tool {
        let output = if tool == "wl-paste" {
            Command::new(tool).arg("--no-newline").output()
        } else {
            Command::new(tool).args(["-o", "-selection", "clipboard"]).output()
        };
        if let Ok(o) = output
            && o.status.success()
        {
            return String::from_utf8_lossy(&o.stdout).into_owned();
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn settings_cache_ttl_hit_miss_and_force_refresh() {
        let mk = |keep_awake: bool| WatchSettings {
            keep_awake,
            notify_speed: !keep_awake,
        };
        let mut c = SettingsCache::default();
        let fetched = Cell::new(0usize);
        let bump = || {
            fetched.set(fetched.get() + 1);
        };

        // 首次：真实拉取
        let v = c.get(
            || {
                bump();
                Some(mk(false))
            },
            false,
        );
        assert!(!v.keep_awake && v.notify_speed);
        assert_eq!(fetched.get(), 1);

        // TTL 内：命中缓存，不再拉取
        let v2 = c.get(
            || {
                bump();
                Some(mk(true))
            },
            false,
        );
        assert!(!v2.keep_awake && v2.notify_speed);
        assert_eq!(fetched.get(), 1);

        // 过期（把采样时间倒拨过 TTL）：重新拉取拿到新值
        c.at = Some(Instant::now() - SETTINGS_TTL - Duration::from_millis(1));
        let v3 = c.get(
            || {
                bump();
                Some(mk(true))
            },
            false,
        );
        assert!(v3.keep_awake && !v3.notify_speed);
        assert_eq!(fetched.get(), 2);

        // 强制刷新无视 TTL
        let v4 = c.get(
            || {
                bump();
                Some(mk(false))
            },
            true,
        );
        assert!(!v4.keep_awake);
        assert_eq!(fetched.get(), 3);
    }

    #[test]
    fn settings_cache_fetch_error_keeps_last_or_defaults() {
        let mut c = SettingsCache::default();
        // 无历史值且拉取失败：沿用旧行为默认开启
        let v = c.get(|| None, false);
        assert!(v.keep_awake && v.notify_speed);
        // 写入一次历史值
        let _ = c.get(
            || {
                Some(WatchSettings {
                    keep_awake: false,
                    notify_speed: false,
                })
            },
            false,
        );
        // 过期后拉取失败：沿用上次值（且不写 at，下个周期会重试）
        c.at = None;
        let v2 = c.get(|| None, false);
        assert!(!v2.keep_awake && !v2.notify_speed);
        assert!(!c.fresh());
    }
}
