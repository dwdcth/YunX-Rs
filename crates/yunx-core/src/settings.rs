//! 应用设置（SettingsRepository.kt 的 Rust 移植；经 KV 持久化，键与原版完全一致）。

use crate::kv::{self, KeyValueStore};
use std::sync::Arc;

pub const CLOSE_BEHAVIOR_ASK: &str = "ask";
pub const CLOSE_BEHAVIOR_EXIT: &str = "exit";
pub const CLOSE_BEHAVIOR_TRAY: &str = "tray";

pub const PROXY_MODE_DIRECT: &str = "direct";
pub const PROXY_MODE_SYSTEM: &str = "system";
pub const PROXY_MODE_MANUAL: &str = "manual";

pub const ENGINE_BUILTIN: &str = "builtin";
pub const ENGINE_GOPEED: &str = "gopeed";

pub const BAIDU_ENGINE_PCS: &str = "baidupcs";
pub const BAIDU_ENGINE_YUNX: &str = "yunx";

pub const PREVIEW_AUTO: &str = "auto";
pub const PREVIEW_JAVA_FX: &str = "javafx";
pub const PREVIEW_FFPLAY: &str = "ffplay";

pub const DEFAULT_DOWNLOAD_THREADS: i32 = 32;
pub const MAX_DOWNLOAD_THREADS: i32 = 512;
pub const XUNLEI_DOWNLOAD_THREADS: i32 = 8;
pub const DEFAULT_MAX_CONCURRENT_DOWNLOADS: i32 = 3;
pub const DEFAULT_DOWNLOAD_RETRY_COUNT: i32 = 3;
pub const DEFAULT_PROXY_PORT: i32 = 7890;
pub const DEFAULT_HTTP2_ENABLED: bool = false;
pub const DEFAULT_DIRECT_WRITE_SINGLE_THREAD: bool = false;
pub const DEFAULT_DIRECT_WRITE_MULTI_THREAD: bool = false;
pub const DEFAULT_DOWNLOAD_BUFFER_SIZE: i32 = 64 * 1024;
pub const MIN_DOWNLOAD_BUFFER_SIZE: i32 = 16 * 1024;
pub const RECOMMENDED_MAX_DOWNLOAD_BUFFER_SIZE: i32 = 1024 * 1024;
pub const MAX_DOWNLOAD_BUFFER_SIZE: i32 = 4 * 1024 * 1024;
pub const DEFAULT_SLOW_PREEMPT_ENABLED: bool = true;
pub const DEFAULT_SLOW_PREEMPT_MIN_BPS: i64 = 12 * 1024;
pub const MIN_SLOW_PREEMPT_MIN_BPS: i64 = 4 * 1024;
pub const RECOMMENDED_MAX_SLOW_PREEMPT_MIN_BPS: i64 = 1024 * 1024;
pub const MAX_SLOW_PREEMPT_MIN_BPS: i64 = 10 * 1024 * 1024;
pub const DEFAULT_SLOW_PREEMPT_MIN_AGE_MS: i64 = 15_000;
pub const MIN_SLOW_PREEMPT_MIN_AGE_MS: i64 = 5_000;
pub const RECOMMENDED_MAX_SLOW_PREEMPT_MIN_AGE_MS: i64 = 120_000;
pub const MAX_SLOW_PREEMPT_MIN_AGE_MS: i64 = 600_000;
pub const DEFAULT_SEED_COLOR: i64 = 0xFF415F91;

/// BT 内置默认 tracker 列表（用户没自定义时下发给引擎）。
pub const DEFAULT_BT_TRACKERS: [&str; 17] = [
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.tracker.cl:1337/announce",
    "udp://open.demonii.com:1337/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://exodus.desync.com:6969/announce",
    "udp://tracker.openbittorrent.com:6969/announce",
    "udp://opentracker.i2p.rocks:6969/announce",
    "udp://explodie.org:6969/announce",
    "udp://tracker1.bt.moack.co.kr:80/announce",
    "udp://tracker.dler.org:6969/announce",
    "udp://tracker.tiny-vps.com:6969/announce",
    "https://tracker.tamersunion.org:443/announce",
    "https://tracker.gbitt.info:443/announce",
    "https://opentracker.i2p.rocks:443/announce",
    "https://tracker.nanoha.org:443/announce",
    "wss://tracker.openwebtorrent.com:443/announce",
    "wss://tracker.btorrent.xyz:443/announce",
];

/// 设置仓库：每次构造都从 KV 现读（调用方拿到的总是最新值）。
pub struct SettingsRepository {
    prefs: Arc<KeyValueStore>,
}

impl Default for SettingsRepository {
    fn default() -> Self {
        Self::new()
    }
}

impl SettingsRepository {
    pub fn new() -> Self {
        Self {
            prefs: kv::named("settings"),
        }
    }

    /// 测试隔离：指定数据根目录。
    pub fn at_data_dir(data_dir: &std::path::Path) -> Self {
        Self {
            prefs: kv::named_at_data_dir("settings", data_dir),
        }
    }

    fn prefs_key(platform: &str) -> String {
        if platform.trim().is_empty() || platform == "generic" {
            "download_threads".to_string()
        } else {
            format!("download_threads_{platform}")
        }
    }

    /// 获取指定平台的下载线程数；迅雷固定 8，其余默认 32、上限 512。
    pub fn download_threads_for(&self, platform: &str) -> i32 {
        if platform == "xunlei" {
            return XUNLEI_DOWNLOAD_THREADS;
        }
        self.prefs
            .get_int(&Self::prefs_key(platform), DEFAULT_DOWNLOAD_THREADS)
            .clamp(1, MAX_DOWNLOAD_THREADS)
    }

    pub fn download_threads(&self) -> i32 {
        self.download_threads_for("generic")
    }

    /// 设置指定平台的下载线程数；迅雷不可修改。
    pub fn set_download_threads(&self, platform: &str, value: i32) {
        if platform == "xunlei" {
            return;
        }
        self.prefs
            .put_int(&Self::prefs_key(platform), value.clamp(1, MAX_DOWNLOAD_THREADS));
    }

    pub fn download_dir_uri(&self) -> Option<String> {
        self.prefs.get("download_dir_uri").filter(|s| !s.trim().is_empty())
    }

    pub fn set_download_dir_uri(&self, value: Option<&str>) {
        match value.filter(|v| !v.trim().is_empty()) {
            Some(v) => self.prefs.put("download_dir_uri", v),
            None => self.prefs.remove("download_dir_uri"),
        }
    }

    pub fn max_concurrent_downloads(&self) -> i32 {
        self.prefs.get_int("max_concurrent_downloads", DEFAULT_MAX_CONCURRENT_DOWNLOADS)
    }

    pub fn set_max_concurrent_downloads(&self, value: i32) {
        self.prefs.put_int("max_concurrent_downloads", value.clamp(1, 10));
    }

    pub fn download_speed_limit(&self) -> i64 {
        self.prefs.get_long("download_speed_limit", 0)
    }

    pub fn download_retry_count(&self) -> i32 {
        self.prefs.get_int("download_retry_count", DEFAULT_DOWNLOAD_RETRY_COUNT)
    }

    pub fn keep_awake_while_downloading(&self) -> bool {
        self.prefs.get_bool("keep_awake_downloading", self.prefs.get_bool("keep_download_when_locked", true))
    }

    pub fn shutdown_when_downloads_complete(&self) -> bool {
        self.prefs.get_bool("shutdown_when_downloads_complete", false)
    }

    pub fn notification_show_speed(&self) -> bool {
        self.prefs.get_bool("notification_show_speed", true)
    }

    pub fn quark_no_save_download(&self) -> bool {
        self.prefs.get_bool("quark_no_save_download", true)
    }

    pub fn clipboard_link_detection(&self) -> bool {
        self.prefs.get_bool("clipboard_link_detection", true)
    }

    pub fn accept_prerelease_update(&self) -> bool {
        self.prefs.get_bool("accept_prerelease_update", false)
    }

    pub fn diagnostic_mode(&self) -> bool {
        self.prefs.get_bool("diagnostic_mode", false)
    }

    pub fn download_debug(&self) -> bool {
        self.prefs.get_bool("download_debug", false)
    }

    pub fn full_file_sha256(&self) -> bool {
        self.prefs.get_bool("download_full_sha256", false)
    }

    pub fn storage_db_dir(&self) -> Option<String> {
        self.prefs.get(crate::context::KEY_DB_DIR).filter(|s| !s.trim().is_empty())
    }

    pub fn set_storage_db_dir(&self, value: Option<&str>) {
        match value.filter(|v| !v.trim().is_empty()) {
            Some(v) => self.prefs.put(crate::context::KEY_DB_DIR, v),
            None => self.prefs.remove(crate::context::KEY_DB_DIR),
        }
    }

    pub fn storage_cache_dir(&self) -> Option<String> {
        self.prefs.get(crate::context::KEY_CACHE_DIR).filter(|s| !s.trim().is_empty())
    }

    pub fn set_storage_cache_dir(&self, value: Option<&str>) {
        match value.filter(|v| !v.trim().is_empty()) {
            Some(v) => self.prefs.put(crate::context::KEY_CACHE_DIR, v),
            None => self.prefs.remove(crate::context::KEY_CACHE_DIR),
        }
    }

    pub fn db_encryption_level(&self) -> String {
        self.prefs.get_or("db_encryption_level", "normal")
    }

    pub fn close_behavior(&self) -> String {
        let v = self.prefs.get_or("close_behavior", CLOSE_BEHAVIOR_ASK);
        match v.as_str() {
            CLOSE_BEHAVIOR_EXIT | CLOSE_BEHAVIOR_TRAY => v,
            _ => CLOSE_BEHAVIOR_ASK.to_string(),
        }
    }

    pub fn ignore_ssl_cert(&self) -> bool {
        self.prefs.get_bool("ignore_ssl_cert", false)
    }

    pub fn dark_mode(&self) -> i32 {
        self.prefs.get_int("dark_mode", 0).clamp(0, 2)
    }

    pub fn theme_color_mode(&self) -> i32 {
        self.prefs.get_int("theme_color_mode", 0).clamp(0, 2)
    }

    pub fn reduce_motion(&self) -> bool {
        self.prefs.get_bool("reduce_motion", false)
    }

    pub fn theme_seed_color(&self) -> i64 {
        self.prefs.get_long("theme_seed_color", DEFAULT_SEED_COLOR)
    }

    pub fn github_mirror_prefix(&self) -> Option<String> {
        self.prefs.get("github_mirror_prefix").filter(|s| !s.trim().is_empty())
    }

    pub fn set_github_mirror_prefix(&self, value: Option<&str>) {
        match value.filter(|v| !v.trim().is_empty()) {
            Some(v) => self.prefs.put("github_mirror_prefix", v),
            None => self.prefs.remove("github_mirror_prefix"),
        }
    }

    pub fn github_mirror_fastest(&self) -> Option<String> {
        self.prefs.get("github_mirror_fastest").filter(|s| !s.trim().is_empty())
    }

    pub fn set_github_mirror_fastest(&self, value: Option<&str>) {
        match value.filter(|v| !v.trim().is_empty()) {
            Some(v) => self.prefs.put("github_mirror_fastest", v),
            None => self.prefs.remove("github_mirror_fastest"),
        }
    }

    pub fn github_mirror_probed_at(&self) -> i64 {
        self.prefs.get_long("github_mirror_probed_at", 0)
    }

    pub fn proxy_mode(&self) -> String {
        let saved = self.prefs.get("proxy_mode");
        match saved {
            Some(v) => match v.as_str() {
                PROXY_MODE_SYSTEM | PROXY_MODE_MANUAL => v,
                _ => PROXY_MODE_DIRECT.to_string(),
            },
            None => {
                // 兼容旧键 proxy_enabled 的一次性迁移
                let migrated = if self.prefs.get_bool("proxy_enabled", false) {
                    PROXY_MODE_MANUAL
                } else {
                    PROXY_MODE_DIRECT
                };
                self.prefs.put("proxy_mode", migrated);
                migrated.to_string()
            }
        }
    }

    pub fn proxy_host(&self) -> String {
        self.prefs.get_or("proxy_host", "")
    }

    pub fn proxy_port(&self) -> i32 {
        self.prefs.get_int("proxy_port", DEFAULT_PROXY_PORT).clamp(1, 65535)
    }

    /// 是否启用 HTTP/2（默认 false：仅 HTTP/1.1）。
    pub fn http2_enabled(&self) -> bool {
        self.prefs.get_bool("http2_enabled", DEFAULT_HTTP2_ENABLED)
    }

    pub fn download_buffer_size(&self) -> i32 {
        self.prefs
            .get_int("download_buffer_size", DEFAULT_DOWNLOAD_BUFFER_SIZE)
            .clamp(MIN_DOWNLOAD_BUFFER_SIZE, MAX_DOWNLOAD_BUFFER_SIZE)
    }

    pub fn slow_preempt_enabled(&self) -> bool {
        self.prefs.get_bool("slow_preempt_enabled", DEFAULT_SLOW_PREEMPT_ENABLED)
    }

    pub fn slow_preempt_min_bps(&self) -> i64 {
        self.prefs
            .get_long("slow_preempt_min_bps", DEFAULT_SLOW_PREEMPT_MIN_BPS)
            .clamp(MIN_SLOW_PREEMPT_MIN_BPS, MAX_SLOW_PREEMPT_MIN_BPS)
    }

    pub fn slow_preempt_min_age_ms(&self) -> i64 {
        self.prefs
            .get_long("slow_preempt_min_age_ms", DEFAULT_SLOW_PREEMPT_MIN_AGE_MS)
            .clamp(MIN_SLOW_PREEMPT_MIN_AGE_MS, MAX_SLOW_PREEMPT_MIN_AGE_MS)
    }

    pub fn direct_write_single_thread(&self) -> bool {
        self.prefs.get_bool("direct_write_single_thread", DEFAULT_DIRECT_WRITE_SINGLE_THREAD)
    }

    pub fn direct_write_multi_thread(&self) -> bool {
        self.prefs.get_bool("direct_write_multi_thread", DEFAULT_DIRECT_WRITE_MULTI_THREAD)
    }

    pub fn home_shortcut_enabled(&self) -> bool {
        self.prefs.get_bool("home_shortcut_enabled", false)
    }

    pub fn download_engine(&self) -> String {
        match self.prefs.get_or("download_engine", ENGINE_BUILTIN) {
            v if v == ENGINE_GOPEED => v,
            _ => ENGINE_BUILTIN.to_string(),
        }
    }

    /// 百度网盘引擎：`baidupcs`（默认，基于 BaiduPCS-Rust 防风控核心）或 `yunx`（原版内置）。
    pub fn baidu_engine(&self) -> String {
        match self.prefs.get("baidu_engine").as_deref() {
            Some(BAIDU_ENGINE_YUNX) => BAIDU_ENGINE_YUNX.to_string(),
            _ => BAIDU_ENGINE_PCS.to_string(),
        }
    }

    pub fn set_baidu_engine(&self, value: &str) {
        let norm = if value.trim().eq_ignore_ascii_case(BAIDU_ENGINE_YUNX) {
            BAIDU_ENGINE_YUNX
        } else {
            BAIDU_ENGINE_PCS
        };
        self.prefs.put("baidu_engine", norm);
    }

    pub fn bt_trackers(&self) -> String {
        self.prefs.get_or("bt_trackers", "")
    }

    pub fn set_bt_trackers(&self, value: &str) {
        let v = value.trim();
        if v.is_empty() {
            self.prefs.remove("bt_trackers");
        } else {
            self.prefs.put("bt_trackers", v);
        }
    }

    pub fn bt_dht_enabled(&self) -> bool {
        self.prefs.get_bool("bt_dht_enabled", true)
    }

    /// 实际下发给引擎的 tracker 列表：用户填的优先，没填用内置默认；过滤脏行并去重。
    pub fn resolved_bt_trackers(&self) -> Vec<String> {
        let lines: Vec<String> = self
            .bt_trackers()
            .split('\n')
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        let source: Vec<String> = if lines.is_empty() {
            DEFAULT_BT_TRACKERS.iter().map(|s| s.to_string()).collect()
        } else {
            lines
        };
        let mut out: Vec<String> = Vec::new();
        for url in source {
            let lower = url.to_lowercase();
            let is_tracker = lower.starts_with("udp://")
                || lower.starts_with("http://")
                || lower.starts_with("https://")
                || lower.starts_with("ws://")
                || lower.starts_with("wss://");
            if is_tracker && !out.contains(&url) {
                out.push(url);
            }
        }
        out
    }

    /// 多账号下载（实验性 C1）：默认关。
    pub fn multi_account_download(&self) -> bool {
        self.prefs.get_bool("multi_account_download", false)
    }

    /// 单文件多源分片（实验性 C2）：默认关，依赖 C1。
    pub fn multi_source_download(&self) -> bool {
        self.prefs.get_bool("multi_source_download", false)
    }

    /// C2 是否真正生效：开关开着且 C1 也开着。
    pub fn multi_source_active(&self) -> bool {
        self.multi_account_download() && self.multi_source_download()
    }

    /// 关闭 C1 时强制关掉 C2（C2 依赖 C1）。
    pub fn disable_multi_source(&self) {
        self.prefs.put_bool("multi_source_download", false);
    }

    pub fn preview_engine(&self) -> String {
        match self.prefs.get_or("preview_engine", PREVIEW_AUTO) {
            v if v == PREVIEW_JAVA_FX || v == PREVIEW_FFPLAY => v,
            _ => PREVIEW_AUTO.to_string(),
        }
    }

    /// 重置「实验性功能」页全部设置为默认值。
    pub fn reset_experimental_features(&self) {
        self.prefs.put_bool("http2_enabled", DEFAULT_HTTP2_ENABLED);
        self.prefs.put_int("download_buffer_size", DEFAULT_DOWNLOAD_BUFFER_SIZE);
        self.prefs.put_bool("slow_preempt_enabled", DEFAULT_SLOW_PREEMPT_ENABLED);
        self.prefs.put_long("slow_preempt_min_bps", DEFAULT_SLOW_PREEMPT_MIN_BPS);
        self.prefs.put_long("slow_preempt_min_age_ms", DEFAULT_SLOW_PREEMPT_MIN_AGE_MS);
        self.prefs.put_bool("direct_write_single_thread", DEFAULT_DIRECT_WRITE_SINGLE_THREAD);
        self.prefs.put_bool("direct_write_multi_thread", DEFAULT_DIRECT_WRITE_MULTI_THREAD);
        self.prefs.put_bool("home_shortcut_enabled", false);
        self.prefs.put_bool("multi_account_download", false);
        self.prefs.put_bool("multi_source_download", false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threads_per_platform_and_clamp() {
        let dir = tempfile::tempdir().unwrap();
        let s = SettingsRepository::at_data_dir(dir.path());
        assert_eq!(s.download_threads(), DEFAULT_DOWNLOAD_THREADS);
        s.set_download_threads("generic", 9999);
        assert_eq!(s.download_threads(), MAX_DOWNLOAD_THREADS);
        s.set_download_threads("xunlei", 64);
        assert_eq!(s.download_threads_for("xunlei"), XUNLEI_DOWNLOAD_THREADS);
        assert_eq!(s.download_threads_for("quark"), DEFAULT_DOWNLOAD_THREADS);
    }

    #[test]
    fn resolved_bt_trackers_dedup_and_filter() {
        let dir = tempfile::tempdir().unwrap();
        let s = SettingsRepository::at_data_dir(dir.path());
        let resolved = s.resolved_bt_trackers();
        assert_eq!(resolved.len(), DEFAULT_BT_TRACKERS.len());
        s.set_bt_trackers("not-a-url\nudp://tracker.example.com:1337/announce\nudp://tracker.example.com:1337/announce\n");
        let resolved = s.resolved_bt_trackers();
        assert_eq!(resolved, vec!["udp://tracker.example.com:1337/announce".to_string()]);
    }

    #[test]
    fn proxy_mode_legacy_migration() {
        let dir = tempfile::tempdir().unwrap();
        let s = SettingsRepository::at_data_dir(dir.path());
        assert_eq!(s.proxy_mode(), PROXY_MODE_DIRECT);
        s.prefs.put_bool("proxy_enabled", true);
        s.prefs.remove("proxy_mode");
        assert_eq!(s.proxy_mode(), PROXY_MODE_MANUAL);
    }

    #[test]
    fn multi_source_depends_on_c1() {
        let dir = tempfile::tempdir().unwrap();
        let s = SettingsRepository::at_data_dir(dir.path());
        assert!(!s.multi_source_active());
        s.prefs.put_bool("multi_account_download", true);
        s.prefs.put_bool("multi_source_download", true);
        assert!(s.multi_source_active());
        s.disable_multi_source();
        assert!(!s.multi_source_active());
    }

    #[test]
    fn baidu_engine_defaults_to_baidupcs_and_validates() {
        let dir = tempfile::tempdir().unwrap();
        let s = SettingsRepository::at_data_dir(dir.path());
        assert_eq!(s.baidu_engine(), BAIDU_ENGINE_PCS);
        s.set_baidu_engine("yunx");
        assert_eq!(s.baidu_engine(), BAIDU_ENGINE_YUNX);
        s.set_baidu_engine("unknown_value");
        assert_eq!(s.baidu_engine(), BAIDU_ENGINE_PCS);
    }
}
