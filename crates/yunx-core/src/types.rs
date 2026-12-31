use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct VersionInfo {
    pub version: String,
    #[serde(default)]
    pub preview: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ParseShareResult {
    pub ok: bool,
    #[serde(default)]
    pub found: bool,
    pub platform: Option<String>,
    pub share_id: Option<String>,
    pub pwd: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DownloadTask {
    pub task_id: i64,
    #[serde(default)]
    pub file_name: String,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub status: i32,
    #[serde(default)]
    pub status_text: String,
    #[serde(default)]
    pub total: i64,
    #[serde(default)]
    pub downloaded: i64,
    #[serde(default)]
    pub speed: i64,
    #[serde(default)]
    pub remain_millis: i64,
    #[serde(default)]
    pub avg_speed: i64,
    pub save_path: Option<String>,
    #[serde(default)]
    pub platform: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DownloadStats {
    #[serde(default)]
    pub merge_percent: i32,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DownloadListResponse {
    pub ok: bool,
    #[serde(default)]
    pub tasks: Vec<DownloadTask>,
    #[serde(default)]
    pub stats: DownloadStats,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DebugChunk {
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub start: i64,
    #[serde(default)]
    pub size: i64,
    #[serde(default)]
    pub worker: i32,
    #[serde(default)]
    pub received: i64,
    #[serde(default)]
    pub bps: i64,
    #[serde(default)]
    pub elapsed_ms: i64,
    #[serde(default)]
    pub idle_ms: i64,
    #[serde(default)]
    pub preempt_count: i32,
    #[serde(default)]
    pub preempting: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DebugResources {
    #[serde(default)]
    pub inflight_cap: i32,
    #[serde(default)]
    pub inflight_used: i32,
    #[serde(default)]
    pub active_tasks: i32,
    #[serde(default)]
    pub heap_used: i64,
    #[serde(default)]
    pub heap_max: i64,
    #[serde(default)]
    pub pool_size: i32,
    #[serde(default)]
    pub pool_active: i32,
    #[serde(default)]
    pub pool_queue: i32,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DebugTaskInfo {
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub file_name: String,
    #[serde(default)]
    pub status: i32,
    #[serde(default)]
    pub status_text: String,
    #[serde(default)]
    pub total: i64,
    #[serde(default)]
    pub downloaded: i64,
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub engine: String,
    #[serde(default)]
    pub chunk_count: i32,
    #[serde(default)]
    pub avg_speed: i64,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub source_count: i32,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DebugInfo {
    pub ok: bool,
    pub error: Option<String>,
    #[serde(default)]
    pub task: DebugTaskInfo,
    #[serde(default)]
    pub chunks: Vec<DebugChunk>,
    #[serde(default)]
    pub resources: DebugResources,
    #[serde(default)]
    pub logs: Vec<String>,
    #[serde(default)]
    pub log_total: usize,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub env: String,
    #[serde(default)]
    pub snapshot: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSettings {
    #[serde(default)]
    pub dark_mode: i32,
    #[serde(default)]
    pub theme_color_mode: i32,
    #[serde(default = "default_seed_color")]
    pub theme_seed_color: i64,
    #[serde(default)]
    pub reduce_motion: bool,
    #[serde(default = "default_threads")]
    pub download_threads: i32,
    pub download_dir_uri: Option<String>,
    #[serde(default = "default_concurrency")]
    pub max_concurrent_downloads: i32,
    #[serde(default)]
    pub download_speed_limit: i64,
    #[serde(default = "default_retries")]
    pub download_retry_count: i32,
    #[serde(default = "default_true")]
    pub keep_awake_while_downloading: bool,
    #[serde(default)]
    pub shutdown_when_downloads_complete: bool,
    #[serde(default = "default_true")]
    pub notification_show_speed: bool,
    #[serde(default = "default_true")]
    pub clipboard_link_detection: bool,
    #[serde(default = "default_close_behavior")]
    pub close_behavior: String,
    #[serde(default = "default_proxy_mode")]
    pub proxy_mode: String,
    #[serde(default)]
    pub proxy_host: String,
    #[serde(default)]
    pub proxy_port: i32,
    #[serde(default = "default_true")]
    pub http2_enabled: bool,
    #[serde(default)]
    pub download_engine: String,
    #[serde(default = "default_baidu_engine")]
    pub baidu_engine: String,
    #[serde(default)]
    pub accept_prerelease_update: bool,
    pub github_mirror_prefix: Option<String>,
    #[serde(default = "default_true")]
    pub bt_dht_enabled: bool,
    #[serde(default)]
    pub bt_trackers: String,
    #[serde(default)]
    pub quark_no_save_download: bool,
    #[serde(default)]
    pub multi_account_download: bool,
    #[serde(default)]
    pub multi_source_download: bool,
    #[serde(default)]
    pub direct_write_single_thread: bool,
    #[serde(default)]
    pub direct_write_multi_thread: bool,
    #[serde(default)]
    pub preview_engine: String,
    #[serde(default)]
    pub diagnostic_mode: bool,
    #[serde(default)]
    pub download_debug: bool,
    #[serde(default)]
    pub full_file_sha256: bool,
    #[serde(default)]
    pub ignore_ssl_cert: bool,
    #[serde(default = "default_enc_level")]
    pub db_encryption_level: String,
    pub storage_db_dir: Option<String>,
    pub storage_cache_dir: Option<String>,
    pub storage_data_dir: Option<String>,
    pub storage_db_dir_effective: Option<String>,
    pub storage_cache_dir_effective: Option<String>,
    pub db_encryption_effective_level: Option<String>,
    #[serde(default)]
    pub onboarding_shown: bool,
}

fn default_seed_color() -> i64 {
    0x3B63D6
}
fn default_threads() -> i32 {
    8
}
fn default_concurrency() -> i32 {
    3
}
fn default_retries() -> i32 {
    3
}
fn default_true() -> bool {
    true
}
fn default_close_behavior() -> String {
    "minimize".to_string()
}
fn default_proxy_mode() -> String {
    "direct".to_string()
}
fn default_enc_level() -> String {
    "loose".to_string()
}
fn default_baidu_engine() -> String {
    "baidupcs".to_string()
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            dark_mode: 0,
            theme_color_mode: 0,
            theme_seed_color: default_seed_color(),
            reduce_motion: false,
            download_threads: default_threads(),
            download_dir_uri: None,
            max_concurrent_downloads: default_concurrency(),
            download_speed_limit: 0,
            download_retry_count: default_retries(),
            keep_awake_while_downloading: true,
            shutdown_when_downloads_complete: false,
            notification_show_speed: true,
            clipboard_link_detection: true,
            close_behavior: default_close_behavior(),
            proxy_mode: default_proxy_mode(),
            proxy_host: String::new(),
            proxy_port: 0,
            http2_enabled: true,
            download_engine: String::new(),
            baidu_engine: default_baidu_engine(),
            accept_prerelease_update: false,
            github_mirror_prefix: None,
            bt_dht_enabled: true,
            bt_trackers: String::new(),
            quark_no_save_download: false,
            multi_account_download: false,
            multi_source_download: false,
            direct_write_single_thread: false,
            direct_write_multi_thread: false,
            preview_engine: String::new(),
            diagnostic_mode: false,
            download_debug: false,
            full_file_sha256: false,
            ignore_ssl_cert: false,
            db_encryption_level: default_enc_level(),
            storage_db_dir: None,
            storage_cache_dir: None,
            storage_data_dir: None,
            storage_db_dir_effective: None,
            storage_cache_dir_effective: None,
            db_encryption_effective_level: None,
            onboarding_shown: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct StorageMigrateResult {
    pub ok: bool,
    pub error: Option<String>,
    #[serde(default)]
    pub migrated: bool,
    pub reason: Option<String>,
    #[serde(default)]
    pub copied_files: i32,
    #[serde(default)]
    pub copied_bytes: i64,
    #[serde(default)]
    pub skipped: Vec<String>,
    #[serde(default)]
    pub skipped_count: i32,
    pub source: Option<String>,
    pub target: Option<String>,
    #[serde(default)]
    pub restart_required: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AccountEntry {
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub nickname: String,
    #[serde(default)]
    pub remark: String,
    #[serde(default)]
    pub is_primary: bool,
    #[serde(default)]
    pub updated_at: i64,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ShareFile {
    #[serde(default)]
    pub fid: String,
    #[serde(default)]
    pub fname: String,
    #[serde(default)]
    pub fsize: i64,
    #[serde(default)]
    pub isdir: bool,
    #[serde(default)]
    pub fid_token: String,
    #[serde(default)]
    pub modify_time: String,
    #[serde(default)]
    pub source_fid: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ShareDetail {
    pub ok: bool,
    pub error: Option<String>,
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub share_id: String,
    #[serde(default)]
    pub guest: bool,
    #[serde(default)]
    pub dir_fid: String,
    #[serde(default)]
    pub files: Vec<ShareFile>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct BatchTask {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub total: i32,
    #[serde(default)]
    pub done: i32,
    #[serde(default)]
    pub failed: i32,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct LinkHistoryItem {
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub pwd: String,
    #[serde(default)]
    pub create_time: i64,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct BookmarkItem {
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub link: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub pwd: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub create_time: i64,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CloudQuota {
    #[serde(default)]
    pub used: i64,
    #[serde(default)]
    pub total: i64,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CloudListResult {
    pub ok: bool,
    pub error: Option<String>,
    #[serde(default)]
    pub files: Vec<ShareFile>,
    #[serde(default)]
    pub dir_fid: String,
    #[serde(default)]
    pub root_fid: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DirectLinkResult {
    pub ok: bool,
    pub error: Option<String>,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub filename: String,
    #[serde(default)]
    pub size: i64,
    #[serde(default)]
    pub is_hls: bool,
    #[serde(default)]
    pub headers: HashMap<String, String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct GithubAsset {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub size: i64,
    #[serde(default)]
    pub url: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct GithubResolveResult {
    pub ok: bool,
    pub error: Option<String>,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub assets: Vec<GithubAsset>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct VideoAccount {
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub nickname: String,
    #[serde(default)]
    pub is_primary: bool,
    #[serde(default)]
    pub remark: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct VideoQuality {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub label: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct VideoMedia {
    #[serde(rename = "type", default)]
    pub media_type: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub size: i64,
    #[serde(default)]
    pub is_hls: bool,
    #[serde(default)]
    pub audio_url: String,
    #[serde(default)]
    pub motion_url: String,
    #[serde(default)]
    pub preview_url: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct VideoParseResult {
    pub ok: bool,
    pub error: Option<String>,
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub cover: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub publish_time: String,
    #[serde(default)]
    pub qualities: Vec<VideoQuality>,
    #[serde(default)]
    pub medias: Vec<VideoMedia>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AnnouncementItem {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub summary: String,
    pub publish_at: Option<String>,
    #[serde(default)]
    pub is_pinned: bool,
    #[serde(default)]
    pub read: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AnnouncementListResult {
    pub ok: bool,
    pub error: Option<String>,
    #[serde(default)]
    pub announcements: Vec<AnnouncementItem>,
    #[serde(default)]
    pub has_more: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AnnouncementDetailResult {
    pub ok: bool,
    pub error: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub content: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    pub ok: bool,
    pub error: Option<String>,
    #[serde(default)]
    pub current: String,
    #[serde(default)]
    pub latest: String,
    #[serde(default)]
    pub has_update: bool,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub notes: String,
}

pub fn json_ok(v: &Value) -> bool {
    v.get("ok").and_then(Value::as_bool).unwrap_or(false)
}

pub fn json_error(v: &Value) -> String {
    v.get("error")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| "未知错误".to_string())
}
