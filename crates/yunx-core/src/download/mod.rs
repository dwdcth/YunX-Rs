//! 内置下载引擎（ChunkDownloader.kt + DownloadManager.kt + DownloadSaver.kt +
//! DirectPartManifest.kt + DownloadPlatform.kt + DownloadTuning.kt + DownloadPathPolicy.kt +
//! VideoDownloads.kt 的 Rust 移植）。
//!
//! ⚠️ 本文件的**引擎侧公开签名已冻结**（engine.rs 与 cloud/mod.rs 依赖）；内部实现可自由组织。
//! 子模块：dash_muxer / ffmpeg_muxer / hls / motion_photo / debug_log。
//!
//! 移植要点（对齐 Kotlin DownloadManager）：
//! - 异步多分片 Range 下载，`.part` 断点续传 + 分片 SHA-256 + 可选全量 SHA-256；
//! - 主池 70% 等分 + 弹性区 30%（IDM 式动态分片：速度自适应 + 尾部收缩）；
//! - `download_threads_for(platform)`（迅雷固定 8）、`max_concurrent_downloads`、
//!   `download_speed_limit`（全局限速令牌桶）、`download_retry_count` 运行时读设置；
//! - 慢分片抢占（slow_preempt_* 设置）+ `force_preempt_chunk` 手动强制重连（掐断在飞请求）；
//! - C2 多源 `alt_sources` 分片级轮换（备选源在分片级轮转）；
//! - `merge_percent`（合并/校验阶段进度）；DASH 合轨（FfmpegMuxer → DashMuxer 兜底）；
//!   HLS 下载；MotionPhoto 合成；
//! - `on_complete` 回调（夸克临时转存目录清理）；真实结果语义的 Pause/Resume；
//!   `redownload`（直链失效返回 false）；
//! - 实验性直写（单线程顺序 / 多线程偏移 + `.plan`/`.done` 清单断点）。

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::db::DownloadTaskEntity;

/// 下载来源平台标识（DownloadPlatform.kt 常量）。
pub mod download_platform {
    pub const QUARK: &str = "quark";
    pub const UC: &str = "uc";
    pub const XUNLEI: &str = "xunlei";
    pub const BAIDU: &str = "baidu";
    pub const C139: &str = "c139";
    pub const PAN123: &str = "pan123";
    pub const PAN115: &str = "pan115";
    pub const GUANGYA: &str = "guangya";
    pub const ILANZOU: &str = "ilanzou";
    pub const LANZOU: &str = "lanzou";
    pub const MAGNET: &str = "magnet";
    pub const ED2K: &str = "ed2k";
    pub const GITHUB: &str = "github";
    pub const GENERIC: &str = "generic";
    pub const BROWSER: &str = "browser";
    pub const VIDEO: &str = "video";
}

/// 入队请求（对齐 DownloadManager.enqueue 的全参形态）。
#[derive(Default)]
pub struct EnqueueArgs {
    pub url: String,
    pub file_name: String,
    pub headers: HashMap<String, String>,
    /// 已知大小（-1/0 = 未知，由下载器探测）。
    pub size: i64,
    pub platform: String,
    /// C2 多源备选源（url + headers）。
    pub alt_sources: Vec<(String, HashMap<String, String>)>,
    pub save_dir: String,
    /// DASH 分轨音轨（哔哩哔哩高清；空串 = 无）。
    pub merge_audio_url: String,
    pub merge_audio_headers: HashMap<String, String>,
    /// 动图资源（Motion Photo 合成；空串 = 无）。
    pub motion_url: String,
    /// 下载完成（或失败落定）后的回调（夸克临时转存目录清理等）。
    pub on_complete: Option<OnComplete>,
}

/// 完成回调（Arc<dyn Fn> 由调用方闭包构造）。
pub type OnComplete = Arc<dyn Fn() + Send + Sync + 'static>;

/// 暂停结果（真实结果语义：已完成/未运行不可暂停）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseResult {
    Paused,
    AlreadyCompleted,
    AlreadyIdle,
    NotFound,
}

/// 启动/继续结果（失败重试同一入口；已完成任务拒绝重跑）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeResult {
    Started,
    AlreadyRunning,
    AlreadyCompleted,
    NotFound,
}

/// 一次任务的实时统计（download_list 的速度/剩余时间 + 合并进度）。
#[derive(Debug, Clone, Copy, Default)]
pub struct TaskStats {
    pub speed: i64,
    pub remain_millis: i64,
    pub chunk_count: i32,
    pub merge_percent: i32,
}

/// 一路在飞分片的调试快照（ChunkDebug）。
#[derive(Debug, Clone, Default)]
pub struct ChunkDebug {
    pub key: String,
    pub start: i64,
    pub size: i64,
    pub worker: i32,
    pub received: i64,
    pub bps: i64,
    pub elapsed_ms: i64,
    pub idle_ms: i64,
    pub preempt_count: i32,
    pub preempting: bool,
}

/// 全局资源调试快照（DownloadResourceDebug；JVM 堆字段在 Rust 侧填 0）。
#[derive(Debug, Clone, Default)]
pub struct ResourceDebug {
    pub inflight_cap: i32,
    pub inflight_used: i32,
    pub active_tasks: i32,
    pub heap_used: i64,
    pub heap_max: i64,
    pub pool_size: i32,
    pub pool_active: i32,
    pub pool_queue: i32,
}

// ---------------------------------------------------------------------------
// DownloadPathPolicy（纯路径校验，Android 存储后端与单元测试共用）
// ---------------------------------------------------------------------------

/// 文件名清洗：替换路径非法字符与控制字符、去首尾空白、超长时保留扩展名截断。
pub(crate) fn sanitize_name(name: &str) -> String {
    let re = regex::Regex::new(r#"[\\/:*?"<>|\x00-\x1f]"#).unwrap();
    let mut cleaned = re.replace_all(name, "_").trim().to_string();
    if cleaned.chars().count() > 120 {
        let ext: String = cleaned
            .rsplit_once('.')
            .map(|(_, e)| e.chars().take(10).collect::<String>())
            .unwrap_or_default();
        let base: String = cleaned
            .rsplit_once('.')
            .map(|(b, _)| b.chars().take(100).collect::<String>())
            .unwrap_or_default();
        cleaned = if !ext.is_empty() && ext != cleaned {
            format!("{base}.{ext}")
        } else {
            cleaned.chars().take(120).collect()
        };
    }
    cleaned
}

/// 清洗后的安全路径（文件名 + 相对目录）。
pub(crate) struct SafePath {
    pub file_name: String,
    pub relative_directory: String,
}

/// 相对路径清洗：拒绝绝对路径与 `.`/`..` 穿越；以 '/' 结尾 = 只给了目录。
pub(crate) fn sanitize(relative_path: &str, fallback_name: &str) -> Option<SafePath> {
    let normalized = relative_path.replace('\\', "/");
    if normalized.starts_with('/') {
        return None;
    }
    let raw_parts: Vec<&str> = normalized.split('/').collect();
    // 按 trim 后判断：sanitize_name 会 trim 每一段，" .. " 净化后就是 ".."（#330）
    if raw_parts.iter().any(|p| matches!(p.trim(), "." | "..")) {
        return None;
    }
    let parts: Vec<&str> = raw_parts.into_iter().filter(|p| !p.is_empty()).collect();
    let name_missing = normalized.ends_with('/');
    let raw_name = if name_missing { "" } else { parts.last().copied().unwrap_or("") };
    let safe_name = {
        let cleaned = sanitize_name(raw_name);
        if cleaned.is_empty() {
            fallback_name.to_string()
        } else {
            cleaned
        }
    };
    let dir_parts: Vec<&str> = if name_missing { parts } else { parts[..parts.len().saturating_sub(1)].to_vec() };
    let safe_directory = dir_parts
        .into_iter()
        .map(|p| {
            let cleaned = sanitize_name(p);
            if cleaned.is_empty() { "_".to_string() } else { cleaned }
        })
        .collect::<Vec<_>>()
        .join("/");
    Some(SafePath { file_name: safe_name, relative_directory: safe_directory })
}

/// candidate 是否严格位于 base 之内（canonicalize 失败按原文比较）。
fn is_contained(base: &Path, candidate: &Path) -> bool {
    let base_canon = base.canonicalize().unwrap_or_else(|_| base.to_path_buf());
    let cand_canon = if candidate.exists() {
        candidate.canonicalize().unwrap_or_else(|_| candidate.to_path_buf())
    } else {
        // 目标还不存在：canonicalize 父目录再拼回文件名
        let parent = candidate.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."));
        let canon_parent = parent.canonicalize().unwrap_or(parent);
        match candidate.file_name() {
            Some(name) => canon_parent.join(name),
            None => cand_fallback(candidate),
        }
    };
    // 标准库组件语义比较：跨平台（Windows canonicalize 是反斜杠，字符串
    // 前缀拼 "/" 永远不命中会让所有下载被误判越界拒绝）
    cand_canon != base_canon && cand_canon.starts_with(&base_canon)
}

fn cand_fallback(candidate: &Path) -> PathBuf {
    candidate.to_path_buf()
}

// ---------------------------------------------------------------------------
// DownloadTuning（进程内调优参数，apply_tuning 装配）
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Tuning {
    buffer_size: usize,
    preempt_enabled: bool,
    preempt_min_bps: i64,
    preempt_min_age_ms: i64,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            buffer_size: crate::settings::DEFAULT_DOWNLOAD_BUFFER_SIZE as usize,
            preempt_enabled: crate::settings::DEFAULT_SLOW_PREEMPT_ENABLED,
            preempt_min_bps: crate::settings::DEFAULT_SLOW_PREEMPT_MIN_BPS,
            preempt_min_age_ms: crate::settings::DEFAULT_SLOW_PREEMPT_MIN_AGE_MS,
        }
    }
}

/// 下载调优快照（模块级单例：apply_tuning 写、tuning 读——必须是同一个 static，
/// 各自声明局部 static 会变成两个互不相通的变量，调优参数从此失效）。
static TUNING: OnceLock<RwLock<Tuning>> = OnceLock::new();

fn tuning() -> Tuning {
    TUNING
        .get_or_init(|| RwLock::new(Tuning::default()))
        .read()
        .map(|t| t.clone())
        .unwrap_or_default()
}

/// 引擎启动装配：下载调优按当前设置生效（DownloadTuning.applyFrom）。
pub fn apply_tuning() {
    let settings = crate::settings::SettingsRepository::new();
    let fresh = Tuning {
        buffer_size: settings.download_buffer_size() as usize,
        preempt_enabled: settings.slow_preempt_enabled(),
        preempt_min_bps: settings.slow_preempt_min_bps(),
        preempt_min_age_ms: settings.slow_preempt_min_age_ms(),
    };
    if let Ok(mut guard) = TUNING.get_or_init(|| RwLock::new(Tuning::default())).write() {
        *guard = fresh;
    }
    // 限速值同步进热路径缓存（settings_set 的统一 apply_tuning 联动即时生效）
    SPEED_LIMIT_BPS.store(settings.download_speed_limit().max(0), Ordering::Relaxed);
}

/// 引擎启动装配：按持久化开关决定是否记录调试日志（DownloadDebugLog.install）。
pub fn install_debug_log() {
    debug_log::install();
}

// ---------------------------------------------------------------------------
// 请求头 / 备选源 落库（加密，对齐 Kotlin encodeHeaders / encodeAltSources）
// ---------------------------------------------------------------------------

/// 头值清洗：非可打印 ASCII 百分号编码（HTTP 头不接受控制字符/宽字符）。
fn sanitize_header_value(value: &str) -> String {
    if value.chars().all(|c| (' '..='~').contains(&c)) {
        return value.to_string();
    }
    const HEX: &[u8] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(value.len() + 16);
    for ch in value.chars() {
        if (' '..='~').contains(&ch) {
            out.push(ch);
        } else {
            let mut buf = [0u8; 4];
            for byte in ch.encode_utf8(&mut buf).as_bytes() {
                out.push('%');
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0xF) as usize] as char);
            }
        }
    }
    out
}

/// 请求头落库：整体 JSON 按用途加密。
fn encode_headers(headers: &HashMap<String, String>, purpose: &str) -> String {
    if headers.is_empty() {
        return String::new();
    }
    let mut map = serde_json::Map::new();
    for (name, value) in headers {
        map.insert(name.clone(), json!(sanitize_header_value(value)));
    }
    crate::security::FileCredentialCipher::new()
        .encrypt(&Value::Object(map).to_string(), purpose)
        .unwrap_or_default()
}

/// 取回落库的请求头（密文损坏/密钥更换时返回空表，不清任务）。
fn decode_headers(stored: &str, purpose: &str) -> HashMap<String, String> {
    if stored.trim().is_empty() {
        return HashMap::new();
    }
    let text = crate::security::credential_try_decrypt(stored, purpose).unwrap_or_else(|| stored.to_string());
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&text) else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    for (name, value) in obj {
        if let Some(s) = value.as_str() {
            out.insert(name, sanitize_header_value(s));
        }
    }
    out
}

/// 备选源（实验性 C2）落库：数组 JSON 按 `download.altSources` 加密。
fn encode_alt_sources(sources: &[(String, HashMap<String, String>)]) -> String {
    if sources.is_empty() {
        return String::new();
    }
    let array: Vec<Value> = sources
        .iter()
        .filter(|(url, _)| !url.is_empty())
        .map(|(url, headers)| {
            let mut map = serde_json::Map::new();
            for (name, value) in headers {
                map.insert(name.clone(), json!(sanitize_header_value(value)));
            }
            json!({"url": url, "headers": Value::Object(map)})
        })
        .collect();
    crate::security::FileCredentialCipher::new()
        .encrypt(&Value::Array(array).to_string(), "download.altSources")
        .unwrap_or_default()
}

fn decode_alt_sources(stored: &str) -> Vec<(String, HashMap<String, String>)> {
    if stored.trim().is_empty() {
        return Vec::new();
    }
    let text =
        crate::security::credential_try_decrypt(stored, "download.altSources").unwrap_or_default();
    let Ok(Value::Array(array)) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in array {
        let url = entry.get("url").and_then(Value::as_str).unwrap_or("").to_string();
        if url.is_empty() {
            continue;
        }
        let mut headers = HashMap::new();
        if let Some(Value::Object(map)) = entry.get("headers") {
            for (name, value) in map {
                if let Some(s) = value.as_str() {
                    headers.insert(name.clone(), sanitize_header_value(s));
                }
            }
        }
        out.push((url, headers));
    }
    out
}

// ---------------------------------------------------------------------------
// DownloadSaver（完成文件保存 + 实验性直写目标）
// ---------------------------------------------------------------------------

/// 默认下载目录：系统「下载」文件夹（无才用 home/Downloads；不能再对
/// download_dir() 的结果二次 join，否则拼成 ~/Downloads/Downloads）。
fn default_download_dir() -> PathBuf {
    dirs::download_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join("Downloads")))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 当前生效的下载保存目录：任务级覆盖 > 设置自定义目录 > 系统下载目录。
fn resolve_save_dir(custom: Option<&str>) -> PathBuf {
    match custom.filter(|c| !c.trim().is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => default_download_dir(),
    }
}

/// 同名防重：base.apk → base_<时间戳>.apk。
fn timestamped_name(file_name: &str, attempt: usize) -> String {
    let ts = chrono::Utc::now().timestamp_millis();
    match file_name.rsplit_once('.') {
        Some((base, ext)) if !base.is_empty() => {
            if attempt == 0 {
                format!("{base}_{ts}.{ext}")
            } else {
                format!("{base}_{ts}_{}.{ext}", attempt + 1)
            }
        }
        _ => {
            if attempt == 0 {
                format!("{file_name}_{ts}")
            } else {
                format!("{file_name}_{ts}_{}", attempt + 1)
            }
        }
    }
}

/// 目标位置是否可用：不存在 → 可用；存在但长度 < replace_incomplete_up_to → 上次中断
/// 的同名半成品，允许覆盖复用。
fn is_target_usable(candidate: &Path, replace_incomplete_up_to: i64) -> bool {
    if !candidate.exists() {
        return true;
    }
    if replace_incomplete_up_to <= 0 {
        return false;
    }
    candidate.is_file() && candidate.metadata().map(|m| m.len() as i64).unwrap_or(0) < replace_incomplete_up_to
}

/// 选一个可用的目标路径（主名 + 3 个时间戳候选；不覆盖已有文件）。
fn pick_destination(file_name: &str, target_dir: Option<&str>, replace_incomplete_up_to: i64) -> Option<PathBuf> {
    let safe_path = sanitize(file_name, &format!("download_{}", chrono::Utc::now().timestamp_millis()))?;
    let base_dir = resolve_save_dir(target_dir);
    let canonical_base = base_dir.canonicalize().unwrap_or_else(|_| base_dir.clone());
    let dest_dir = if safe_path.relative_directory.is_empty() {
        canonical_base.clone()
    } else {
        canonical_base.join(&safe_path.relative_directory)
    };
    if dest_dir != canonical_base && !is_contained(&canonical_base, &dest_dir) {
        return None;
    }
    std::fs::create_dir_all(&dest_dir).ok()?;
    let mut candidates = vec![safe_path.file_name.clone()];
    for i in 0..3 {
        candidates.push(timestamped_name(&safe_path.file_name, i));
    }
    candidates
        .into_iter()
        .map(|name| dest_dir.join(name))
        .find(|candidate| is_contained(&canonical_base, candidate) && is_target_usable(candidate, replace_incomplete_up_to))
}

/// 「重入防护」：主名目标已存在且大小与预期完全一致时返回其绝对路径
/// （本任务上一次合并已提交的成品，跳过重新合并直接按完成收尾）。
fn existing_exact_sized_target(file_name: &str, target_dir: Option<&str>, expected_size: i64) -> Option<PathBuf> {
    if expected_size <= 0 {
        return None;
    }
    let safe_path = sanitize(file_name, &format!("download_{}", chrono::Utc::now().timestamp_millis()))?;
    let base_dir = resolve_save_dir(target_dir);
    let canonical_base = base_dir.canonicalize().unwrap_or_else(|_| base_dir.clone());
    let dest_dir = if safe_path.relative_directory.is_empty() {
        canonical_base.clone()
    } else {
        canonical_base.join(&safe_path.relative_directory)
    };
    let primary = dest_dir.join(&safe_path.file_name);
    if !is_contained(&canonical_base, &primary) {
        return None;
    }
    if primary.is_file()
        && primary.metadata().map(|m| m.len() as i64).ok() == Some(expected_size)
    {
        Some(primary)
    } else {
        None
    }
}

/// 保存文件到下载目录（拷贝语义；DASH/HLS/MotionPhoto 产物用）。返回最终绝对路径。
fn save_to_download_dir(file_name: &str, source: &Path, target_dir: Option<&str>) -> Option<PathBuf> {
    let dest = pick_destination(file_name, target_dir, 0)?;
    std::fs::copy(source, &dest).ok()?;
    Some(dest)
}

// ---------------------------------------------------------------------------
// DirectPartManifest（多线程直写进度清单）
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
struct DirectPlan {
    total: i64,
    chunk_count: i32,
    chunk_size: i64,
}

fn direct_plan_file(part: &Path) -> PathBuf {
    let mut s = part.as_os_str().to_os_string();
    s.push(".plan");
    PathBuf::from(s)
}

fn direct_done_file(part: &Path) -> PathBuf {
    let mut s = part.as_os_str().to_os_string();
    s.push(".done");
    PathBuf::from(s)
}

fn write_direct_plan(part: &Path, plan: &DirectPlan) -> bool {
    let tmp = {
        let mut s = part.as_os_str().to_os_string();
        s.push(".plan.tmp");
        PathBuf::from(s)
    };
    let content = format!("total={}\nchunks={}\nchunkSize={}\n", plan.total, plan.chunk_count, plan.chunk_size);
    if std::fs::write(&tmp, content).is_err() {
        return false;
    }
    let _ = std::fs::remove_file(direct_plan_file(part));
    std::fs::rename(&tmp, direct_plan_file(part)).is_ok()
}

fn read_direct_plan(part: &Path) -> Option<DirectPlan> {
    let text = std::fs::read_to_string(direct_plan_file(part)).ok()?;
    let mut map: HashMap<&str, &str> = HashMap::new();
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            map.insert(k.trim(), v.trim());
        }
    }
    let total = map.get("total")?.parse::<i64>().ok()?;
    let chunk_count = map.get("chunks")?.parse::<i32>().ok()?;
    let chunk_size = map.get("chunkSize")?.parse::<i64>().ok()?;
    (total > 0 && chunk_count > 0 && chunk_size > 0).then_some(DirectPlan { total, chunk_count, chunk_size })
}

fn read_direct_done(part: &Path) -> HashMap<i32, String> {
    let Ok(text) = std::fs::read_to_string(direct_done_file(part)) else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some((idx, hex)) = line.split_once(' ') {
            if let Ok(idx) = idx.trim().parse::<i32>() {
                let hex = hex.trim().to_string();
                if idx >= 0 && hex.len() == 64 {
                    out.insert(idx, hex);
                }
            }
        }
    }
    out
}

fn append_direct_done(part: &Path, index: i32, hash: &str) {
    use std::io::Write as _;
    if let Ok(mut out) = std::fs::OpenOptions::new().create(true).append(true).open(direct_done_file(part)) {
        let _ = writeln!(out, "{index} {hash}");
    }
}

fn rewrite_direct_done(part: &Path, entries: &HashMap<i32, String>) {
    let tmp = {
        let mut s = part.as_os_str().to_os_string();
        s.push(".done.tmp");
        PathBuf::from(s)
    };
    let mut keys: Vec<&i32> = entries.keys().collect();
    keys.sort();
    let mut content = String::new();
    for key in keys {
        content.push_str(&format!("{key} {}\n", entries[key]));
    }
    if std::fs::write(&tmp, content).is_err() {
        return;
    }
    let _ = std::fs::remove_file(direct_done_file(part));
    let _ = std::fs::rename(&tmp, direct_done_file(part));
}

/// 读取文件指定区间的 SHA-256（恢复/提交前校验用）；读取不完整返回 None。
fn hash_range(file: &Path, start: i64, length: i64) -> Option<String> {
    let mut raf = std::fs::File::open(file).ok()?;
    raf.seek(SeekFrom::Start(start as u64)).ok()?;
    let mut digest = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    let mut remaining = length;
    while remaining > 0 {
        let want = (buf.len() as i64).min(remaining) as usize;
        let read = raf.read(&mut buf[..want]).ok()?;
        if read == 0 {
            break;
        }
        digest.update(&buf[..read]);
        remaining -= read as i64;
    }
    if remaining != 0 {
        return None;
    }
    Some(hex::encode(digest.finalize()))
}

/// 删除直写临时文件及其清单。
fn delete_direct_part(part_path: Option<&str>) {
    let Some(path) = part_path.filter(|p| !p.trim().is_empty()) else {
        return;
    };
    let part = PathBuf::from(path);
    let _ = std::fs::remove_file(&part);
    let _ = std::fs::remove_file(direct_plan_file(&part));
    let _ = std::fs::remove_file(direct_done_file(&part));
}

/// 直写目标：`<目录>/<名>.yunx-<任务id>.part`，完成后改名。
struct DirectPartLocation {
    part_file: PathBuf,
    dest_dir: PathBuf,
    final_name: String,
}

fn prepare_direct_part(file_name: &str, target_dir: Option<&str>, task_id: i64) -> Option<DirectPartLocation> {
    let safe_path = sanitize(file_name, &format!("download_{}", chrono::Utc::now().timestamp_millis()))?;
    let base_dir = resolve_save_dir(target_dir);
    let canonical_base = base_dir.canonicalize().unwrap_or_else(|_| base_dir.clone());
    let dest_dir = if safe_path.relative_directory.is_empty() {
        canonical_base.clone()
    } else {
        canonical_base.join(&safe_path.relative_directory)
    };
    std::fs::create_dir_all(&dest_dir).ok()?;
    let part = dest_dir.join(format!("{}.yunx-{task_id}.part", safe_path.file_name));
    // Windows 默认路径上限 260；留出 .plan/.done 后缀余量
    if part.to_string_lossy().len() > 235 {
        return None;
    }
    Some(DirectPartLocation { part_file: part, dest_dir, final_name: safe_path.file_name })
}

/// 直写完成后把 `.part` 改名为最终文件（同名自动加时间戳）。
fn commit_direct_part(
    part: &Path,
    dest_dir: &Path,
    final_name: &str,
    replace_incomplete_up_to: i64,
) -> Option<String> {
    let mut candidates = vec![final_name.to_string()];
    for i in 0..3 {
        candidates.push(timestamped_name(final_name, i));
    }
    let canonical_dest = dest_dir.canonicalize().unwrap_or_else(|_| dest_dir.to_path_buf());
    let dest = candidates
        .into_iter()
        .map(|name| canonical_dest.join(name))
        .find(|candidate| is_contained(&canonical_dest, candidate) && is_target_usable(candidate, replace_incomplete_up_to))?;
    let moved = std::fs::rename(part, &dest).or_else(|_| {
        // 跨设备/被占用：退化为复制后删除
        std::fs::copy(part, &dest).map(|_| ()).and_then(|_| std::fs::remove_file(part))
    });
    moved.ok()?;
    let _ = std::fs::remove_file(direct_plan_file(part));
    let _ = std::fs::remove_file(direct_done_file(part));
    Some(dest.to_string_lossy().to_string())
}

// ---------------------------------------------------------------------------
// ChunkDownloader（分片下载核心）
// ---------------------------------------------------------------------------

/// 分片下载结果（结构化）：OK / RANGE_IGNORED（服务器忽略 Range）/ FAILED。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChunkOutcome {
    Ok,
    RangeIgnored,
    Failed,
}

/// 分片下载单次失败后的瞬时 IO 重试次数。
const CHUNK_RETRIES: usize = 3;
/// 服务器忽略 Range（200 整文件）时对单分片重试 Range 的次数。
const RANGE_RETRIES: usize = 4;
/// 进度落盘节流（毫秒）。
const PROGRESS_PERSIST_INTERVAL_MS: i64 = 500;
/// 单文件 Range 分片的安全并发上限（迅雷等 CDN 对单文件并发 Range 有阈值）。
const RANGE_WORKERS_CAP: i32 = 8;
/// 错峰建连上限与间隔。
const STAGGER_CAP: i64 = 8;
const STAGGER_MS: u64 = 25;
/// 慢连接抢占看门狗采样间隔。
const PREEMPT_TICK_MS: u64 = 5_000;
/// 同一分片两次抢占之间的冷却期。
const PREEMPT_COOLDOWN_MS: i64 = 10_000;
/// 剩余不足这个数就不再折腾（换连接本身也有握手成本）。
const PREEMPT_MIN_REMAIN: i64 = 128 * 1024;
/// 单个分片最多被抢占几次。
const PREEMPT_MAX: i32 = 3;
/// 每轮看门狗最多抢占几路。
const PREEMPT_PER_TICK: usize = 2;
/// 收尾判定：在飞分片不超过这个数就认为「其余连接已无事可做」。
const PREEMPT_ENDGAME_INFLIGHT: usize = 3;
/// 收尾时的最小存活时间。
const PREEMPT_ENDGAME_MIN_AGE_MS: i64 = 3_000;
/// RANGE_IGNORED 容忍次数：超过才整任务回退单流。
const RANGE_IGNORED_TOLERANCE: i32 = 3;
/// 全进程在飞分片上限（内存预算推导的钳制上限）。
const MAX_INFLIGHT_CHUNKS: i32 = 512;
/// DASH 分轨相关（对齐 Kotlin）。
const DASH_CHUNK_MIN: i64 = 2 * 1024 * 1024;
const DASH_WORKERS_CAP: i32 = 32;
const DASH_MAX_CHUNKS: i64 = 1024;
const DASH_CHUNK_ATTEMPTS: usize = 2;
const PARALLEL_MIN_BYTES: i64 = 4 * 1024 * 1024;
/// 合并缓冲（1MB：纯本地顺序读写，越大 syscall 越少）。
const MERGE_BUFFER_SIZE: usize = 1024 * 1024;

/// 一次请求的 Content-Range 解析（HttpRangePolicy）。
fn parse_content_range(value: Option<&str>) -> Option<(i64, i64, Option<i64>)> {
    let value = value?.trim();
    let re = regex::Regex::new(r"(?i)^bytes\s+(\d+)-(\d+)/(\d+|\*)$").ok()?;
    let caps = re.captures(value)?;
    let start = caps.get(1)?.as_str().parse::<i64>().ok()?;
    let end = caps.get(2)?.as_str().parse::<i64>().ok()?;
    let total = match caps.get(3)?.as_str() {
        "*" => None,
        digits => Some(digits.parse::<i64>().ok()?),
    };
    if start < 0 || end < start || total.is_some_and(|t| end >= t) {
        return None;
    }
    Some((start, end, total))
}

/// Content-Range 与请求区间是否一致。
fn content_range_matches(value: Option<&str>, requested_start: i64, requested_end: Option<i64>) -> bool {
    match parse_content_range(value) {
        Some((start, end, _)) => {
            start == requested_start && requested_end.is_none_or(|e| end == e)
        }
        None => false,
    }
}

/// 总大小探测：Range 0-0 的 Content-Range 是真实总大小；失败退回 Content-Length。
async fn get_total_size(url: &str, headers: &HashMap<String, String>) -> Option<i64> {
    if let Some(size) = probe_size(url, headers, true).await {
        return Some(size);
    }
    probe_size(url, headers, false).await
}

/// 运行时注入动态鉴权头（目前仅对 `https://api.github.com/repos/...` 生效，凭证不落盘到 DB/URL）。
fn apply_runtime_download_headers(url: &str, mut req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    let token = if url.starts_with("https://api.github.com/repos/") {
        crate::github::github_token_store::get_token()
    } else {
        None
    };
    for (k, v) in crate::github::github_download_auth_headers(url, token.as_deref()) {
        req = req.header(k, v);
    }
    req
}

async fn probe_size(url: &str, headers: &HashMap<String, String>, with_range: bool) -> Option<i64> {
    let client = crate::http::download_client().await;
    let mut req = client.get(url);
    for (k, v) in headers {
        req = req.header(k, v);
    }
    req = apply_runtime_download_headers(url, req);
    if with_range {
        req = req.header("Range", "bytes=0-0");
    }
    let response = req.send().await.ok()?;
    // 防盗链/过期/错误页（HTML）直接视为无法取大小
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_lowercase();
    if content_type.contains("text/html") {
        return None;
    }
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        return None;
    }
    if with_range {
        if status != 206 {
            return None;
        }
        let range = response
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok());
        let (start, end, total) = parse_content_range(range)?;
        if start != 0 || end != 0 {
            return None;
        }
        total
    } else {
        response
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<i64>().ok())
            .filter(|len| *len > 0)
    }
}

/// 一个在飞分片的采样状态（慢连接抢占的判定依据）。
struct InflightChunk {
    start: i64,
    size: i64,
    worker: i32,
    bytes: AtomicI64,
    /// 抢占标志：置位后读循环立即断开（select! notify），已写字节保留。
    preempt: AtomicBool,
    notify: tokio::sync::Notify,
    watch: Mutex<InflightWatch>,
}

struct InflightWatch {
    started_at_ms: i64,
    last_bytes: i64,
    last_at_ms: i64,
    last_bps: i64,
    preempt_count: i32,
    last_preempt_at_ms: i64,
    last_activity_ms: i64,
}

impl Drop for InflightChunk {
    fn drop(&mut self) {
        // 最后一个引用（在飞表移除 + 局部变量离开作用域）释放时归还全局在飞计数
        engine().inflight_used.fetch_sub(1, Ordering::SeqCst);
    }
}

impl InflightChunk {
    fn new(start: i64, size: i64, worker: i32) -> Arc<Self> {
        engine().inflight_used.fetch_add(1, Ordering::SeqCst);
        let now = now_millis();
        Arc::new(Self {
            start,
            size,
            worker,
            bytes: AtomicI64::new(0),
            preempt: AtomicBool::new(false),
            notify: tokio::sync::Notify::new(),
            watch: Mutex::new(InflightWatch {
                started_at_ms: now,
                last_bytes: 0,
                last_at_ms: now,
                last_bps: 0,
                preempt_count: 0,
                last_preempt_at_ms: 0,
                last_activity_ms: now,
            }),
        })
    }
}

fn now_millis() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// 下载一个分片到 part_file（断点续传；瞬时 IO 异常指数退避重试；
/// 服务器忽略 Range 返回 RangeIgnored 交由上层回退单流；
/// 慢连接抢占：置位即断开当前连接、保留已写字节，立刻换新连接续传）。
#[allow(clippy::too_many_arguments)]
async fn download_chunk(
    url: &str,
    start: i64,
    end: i64,
    part_file: &Path,
    headers: &HashMap<String, String>,
    diag: Option<&Arc<InflightChunk>>,
    digest: &mut Option<Sha256>,
    progress: &ProgressHub,
    buffer_size: usize,
) -> Result<ChunkOutcome, Cancelled> {
    let attempts = CHUNK_RETRIES + RANGE_RETRIES;
    let mut attempt = 0usize;
    loop {
        if progress.cancelled() {
            return Err(Cancelled::default());
        }
        let existing = std::fs::metadata(part_file).map(|m| m.len() as i64).unwrap_or(0);
        let from = start + existing;
        let unknown_total = end == i64::MAX;
        let expected = if unknown_total { -1 } else { end - start + 1 };
        // 分片已完整（含断点续传）：直接成功
        if !unknown_total && existing >= expected {
            return Ok(ChunkOutcome::Ok);
        }
        if digest.is_none() {
            // 分片级校验：先把断点续传已有的前缀喂进摘要（失败则整片放弃校验）
            *digest = Some(Sha256::new());
            if existing > 0 {
                if let Ok(mut file) = std::fs::File::open(part_file) {
                    let mut buf = vec![0u8; 64 * 1024];
                    let mut remain = existing;
                    while remain > 0 {
                        let want = (buf.len() as i64).min(remain) as usize;
                        match file.read(&mut buf[..want]) {
                            Ok(0) | Err(_) => {
                                *digest = None;
                                break;
                            }
                            Ok(n) => {
                                if let Some(d) = digest.as_mut() {
                                    d.update(&buf[..n]);
                                }
                                remain -= n as i64;
                            }
                        }
                    }
                }
            }
        }
        let (outcome, preempted) = chunk_attempt(
            url,
            from,
            end,
            unknown_total,
            existing,
            part_file,
            headers,
            diag,
            digest.as_mut(),
            progress,
            buffer_size,
        )
        .await;
        match outcome {
            Ok(ChunkOutcome::Ok) => return Ok(ChunkOutcome::Ok),
            Ok(ChunkOutcome::Failed) => return Ok(ChunkOutcome::Failed),
            Ok(ChunkOutcome::RangeIgnored) => return Ok(ChunkOutcome::RangeIgnored),
            Err(()) => {
                // 抢占属于「换连接」：先清零标志再重试（不清零会把新连接的普通读错误
                // 误判成抢占、跳过失败上限，陷入无限重连），且不占失败名额、不退避
                if let Some(d) = diag {
                    d.preempt.store(false, Ordering::SeqCst);
                }
                if !preempted {
                    attempt += 1;
                    if attempt >= attempts {
                        return Ok(ChunkOutcome::Failed);
                    }
                    tokio::time::sleep(Duration::from_millis((500 * attempt as u64).min(3000))).await;
                }
            }
        }
    }
}

type ChunkAttemptResult = (Result<ChunkOutcome, ()>, bool /*preempted*/);

/// 单次分片请求：读循环里 select! 抢占通知；Err(()) = IO 异常可重试。
#[allow(clippy::too_many_arguments)]
async fn chunk_attempt(
    url: &str,
    from: i64,
    end: i64,
    unknown_total: bool,
    existing: i64,
    part_file: &Path,
    headers: &HashMap<String, String>,
    diag: Option<&Arc<InflightChunk>>,
    mut digest: Option<&mut Sha256>,
    progress: &ProgressHub,
    buffer_size: usize,
) -> ChunkAttemptResult {
    let client = crate::http::download_client().await;
    let mut req = client.get(url);
    for (k, v) in headers {
        req = req.header(k, v);
    }
    req = apply_runtime_download_headers(url, req);
    let range = if unknown_total {
        format!("bytes={from}-")
    } else {
        format!("bytes={from}-{end}")
    };
    req = req.header("Range", range);
    let response = match req.send().await {
        Ok(response) => response,
        Err(_) => return (Err(()), false),
    };
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_lowercase();
    if content_type.contains("text/html") {
        // 防盗链/广告回退页：直接判失败
        return (Ok(ChunkOutcome::Failed), false);
    }
    let status = response.status().as_u16();
    if status == 200 {
        return (Ok(ChunkOutcome::RangeIgnored), false);
    }
    if status != 206 {
        return (Ok(ChunkOutcome::Failed), false);
    }
    let requested_end = if unknown_total { None } else { Some(end) };
    let content_range = response
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    if !content_range_matches(content_range.as_deref(), from, requested_end) {
        return (Ok(ChunkOutcome::Failed), false);
    }
    // 写入分片，严格截断到预期区间。
    // ★ 写盘缓冲：高并发分片下小包直接 write 会产生海量 syscall；缓冲大小取
    //   调优值并钳制在 64KB–1MB。所有提前返回路径（抢占/取消/错误）都必须先
    //   flush——断点续传以磁盘真实长度为准，缓冲里未落盘的字节绝不能丢。
    let mut file = match std::fs::OpenOptions::new().create(true).write(true).open(part_file) {
        Ok(file) => std::io::BufWriter::with_capacity(buffer_size.clamp(64 * 1024, 1024 * 1024), file),
        Err(_) => return (Err(()), false),
    };
    if file.seek(SeekFrom::Start(existing as u64)).is_err() {
        return (Err(()), false);
    }
    let mut response = response;
    let mut written: i64 = 0;
    let expected = if unknown_total { -1 } else { end - from + 1 };
    loop {
        if progress.cancelled() {
            let _ = file.flush();
            return (Err(()), false);
        }
        let chunk = match diag {
            Some(d) => {
                tokio::select! {
                    received = response.chunk() => received,
                    _ = d.notify.notified() => {
                        // 抢占/手动重连：立即断开，已写字节保留（先落盘缓冲）
                        let _ = file.flush();
                        return (Err(()), true);
                    }
                }
            }
            None => response.chunk().await,
        };
        let chunk = match chunk {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(_) => {
                // 读错误：抢占导致的连接掐断按「换连接」处理
                let preempted = diag.is_some_and(|d| d.preempt.load(Ordering::SeqCst));
                let _ = file.flush();
                return (Err(()), preempted);
            }
        };
        let allow = if expected < 0 {
            chunk.len() as i64
        } else {
            (chunk.len() as i64).min(expected - written)
        };
        if allow <= 0 {
            break;
        }
        // 写盘（阻塞极短；本地顺序写，经缓冲合并 syscall）
        if file.write_all(&chunk[..allow as usize]).is_err() {
            return (Err(()), false);
        }
        if let Some(d) = digest.as_deref_mut() {
            d.update(&chunk[..allow as usize]);
        }
        written += allow;
        if let Some(d) = diag {
            // 纯统计位：无同步语义，Relaxed 即可（热路径每 chunk 一次原子）
            d.bytes.fetch_add(allow, Ordering::Relaxed);
        }
        if progress.on_bytes(allow).await.is_err() {
            let _ = file.flush();
            return (Err(()), false);
        }
        // 慢连接抢占：读到检查点即停（配合 notify 已即时生效）
        if diag.is_some_and(|d| d.preempt.load(Ordering::SeqCst)) {
            let _ = file.flush();
            return (Err(()), true);
        }
        if expected >= 0 && written >= expected {
            break;
        }
    }
    if file.flush().is_err() {
        return (Err(()), false);
    }
    if diag.is_some_and(|d| d.preempt.load(Ordering::SeqCst)) {
        return (Err(()), true);
    }
    if !unknown_total && written != expected {
        return (Ok(ChunkOutcome::Failed), false);
    }
    (Ok(ChunkOutcome::Ok), false)
}

/// 单流整文件下载（服务器忽略 Range / 流式未知大小回退）：从 0 写满或到 EOF。
async fn download_full(
    url: &str,
    part_file: &Path,
    headers: &HashMap<String, String>,
    total: i64,
    progress: &ProgressHub,
) -> Result<bool, Cancelled> {
    // 完整 GET 的响应从字节 0 开始，必须丢弃任何旧前缀
    if part_file.exists() {
        let _ = std::fs::remove_file(part_file);
    }
    let client = crate::http::download_client().await;
    let mut req = client.get(url);
    for (k, v) in headers {
        req = req.header(k, v);
    }
    req = apply_runtime_download_headers(url, req);
    let response = match req.send().await {
        Ok(response) => response,
        Err(_) => return Ok(false),
    };
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_lowercase();
    if content_type.contains("text/html") {
        return Err(Cancelled { message: Some("下载失败：链接已失效或需要 Referer（返回 HTML 页）".to_string()) });
    }
    if !response.status().is_success() {
        return Err(Cancelled { message: Some(format!("下载失败 HTTP {}", response.status().as_u16())) });
    }
    // ★ 写盘缓冲（单流同样吃小包 syscall 放大；取消/错误路径先 flush 保字节）
    let mut file = match std::fs::File::create(part_file) {
        Ok(file) => std::io::BufWriter::with_capacity(256 * 1024, file),
        Err(_) => return Ok(false),
    };
    let expected = if total > 0 { total } else { -1 };
    let mut response = response;
    let mut written: i64 = 0;
    loop {
        if progress.cancelled() {
            let _ = file.flush();
            return Err(Cancelled::default());
        }
        let chunk = match response.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(_) => {
                let _ = file.flush();
                return Ok(false);
            }
        };
        let allow = if expected < 0 {
            chunk.len() as i64
        } else {
            (chunk.len() as i64).min(expected - written)
        };
        if allow <= 0 {
            break;
        }
        if file.write_all(&chunk[..allow as usize]).is_err() {
            return Ok(false);
        }
        written += allow;
        if let Err(cancelled) = progress.on_bytes(allow).await {
            // ★ 用户暂停/取消：传播 Cancelled（误当 Ok(false) 会把「暂停」记成「失败」）
            let _ = file.flush();
            return Err(cancelled);
        }
        if expected >= 0 && written >= expected {
            break;
        }
    }
    if file.flush().is_err() {
        return Ok(false);
    }
    // 已知总大小：落盘必须恰好达到 total，否则视为失败（防空洞/截断损坏）
    if total > 0 && written < total {
        return Ok(false);
    }
    Ok(true)
}

/// 把一个分片直接写到已打开目标文件的对应偏移（多线程直写 / DASH 分轨用）。
#[allow(clippy::too_many_arguments)]
async fn download_range_to_channel(
    url: &str,
    start: i64,
    end: i64,
    target: &Path,
    open_offset: i64,
    headers: &HashMap<String, String>,
    diag: Option<&Arc<InflightChunk>>,
    digest: &mut Option<Sha256>,
    progress: &ProgressHub,
    buffer_size: usize,
) -> Result<ChunkOutcome, Cancelled> {
    let expected = end - start + 1;
    if expected <= 0 {
        return Ok(ChunkOutcome::Ok);
    }
    let attempts = CHUNK_RETRIES + RANGE_RETRIES;
    let mut written: i64 = 0;
    let mut attempt = 0usize;
    // ★ 直写路径的调用方传 None 进来：这里必须初始化摘要，否则 .done 清单恒空、
    //   断点续传校验与提交前逐片重读全部失效（download_chunk 有同样逻辑）
    if digest.is_none() {
        *digest = Some(Sha256::new());
    }
    loop {
        if progress.cancelled() {
            return Err(Cancelled::default());
        }
        if written >= expected {
            return Ok(ChunkOutcome::Ok);
        }
        let from = start + written;
        let (outcome, preempted) = channel_attempt(
            url,
            from,
            end,
            target,
            open_offset + written,
            headers,
            diag,
            digest.as_mut(),
            progress,
            buffer_size,
            &mut written,
        )
        .await;
        match outcome {
            Ok(ChunkOutcome::Ok) => {
                return Ok(if written >= expected { ChunkOutcome::Ok } else { ChunkOutcome::Failed });
            }
            Ok(ChunkOutcome::Failed) => return Ok(ChunkOutcome::Failed),
            Ok(ChunkOutcome::RangeIgnored) => return Ok(ChunkOutcome::RangeIgnored),
            Err(()) => {
                // 同 download_chunk：抢占先清标志、不占失败名额（防无限重连死循环）
                if let Some(d) = diag {
                    d.preempt.store(false, Ordering::SeqCst);
                }
                if !preempted {
                    attempt += 1;
                    if attempt >= attempts {
                        return Ok(ChunkOutcome::Failed);
                    }
                    tokio::time::sleep(Duration::from_millis((500 * attempt as u64).min(3000))).await;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn channel_attempt(
    url: &str,
    from: i64,
    end: i64,
    target: &Path,
    write_position: i64,
    headers: &HashMap<String, String>,
    diag: Option<&Arc<InflightChunk>>,
    mut digest: Option<&mut Sha256>,
    progress: &ProgressHub,
    buffer_size: usize,
    written: &mut i64,
) -> ChunkAttemptResult {
    let client = crate::http::download_client().await;
    let mut req = client.get(url);
    for (k, v) in headers {
        req = req.header(k, v);
    }
    req = apply_runtime_download_headers(url, req);
    req = req.header("Range", format!("bytes={from}-{end}"));
    let response = match req.send().await {
        Ok(response) => response,
        Err(_) => return (Err(()), false),
    };
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_lowercase();
    if content_type.contains("text/html") {
        return (Ok(ChunkOutcome::Failed), false);
    }
    let status = response.status().as_u16();
    if status == 200 {
        return (Ok(ChunkOutcome::RangeIgnored), false);
    }
    if status != 206 {
        return (Ok(ChunkOutcome::Failed), false);
    }
    let content_range = response
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    if !content_range_matches(content_range.as_deref(), from, Some(end)) {
        return (Ok(ChunkOutcome::Failed), false);
    }
    // 每个 worker 各自持有一个文件句柄（同一路径），按偏移写；缓冲写盘（全 return 先 flush）
    let mut file = match std::fs::OpenOptions::new().write(true).create(true).open(target) {
        Ok(file) => std::io::BufWriter::with_capacity(buffer_size.clamp(64 * 1024, 1024 * 1024), file),
        Err(_) => return (Err(()), false),
    };
    if file.seek(SeekFrom::Start(write_position as u64)).is_err() {
        return (Err(()), false);
    }
    let mut response = response;
    let expected = end - from + 1;
    let mut local_written: i64 = 0;
    loop {
        if progress.cancelled() {
            let _ = file.flush();
            return (Err(()), false);
        }
        let chunk = match diag {
            Some(d) => {
                tokio::select! {
                    received = response.chunk() => received,
                    _ = d.notify.notified() => {
                        let _ = file.flush();
                        return (Err(()), true);
                    }
                }
            }
            None => response.chunk().await,
        };
        let chunk = match chunk {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(_) => {
                let preempted = diag.is_some_and(|d| d.preempt.load(Ordering::SeqCst));
                let _ = file.flush();
                return (Err(()), preempted);
            }
        };
        let allow = (chunk.len() as i64).min(expected - local_written);
        if allow <= 0 {
            break;
        }
        if file.write_all(&chunk[..allow as usize]).is_err() {
            return (Err(()), false);
        }
        if let Some(d) = digest.as_deref_mut() {
            d.update(&chunk[..allow as usize]);
        }
        local_written += allow;
        *written += allow;
        if let Some(d) = diag {
            // 纯统计位（热路径）：Relaxed
            d.bytes.fetch_add(allow, Ordering::Relaxed);
        }
        if progress.on_bytes(allow).await.is_err() {
            let _ = file.flush();
            return (Err(()), false);
        }
        if diag.is_some_and(|d| d.preempt.load(Ordering::SeqCst)) {
            let _ = file.flush();
            return (Err(()), true);
        }
        if local_written >= expected {
            break;
        }
    }
    if file.flush().is_err() {
        return (Err(()), false);
    }
    if diag.is_some_and(|d| d.preempt.load(Ordering::SeqCst)) {
        return (Err(()), true);
    }
    if local_written != expected {
        return (Ok(ChunkOutcome::Failed), false);
    }
    (Ok(ChunkOutcome::Ok), false)
}

// ---------------------------------------------------------------------------
// 弹性区动态分片分配器（IDM 式）
// ---------------------------------------------------------------------------

/// 弹性区动态分片分配器：按字节顺序发块、块大小随实时速度自适应 + 尾部收缩。
struct ElasticAllocator {
    inner: Mutex<ElasticState>,
    total: i64,
    workers: i32,
    chunk_size: i64,
}

struct ElasticState {
    next_start: i64,
    completed: Vec<(i64, i64)>,
    completed_index: usize,
}

impl ElasticAllocator {
    fn new(total: i64, elastic_start: i64, workers: i32, chunk_size: i64, completed_ranges: Vec<(i64, i64)>) -> Self {
        let mut completed = completed_ranges;
        completed.sort_by_key(|r| r.0);
        Self {
            inner: Mutex::new(ElasticState { next_start: elastic_start, completed, completed_index: 0 }),
            total,
            workers,
            chunk_size,
        }
    }

    /// 领取下一个弹性块（跳过已完成区间；块大小随速度与剩余量动态收缩）。
    fn take(&self, recent_bps: i64) -> Option<(i64, i64)> {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // 完整块可能乱序完成；跨过所有已完成区间
        while state.completed_index < state.completed.len() {
            let (start, end) = state.completed[state.completed_index];
            if start > state.next_start {
                break;
            }
            state.next_start = state.next_start.max(end + 1);
            state.completed_index += 1;
        }
        if state.next_start >= self.total {
            return None;
        }
        let gap_end = state.completed.get(state.completed_index).map(|r| r.0).unwrap_or(self.total);
        let remaining = gap_end - state.next_start;
        let base = self.base_block_size(recent_bps);
        let w = self.workers.max(1) as i64;
        let block = if remaining <= w * base {
            (remaining / w).clamp(MIN_TAIL_BLOCK, base)
        } else {
            base
        };
        let s = state.next_start;
        let e = (s + block - 1).min(gap_end - 1);
        state.next_start = e + 1;
        Some((s, e))
    }

    /// 速度自适应块大小：块 ≈ 单 worker 下载 TARGET_SECONDS 秒的量。
    fn base_block_size(&self, recent_bps: i64) -> i64 {
        let w = self.workers.max(1) as i64;
        let per_worker = (recent_bps / w).max(0);
        if per_worker <= 0 {
            return self.chunk_size.clamp(MIN_ELASTIC_BLOCK, MAX_ELASTIC_BLOCK);
        }
        (per_worker * TARGET_SECONDS).clamp(MIN_ELASTIC_BLOCK, MAX_ELASTIC_BLOCK)
    }
}

/// 常态块下限（256KB）。
const MIN_ELASTIC_BLOCK: i64 = 256 * 1024;
/// 常态块上限（4MB）。
const MAX_ELASTIC_BLOCK: i64 = 4 * 1024 * 1024;
/// 尾部收缩下限（64KB）。
const MIN_TAIL_BLOCK: i64 = 64 * 1024;
/// 自适应支点：每块 ≈ 单 worker 下载此秒数。
const TARGET_SECONDS: i64 = 5;

// ---------------------------------------------------------------------------
// 速度采样器 / 全局限速器
// ---------------------------------------------------------------------------

/// 速度采样器：近 5 秒滑动窗口的平均速度；250ms 发射一次。
struct SpeedRecorder {
    samples: std::collections::VecDeque<(i64 /*time_ms*/, i64 /*total_bytes*/)>,
    last_emit: i64,
}

impl SpeedRecorder {
    fn new() -> Self {
        Self { samples: std::collections::VecDeque::new(), last_emit: 0 }
    }

    fn on_bytes(&mut self, total: i64) -> Option<i64> {
        const WINDOW_MS: i64 = 5000;
        let now = now_millis();
        self.samples.push_back((now, total));
        while self.samples.len() > 2 && now - self.samples.front()?.0 > WINDOW_MS {
            self.samples.pop_front();
        }
        if now - self.last_emit < 250 {
            return None;
        }
        let first = *self.samples.front()?;
        let elapsed = now - first.0;
        let speed = if elapsed > 0 { ((total - first.1) * 1000 / elapsed).max(0) } else { 0 };
        self.last_emit = now;
        Some(speed)
    }
}

/// 全局限速器（令牌桶）：所有任务合计不超过设置的字节/秒；0 = 不限速。
struct SpeedLimiter {
    state: Mutex<(f64, Instant)>,
}

impl Default for SpeedLimiter {
    fn default() -> Self {
        Self { state: Mutex::new((0.0, Instant::now())) }
    }
}

/// 全局限速值缓存（apply_tuning 更新；-1 = 尚未读设置）。
/// 热路径（每个 HTTP chunk 都要过限速）绝不能每次 new SettingsRepository（多层锁 + parse）。
static SPEED_LIMIT_BPS: AtomicI64 = AtomicI64::new(-1);

impl SpeedLimiter {
    async fn await_allow(&self, bytes: i64) {
        let mut limit = SPEED_LIMIT_BPS.load(Ordering::Relaxed);
        if limit < 0 {
            // 首次调用（apply_tuning 未跑过，如单测直连引擎）：读一次设置并缓存
            limit = crate::settings::SettingsRepository::new().download_speed_limit().max(0);
            SPEED_LIMIT_BPS.store(limit, Ordering::Relaxed);
        }
        if limit <= 0 {
            return;
        }
        loop {
            let wait_ms = {
                let Ok(mut guard) = self.state.lock() else { return };
                let now = Instant::now();
                let elapsed = now.duration_since(guard.1).as_secs_f64();
                guard.1 = now;
                guard.0 = (guard.0 + elapsed * limit as f64).min(limit as f64);
                if bytes as f64 <= guard.0 {
                    guard.0 -= bytes as f64;
                    return;
                }
                (((bytes as f64 - guard.0) * 1000.0 / limit as f64) as u64).clamp(1, 200)
            };
            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        }
    }
}

// ---------------------------------------------------------------------------
// 引擎状态
// ---------------------------------------------------------------------------

/// 任务被取消（暂停/删除）—— 不算失败，不写 FAILED。
#[derive(Default)]
struct Cancelled {
    message: Option<String>,
}

/// 任务运行中的共享枢纽：取消旗、进度聚合、限流、统计。
struct ProgressHub {
    task_id: i64,
    cancel: Arc<AtomicBool>,
    engine: Arc<EngineInner>,
    downloaded: AtomicI64,
    total: AtomicI64,
    workers: AtomicI32,
    last_persist_at: AtomicI64,
    speed_recorder: Mutex<SpeedRecorder>,
    recent_speed_bps: AtomicI64,
    report_scale: (i64, i64), // (num, den)：进度上报缩放（DASH/MotionPhoto 0~90% 用 9/10）
}

impl ProgressHub {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// 每收到一段字节：限速 → 聚合计数 → 速度/剩余时间统计 → 节流落盘。
    async fn on_bytes(&self, n: i64) -> Result<(), Cancelled> {
        self.engine.speed_limiter.await_allow(n).await;
        // 统计位（进度显示）：Relaxed 足够；取消旗保持 SeqCst
        let total = self.total.load(Ordering::Relaxed);
        let raw = self.downloaded.fetch_add(n, Ordering::Relaxed) + n;
        let new = if total > 0 { raw.min(total) } else { raw };
        if self.cancelled() {
            return Err(Cancelled::default());
        }
        if let Ok(mut recorder) = self.speed_recorder.lock() {
            if let Some(speed) = recorder.on_bytes(new) {
                self.recent_speed_bps.store(speed, Ordering::Relaxed);
                let remain = if speed > 0 && total > new { (total - new) * 1000 / speed } else { -1 };
                self.engine.set_stats(
                    self.task_id,
                    TaskStats {
                        speed,
                        remain_millis: remain,
                        chunk_count: self.workers.load(Ordering::Relaxed),
                        merge_percent: -1,
                    },
                );
            }
        }
        self.persist_progress_if_due(new, total, false);
        Ok(())
    }

    /// 进度落盘节流：每 500ms 最多写一次 DB；完成时强制写。
    fn persist_progress_if_due(&self, new: i64, total: i64, force: bool) {
        let now = now_millis();
        let last = self.last_persist_at.load(Ordering::SeqCst);
        if force || (total > 0 && new >= total) || now - last >= PROGRESS_PERSIST_INTERVAL_MS {
            if self
                .last_persist_at
                .compare_exchange(last, now, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                let db = crate::db::global();
                let _ = db.task_update_progress(
                    self.task_id,
                    DownloadTaskEntity::STATUS_DOWNLOADING,
                    self.reported(new),
                    total,
                );
            }
        }
    }

    /// 上报进度缩放（DASH/MotionPhoto：下载阶段只占 0~90%）。
    fn reported(&self, done: i64) -> i64 {
        let total = self.total.load(Ordering::SeqCst);
        if total > 0 {
            done.min(total) * self.report_scale.0 / self.report_scale.1
        } else {
            done
        }
    }
}

struct TaskJob {
    handle: tokio::task::JoinHandle<()>,
    cancel: Arc<AtomicBool>,
}

struct EngineInner {
    force_cache: Mutex<std::collections::HashSet<i64>>,
    /// 已进入终态提交（COMPLETED 落库）的任务集合：与 `pause()` 互斥，彻底消除 #320 窄窗 TOCTOU。
    finalized: Mutex<std::collections::HashSet<i64>>,
    jobs: Mutex<HashMap<i64, TaskJob>>,
    stats: Mutex<HashMap<i64, TaskStats>>,
    chunk_maps: Mutex<HashMap<i64, Arc<Mutex<HashMap<String, Arc<InflightChunk>>>>>>,
    callbacks: Mutex<HashMap<i64, OnComplete>>,
    alt_sources: Mutex<HashMap<i64, Vec<(String, HashMap<String, String>)>>>,
    start_times: Mutex<HashMap<i64, i64>>,
    active_downloads: AtomicI32,
    inflight_used: AtomicI32,
    speed_limiter: SpeedLimiter,
}

/// 实验性直写回退缓存模式的任务集合（服务器不支持 Range 时整任务改走缓存分片）。
fn add_force_cache(task_id: i64) {
    if let Ok(mut guard) = engine().force_cache.lock() {
        guard.insert(task_id);
    }
}

fn engine() -> &'static Arc<EngineInner> {
    static ENGINE: OnceLock<Arc<EngineInner>> = OnceLock::new();
    ENGINE.get_or_init(|| {
        Arc::new(EngineInner {
            force_cache: Mutex::new(std::collections::HashSet::new()),
            finalized: Mutex::new(std::collections::HashSet::new()),
            jobs: Mutex::new(HashMap::new()),
            stats: Mutex::new(HashMap::new()),
            chunk_maps: Mutex::new(HashMap::new()),
            callbacks: Mutex::new(HashMap::new()),
            alt_sources: Mutex::new(HashMap::new()),
            start_times: Mutex::new(HashMap::new()),
            active_downloads: AtomicI32::new(0),
            inflight_used: AtomicI32::new(0),
            speed_limiter: SpeedLimiter::default(),
        })
    })
}

impl EngineInner {
    fn set_stats(&self, task_id: i64, stats: TaskStats) {
        if let Ok(mut guard) = self.stats.lock() {
            guard.insert(task_id, stats);
        }
    }

    fn remove_stats(&self, task_id: i64) {
        if let Ok(mut guard) = self.stats.lock() {
            guard.remove(&task_id);
        }
    }

    /// 等待并发许可：当前下载任务数 >= 上限时轮询等待（暂停/取消可退出等待）。
    async fn await_concurrency_slot(&self, cancel: &AtomicBool) -> bool {
        let max = crate::settings::SettingsRepository::new().max_concurrent_downloads().max(1);
        while self.active_downloads.load(Ordering::SeqCst) >= max {
            if cancel.load(Ordering::SeqCst) {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        true
    }

    /// 占一个并发槽（Drop 时释放 —— 任务被 abort 也不会泄漏计数）。
    fn acquire_slot(self: &Arc<Self>) -> ActiveSlotGuard {
        self.active_downloads.fetch_add(1, Ordering::SeqCst);
        ActiveSlotGuard { engine: self.clone() }
    }
}

/// 并发槽守卫：Drop 释放（含 abort 路径）。
struct ActiveSlotGuard {
    engine: Arc<EngineInner>,
}

impl Drop for ActiveSlotGuard {
    fn drop(&mut self) {
        self.engine.active_downloads.fetch_sub(1, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------------------
// 引擎侧入口（冻结签名）
// ---------------------------------------------------------------------------

/// 入队一个下载任务，返回任务 id。立即返回（实际下载在后台推进）。
pub async fn enqueue(args: EnqueueArgs) -> crate::ApiResult<i64> {
    // 文件名兜底：空白时从 URL 推导
    let safe_name = if args.file_name.trim().is_empty() {
        let from_url = args
            .url
            .rsplit('/')
            .next()
            .unwrap_or("")
            .split(['?', '#'])
            .next()
            .unwrap_or("")
            .to_string();
        if from_url.is_empty() {
            format!("download_{}", chrono::Utc::now().timestamp_millis())
        } else {
            from_url
        }
    } else {
        args.file_name.clone()
    };
    let entity = DownloadTaskEntity {
        url: args.url.clone(),
        file_name: safe_name.clone(),
        // ★ 已知大小必须落库（download_list 的 total、进度分母都靠它），未知传 0 由下载器探测
        total_size: args.size.max(0),
        // ★ 平台标签必须落库：迅雷 8 线程安全上限、按平台线程设置、调试页平台列都依赖它
        platform: args.platform.trim().to_string(),
        downloaded_size: 0,
        status: DownloadTaskEntity::STATUS_PENDING,
        request_headers_json: encode_headers(&args.headers, "download.requestHeaders"),
        alt_sources_json: encode_alt_sources(&args.alt_sources),
        save_dir: args.save_dir.trim().to_string(),
        merge_audio_url: args.merge_audio_url.trim().to_string(),
        merge_audio_headers_json: if args.merge_audio_headers.is_empty() {
            String::new()
        } else {
            encode_headers(&args.merge_audio_headers, "download.mergeAudioHeaders")
        },
        motion_url: args.motion_url.trim().to_string(),
        create_time: chrono::Utc::now().timestamp_millis(),
        ..Default::default()
    };
    let db = crate::db::global();
    let id = db.task_insert(&entity)?;
    debug_log::log(
        id,
        "入队",
        &format!(
            "平台={} 文件名={} 大小={} 直链=<redacted>",
            if args.platform.is_empty() { "-" } else { &args.platform },
            safe_name,
            if args.size > 0 { args.size.to_string() } else { "未知".to_string() }
        ),
    );
    if !args.alt_sources.is_empty() {
        if let Ok(mut guard) = engine().alt_sources.lock() {
            guard.insert(id, args.alt_sources.clone());
        }
    }
    if let Some(callback) = args.on_complete {
        if let Ok(mut guard) = engine().callbacks.lock() {
            guard.insert(id, callback);
        }
    }
    start(id).await;
    Ok(id)
}

/// 暂停任务（真实结果语义，绝不把 COMPLETED 翻成 PAUSED）。
pub async fn pause(task_id: i64) -> PauseResult {
    debug_log::log(task_id, "暂停", "用户暂停，分片文件保留");
    let Some(task) = crate::db::global().task_get(task_id).ok().flatten() else {
        return PauseResult::NotFound;
    };
    match task.status {
        DownloadTaskEntity::STATUS_COMPLETED => {
            debug_log::log(task_id, "暂停被忽略", "任务已完成，保持完成态");
            return PauseResult::AlreadyCompleted;
        }
        DownloadTaskEntity::STATUS_PAUSED | DownloadTaskEntity::STATUS_FAILED => {
            return PauseResult::AlreadyIdle;
        }
        _ => {}
    }
    let job = engine().jobs.lock().ok().and_then(|mut g| g.remove(&task_id));
    engine().remove_stats(task_id);
    if let Some(job) = job {
        job.cancel.store(true, Ordering::SeqCst);
        // 掐断所有在飞连接（挂住的 read 立即停）
        preempt_all_chunks(task_id);
        job.handle.abort();
        let _ = job.handle.await;
    }
    // ★ 回写前再校验一次状态机（快速 pause→resume 的竞态）：新任务已接管则不动
    if engine()
        .jobs
        .lock()
        .map(|g| g.contains_key(&task_id))
        .unwrap_or(false)
    {
        return PauseResult::Paused;
    }
    // 先在锁外算磁盘已收字节数，再持 finalized 短锁与 finalize_completed_download 互斥（P2-2 / #320）
    let real = chunk_dir_size(&chunk_dir_of(task_id));
    {
        let _finalized = engine().finalized.lock().unwrap_or_else(|e| e.into_inner());
        if _finalized.contains(&task_id) {
            debug_log::log(task_id, "暂停被忽略", "任务已完成，保持完成态");
            return PauseResult::AlreadyCompleted;
        }
        let db = crate::db::global();
        let Some(task) = db.task_get(task_id).ok().flatten() else {
            return PauseResult::Paused;
        };
        if task.status == DownloadTaskEntity::STATUS_COMPLETED {
            debug_log::log(task_id, "暂停被忽略", "任务已完成，保持完成态");
            return PauseResult::AlreadyCompleted;
        }
        if task.status != DownloadTaskEntity::STATUS_DOWNLOADING
            && task.status != DownloadTaskEntity::STATUS_PENDING
        {
            return PauseResult::Paused;
        }
        // 以磁盘 part/seg 真实大小为准回写进度（暂停瞬间最后一次 on_bytes 可能被取消丢弃）
        if real > task.downloaded_size {
            let _ = db.task_update_progress(task_id, DownloadTaskEntity::STATUS_PAUSED, real, task.total_size);
        } else {
            let _ = db.task_update_status(task_id, DownloadTaskEntity::STATUS_PAUSED);
        }
    }
    debug_log::log(task_id, "已暂停", &format!("磁盘已收 {real} 字节"));
    PauseResult::Paused
}

/// 启动/继续/重试任务（断点续传；已完成拒绝重跑）。
pub async fn start(task_id: i64) -> ResumeResult {
    // ★ 状态机守卫：已完成任务拒绝「继续」（旧实现会把成品整个重下一遍）
    let Some(task) = crate::db::global().task_get(task_id).ok().flatten() else {
        debug_log::log(task_id, "继续被忽略", "任务不存在");
        return ResumeResult::NotFound;
    };
    if task.status == DownloadTaskEntity::STATUS_COMPLETED {
        debug_log::log(task_id, "继续被忽略", "任务已完成，无需继续");
        return ResumeResult::AlreadyCompleted;
    }
    if let Ok(mut finalized) = engine().finalized.lock() {
        finalized.remove(&task_id);
    }
    {
        let Ok(mut jobs) = engine().jobs.lock() else { return ResumeResult::Started };
        if let Some(existing) = jobs.get(&task_id) {
            if !existing.handle.is_finished() {
                return ResumeResult::AlreadyRunning;
            }
            // 旧协程已结束但尚未清理（暂停后立即恢复的残留）：移除旧引用继续注册
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let spawn_cancel = cancel.clone();
        let handle = crate::client::spawn_core(run_task_with_retry(task_id, spawn_cancel));
        jobs.insert(task_id, TaskJob { handle, cancel });
    }
    ResumeResult::Started
}

/// 删除任务（delete_local = 同时删除本地文件与分片）。
pub async fn remove(task_id: i64, delete_local: bool) {
    debug_log::log(task_id, "删除", &format!("deleteLocal={delete_local}"));
    debug_log::drop(task_id);
    let job = engine().jobs.lock().ok().and_then(|mut g| g.remove(&task_id));
    if let Some(job) = job {
        job.cancel.store(true, Ordering::SeqCst);
        preempt_all_chunks(task_id);
        job.handle.abort();
        let _ = job.handle.await;
    }
    engine().remove_stats(task_id);
    let task = crate::db::global().task_get(task_id).ok().flatten();
    // 删除任务同样触发清理回调（用户放弃下载时云盘里已转存的临时文件也应一并清理）
    let cleanup = engine().callbacks.lock().ok().and_then(|mut g| g.remove(&task_id));
    if let Ok(mut guard) = engine().alt_sources.lock() {
        guard.remove(&task_id);
    }
    if let Ok(mut guard) = engine().chunk_maps.lock() {
        guard.remove(&task_id);
    }
    if let Ok(mut guard) = engine().start_times.lock() {
        guard.remove(&task_id);
    }
    if let Ok(mut guard) = engine().finalized.lock() {
        guard.remove(&task_id);
    }
    if delete_local
        && let Some(task) = &task
        && !task.save_path.is_empty()
    {
        let path = PathBuf::from(&task.save_path);
        if path.is_dir() {
            let _ = std::fs::remove_dir_all(&path);
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
    if let Some(task) = &task {
        delete_direct_part(Some(&task.direct_part));
    }
    let _ = crate::db::global().task_delete(task_id);
    let _ = std::fs::remove_dir_all(chunk_dir_of(task_id));
    if let Some(callback) = cleanup {
        callback();
    }
}

/// 重新下载 = 用原直链新建任务；false = 直链已失效（Range 探测失败）或任务不存在。
pub async fn redownload(task_id: i64) -> bool {
    let Some(task) = crate::db::global().task_get(task_id).ok().flatten() else {
        return false;
    };
    let headers = decode_headers(&task.request_headers_json, "download.requestHeaders");
    let valid = get_total_size(&task.url, &headers).await.is_some();
    if !valid {
        return false;
    }
    // 「重新下载」语义是重头下：旧任务的分片不会再被新任务复用
    let freed = dir_size(&chunk_dir_of(task_id));
    if freed > 0 {
        debug_log::log(task_id, "清理旧分片", &format!("重新下载前释放 {freed} 字节"));
    }
    let _ = std::fs::remove_dir_all(chunk_dir_of(task_id));
    delete_direct_part(Some(&task.direct_part));
    if !task.direct_part.is_empty() {
        let _ = crate::db::global().task_update_direct(task_id, "", 0);
    }
    let audio_headers = decode_headers(&task.merge_audio_headers_json, "download.mergeAudioHeaders");
    let enqueue_result = enqueue(EnqueueArgs {
        url: task.url,
        file_name: task.file_name,
        headers,
        size: task.total_size,
        platform: task.platform,
        save_dir: task.save_dir,
        merge_audio_url: task.merge_audio_url,
        merge_audio_headers: audio_headers,
        motion_url: task.motion_url,
        ..Default::default()
    })
    .await;
    enqueue_result.is_ok()
}

/// 实时统计快照（taskId → 速度/剩余/线程数/合并进度）。
pub fn stats_snapshot() -> HashMap<i64, TaskStats> {
    engine().stats.lock().map(|g| g.clone()).unwrap_or_default()
}

/// 某任务在飞分片的调试快照。
pub fn chunk_debug_snapshot(task_id: i64) -> Vec<ChunkDebug> {
    let map = engine().chunk_maps.lock().ok().and_then(|g| g.get(&task_id).cloned());
    let Some(map) = map else {
        return Vec::new();
    };
    let guard = map.lock().ok();
    let Some(guard) = guard else {
        return Vec::new();
    };
    let now = now_millis();
    let mut out: Vec<ChunkDebug> = guard
        .iter()
        .map(|(key, d)| {
            let watch = d.watch.lock().map(|w| (w.last_bps, w.preempt_count)).unwrap_or((0, 0));
            let (started_at, last_activity) = d
                .watch
                .lock()
                .map(|w| (w.started_at_ms, w.last_activity_ms))
                .unwrap_or((now, now));
            ChunkDebug {
                key: key.clone(),
                start: d.start,
                size: d.size,
                worker: d.worker,
                received: d.bytes.load(Ordering::SeqCst),
                bps: watch.0,
                elapsed_ms: now - started_at,
                idle_ms: now - last_activity,
                preempt_count: watch.1,
                preempting: d.preempt.load(Ordering::SeqCst),
            }
        })
        .collect();
    out.sort_by_key(|c| c.start);
    out
}

/// 全局资源调试快照。
pub fn resource_debug_snapshot() -> Option<ResourceDebug> {
    let engine = engine();
    let active = engine.jobs.lock().map(|g| g.len()).unwrap_or(0) as i32;
    Some(ResourceDebug {
        inflight_cap: MAX_INFLIGHT_CHUNKS,
        inflight_used: engine.inflight_used.load(Ordering::SeqCst),
        active_tasks: active,
        heap_used: 0,
        heap_max: 0,
        pool_size: 0,
        pool_active: 0,
        pool_queue: 0,
    })
}

/// 手动强制重连某一路分片（调试页「强制重连」）；分片不在活跃集返回 false。
pub async fn force_preempt_chunk(task_id: i64, key: &str) -> bool {
    let map = engine().chunk_maps.lock().ok().and_then(|g| g.get(&task_id).cloned());
    let Some(map) = map else { return false };
    let guard = map.lock().ok();
    let Some(chunk) = guard.and_then(|g| g.get(key).cloned()) else {
        return false;
    };
    debug_log::log(
        task_id,
        "手动重连",
        &format!(
            "key={} 起点={} 已收={}/{} → 已掐断当前连接、换新连接从已收字节续传",
            key,
            chunk.start,
            chunk.bytes.load(Ordering::SeqCst),
            chunk.size
        ),
    );
    chunk.preempt.store(true, Ordering::SeqCst);
    chunk.notify.notify_waiters();
    true
}

/// 任务状态文案（对齐 DownloadTaskEntity.statusText）。
pub fn status_text(status: i32) -> &'static str {
    DownloadTaskEntity::status_text(status)
}

// ---------------------------------------------------------------------------
// 任务执行
// ---------------------------------------------------------------------------

/// 执行任务并支持失败自动重试（断点续传，part 文件保留）+ 并发许可获取/释放。
/// 任务协程退出守卫：正常结束 / 失败落定 / 被 abort（含暂停）都统一清理登记表。
/// jobs 只在「表里登记的还是本协程的 cancel」时移除 —— 快速 pause→resume 已注册新任务时
/// 不误删；start_times / force_cache 无归属歧义，直接清。
struct TaskExitGuard {
    task_id: i64,
    cancel: Arc<AtomicBool>,
}

impl Drop for TaskExitGuard {
    fn drop(&mut self) {
        let e = engine();
        let mine = e
            .jobs
            .lock()
            .map(|g| g.get(&self.task_id).is_some_and(|j| Arc::ptr_eq(&j.cancel, &self.cancel)))
            .unwrap_or(false);
        if mine
            && let Ok(mut g) = e.jobs.lock()
        {
            g.remove(&self.task_id);
        }
        if let Ok(mut g) = e.start_times.lock() {
            g.remove(&self.task_id);
        }
        if let Ok(mut g) = e.force_cache.lock() {
            g.remove(&self.task_id);
        }
    }
}

async fn run_task_with_retry(task_id: i64, cancel: Arc<AtomicBool>) {
    let _exit_guard = TaskExitGuard { task_id, cancel: cancel.clone() };
    let mut attempts = 0u32;
    let settings = crate::settings::SettingsRepository::new();
    let max_retries = settings.download_retry_count().clamp(0, 10) as u32;
    loop {
        if !engine().await_concurrency_slot(&cancel).await {
            return;
        }
        if cancel.load(Ordering::SeqCst) {
            return;
        }
        let _slot = engine().acquire_slot();
        let result = run_task(task_id, &cancel).await;
        match result {
            Ok(()) => return,
            Err(failure) => match failure {
                TaskFailure::Cancelled { message } => {
                    if let Some(message) = message {
                        // 直写/单流路径的「确定性失败」也走 Cancelled 通道落 FAILED
                        fail_task(task_id, &message);
                    }
                    engine().remove_stats(task_id);
                    return;
                }
                TaskFailure::Failed(message) => {
                    attempts += 1;
                    if !cancel.load(Ordering::SeqCst) && attempts <= max_retries {
                        debug_log::log(
                            task_id,
                            "自动重试",
                            &format!("失败，自动重试 {attempts}/{max_retries}：{message}"),
                        );
                        // 逐次递增延迟，避免失败风暴
                        tokio::time::sleep(Duration::from_millis(1200 * attempts as u64)).await;
                    } else {
                        fail_task(task_id, &message);
                        engine().remove_stats(task_id);
                        return;
                    }
                }
                TaskFailure::ChunkVerification(message) => {
                    // 校验失败的分片不可信：先清空分片目录并归零进度再重试，避免 100%→0%→100% 循环合并坏分片（#165）
                    debug_log::log(
                        task_id,
                        "校验失败重下",
                        &format!("丢弃分片目录重新下载：{message}"),
                    );
                    let _ = std::fs::remove_dir_all(chunk_dir_of(task_id));
                    let db = crate::db::global();
                    let cur_total = db.task_get(task_id).ok().flatten().map(|t| t.total_size).unwrap_or(0);
                    let _ = db.task_update_progress(task_id, DownloadTaskEntity::STATUS_DOWNLOADING, 0, cur_total);
                    attempts += 1;
                    if !cancel.load(Ordering::SeqCst) && attempts <= max_retries {
                        tokio::time::sleep(Duration::from_millis(1200 * attempts as u64)).await;
                    } else {
                        fail_task(task_id, &message);
                        engine().remove_stats(task_id);
                        return;
                    }
                }
                TaskFailure::DirectFallback(reason) => {
                    // 直写回退缓存分片：清直写标记后立即重跑（不消耗重试次数）
                    debug_log::log(task_id, "直写回退", &reason);
                    add_force_cache(task_id);
                    let _ = crate::db::global().task_update_direct(task_id, "", 0);
                    continue;
                }
            },
        }
    }
}

fn fail_task(task_id: i64, message: &str) {
    debug_log::log(task_id, "失败", message);
    let db = crate::db::global();
    let _ = db.task_update_status(task_id, DownloadTaskEntity::STATUS_FAILED);
    let _ = db.task_update_error(task_id, message);
    // 最终失败（非中途重试）同样触发清理回调：云盘临时转存目录不能因下载失败而永久残留
    let callback = engine().callbacks.lock().ok().and_then(|mut g| g.remove(&task_id));
    if let Some(callback) = callback {
        callback();
    }
}

enum TaskFailure {
    Cancelled { message: Option<String> },
    Failed(String),
    /// 分片摘要 / 合并大小校验失败：重试前必须丢弃分片目录重新下载（#165）。
    ChunkVerification(String),
    /// 实验性直写无法继续（服务器不支持 Range / 临时文件创建失败）：上层清直写状态后
    /// 立即按缓存分片重跑（不算一次失败重试，不消耗 retryCount）。
    DirectFallback(String),
}

fn cancelled() -> TaskFailure {
    TaskFailure::Cancelled { message: None }
}

/// Cancelled 里带 message 的是「确定性失败」（HTML 页 / HTTP 错误），落 FAILED。
fn map_cancelled(c: Cancelled) -> TaskFailure {
    match c.message {
        Some(message) => TaskFailure::Failed(message),
        None => cancelled(),
    }
}

/// 分片临时目录：download_tmp/<taskId>（context::download_tmp_dir 本身已含 download_tmp 段）。
fn chunk_dir_of(task_id: i64) -> PathBuf {
    crate::context::download_tmp_dir().join(task_id.to_string())
}

fn chunk_dir_size(dir: &Path) -> i64 {
    dir_size(dir)
}

fn dir_size(dir: &Path) -> i64 {
    let mut total = 0i64;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                total += entry.metadata().map(|m| m.len() as i64).unwrap_or(0);
            }
        }
    }
    total
}

/// 弹性块文件名 `seg_{start}_{end}.part` → 字节区间。
fn parse_seg_range(path: &Path) -> Option<(i64, i64)> {
    let name = path.file_name()?.to_string_lossy();
    let body = name.strip_prefix("seg_")?.strip_suffix(".part")?;
    let (s, e) = body.split_once('_')?;
    Some((s.parse().ok()?, e.parse().ok()?))
}

/// 分片数规划：分片数 = 线程数 × 8（任务池模型），256KB 单片下限、512 封顶。
fn chunk_count_for(total: i64, threads: i32) -> i32 {
    if total <= 0 {
        return 1;
    }
    let min_chunk_bytes = 256 * 1024i64;
    let by_size: i64 = if total < 5 * 1024 * 1024 {
        1
    } else if total < 50 * 1024 * 1024 {
        8
    } else if total < 500 * 1024 * 1024 {
        32
    } else {
        64
    };
    let want = by_size.max(threads as i64 * 8);
    (want.min(total / min_chunk_bytes).max(1)).min(512) as i32
}

/// 主任务体（runTask）：动图 / DASH / HLS / 直写 / 分片五条路径分流。
async fn run_task(task_id: i64, cancel: &Arc<AtomicBool>) -> Result<(), TaskFailure> {
    if cancel.load(Ordering::SeqCst) {
        return Ok(());
    }
    let Some(mut task) = crate::db::global().task_get(task_id).ok().flatten() else {
        return Ok(());
    };
    let db = crate::db::global();
    let _ = db.task_update_status(task_id, DownloadTaskEntity::STATUS_DOWNLOADING);
    if let Ok(mut guard) = engine().start_times.lock() {
        guard.insert(task_id, now_millis());
    }
    let headers = decode_headers(&task.request_headers_json, "download.requestHeaders");

    // ★ 以下两条分支必须排在 HLS 判断之前：它们是「多资源合成一个文件」的语义。
    // ① 动态照片（Motion Photo）：静图 + 动图资源 → 单文件
    if !task.motion_url.is_empty() {
        debug_log::log(task_id, "动图任务", "静图 + 动图 → 动态照片（合成失败降级为静图）");
        return motion_photo_download(task_id, &task, &headers, cancel).await;
    }
    // ② DASH 双轨（音视频分离）→ 合轨成普通 MP4
    if !task.merge_audio_url.is_empty() {
        debug_log::log(task_id, "DASH 双轨", "视频轨 + 音轨 → 合轨（不重编码）");
        return dash_merge_download(task_id, &task, &headers, cancel).await;
    }

    // HLS（m3u8 转码流）：不走 Range 分片，直接拉分片合并
    let lower_url = task.url.to_lowercase();
    if lower_url.contains(".m3u8") || lower_url.contains(".m3u") {
        debug_log::log(task_id, "HLS 任务", "m3u8 转码流下载");
        return hls_download(task_id, &task, &headers, cancel).await;
    }

    // 总大小以服务器探测为准（避免各平台传入的 size 与实际不符导致分片区间错误）
    let probed = get_total_size(&task.url, &headers).await;
    let total = probed.or(Some(task.total_size).filter(|s| *s > 0));

    // 实验性直写：优先按任务已记录的模式恢复；新任务再按开关 + 线程数选择
    let settings = crate::settings::SettingsRepository::new();
    let thread_count_for_mode = threads_for(&task).max(1);
    if !task.direct_part.is_empty()
        && (!(1..=2).contains(&task.direct_mode)
            || !Path::new(&task.direct_part).is_file())
    {
        let _ = db.task_update_direct(task_id, "", 0);
        task.direct_part = String::new();
        task.direct_mode = 0;
    }
    let forced_cache = engine().force_cache.lock().map(|g| g.contains(&task_id)).unwrap_or(false);
    let direct_mode: i32 = if forced_cache {
        0
    } else if task.direct_mode == 2 && total.is_none() {
        0
    } else if (1..=2).contains(&task.direct_mode) && !task.direct_part.is_empty() {
        task.direct_mode
    } else if settings.direct_write_single_thread() && thread_count_for_mode == 1 {
        1
    } else if settings.direct_write_multi_thread() && thread_count_for_mode > 1 && total.unwrap_or(0) > 0 {
        2
    } else {
        0
    };
    if direct_mode != 0 {
        if direct_mode == 1 {
            return run_direct_single(task_id, &task, &headers, total, cancel).await;
        }
        return run_direct_multi(task_id, &task, &headers, total.unwrap_or(0), cancel).await;
    }
    if !task.direct_part.is_empty() {
        delete_direct_part(Some(&task.direct_part));
        let _ = db.task_update_direct(task_id, "", 0);
        task.direct_part = String::new();
        task.direct_mode = 0;
    }

    let Some(total) = total else {
        // 服务器不返回文件大小：降级为流式下载（开放区间 Range）
        debug_log::log(task_id, "流式降级", "服务器没给大小，降级流式下载");
        return stream_download(task_id, &task, &headers, cancel).await;
    };
    // ★ 钳制后再回写：库里可能残留旧版本写下的虚高进度
    let _ = db.task_update_progress(
        task_id,
        DownloadTaskEntity::STATUS_DOWNLOADING,
        task.downloaded_size.min(total),
        total,
    );
    if cancel.load(Ordering::SeqCst) {
        return Ok(());
    }

    let thread_count = threads_for(&task).max(1);
    let chunk_dir = chunk_dir_of(task_id);
    std::fs::create_dir_all(&chunk_dir).map_err(|e| TaskFailure::Failed(format!("创建分片目录失败：{e}")))?;
    let part_digests: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));
    let plan_file = chunk_dir.join("plan.txt");
    // ★ 分片计划：total 变了必须整目录重下；只是线程数变了则沿用旧计划续传
    let stored_plan = std::fs::read_to_string(&plan_file).unwrap_or_default();
    let plan_value = |key: &str| -> Option<i64> {
        regex::Regex::new(&format!(r"{key}=(\d+)"))
            .ok()?
            .captures(&stored_plan)?
            .get(1)?
            .as_str()
            .parse()
            .ok()
    };
    let stored_total = plan_value("total");
    let stored_chunks = plan_value("chunks");
    let stored_main = plan_value("main");
    let can_reuse = stored_total == Some(total)
        && stored_chunks.is_some_and(|c| c > 0)
        && stored_main.is_some_and(|m| (1..=stored_chunks.unwrap()).contains(&m));
    let (chunk_count, main_pool_count) = if can_reuse {
        (stored_chunks.unwrap() as i32, stored_main.unwrap() as i32)
    } else {
        let need_reset = !stored_plan.is_empty() || has_residual_chunks(&chunk_dir);
        if need_reset {
            debug_log::log(
                task_id,
                "断点失效",
                &format!("分片计划不可复用（旧 total={:?}，新 total={total}），清空旧分片重下", stored_total),
            );
            let _ = std::fs::remove_dir_all(&chunk_dir);
            std::fs::create_dir_all(&chunk_dir).ok();
        }
        let chunk_count = chunk_count_for(total, thread_count);
        let main_pool_count = ((chunk_count as f64 * 0.7) as i32).clamp(1, chunk_count);
        let _ = std::fs::write(&plan_file, format!("chunks={chunk_count} total={total} main={main_pool_count}"));
        (chunk_count, main_pool_count)
    };
    let chunk_size = ((total as f64) / chunk_count as f64).ceil() as i64;
    let elastic_start = main_pool_count as i64 * chunk_size;
    debug_log::log(
        task_id,
        "分片规划",
        &format!(
            "分片数={chunk_count} 主池={main_pool_count} 弹性起点={elastic_start} 单片={chunk_size} 线程={thread_count} 沿用旧计划={}",
            can_reuse
        ),
    );
    // 有效并发：仅迅雷封顶安全上限（CDN 对单文件并发 Range 有阈值）
    let is_xunlei = headers
        .get("User-Agent")
        .is_some_and(|ua| ua.to_lowercase().contains("xunlei"))
        || task.url.to_lowercase().contains("xunlei");
    let effective_workers = if is_xunlei {
        thread_count.min(RANGE_WORKERS_CAP).max(1)
    } else {
        thread_count.max(1)
    };
    let actual_workers = effective_workers.min(MAX_INFLIGHT_CHUNKS);

    // ---------- 单文件多源分片（实验性 C2）：分片按序号轮流交给不同源 ----------
    let alt_sources = {
        let cached = engine().alt_sources.lock().ok().and_then(|mut g| g.remove(&task_id));
        match cached {
            Some(sources) => sources,
            None => decode_alt_sources(&task.alt_sources_json),
        }
    };
    let mut sources: Vec<(String, HashMap<String, String>)> = Vec::with_capacity(1 + alt_sources.len());
    sources.push((task.url.clone(), headers.clone()));
    for (url, source_headers) in alt_sources {
        if !url.is_empty() {
            sources.push((url, source_headers));
        }
    }
    if sources.len() > 1 {
        debug_log::log(task_id, "多源分片", &format!("源数={}（含主源）分片按序号轮流使用", sources.len()));
    }

    let progress = Arc::new(ProgressHub {
        task_id,
        cancel: cancel.clone(),
        engine: engine().clone(),
        downloaded: AtomicI64::new(0),
        total: AtomicI64::new(total),
        workers: AtomicI32::new(actual_workers),
        last_persist_at: AtomicI64::new(0),
        speed_recorder: Mutex::new(SpeedRecorder::new()),
        recent_speed_bps: AtomicI64::new(0),
        report_scale: (1, 1),
    });

    // ---------- 续传净化：清理计划外/越界/不完整/重叠分片并计算真实已下载起点（#165/#126） ----------
    let (completed_elastic, init) = sanitize_resume_chunks(
        task_id,
        &chunk_dir,
        total,
        chunk_size,
        main_pool_count,
        elastic_start,
    );
    let allocator = Arc::new(ElasticAllocator::new(total, elastic_start, actual_workers, chunk_size, completed_elastic));
    progress.downloaded.store(init, Ordering::SeqCst);
    // ★ 以磁盘真实长度为准双向回写 DB（避免进度回跳 / 残留 100% 卡死）
    if init != task.downloaded_size {
        let _ = db.task_update_progress(task_id, DownloadTaskEntity::STATUS_DOWNLOADING, init, total);
    }

    // 在飞分片表（key = m<片号> / seg@<起点> / retry@<起点>）
    let inflight: Arc<Mutex<HashMap<String, Arc<InflightChunk>>>> = Arc::new(Mutex::new(HashMap::new()));
    if let Ok(mut guard) = engine().chunk_maps.lock() {
        guard.insert(task_id, inflight.clone());
    }

    // ---------- 主池 + 弹性区（结构化并发：父任务被 abort 时 JoinSet 一并终止） ----------
    let next_idx = Arc::new(AtomicI32::new(0));
    let fallback_flag = Arc::new(AtomicBool::new(false));
    let range_ignored_count = Arc::new(AtomicI32::new(0));
    let fail_reason: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let elastic_results: Arc<Mutex<HashMap<String, ChunkOutcome>>> = Arc::new(Mutex::new(HashMap::new()));

    let mut set = tokio::task::JoinSet::new();
    for worker_index in 0..actual_workers {
        let next_idx = next_idx.clone();
        let fallback_flag = fallback_flag.clone();
        let range_ignored_count = range_ignored_count.clone();
        let fail_reason = fail_reason.clone();
        let elastic_results = elastic_results.clone();
        let inflight = inflight.clone();
        let allocator = allocator.clone();
        let progress = progress.clone();
        let part_digests = part_digests.clone();
        let chunk_dir = chunk_dir.clone();
        let sources = Arc::new(sources.clone());
        let buffer_size = tuning().buffer_size;
        let cancel = cancel.clone();
        set.spawn(async move {
            let source_of = {
                let sources = sources.clone();
                let chunk_size = chunk_size;
                move |offset: i64| (offset / chunk_size % sources.len() as i64) as usize
            };
            // 阶段 1：主池循环领取
            loop {
                if fallback_flag.load(Ordering::SeqCst) || cancel.load(Ordering::SeqCst) {
                    break;
                }
                let i = next_idx.fetch_add(1, Ordering::SeqCst);
                if i >= main_pool_count {
                    break;
                }
                // 错峰建连：首请求前按序号微延迟
                if i > 0 {
                    tokio::time::sleep(Duration::from_millis((i.min(STAGGER_CAP as i32) as u64) * STAGGER_MS)).await;
                }
                let start = i as i64 * chunk_size;
                let end = (start + chunk_size - 1).min(total - 1);
                let diag_key = format!("m{}", i + 1);
                let diag = InflightChunk::new(start, end - start + 1, worker_index);
                if let Ok(mut guard) = inflight.lock() {
                    guard.insert(diag_key.clone(), diag.clone());
                }
                let part_file = chunk_dir.join(format!("part_{i}"));
                let source_index = source_of(start);
                let (url, headers) = (sources[source_index].0.clone(), sources[source_index].1.clone());
                let mut digest: Option<Sha256> = None;
                let outcome = download_chunk(
                    &url,
                    start,
                    end,
                    &part_file,
                    &headers,
                    Some(&diag),
                    &mut digest,
                    &progress,
                    buffer_size,
                )
                .await;
                let outcome = match outcome {
                    Ok(outcome) => outcome,
                    Err(_) => ChunkOutcome::Failed,
                };
                if let Ok(mut guard) = inflight.lock() {
                    guard.remove(&diag_key);
                }
                if outcome == ChunkOutcome::Ok
                    && let Some(digest) = digest.as_ref()
                {
                    let hex = hex::encode(digest.clone().finalize());
                    if let Ok(mut guard) = part_digests.lock() {
                        guard.insert(part_file.file_name().unwrap_or_default().to_string_lossy().to_string(), hex);
                    }
                }
                if diag.watch.lock().map(|w| w.preempt_count).unwrap_or(0) > 0 {
                    debug_log::log(
                        task_id,
                        "抢占结果",
                        &format!("分片={diag_key} worker#{worker_index} 结果={outcome:?}"),
                    );
                }
                match outcome {
                    ChunkOutcome::RangeIgnored => {
                        let n = range_ignored_count.fetch_add(1, Ordering::SeqCst) + 1;
                        if n >= RANGE_IGNORED_TOLERANCE {
                            let _ = fallback_flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst);
                        }
                    }
                    ChunkOutcome::Failed => {
                        if let Ok(mut guard) = fail_reason.lock() {
                            if guard.is_none() {
                                *guard = Some(format!("分片 {}/{} 下载失败", i + 1, main_pool_count));
                            }
                        }
                    }
                    ChunkOutcome::Ok => {}
                }
            }
            // 阶段 2：主池取空 → 弹性区按字节顺序领取自适应块
            loop {
                if fallback_flag.load(Ordering::SeqCst) || cancel.load(Ordering::SeqCst) {
                    break;
                }
                let recent = progress.recent_speed_bps.load(Ordering::SeqCst);
                let Some((s, e)) = allocator.take(recent) else { break };
                let key = format!("{s}_{e}");
                let diag_key = format!("seg@{s}");
                let diag = InflightChunk::new(s, e - s + 1, worker_index);
                if let Ok(mut guard) = inflight.lock() {
                    guard.insert(diag_key.clone(), diag.clone());
                }
                let seg_file = chunk_dir.join(format!("seg_{key}.part"));
                let source_index = source_of(s);
                let (url, headers) = (sources[source_index].0.clone(), sources[source_index].1.clone());
                let mut digest: Option<Sha256> = None;
                let outcome = download_chunk(
                    &url,
                    s,
                    e,
                    &seg_file,
                    &headers,
                    Some(&diag),
                    &mut digest,
                    &progress,
                    buffer_size,
                )
                .await;
                let outcome = match outcome {
                    Ok(outcome) => outcome,
                    Err(_) => ChunkOutcome::Failed,
                };
                if let Ok(mut guard) = inflight.lock() {
                    guard.remove(&diag_key);
                }
                if outcome == ChunkOutcome::Ok
                    && let Some(digest) = digest.as_ref()
                {
                    let hex = hex::encode(digest.clone().finalize());
                    if let Ok(mut guard) = part_digests.lock() {
                        guard.insert(seg_file.file_name().unwrap_or_default().to_string_lossy().to_string(), hex);
                    }
                }
                if let Ok(mut guard) = elastic_results.lock() {
                    guard.insert(key.clone(), outcome);
                }
                match outcome {
                    ChunkOutcome::RangeIgnored => {
                        let n = range_ignored_count.fetch_add(1, Ordering::SeqCst) + 1;
                        if n >= RANGE_IGNORED_TOLERANCE {
                            let _ = fallback_flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst);
                        }
                    }
                    ChunkOutcome::Failed => {
                        if let Ok(mut guard) = fail_reason.lock() {
                            if guard.is_none() {
                                *guard = Some(format!("弹性区间 {s}-{e} 下载失败"));
                            }
                        }
                    }
                    ChunkOutcome::Ok => {}
                }
            }
        });
    }
    // 看门狗：周期刷新每路瞬时速度，并判定是否把慢连接换掉
    // （单独 spawn：worker 全部跑完后 abort —— 放进 JoinSet 会让 join_next 永远等它）
    let watchdog = {
        let inflight = inflight.clone();
        let progress = progress.clone();
        let cancel = cancel.clone();
        crate::client::spawn_core(async move {
            let run_start = now_millis();
            loop {
                tokio::time::sleep(Duration::from_millis(PREEMPT_TICK_MS)).await;
                if cancel.load(Ordering::SeqCst) {
                    break;
                }
                sample_inflight_chunks(&inflight);
                preempt_slow_chunks(
                    task_id,
                    progress.downloaded.load(Ordering::SeqCst),
                    now_millis() - run_start,
                    progress.workers.load(Ordering::SeqCst),
                    &inflight,
                );
            }
        })
    };
    while let Some(joined) = set.join_next().await {
        if joined.is_err() {
            // 单个 worker panic：按该池失败处理，由缺失区间补齐阶段兜住
            if let Ok(mut guard) = fail_reason.lock() {
                if guard.is_none() {
                    *guard = Some("下载工作线程异常退出".to_string());
                }
            }
        }
    }
    watchdog.abort();
    // ★ chunk_maps 此刻不移除：缺失区间补齐重试仍需它支撑 force_preempt_chunk 与调试快照，
    //   统一在重试结束 / 回退单流前 / finish_download 前再移除（见下方三处 remove）
    if cancel.load(Ordering::SeqCst) {
        return Err(cancelled());
    }

    // ---------- 收尾 ----------
    if fallback_flag.load(Ordering::SeqCst) {
        // 服务器忽略 Range：回退单条整文件流（只下一次，不按分片重复下载整文件）
        debug_log::log(task_id, "回退单流", "服务器忽略 Range，整文件单流下载");
        return single_stream_fallback(task_id, &task, &headers, total, &chunk_dir, cancel).await;
    }
    // ★ 一律以「磁盘真实长度」为准收集缺失区间（分片可能报了 OK 但长度不足）
    let mut missing: Vec<(i64, i64, PathBuf)> = Vec::new();
    let mut seen: std::collections::HashSet<i64> = std::collections::HashSet::new();
    for i in 0..main_pool_count {
        let f = chunk_dir.join(format!("part_{i}"));
        let s = i as i64 * chunk_size;
        let e = (s + chunk_size - 1).min(total - 1);
        let len = f.metadata().map(|m| m.len() as i64).unwrap_or(0);
        if len < e - s + 1 && seen.insert(s) {
            missing.push((s, e, f));
        }
    }
    if let Ok(elastic) = elastic_results.lock() {
        for (key, outcome) in elastic.iter() {
            if *outcome != ChunkOutcome::Ok {
                let mut parts = key.splitn(2, '_');
                let s = parts.next().and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
                let e = parts.next().and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
                if seen.insert(s) {
                    missing.push((s, e, chunk_dir.join(format!("seg_{key}.part"))));
                }
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(&chunk_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            if !name.starts_with("seg_") || !name.ends_with(".part") {
                continue;
            }
            if let Some(range) = parse_seg_range(&path) {
                let len = entry.metadata().map(|m| m.len() as i64).unwrap_or(0);
                if len < range.1 - range.0 + 1 && seen.insert(range.0) {
                    missing.push((range.0, range.1, path));
                }
            }
        }
    }
    if !missing.is_empty() {
        debug_log::log(task_id, "补齐缺失区间", &format!("缺失区间 {} 个，并行补齐", missing.len()));
        // 并行补齐（结构与主池一致；重试区间同样登记在飞表、受看门狗抢占）
        let retry_next = Arc::new(AtomicI32::new(0));
        let retry_total = missing.len();
        let retry_workers = actual_workers.min(retry_total as i32).max(1);
        let mut retry_set = tokio::task::JoinSet::new();
        let missing = Arc::new(missing);
        let retry_fail_reason = fail_reason.clone();
        for retry_worker in 0..retry_workers {
            let retry_next = retry_next.clone();
            let missing = missing.clone();
            let inflight = inflight.clone();
            let progress = progress.clone();
            let part_digests = part_digests.clone();
            let sources = Arc::new(sources.clone());
            let buffer_size = tuning().buffer_size;
            let cancel = cancel.clone();
            let fail_reason = retry_fail_reason.clone();
            retry_set.spawn(async move {
                loop {
                    if cancel.load(Ordering::SeqCst) {
                        break;
                    }
                    let pos = retry_next.fetch_add(1, Ordering::SeqCst) as usize;
                    if pos >= retry_total {
                        break;
                    }
                    let (start, end, file) = missing[pos].clone();
                    let diag_key = format!("retry@{start}");
                    let diag = InflightChunk::new(start, end - start + 1, retry_worker);
                    if let Ok(mut guard) = inflight.lock() {
                        guard.insert(diag_key.clone(), diag.clone());
                    }
                    let source_index = (start / chunk_size % sources.len() as i64) as usize;
                    let (url, headers) = (sources[source_index].0.clone(), sources[source_index].1.clone());
                    let mut digest: Option<Sha256> = None;
                    let outcome = download_chunk(
                        &url,
                        start,
                        end,
                        &file,
                        &headers,
                        Some(&diag),
                        &mut digest,
                        &progress,
                        buffer_size,
                    )
                    .await
                    .unwrap_or(ChunkOutcome::Failed);
                    if let Ok(mut guard) = inflight.lock() {
                        guard.remove(&diag_key);
                    }
                    if outcome == ChunkOutcome::Ok
                        && let Some(digest) = digest.as_ref()
                    {
                        let hex = hex::encode(digest.clone().finalize());
                        if let Ok(mut guard) = part_digests.lock() {
                            guard.insert(file.file_name().unwrap_or_default().to_string_lossy().to_string(), hex);
                        }
                    }
                    if outcome != ChunkOutcome::Ok {
                        if let Ok(mut guard) = fail_reason.lock() {
                            if guard.is_none() {
                                *guard = Some(format!("区间 {start}-{end} 重试仍失败"));
                            }
                        }
                    }
                }
            });
        }
        while retry_set.join_next().await.is_some() {}
        // 重试后再核一遍磁盘：仍有缺口则回退单流
        let mut still_missing = false;
        for (start, end, file) in missing.iter() {
            let len = file.metadata().map(|m| m.len() as i64).unwrap_or(0);
            if len < end - start + 1 {
                still_missing = true;
                break;
            }
        }
        if let Ok(mut guard) = engine().chunk_maps.lock() {
            guard.remove(&task_id);
        }
        if still_missing {
            debug_log::log(task_id, "回退单流", "分片重试失败，整文件单流下载");
            return single_stream_fallback(task_id, &task, &headers, total, &chunk_dir, cancel).await;
        }
    }
    if let Ok(mut guard) = engine().chunk_maps.lock() {
        guard.remove(&task_id);
    }
    let expected_digests = part_digests.lock().map(|g| g.clone()).unwrap_or_default();
    finish_download(task_id, &chunk_dir, &final_chunk_files(&chunk_dir, main_pool_count), &task.file_name, total, effective_save_dir(&task), &expected_digests, cancel).await
}

/// 任务的分片线程数：任务级覆盖优先，0 = 跟随平台设置。
fn threads_for(task: &DownloadTaskEntity) -> i32 {
    if task.threads > 0 {
        task.threads
    } else {
        crate::settings::SettingsRepository::new().download_threads_for(&task.platform)
    }
}

/// 任务实际使用的保存目录：任务级覆盖 > 设置里的全局下载目录 > None（系统默认）。
fn effective_save_dir(task: &DownloadTaskEntity) -> Option<String> {
    let task_dir = task.save_dir.trim();
    if !task_dir.is_empty() {
        return Some(task_dir.to_string());
    }
    crate::settings::SettingsRepository::new().download_dir_uri()
}

/// 目录内是否存在可干扰分片计划的残留分片（#165）。
fn has_residual_chunks(chunk_dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(chunk_dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        s.starts_with("part_") || s == "full_single.bin" || (s.starts_with("seg_") && s.ends_with(".part"))
    })
}

/// 续传前净化分片目录（#165 / #126）：
/// - 删除越界、落在主池区、不完整、超长或与靠前已完成块重叠的弹性分片 `seg_*.part`；
/// - 删除超长的 `part_i` 以及计划外/非法命名的 `part_*`；
/// - 返回 `(completed_elastic, init_downloaded.min(total))`。
fn sanitize_resume_chunks(
    task_id: i64,
    chunk_dir: &Path,
    total: i64,
    chunk_size: i64,
    main_pool_count: i32,
    elastic_start: i64,
) -> (Vec<(i64, i64)>, i64) {
    let mut elastic_candidates: Vec<(PathBuf, (i64, i64))> = Vec::new();
    let mut part_files: Vec<(PathBuf, String)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(chunk_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("seg_") && name.ends_with(".part") {
                let len = entry.metadata().map(|m| m.len() as i64).unwrap_or(0);
                let range = parse_seg_range(&path);
                let keep = range.is_some_and(|(s, e)| {
                    e >= s
                        && s >= elastic_start
                        && e < total
                        && len == e - s + 1
                });
                if keep && let Some(r) = range {
                    elastic_candidates.push((path, r));
                } else {
                    debug_log::log(
                        task_id,
                        "清理残留分片",
                        &format!("删除不可复用的弹性分片 {name}（长度={len}）"),
                    );
                    let _ = std::fs::remove_file(&path);
                }
            } else if name.starts_with("part_") {
                part_files.push((path, name));
            }
        }
    }
    // 按起点排序，删除与前块重叠的靠后弹性块（#126）
    elastic_candidates.sort_by_key(|(_, (s, _))| *s);
    let mut completed_elastic: Vec<(i64, i64)> = Vec::new();
    let mut covered_until = elastic_start - 1;
    for (path, (s, e)) in elastic_candidates {
        if s <= covered_until {
            let _ = std::fs::remove_file(&path);
        } else {
            completed_elastic.push((s, e));
            covered_until = e;
        }
    }
    let mut downloaded: i64 = 0;
    for i in 0..main_pool_count {
        let begin = i as i64 * chunk_size;
        let end = (begin + chunk_size).min(total);
        let expected_len = (end - begin).max(0);
        let part_file = chunk_dir.join(format!("part_{i}"));
        let len = part_file.metadata().map(|m| m.len() as i64).unwrap_or(0);
        if len > expected_len {
            let _ = std::fs::remove_file(&part_file);
        } else {
            downloaded += len.clamp(0, expected_len);
        }
    }
    for (path, name) in part_files {
        let valid_idx = name
            .strip_prefix("part_")
            .and_then(|s| s.parse::<i32>().ok())
            .is_some_and(|idx| (0..main_pool_count).contains(&idx));
        if !valid_idx {
            let _ = std::fs::remove_file(&path);
        }
    }
    for (s, e) in &completed_elastic {
        downloaded += e - s + 1;
    }
    (completed_elastic, downloaded.min(total))
}
fn final_chunk_files(chunk_dir: &Path, main_pool_count: i32) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = (0..main_pool_count).map(|i| chunk_dir.join(format!("part_{i}"))).collect();
    let mut elastic: Vec<(i64, PathBuf)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(chunk_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            // 只合并文件名可解析为合法区间的 seg 块（命名异常的残留不参与合并 #165）
            if name.starts_with("seg_") && name.ends_with(".part")
                && let Some((start, _)) = parse_seg_range(&path)
            {
                elastic.push((start, path));
            }
        }
    }
    elastic.sort_by_key(|(start, _)| *start);
    files.extend(elastic.into_iter().map(|(_, path)| path));
    files
}

/// 看门狗：刷新每路在飞分片的瞬时速度（b=周期增量字节/周期耗时）。
fn sample_inflight_chunks(inflight: &Arc<Mutex<HashMap<String, Arc<InflightChunk>>>>) {
    let Ok(guard) = inflight.lock() else { return };
    let now = now_millis();
    for chunk in guard.values() {
        let bytes = chunk.bytes.load(Ordering::SeqCst);
        let Ok(mut watch) = chunk.watch.lock() else { continue };
        watch.last_bps = ((bytes - watch.last_bytes).max(0) * 1000 / (now - watch.last_at_ms).max(1)).max(0);
        if bytes > watch.last_bytes {
            watch.last_activity_ms = now;
        }
        watch.last_bytes = bytes;
        watch.last_at_ms = now;
    }
}

/// ★ 慢连接抢占：把「跑得远低于同伴」的在飞分片换到新连接上续传。
/// 判定阈值 = max(设置的绝对下限, 本任务平均单连接速度 / 2)。
fn preempt_slow_chunks(
    task_id: i64,
    downloaded: i64,
    elapsed_ms: i64,
    workers: i32,
    inflight: &Arc<Mutex<HashMap<String, Arc<InflightChunk>>>>,
) {
    let tuning = tuning();
    if !tuning.preempt_enabled {
        return;
    }
    let Ok(guard) = inflight.lock() else { return };
    if guard.is_empty() {
        return;
    }
    let avg_per_conn = if elapsed_ms > 0 && workers > 0 {
        downloaded * 1000 / elapsed_ms / workers as i64
    } else {
        0
    };
    let floor = tuning.preempt_min_bps.max(avg_per_conn / 2);
    let now = now_millis();
    let mut candidates: Vec<(i64, Arc<InflightChunk>, String)> = guard
        .iter()
        .map(|(key, chunk)| {
            let bps = chunk.watch.lock().map(|w| w.last_bps).unwrap_or(0);
            (bps, chunk.clone(), key.clone())
        })
        .collect();
    candidates.sort_by_key(|(bps, _, _)| *bps);
    let mut taken = 0usize;
    let inflight_len = candidates.len();
    for (bps, chunk, key) in candidates {
        if taken >= PREEMPT_PER_TICK {
            break;
        }
        let Ok(mut watch) = chunk.watch.lock() else { continue };
        if watch.preempt_count >= PREEMPT_MAX {
            continue;
        }
        if now - watch.last_preempt_at_ms < PREEMPT_COOLDOWN_MS {
            continue;
        }
        let elapsed = now - watch.started_at_ms;
        let received = chunk.bytes.load(Ordering::SeqCst);
        // 收尾（在飞 ≤ PREEMPT_ENDGAME_INFLIGHT）时放宽「跑够久」和「剩余够多」两条门槛
        if inflight_len <= PREEMPT_ENDGAME_INFLIGHT {
            if elapsed < PREEMPT_ENDGAME_MIN_AGE_MS {
                continue;
            }
        } else {
            if elapsed < tuning.preempt_min_age_ms {
                continue;
            }
            if chunk.size - received < PREEMPT_MIN_REMAIN {
                continue;
            }
        }
        if bps >= floor {
            continue;
        }
        watch.preempt_count += 1;
        watch.last_preempt_at_ms = now;
        drop(watch);
        chunk.preempt.store(true, Ordering::SeqCst);
        // ★ 必须主动掐断在飞连接：连接被 CDN 挂住时读循环轮不到检查标志
        chunk.notify.notify_waiters();
        debug_log::log(
            task_id,
            "自动重连",
            &format!(
                "分片={key} worker#{} 起点={} 已收={}/{} 瞬时={bps}B/s 阈值={floor}B/s 第{}/{} 次（换连接续传）",
                chunk.worker,
                chunk.start,
                received,
                chunk.size,
                chunk.watch.lock().map(|w| w.preempt_count).unwrap_or(0),
                PREEMPT_MAX
            ),
        );
        taken += 1;
    }
}

/// 掐断某任务全部在飞分片（暂停/删除用：挂住的 read 立即停）。
fn preempt_all_chunks(task_id: i64) {
    let map = engine().chunk_maps.lock().ok().and_then(|g| g.get(&task_id).cloned());
    let Some(map) = map else { return };
    if let Ok(guard) = map.lock() {
        for chunk in guard.values() {
            chunk.preempt.store(true, Ordering::SeqCst);
            chunk.notify.notify_waiters();
        }
    }
}

/// 回退：单条整文件流下载（服务器忽略 Range 时）。
/// 写入独立的 full_single.bin（从 0 开始），不复用 part_0。
async fn single_stream_fallback(
    task_id: i64,
    task: &DownloadTaskEntity,
    headers: &HashMap<String, String>,
    total: i64,
    chunk_dir: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<(), TaskFailure> {
    let full_file = chunk_dir.join("full_single.bin");
    let _ = std::fs::remove_file(&full_file);
    let progress = Arc::new(ProgressHub {
        task_id,
        cancel: cancel.clone(),
        engine: engine().clone(),
        downloaded: AtomicI64::new(0),
        total: AtomicI64::new(total),
        workers: AtomicI32::new(1),
        last_persist_at: AtomicI64::new(0),
        speed_recorder: Mutex::new(SpeedRecorder::new()),
        recent_speed_bps: AtomicI64::new(0),
        report_scale: (1, 1),
    });
    let ok = download_full(&task.url, &full_file, headers, total, &progress)
        .await
        .map_err(map_cancelled)?;
    if !ok {
        return Err(TaskFailure::Failed("分片与单流下载均失败".to_string()));
    }
    finish_download(
        task_id,
        chunk_dir,
        &[full_file],
        &task.file_name,
        total,
        effective_save_dir(task),
        &HashMap::new(),
        cancel,
    )
    .await
}

/// 流式降级下载：总大小未知时单分片开放区间下载（Range: bytes=from-），读到 EOF。
async fn stream_download(
    task_id: i64,
    task: &DownloadTaskEntity,
    headers: &HashMap<String, String>,
    cancel: &Arc<AtomicBool>,
) -> Result<(), TaskFailure> {
    if cancel.load(Ordering::SeqCst) {
        return Ok(());
    }
    let db = crate::db::global();
    let _ = db.task_update_progress(task_id, DownloadTaskEntity::STATUS_DOWNLOADING, task.downloaded_size, 0);
    let chunk_dir = chunk_dir_of(task_id);
    std::fs::create_dir_all(&chunk_dir).map_err(|e| TaskFailure::Failed(format!("创建分片目录失败：{e}")))?;
    let part_file = chunk_dir.join("part_0");
    let existing = part_file.metadata().map(|m| m.len() as i64).unwrap_or(0);
    let progress = Arc::new(ProgressHub {
        task_id,
        cancel: cancel.clone(),
        engine: engine().clone(),
        downloaded: AtomicI64::new(existing),
        total: AtomicI64::new(0),
        workers: AtomicI32::new(1),
        last_persist_at: AtomicI64::new(0),
        speed_recorder: Mutex::new(SpeedRecorder::new()),
        recent_speed_bps: AtomicI64::new(0),
        report_scale: (1, 1),
    });
    engine().set_stats(task_id, TaskStats { speed: 0, remain_millis: -1, chunk_count: 1, merge_percent: -1 });
    let mut digest: Option<Sha256> = None;
    let outcome = download_chunk(
        &task.url,
        0,
        i64::MAX,
        &part_file,
        headers,
        None,
        &mut digest,
        &progress,
        tuning().buffer_size,
    )
    .await
    .map_err(|_| cancelled())?;
    if outcome != ChunkOutcome::Ok {
        // Range 被拒/忽略：回退为无 Range 完整 GET
        let _ = db.task_update_progress(task_id, DownloadTaskEntity::STATUS_DOWNLOADING, 0, 0);
        let ok = download_full(&task.url, &part_file, headers, -1, &progress)
            .await
            .map_err(map_cancelled)?;
        if !ok {
            return Err(TaskFailure::Failed("下载失败（Range 与完整下载均失败）".to_string()));
        }
    }
    if cancel.load(Ordering::SeqCst) {
        return Err(cancelled());
    }
    let expected = HashMap::new();
    finish_download(task_id, &chunk_dir, &[part_file], &task.file_name, 0, effective_save_dir(task), &expected, cancel).await
}

/// 分片流式合并 → 直接写入最终保存位置 → 校验通过后清空分片目录。
/// ★ 合并期间不删除分片：失败重试只是重新合并一遍；完成收尾（COMPLETED + 回调 +
///   清分片）一口气做完，暂停竞态不会留下「文件完整在盘、任务停在 PAUSED@100%」的现场。
#[allow(clippy::too_many_arguments)]
async fn finish_download(
    task_id: i64,
    chunk_dir: &Path,
    chunk_files: &[PathBuf],
    file_name: &str,
    total: i64,
    save_dir: Option<String>,
    expected_digests: &HashMap<String, String>,
    cancel: &Arc<AtomicBool>,
) -> Result<(), TaskFailure> {
    if cancel.load(Ordering::SeqCst) {
        return Err(cancelled());
    }
    // 1) 分片完整性
    for part in chunk_files {
        let len = part.metadata().map(|m| m.len()).unwrap_or(0);
        if len == 0 {
            return Err(TaskFailure::Failed("分片文件缺失或为空，拒绝合并（防止文件损坏）".to_string()));
        }
    }
    // 2) 重入防护：目标目录已存在「主名 + 大小完全一致」的文件 ⇒ 上一次合并已提交的成品
    let merge_total = if total > 0 { total } else { chunk_files.iter().map(|f| f.metadata().map(|m| m.len() as i64).unwrap_or(0)).sum() };
    if let Some(adopted) = existing_exact_sized_target(file_name, save_dir.as_deref(), merge_total) {
        let adopted_text = adopted.to_string_lossy().to_string();
        debug_log::log(task_id, "跳过合并", &format!("目标已存在同名同大小成品，直接按完成处理：{adopted_text}"));
        finalize_completed_download(task_id, Some(chunk_dir), chunk_files, &adopted_text, total);
        return Ok(());
    }
    // 3) 合并阶段进度（「合并中 n%」只走内存 stats、不写 DB）
    engine().set_stats(task_id, TaskStats { speed: 0, remain_millis: -1, chunk_count: 1, merge_percent: 0 });
    let dest = pick_destination(file_name, save_dir.as_deref(), 0)
        .ok_or_else(|| TaskFailure::Failed("无法创建下载目标（下载目录不可用）".to_string()))?;
    // 全量 SHA-256（设置项，默认关）：合并这一遍本来就在读所有字节，顺带算掉
    let full_sha_enabled = debug_log::is_enabled()
        && crate::settings::SettingsRepository::new().full_file_sha256();
    let merge_task_id = task_id;
    let cancel_flag = cancel.clone();
    let files = chunk_files.to_vec();
    let expected = expected_digests.clone();
    let stats_engine = engine().clone();
    let dest_path = dest.clone();
    let chunk_dir_owned = chunk_dir.to_path_buf();
    // 预分配长度用分片实际字节数（sum of files），非远端声明 total
    let actual_bytes_for_alloc: u64 = files.iter().map(|f| f.metadata().map(|m| m.len()).unwrap_or(0)).sum();
    enum MergeError {
        Cancelled,
        Verification(String),
        Other(String),
    }
    let merge_result = tokio::task::spawn_blocking(move || -> Result<i64, MergeError> {
        let mut written: i64 = 0;
        let mut full_digest = if full_sha_enabled { Some(Sha256::new()) } else { None };
        let file = std::fs::File::create(&dest_path).map_err(|e| MergeError::Other(e.to_string()))?;
        // ★ 预分配磁盘空间：大文件顺序写满前先 set_len，减少碎片与扩容重分配
        //   （失败静默忽略——不影响正确性，只是退化为普通创建）。
        //   合并全程顺序写满 merge_total 字节，最终长度与预分配一致、无空洞。
        if actual_bytes_for_alloc > 0 {
            // ★ 按实际分片总字节数预分配：与即将顺序写入的精确长度一致，
            //   绝无尾零/空洞（远端声明 total 与分片实际和可能不等）
            let _ = file.set_len(actual_bytes_for_alloc);
        }
        let mut out = std::io::BufWriter::with_capacity(MERGE_BUFFER_SIZE, file);
        let mut buffer = vec![0u8; MERGE_BUFFER_SIZE];
        let mut last_percent = -1i32;
        for part in &files {
            if cancel_flag.load(Ordering::SeqCst) {
                let _ = out.flush();
                drop(out);
                let _ = std::fs::remove_file(&dest_path);
                return Err(MergeError::Cancelled);
            }
            let mut digest = Sha256::new();
            let mut file = std::fs::File::open(part).map_err(|e| MergeError::Other(e.to_string()))?;
            loop {
                if cancel_flag.load(Ordering::SeqCst) {
                    drop(out);
                    let _ = std::fs::remove_file(&dest_path);
                    return Err(MergeError::Cancelled);
                }
                let read = file.read(&mut buffer).map_err(|e| MergeError::Other(e.to_string()))?;
                if read == 0 {
                    break;
                }
                out.write_all(&buffer[..read]).map_err(|e| MergeError::Other(e.to_string()))?;
                digest.update(&buffer[..read]);
                if let Some(full) = full_digest.as_mut() {
                    full.update(&buffer[..read]);
                }
                written += read as i64;
                if merge_total > 0 {
                    let percent = ((written * 100 / merge_total) as i32).clamp(0, 100);
                    if percent != last_percent {
                        last_percent = percent;
                        stats_engine.set_stats(
                            merge_task_id,
                            TaskStats { speed: 0, remain_millis: -1, chunk_count: 1, merge_percent: percent },
                        );
                    }
                }
            }
            // ★ 分片级校验：重算该片摘要，与下载时记录的对不上 ⇒ 内容级损坏，拒绝保存
            let hex = hex::encode(digest.finalize());
            let part_name = part.file_name().unwrap_or_default().to_string_lossy().to_string();
            if let Some(expected_hex) = expected.get(&part_name) {
                if expected_hex != &hex {
                    drop(out);
                    let _ = std::fs::remove_file(&dest_path);
                    return Err(MergeError::Verification(format!(
                        "分片 {part_name} 校验失败：内容与下载时不一致（已拒绝保存损坏文件）"
                    )));
                }
            }
        }
        out.flush().map_err(|e| MergeError::Other(e.to_string()))?;
        drop(out);
        if let Some(full) = full_digest {
            let full_hex = hex::encode(full.finalize());
            debug_log::log(merge_task_id, "全量校验", &format!("SHA-256={full_hex} 共 {written} 字节"));
        }
        if total > 0 && written != total {
            let _ = std::fs::remove_file(&dest_path);
            return Err(MergeError::Verification(format!(
                "文件大小校验失败：期望 {total} 字节，实际 {written} 字节（已拒绝保存损坏文件）"
            )));
        }
        // ★ 成品已完整落盘：在 spawn_blocking 内不可取消地完成 COMPLETED 记账、回调与分片清理（#320）
        let saved = dest_path.to_string_lossy().to_string();
        finalize_completed_download(merge_task_id, Some(&chunk_dir_owned), &files, &saved, total);
        Ok(written)
    })
    .await;
    match merge_result {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(MergeError::Cancelled)) => {
            engine().remove_stats(task_id);
            Err(cancelled())
        }
        Ok(Err(MergeError::Verification(reason))) => {
            engine().remove_stats(task_id);
            Err(TaskFailure::ChunkVerification(reason))
        }
        Ok(Err(MergeError::Other(reason))) => {
            engine().remove_stats(task_id);
            Err(TaskFailure::Failed(reason))
        }
        Err(join_err) => {
            let _ = std::fs::remove_file(&dest);
            engine().remove_stats(task_id);
            Err(TaskFailure::Failed(format!("合并任务异常：{join_err}")))
        }
    }
}

/// 成品收尾：写 COMPLETED（含平均速度）、触发完成回调、清合并进度与分片目录。
/// `cleanup_dir` 为 Some 时删除该分片目录（仅缓存分片路径传；merge_dir 共享目录绝不删）。
fn finalize_completed_download(task_id: i64, cleanup_dir: Option<&Path>, chunk_files: &[PathBuf], saved_path: &str, total: i64) {
    let db = crate::db::global();
    let start = engine().start_times.lock().ok().and_then(|mut g| g.remove(&task_id)).unwrap_or(0);
    let elapsed_sec = ((now_millis() - start) as f64 / 1000.0).max(1.0);
    let avg = if total > 0 { (total as f64 / elapsed_sec) as i64 } else { 0 };
    debug_log::log(task_id, "完成", &format!("总大小={total} 平均速度={avg} B/s 保存={saved_path}"));
    {
        // 与 pause() 互斥：在 finalized 短锁内原子登记并写 COMPLETED，随后立即放锁再做回调与删目录（P2-2）
        let mut finalized = engine().finalized.lock().unwrap_or_else(|e| e.into_inner());
        finalized.insert(task_id);
        let _ = db.task_complete(task_id, DownloadTaskEntity::STATUS_COMPLETED, saved_path, avg);
    }
    let callback = engine().callbacks.lock().ok().and_then(|mut g| g.remove(&task_id));
    engine().remove_stats(task_id);
    if let Some(dir) = cleanup_dir {
        let _ = std::fs::remove_dir_all(dir);
        debug_log::log(task_id, "清理临时文件", &format!("删除分片目录（{} 片）", chunk_files.len()));
    }
    if let Some(callback) = callback {
        callback();
    }
}

// ---------------------------------------------------------------------------
// HLS 下载路径
// ---------------------------------------------------------------------------

/// HLS（m3u8 转码流）下载：拉取分片合并 →（有 ffmpeg 时转封装 MP4）→ 保存 → 完成回调。
async fn hls_download(
    task_id: i64,
    task: &DownloadTaskEntity,
    headers: &HashMap<String, String>,
    cancel: &Arc<AtomicBool>,
) -> Result<(), TaskFailure> {
    if cancel.load(Ordering::SeqCst) {
        return Ok(());
    }
    engine().set_stats(task_id, TaskStats { speed: 0, remain_millis: -1, chunk_count: 1, merge_percent: -1 });
    let hls_file = crate::context::merge_dir().join(format!("hls_{task_id}"));
    let _ = std::fs::remove_file(&hls_file);
    let result = super::download::hls::download(&task.url, &hls_file, headers).await;
    if cancel.load(Ordering::SeqCst) {
        let _ = std::fs::remove_file(&hls_file);
        return Err(cancelled());
    }
    if let Err(e) = result {
        let _ = std::fs::remove_file(&hls_file);
        return Err(TaskFailure::Failed(format!("HLS 转码流下载失败：{e}")));
    }
    // HLS 合并产物是 TS：有 ffmpeg 时转封装成 MP4（-c copy），没有则保留 TS
    let (out_file, out_name) = prepare_hls_output(task_id, task, &hls_file).await;
    let Some(saved_path) = save_to_download_dir(&out_name, &out_file, effective_save_dir(task).as_deref()) else {
        let _ = std::fs::remove_file(&hls_file);
        return Err(TaskFailure::Failed("保存到下载目录失败".to_string()));
    };
    let real_size = std::fs::metadata(&saved_path)
        .ok()
        .map(|m| m.len() as i64)
        .filter(|s| *s > 0)
        .unwrap_or_else(|| std::fs::metadata(&hls_file).map(|m| m.len() as i64).unwrap_or(0));
    if out_file != hls_file {
        let _ = std::fs::remove_file(&out_file);
    }
    // 回写真实大小：HLS 链路此前不写 totalSize，DB 里恒为 0 → UI 显示 0B
    let db = crate::db::global();
    if real_size > 0 {
        let _ = db.task_update_progress(task_id, DownloadTaskEntity::STATUS_DOWNLOADING, real_size, real_size);
    }
    if out_name != task.file_name {
        let _ = db.task_update_file_name(task_id, &out_name);
    }
    let saved_text = saved_path.to_string_lossy().to_string();
    let _ = std::fs::remove_file(&hls_file);
    finalize_completed_download(task_id, None, &[hls_file.clone()], &saved_text, real_size);
    Ok(())
}

/// HLS 产物收口：TS 且本机有 ffmpeg 时转封装成 MP4；缺引擎/失败时原样返回 TS。
async fn prepare_hls_output(task_id: i64, task: &DownloadTaskEntity, merged: &Path) -> (PathBuf, String) {
    if !task.file_name.to_lowercase().ends_with(".ts") {
        return (merged.to_path_buf(), task.file_name.clone());
    }
    let mp4 = crate::context::merge_dir().join(format!("hls_{task_id}.mp4"));
    let remuxed = super::download::ffmpeg_muxer::remux_to_mp4(merged, &mp4, None).await;
    if remuxed && mp4.is_file() && mp4.metadata().map(|m| m.len()).unwrap_or(0) > 0 {
        // 去掉末尾 3 个字符（".ts"/".TS"），按字符处理避免非 ASCII 边界 panic
        let stem: String = task.file_name.chars().rev().skip(3).collect::<Vec<_>>().into_iter().rev().collect();
        return (mp4, format!("{stem}.mp4"));
    }
    let _ = std::fs::remove_file(&mp4);
    debug_log::log(task_id, "HLS 未转封装", "保留 TS 产物");
    (merged.to_path_buf(), task.file_name.clone())
}

// ---------------------------------------------------------------------------
// DASH 双轨合轨
// ---------------------------------------------------------------------------

/// DASH 双轨（音视频分离）下载 + 合轨，产物是一个普通 MP4。
/// 两轨并行 + 每轨多连接 Range 并发（B 站 CDN 单连接限速）；
/// 本路径不做分片级断点续传：暂停/失败后临时文件一律丢弃，恢复时整文件重下。
async fn dash_merge_download(
    task_id: i64,
    task: &DownloadTaskEntity,
    headers: &HashMap<String, String>,
    cancel: &Arc<AtomicBool>,
) -> Result<(), TaskFailure> {
    let merge_dir = crate::context::merge_dir();
    std::fs::create_dir_all(&merge_dir).map_err(|e| TaskFailure::Failed(format!("创建合并目录失败：{e}")))?;
    let video_file = merge_dir.join(format!("dash_video_{task_id}"));
    let audio_file = merge_dir.join(format!("dash_audio_{task_id}"));
    let merged_file = merge_dir.join(super::download::dash_muxer::dash_merged_file_name(task_id));
    let audio_headers = decode_headers(&task.merge_audio_headers_json, "download.mergeAudioHeaders");
    engine().set_stats(task_id, TaskStats { speed: 0, remain_millis: -1, chunk_count: 1, merge_percent: -1 });
    let result = async {
        let _ = std::fs::remove_file(&video_file);
        let _ = std::fs::remove_file(&audio_file);
        let _ = std::fs::remove_file(&merged_file);
        let video_total = get_total_size(&task.url, headers).await.unwrap_or(0);
        let audio_total = get_total_size(&task.merge_audio_url, &audio_headers).await.unwrap_or(0);
        let total = if video_total > 0 && audio_total > 0 { video_total + audio_total } else { 0 };
        let db = crate::db::global();
        let _ = db.task_update_progress(task_id, DownloadTaskEntity::STATUS_DOWNLOADING, 0, total);
        let progress = Arc::new(ProgressHub {
            task_id,
            cancel: cancel.clone(),
            engine: engine().clone(),
            downloaded: AtomicI64::new(0),
            total: AtomicI64::new(total),
            workers: AtomicI32::new(1),
            last_persist_at: AtomicI64::new(0),
            speed_recorder: Mutex::new(SpeedRecorder::new()),
            recent_speed_bps: AtomicI64::new(0),
            // 下载阶段只映射到 0~90%：把最后 10% 留给合轨
            report_scale: (9, 10),
        });
        // 两轨并行 + 每轨多连接：线程数按任务所属视频平台取并封顶
        let worker_platform = if task.platform.is_empty() { download_platform::VIDEO.to_string() } else { task.platform.clone() };
        let workers = crate::settings::SettingsRepository::new()
            .download_threads_for(&worker_platform)
            .min(DASH_WORKERS_CAP)
            .max(1);
        progress.workers.store(workers, Ordering::SeqCst);
        let parallel = video_total > 0 && audio_total > 0 && video_total + audio_total >= PARALLEL_MIN_BYTES;
        // 两轨并行（JoinSet 带身份标记：is_video 区分两路结果）
        let mut set = tokio::task::JoinSet::new();
        {
            let progress = progress.clone();
            let url = task.url.clone();
            let headers = headers.clone();
            let file = video_file.clone();
            set.spawn(async move {
                let ok = download_dash_track(task_id, &url, &file, &headers, video_total, parallel, workers, &progress).await;
                (true, ok)
            });
        }
        {
            let progress = progress.clone();
            let url = task.merge_audio_url.clone();
            let headers = audio_headers.clone();
            let file = audio_file.clone();
            set.spawn(async move {
                let ok = download_dash_track(task_id, &url, &file, &headers, audio_total, parallel, workers, &progress).await;
                (false, ok)
            });
        }
        let mut video_ok = false;
        let mut audio_ok = false;
        while let Some(joined) = set.join_next().await {
            if let Ok((is_video, ok)) = joined {
                if is_video {
                    video_ok = ok;
                } else {
                    audio_ok = ok;
                }
            }
        }
        if !video_ok {
            return Err(TaskFailure::Failed("视频轨下载失败（直链可能已过期）".to_string()));
        }
        if !audio_ok {
            return Err(TaskFailure::Failed("音轨下载失败（直链可能已过期，或需要独立的 Cookie）".to_string()));
        }
        if cancel.load(Ordering::SeqCst) {
            return Err(cancelled());
        }
        // 合轨阶段（90%~100%）：ffmpeg 为主（只重封装），缺引擎/失败时退回内置纯 Rust 合轨
        let mux_ratio = Arc::new(AtomicI64::new(0));
        let report_progress = progress.clone();
        let ratio_for_cb = mux_ratio.clone();
        let progress_cb: Option<Arc<dyn Fn(f64) + Send + Sync>> = Some(Arc::new(move |p: f64| {
            ratio_for_cb.store((p.clamp(0.0, 1.0) * 1000.0) as i64, Ordering::SeqCst);
            report_progress.engine.set_stats(
                report_progress.task_id,
                TaskStats { speed: 0, remain_millis: -1, chunk_count: 1, merge_percent: (p * 100.0) as i32 },
            );
        }));
        let mux_ok = match super::download::ffmpeg_muxer::mux_av(&video_file, &audio_file, &merged_file, progress_cb).await {
            Ok(()) => true,
            Err(_) => {
                debug_log::log(task_id, "合轨", "ffmpeg 不可用或失败，退回内置 Rust 合轨");
                super::download::dash_muxer::mux_to_path(&video_file, &audio_file, &merged_file).is_ok()
            }
        };
        if !mux_ok {
            return Err(TaskFailure::Failed("合轨失败（视频轨/音轨不是可解析的 MP4 分轨）".to_string()));
        }
        if cancel.load(Ordering::SeqCst) {
            return Err(cancelled());
        }
        if total > 0 {
            let _ = crate::db::global().task_update_progress(task_id, DownloadTaskEntity::STATUS_DOWNLOADING, total, total);
        }
        let Some(saved_path) = save_to_download_dir(&task.file_name, &merged_file, effective_save_dir(task).as_deref()) else {
            return Err(TaskFailure::Failed("保存到下载目录失败".to_string()));
        };
        let size = std::fs::metadata(&merged_file)
            .ok()
            .map(|m| m.len() as i64)
            .filter(|s| *s > 0)
            .unwrap_or(total);
        debug_log::log(task_id, "合轨完成", &format!("成品={size} 保存={}", saved_path.display()));
        finalize_completed_download(task_id, None, &[video_file.clone(), audio_file.clone()], &saved_path.to_string_lossy(), size);
        Ok(())
    }
    .await;
    // 临时文件一律清理：本路径不支持分片续传，半截文件下一轮也用不上
    let _ = std::fs::remove_file(&video_file);
    let _ = std::fs::remove_file(&audio_file);
    let _ = std::fs::remove_file(&merged_file);
    result
}

/// DASH 单轨下载：能切块就「多连接 Range 并发」，否则/被 CDN 忽略 Range 时回退单流。
async fn download_dash_track(
    task_id: i64,
    url: &str,
    target: &Path,
    headers: &HashMap<String, String>,
    total: i64,
    parallel: bool,
    workers: i32,
    progress: &Arc<ProgressHub>,
) -> bool {
    if parallel && total > 0 {
        match download_track_by_ranges(task_id, url, target, headers, total, workers, progress).await {
            Some(ok) => return ok,
            None => {
                debug_log::log(task_id, "DASH 分轨", "服务器忽略 Range，回退单流下载");
            }
        }
    }
    download_full(url, target, headers, total, progress).await.unwrap_or(false)
}

/// 把一个分轨按 workers 路并发写进 target（预分配长度）。
/// 动态块队列（谁先下完谁领下一块）+ 慢连接抢占看门狗。
/// 返回 Some(true/false) = 成功/失败；None = 服务器忽略 Range（调用方回退单流）。
async fn download_track_by_ranges(
    task_id: i64,
    url: &str,
    target: &Path,
    headers: &HashMap<String, String>,
    total: i64,
    workers: i32,
    progress: &Arc<ProgressHub>,
) -> Option<bool> {
    let chunk_bytes: i64 = if total > 512 * 1024 * 1024 {
        8 * 1024 * 1024
    } else if total > 128 * 1024 * 1024 {
        4 * 1024 * 1024
    } else {
        DASH_CHUNK_MIN
    };
    let chunk_count = (((total as f64) / chunk_bytes as f64).ceil() as i64).clamp(1, DASH_MAX_CHUNKS) as i32;
    // 均分一遍，避免最后一块特别小
    let per_chunk = ((total as f64) / chunk_count as f64).ceil() as i64;
    let worker_count = workers.min(chunk_count).max(1);
    let _ = std::fs::remove_file(target);
    if let Ok(file) = std::fs::OpenOptions::new().create(true).write(true).read(true).open(target) {
        file.set_len(total as u64).ok();
    }
    let next_index = Arc::new(AtomicI32::new(0));
    let range_ignored = Arc::new(AtomicI32::new(0));
    let failed = Arc::new(AtomicI32::new(0));
    let inflight: Arc<Mutex<HashMap<String, Arc<InflightChunk>>>> = Arc::new(Mutex::new(HashMap::new()));
    let mut set = tokio::task::JoinSet::new();
    let buffer_size = tuning().buffer_size;
    for worker_index in 0..worker_count {
        let url = url.to_string();
        let headers = headers.clone();
        let target = target.to_path_buf();
        let next_index = next_index.clone();
        let range_ignored = range_ignored.clone();
        let failed = failed.clone();
        let inflight = inflight.clone();
        let progress = progress.clone();
        set.spawn(async move {
            loop {
                if range_ignored.load(Ordering::SeqCst) > 0 || progress.cancelled() {
                    break;
                }
                let index = next_index.fetch_add(1, Ordering::SeqCst);
                if index >= chunk_count {
                    break;
                }
                let start = index as i64 * per_chunk;
                let end = (start + per_chunk).min(total) - 1;
                let diag_key = format!("dash{}", index + 1);
                let diag = InflightChunk::new(start, end - start + 1, worker_index);
                if let Ok(mut guard) = inflight.lock() {
                    guard.insert(diag_key.clone(), diag.clone());
                }
                let mut attempt = 0usize;
                loop {
                    let mut digest: Option<Sha256> = None;
                    let outcome = download_range_to_channel(
                        &url,
                        start,
                        end,
                        &target,
                        start,
                        &headers,
                        Some(&diag),
                        &mut digest,
                        &progress,
                        buffer_size,
                    )
                    .await;
                    match outcome {
                        Ok(ChunkOutcome::Ok) => break,
                        Ok(ChunkOutcome::RangeIgnored) => {
                            range_ignored.fetch_add(1, Ordering::SeqCst);
                            break;
                        }
                        Ok(ChunkOutcome::Failed) | Err(_) => {
                            attempt += 1;
                            if attempt >= DASH_CHUNK_ATTEMPTS {
                                failed.fetch_add(1, Ordering::SeqCst);
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(300 * attempt as u64)).await;
                        }
                    }
                }
                if let Ok(mut guard) = inflight.lock() {
                    guard.remove(&diag_key);
                }
            }
        });
    }
    // 看门狗：DASH 分轨与主下载路径同一套慢连接抢占阈值（单独 spawn，跑完 abort）
    let watchdog = {
        let inflight = inflight.clone();
        let progress = progress.clone();
        crate::client::spawn_core(async move {
            let run_start = now_millis();
            loop {
                tokio::time::sleep(Duration::from_millis(PREEMPT_TICK_MS)).await;
                if progress.cancelled() {
                    break;
                }
                sample_inflight_chunks(&inflight);
                preempt_slow_chunks(
                    task_id,
                    progress.downloaded.load(Ordering::SeqCst),
                    now_millis() - run_start,
                    worker_count,
                    &inflight,
                );
            }
        })
    };
    while set.join_next().await.is_some() {}
    watchdog.abort();
    let ok = if range_ignored.load(Ordering::SeqCst) > 0 {
        None
    } else if failed.load(Ordering::SeqCst) > 0 {
        Some(false)
    } else {
        Some(true)
    };
    // 失败/回退的残片一律丢掉：单流下载从 0 开始，留着只会误导
    if ok != Some(true) {
        let _ = std::fs::remove_file(target);
    }
    ok
}

// ---------------------------------------------------------------------------
// 动态照片（Motion Photo）合成下载
// ---------------------------------------------------------------------------

/// 动态照片合成下载：静图 + 动图资源 → 一个「会动的照片」文件。
/// ★ 降级策略：动图只是加分项 —— 动图下载/重封装/合成任一步失败都**不让任务失败**，
///   而是把静图原样存成普通图片并标记完成；静图本身下不下来才报 FAILED。
async fn motion_photo_download(
    task_id: i64,
    task: &DownloadTaskEntity,
    headers: &HashMap<String, String>,
    cancel: &Arc<AtomicBool>,
) -> Result<(), TaskFailure> {
    let merge_dir = crate::context::merge_dir();
    std::fs::create_dir_all(&merge_dir).map_err(|e| TaskFailure::Failed(format!("创建合并目录失败：{e}")))?;
    let still_file = merge_dir.join(format!("motion_still_{task_id}"));
    let video_file = merge_dir.join(format!("motion_video_{task_id}"));
    let remuxed_file = merge_dir.join(format!("motion_video_{task_id}.mp4"));
    let out_file = merge_dir.join(format!("motion_out_{task_id}"));
    engine().set_stats(task_id, TaskStats { speed: 0, remain_millis: -1, chunk_count: 1, merge_percent: -1 });
    // 微博动图的 motionUrl 可能是 `//video.weibo.com/...` 协议相对形态：
    // 直接喂 reqwest 会报 relative URL without a base —— 只补 https 前缀；
    // 不动 http://（本地/内网直链强制升级 https 反而会断）
    let normalize_web_url = |u: &str| -> String {
        let t = u.trim();
        match t.strip_prefix("//") {
            Some(rest) => format!("https://{rest}"),
            None => t.to_string(),
        }
    };
    let still_url = normalize_web_url(&task.url);
    let motion_url = normalize_web_url(&task.motion_url);
    let result: Result<(), TaskFailure> = async {
        let _ = std::fs::remove_file(&still_file);
        let _ = std::fs::remove_file(&video_file);
        let _ = std::fs::remove_file(&remuxed_file);
        let _ = std::fs::remove_file(&out_file);
        let still_total = get_total_size(&still_url, headers).await.unwrap_or(0);
        let motion_total = get_total_size(&motion_url, headers).await.unwrap_or(0);
        let total = if still_total > 0 && motion_total > 0 { still_total + motion_total } else { 0 };
        let db = crate::db::global();
        let _ = db.task_update_progress(task_id, DownloadTaskEntity::STATUS_DOWNLOADING, 0, total);
        let progress = Arc::new(ProgressHub {
            task_id,
            cancel: cancel.clone(),
            engine: engine().clone(),
            downloaded: AtomicI64::new(0),
            total: AtomicI64::new(total),
            workers: AtomicI32::new(1),
            last_persist_at: AtomicI64::new(0),
            speed_recorder: Mutex::new(SpeedRecorder::new()),
            recent_speed_bps: AtomicI64::new(0),
            // 下载阶段占 0~90%，最后 10% 留给「重封装 + 合成」
            report_scale: (9, 10),
        });
        // 静图是唯一兜底内容：拿不到就没有任何可保存的东西，只能按失败收尾
        let still_ok = download_full(&still_url, &still_file, headers, still_total, &progress)
            .await
            .map_err(map_cancelled)?;
        if !still_ok {
            return Err(TaskFailure::Failed("静图下载失败（直链可能已过期）".to_string()));
        }
        if cancel.load(Ordering::SeqCst) {
            return Err(cancelled());
        }
        // 动图这一段失败不致命：记下原因，后面走降级
        let motion_error: Option<String> = async {
            let motion_ok = download_full(&motion_url, &video_file, headers, motion_total, &progress).await;
            match motion_ok {
                Err(c) => c.message.clone(),
                Ok(false) => Some("动图资源下载失败（直链可能已过期）".to_string()),
                Ok(true) => None,
            }
        }
        .await;
        let motion_error = match motion_error {
            Some(e) => Some(e),
            None => {
                if cancel.load(Ordering::SeqCst) {
                    return Err(cancelled());
                }
                // 微博的动图是 QuickTime（.mov）：先换标准 mp4 容器再内嵌；失败就用原文件再试
                let motion_input = if needs_mp4_remux(&video_file, &motion_url) {
                    let remuxed = super::download::dash_muxer::remux_to_mp4(&video_file, &remuxed_file);
                    if remuxed {
                        remuxed_file.clone()
                    } else {
                        debug_log::log(task_id, "动图重封装", "失败，改用原文件继续尝试合成");
                        video_file.clone()
                    }
                } else {
                    video_file.clone()
                };
                match super::download::motion_photo::write(&still_file, &motion_input, &out_file).await {
                    Ok(()) => None,
                    Err(e) => Some(e),
                }
            }
        };
        if cancel.load(Ordering::SeqCst) {
            return Err(cancelled());
        }
        if total > 0 {
            let _ = crate::db::global().task_update_progress(task_id, DownloadTaskEntity::STATUS_DOWNLOADING, total, total);
        }
        let compose_missing = out_file.metadata().map(|m| m.len()).unwrap_or(0) == 0;
        let degraded_reason = motion_error.or_else(|| compose_missing.then(|| "合成产物为空".to_string()));
        let source = if degraded_reason.is_none() { &out_file } else { &still_file };
        if let Some(reason) = &degraded_reason {
            debug_log::log(task_id, "动图降级", &format!("合成失败，改为保存静图：{reason}"));
        }
        let Some(saved_path) = save_to_download_dir(&task.file_name, source, effective_save_dir(task).as_deref()) else {
            return Err(TaskFailure::Failed("保存到下载目录失败".to_string()));
        };
        let size = source.metadata().map(|m| m.len() as i64).unwrap_or(0);
        debug_log::log(task_id, "保存完成", &format!("文件名={} 大小={size} 降级={}", task.file_name, degraded_reason.is_some()));
        finalize_completed_download(task_id, None, &[still_file.clone(), video_file.clone()], &saved_path.to_string_lossy(), size);
        Ok(())
    }
    .await;
    // 临时文件一律清理
    let _ = std::fs::remove_file(&still_file);
    let _ = std::fs::remove_file(&video_file);
    let _ = std::fs::remove_file(&remuxed_file);
    let _ = std::fs::remove_file(&out_file);
    result
}

/// 动图资源是否需要先重封装成 MP4：URL 扩展名（微博是 .mov）+ 文头 ftyp 品牌（qt）。
fn needs_mp4_remux(file: &Path, url: &str) -> bool {
    let ext = url
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_lowercase();
    if !ext.is_empty() && ext != "mp4" && ext != "m4v" {
        return true;
    }
    let Ok(mut f) = std::fs::File::open(file) else {
        return true;
    };
    let mut head = [0u8; 12];
    if f.read_exact(&mut head).is_err() {
        return true;
    }
    if &head[4..8] != b"ftyp" {
        return true;
    }
    &head[8..12] == b"qt  "
}

// ---------------------------------------------------------------------------
// 实验性直写（缓存 0；目标目录 .yunx-*.part → 完成后改名）
// ---------------------------------------------------------------------------

/// 单线程直写：顺序写目标目录的 `.part`，完成校验大小后改名。
/// 暂停/失败保留 `.part`，下次按文件长度续传；服务器忽略 Range 时用完整 GET 从头写。
async fn run_direct_single(
    task_id: i64,
    task: &DownloadTaskEntity,
    headers: &HashMap<String, String>,
    total: Option<i64>,
    cancel: &Arc<AtomicBool>,
) -> Result<(), TaskFailure> {
    let loc = match prepare_direct_part(&task.file_name, effective_save_dir(task).as_deref(), task_id) {
        Some(loc) => loc,
        None => {
            // 目标目录不可建/路径过长：回退缓存分片模式重跑
            return Err(TaskFailure::DirectFallback("直写临时文件创建失败，已回退缓存分片模式".to_string()));
        }
    };
    let part = &loc.part_file;
    let db = crate::db::global();
    // 新任务若同名临时文件已存在（数据库重置/任务 id 复用），先删掉，避免误续传
    if task.direct_part.is_empty() && part.exists() {
        let _ = std::fs::remove_file(part);
    }
    if let Some(total) = total.filter(|t| *t > 0) {
        if part.metadata().map(|m| m.len()).unwrap_or(0) > total as u64 {
            let _ = std::fs::remove_file(part);
        }
    }
    let _ = db.task_update_direct(task_id, &part.to_string_lossy(), 1);
    let progress = Arc::new(ProgressHub {
        task_id,
        cancel: cancel.clone(),
        engine: engine().clone(),
        downloaded: AtomicI64::new(part.metadata().map(|m| m.len() as i64).unwrap_or(0)),
        total: AtomicI64::new(total.unwrap_or(0)),
        workers: AtomicI32::new(1),
        last_persist_at: AtomicI64::new(0),
        speed_recorder: Mutex::new(SpeedRecorder::new()),
        recent_speed_bps: AtomicI64::new(0),
        report_scale: (1, 1),
    });
    let initial = progress.downloaded.load(Ordering::SeqCst);
    if cancel.load(Ordering::SeqCst) {
        return Err(cancelled());
    }
    if let Some(total) = total.filter(|t| *t > 0)
        && initial >= total
    {
        // 上次已下完但没来得及改名（例如提交前崩溃）
        return commit_direct(task_id, part, &loc.dest_dir, &loc.final_name, total);
    }
    let end = total.filter(|t| *t > 0).map(|t| t - 1).unwrap_or(i64::MAX);
    let mut digest: Option<Sha256> = None;
    let outcome = download_chunk(&task.url, 0, end, part, headers, None, &mut digest, &progress, tuning().buffer_size)
        .await
        .map_err(|_| cancelled())?;
    let outcome = if outcome == ChunkOutcome::RangeIgnored {
        // 服务器忽略 Range：完整 GET 从头写
        progress.downloaded.store(0, Ordering::SeqCst);
        let _ = db.task_update_progress(task_id, DownloadTaskEntity::STATUS_DOWNLOADING, 0, total.unwrap_or(0));
        let ok = download_full(&task.url, part, headers, total.unwrap_or(-1), &progress)
            .await
            .map_err(|_| cancelled())?;
        if ok { ChunkOutcome::Ok } else { ChunkOutcome::Failed }
    } else {
        outcome
    };
    if cancel.load(Ordering::SeqCst) {
        return Err(cancelled());
    }
    if outcome != ChunkOutcome::Ok {
        return Err(TaskFailure::Failed("直写下载失败".to_string()));
    }
    if let Some(total) = total.filter(|t| *t > 0) {
        let actual = part.metadata().map(|m| m.len()).unwrap_or(0);
        if actual != total as u64 {
            return Err(TaskFailure::Failed(format!(
                "直写文件大小校验失败：期望 {total} 字节，实际 {actual} 字节（已保留临时文件可重试）"
            )));
        }
        return commit_direct(task_id, part, &loc.dest_dir, &loc.final_name, total);
    }
    commit_direct(task_id, part, &loc.dest_dir, &loc.final_name, 0)
}

/// 直写提交：改名 + 落 COMPLETED 一口气完成（暂停竞态不会留下双文件现场）。
fn commit_direct(task_id: i64, part: &Path, dest_dir: &Path, final_name: &str, total: i64) -> Result<(), TaskFailure> {
    let Some(saved) = commit_direct_part(part, dest_dir, final_name, total) else {
        return Err(TaskFailure::Failed("直写：无法创建最终文件（目标目录不可用或文件名冲突）".to_string()));
    };
    let _ = crate::db::global().task_update_direct(task_id, "", 0);
    debug_log::log(task_id, "直写完成", &format!("path={saved} size={total}"));
    finalize_completed_download(task_id, None, &[], &saved, total);
    Ok(())
}

/// 多线程直写：预分配目标目录的单个 `.part`，各 worker 按字节偏移并行写。
/// `.plan` 记录 total/分片数/分片大小；`.done` 只记录完整分片（index + SHA-256）；
/// 恢复时逐片重读校验，坏片/半片重下；提交前再逐片读一遍校验，然后改名。
async fn run_direct_multi(
    task_id: i64,
    task: &DownloadTaskEntity,
    headers: &HashMap<String, String>,
    total: i64,
    cancel: &Arc<AtomicBool>,
) -> Result<(), TaskFailure> {
    if total <= 0 {
        return Err(TaskFailure::Failed("多线程直写需要文件总大小".to_string()));
    }
    let Some(loc) = prepare_direct_part(&task.file_name, effective_save_dir(task).as_deref(), task_id) else {
        return Err(TaskFailure::DirectFallback("直写临时文件创建失败，已回退缓存分片模式".to_string()));
    };
    let part = loc.part_file.clone();
    let thread_count = threads_for(task).max(2);
    let is_xunlei = headers
        .get("User-Agent")
        .is_some_and(|ua| ua.to_lowercase().contains("xunlei"))
        || task.url.to_lowercase().contains("xunlei");
    let effective_threads = if is_xunlei { thread_count.min(RANGE_WORKERS_CAP) } else { thread_count };
    let workers = effective_threads.min(MAX_INFLIGHT_CHUNKS).max(1);
    // 先把临时文件路径落到 DB：即使预分配过程中进程崩溃，下次启动也能识别并续传/清理
    let db = crate::db::global();
    let _ = db.task_update_direct(task_id, &part.to_string_lossy(), 2);

    let existing_plan = read_direct_plan(&part);
    let reusable = existing_plan.filter(|p| p.total == total && p.chunk_count > 0 && p.chunk_size > 0);
    let chunk_count = reusable.as_ref().map(|p| p.chunk_count).unwrap_or_else(|| chunk_count_for(total, thread_count));
    let chunk_size = reusable
        .as_ref()
        .map(|p| p.chunk_size)
        .unwrap_or_else(|| ((total as f64) / chunk_count as f64).ceil() as i64);
    let plan = DirectPlan { total, chunk_count, chunk_size };
    if reusable.is_none() || !part.is_file() {
        delete_direct_part(Some(&part.to_string_lossy()));
        if let Ok(file) = std::fs::OpenOptions::new().create(true).write(true).read(true).open(&part) {
            file.set_len(total as u64).ok();
        }
        write_direct_plan(&part, &plan);
    } else if let Ok(file) = std::fs::OpenOptions::new().write(true).read(true).open(&part) {
        if file.metadata().map(|m| m.len()).unwrap_or(0) != total as u64 {
            file.set_len(total as u64).ok();
        }
    }

    let progress = Arc::new(ProgressHub {
        task_id,
        cancel: cancel.clone(),
        engine: engine().clone(),
        downloaded: AtomicI64::new(0),
        total: AtomicI64::new(total),
        workers: AtomicI32::new(workers),
        last_persist_at: AtomicI64::new(0),
        speed_recorder: Mutex::new(SpeedRecorder::new()),
        recent_speed_bps: AtomicI64::new(0),
        report_scale: (1, 1),
    });
    // 恢复：只保留「清单里有记录且重读校验通过」的分片
    let valid: Arc<Mutex<HashMap<i32, String>>> = Arc::new(Mutex::new(HashMap::new()));
    {
        let done = read_direct_done(&part);
        let mut verified: i64 = 0;
        let mut last_pct = -1i32;
        for (idx, hash) in &done {
            if cancel.load(Ordering::SeqCst) {
                return Err(cancelled());
            }
            if *idx < 0 || *idx >= chunk_count {
                continue;
            }
            let Some(range) = chunk_range(*idx, chunk_size, total) else { continue };
            let len = range.1 - range.0 + 1;
            if let Some(actual) = hash_range(&part, range.0, len) {
                if actual == *hash {
                    if let Ok(mut guard) = valid.lock() {
                        guard.insert(*idx, hash.clone());
                    }
                    verified += len;
                    let pct = ((verified * 100 / total) as i32).clamp(0, 100);
                    if pct != last_pct {
                        last_pct = pct;
                        engine().set_stats(task_id, TaskStats { speed: 0, remain_millis: -1, chunk_count: workers, merge_percent: pct });
                    }
                }
            }
        }
        if let Ok(guard) = valid.lock() {
            if guard.len() != done.len() {
                rewrite_direct_done(&part, &guard);
            }
        }
        progress.downloaded.store(verified, Ordering::SeqCst);
    }
    let _ = db.task_update_progress(task_id, DownloadTaskEntity::STATUS_DOWNLOADING, progress.downloaded.load(Ordering::SeqCst), total);

    // 下载缺失分片（worker 各持文件句柄按偏移写；完成一片记一片 .done）
    let next = Arc::new(AtomicI32::new(0));
    let failure: Arc<Mutex<Option<ChunkOutcome>>> = Arc::new(Mutex::new(None));
    let mut set = tokio::task::JoinSet::new();
    let buffer_size = tuning().buffer_size;
    for _ in 0..workers {
        let url = task.url.clone();
        let headers = headers.clone();
        let part = part.clone();
        let next = next.clone();
        let failure = failure.clone();
        let valid = valid.clone();
        let progress = progress.clone();
        set.spawn(async move {
            loop {
                if failure.lock().ok().and_then(|f| *f).is_some() || progress.cancelled() {
                    break;
                }
                let idx = next.fetch_add(1, Ordering::SeqCst);
                if idx >= chunk_count {
                    break;
                }
                if valid.lock().map(|v| v.contains_key(&idx)).unwrap_or(false) {
                    continue;
                }
                let Some(range) = chunk_range(idx, chunk_size, total) else { break };
                let mut digest: Option<Sha256> = None;
                let outcome = download_range_to_channel(
                    &url,
                    range.0,
                    range.1,
                    &part,
                    range.0,
                    &headers,
                    None,
                    &mut digest,
                    &progress,
                    buffer_size,
                )
                .await
                .unwrap_or(ChunkOutcome::Failed);
                if outcome == ChunkOutcome::Ok {
                    if let Some(digest) = digest.as_ref() {
                        let hex = hex::encode(digest.clone().finalize());
                        append_direct_done(&part, idx, &hex);
                        if let Ok(mut guard) = valid.lock() {
                            guard.insert(idx, hex);
                        }
                    }
                } else {
                    if let Ok(mut guard) = failure.lock() {
                        if guard.is_none() {
                            *guard = Some(outcome);
                        }
                    }
                    break;
                }
            }
        });
    }
    while set.join_next().await.is_some() {}
    if cancel.load(Ordering::SeqCst) {
        return Err(cancelled());
    }
    let fail = failure.lock().ok().and_then(|f| *f);
    if fail == Some(ChunkOutcome::RangeIgnored) {
        // 服务器不支持 Range：清掉直写临时文件，回退缓存分片重跑
        delete_direct_part(Some(&part.to_string_lossy()));
        let _ = db.task_update_direct(task_id, "", 0);
        return Err(TaskFailure::DirectFallback("服务器不支持 Range，已回退缓存分片模式".to_string()));
    }
    if fail.is_some() {
        return Err(TaskFailure::Failed("直写分片下载失败".to_string()));
    }
    let valid_count = valid.lock().map(|v| v.len()).unwrap_or(0);
    if valid_count != chunk_count as usize {
        return Err(TaskFailure::Failed(format!("直写分片未全部完成（{valid_count}/{chunk_count}）")));
    }

    // 提交前逐片重读校验（与缓存模式合并时逐片校验等价）
    {
        let expected = valid.lock().map(|g| g.clone()).unwrap_or_default();
        let mut verify_done: i64 = 0;
        let mut verify_pct = -1i32;
        for i in 0..chunk_count {
            if cancel.load(Ordering::SeqCst) {
                return Err(cancelled());
            }
            let range = chunk_range(i, chunk_size, total)
                .ok_or_else(|| TaskFailure::Failed(format!("直写分片区间异常：{i}")))?;
            let expected_hash = expected
                .get(&i)
                .ok_or_else(|| TaskFailure::Failed(format!("直写分片缺少校验记录：{i}")))?;
            let len = range.1 - range.0 + 1;
            let actual = hash_range(&part, range.0, len)
                .ok_or_else(|| TaskFailure::Failed(format!("直写文件读取失败（分片 {i}）")))?;
            if &actual != expected_hash {
                return Err(TaskFailure::Failed(format!("直写文件校验失败（分片 {i}，已保留临时文件可重试）")));
            }
            verify_done += len;
            let pct = ((verify_done * 100 / total) as i32).clamp(0, 100);
            if pct != verify_pct {
                verify_pct = pct;
                engine().set_stats(task_id, TaskStats { speed: 0, remain_millis: -1, chunk_count: workers, merge_percent: pct });
            }
        }
        if part.metadata().map(|m| m.len()).unwrap_or(0) != total as u64 {
            return Err(TaskFailure::Failed(format!(
                "直写文件大小校验失败：期望 {total} 字节，实际 {} 字节",
                part.metadata().map(|m| m.len()).unwrap_or(0)
            )));
        }
    }
    // ★ 改名提交 + 落 COMPLETED 一口气完成
    let Some(saved) = commit_direct_part(&part, &loc.dest_dir, &loc.final_name, total) else {
        return Err(TaskFailure::Failed("直写：无法创建最终文件（目标目录不可用或文件名冲突）".to_string()));
    };
    let _ = db.task_update_direct(task_id, "", 0);
    debug_log::log(task_id, "直写完成", &format!("path={saved} size={total} chunks={chunk_count}"));
    finalize_completed_download(task_id, None, &[], &saved, total);
    Ok(())
}

fn chunk_range(index: i32, chunk_size: i64, total: i64) -> Option<(i64, i64)> {
    let start = index as i64 * chunk_size;
    if start >= total {
        return None;
    }
    let end = (start + chunk_size - 1).min(total - 1);
    Some((start, end))
}

pub mod dash_muxer;
pub mod debug_log;
pub mod ffmpeg_muxer;
pub mod hls;
pub mod motion_photo;

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Once;

    /// 测试隔离兜底（历史入口）：真正的隔离由 context::raw_data_dir 的 cfg!(test)
    /// 分支保证——未设 YUNX_DESKTOP_DATA_DIR 时数据根自动落到
    /// /tmp/yunx-core-test-<pid>，无需也不允许 unsafe set_var（多线程测试下有 UB 风险，
    /// 且可能晚于 CTX 初始化把测试数据写进宿主真实目录）。
    static TEST_ENV: Once = Once::new();

    fn ensure_test_env() {
        TEST_ENV.call_once(|| {
            let dir = std::env::temp_dir().join(format!("yunx-core-dl-test-{}", std::process::id()));
            let _ = std::fs::create_dir_all(&dir);
        });
    }

    #[test]
    fn sanitize_name_rules() {
        assert_eq!(sanitize_name(r#"a/b\c:d*e?f"g<h>i|j"#), "a_b_c_d_e_f_g_h_i_j");
        assert_eq!(sanitize_name("  名字  "), "名字");
        assert_eq!(sanitize_name(&"x".repeat(200)).chars().count(), 120);
    }

    #[test]
    fn sanitize_path_traversal_rejected() {
        assert!(sanitize("../etc/passwd", "fallback").is_none());
        assert!(sanitize(" .. /etc/passwd", "fallback").is_none());
        assert!(sanitize("a/ . /b.txt", "fallback").is_none());
        assert!(sanitize("/abs/path", "fallback").is_none());
        assert!(sanitize("a/./b", "fallback").is_none());
        let safe = sanitize("文件夹A/子/文件.mp4", "fallback").unwrap();
        assert_eq!(safe.file_name, "文件.mp4");
        assert_eq!(safe.relative_directory, "文件夹A/子");
        // 以 '/' 结尾 = 只给了目录：名字用 fallback，目录保留
        let dir_only = sanitize("文件夹A/", "fallback.bin").unwrap();
        assert_eq!(dir_only.file_name, "fallback.bin");
        assert_eq!(dir_only.relative_directory, "文件夹A");
    }

    #[test]
    fn content_range_parsing() {
        assert_eq!(parse_content_range(Some("bytes 0-0/12345")), Some((0, 0, Some(12345))));
        assert_eq!(parse_content_range(Some("bytes 5-9/100")), Some((5, 9, Some(100))));
        assert_eq!(parse_content_range(Some("bytes 5-9/*")), Some((5, 9, None)));
        // 越界 / 乱序拒绝
        assert_eq!(parse_content_range(Some("bytes 9-5/100")), None);
        assert_eq!(parse_content_range(Some("bytes 5-9/9")), None);
        assert_eq!(parse_content_range(None), None);
        assert!(content_range_matches(Some("bytes 100-199/1000"), 100, Some(199)));
        assert!(!content_range_matches(Some("bytes 100-199/1000"), 101, Some(199)));
    }

    #[test]
    fn chunk_count_planning() {
        assert_eq!(chunk_count_for(0, 8), 1);
        // <5MB 也受 threads*8 与单片下限钳制：1MB/256K = 4 片
        assert_eq!(chunk_count_for(1 * 1024 * 1024, 8), 4);
        // 10MB / 256KB = 40 片：threads*8 与单片下限共同钳制
        assert_eq!(chunk_count_for(10 * 1024 * 1024, 8), 40);
        assert_eq!(chunk_count_for(10 * 1024 * 1024, 64), 40);
        // 大文件受 512 封顶
        assert_eq!(chunk_count_for(2 * 1024 * 1024 * 1024, 64), 512);
        // 小文件受 256KB 单片下限约束
        assert_eq!(chunk_count_for(300 * 1024, 32), 1);
    }

    #[test]
    fn elastic_allocator_skips_completed_and_shrinks_tail() {
        // total=1MB，弹性区从 0 开始，1 worker，chunk_size=1MB
        let allocator = ElasticAllocator::new(
            1024 * 1024,
            0,
            1,
            1024 * 1024,
            vec![(0, 256 * 1024 - 1)], // 已完成第一块
        );
        // 下一个块从 256K 开始（跳过已完成区间）；剩余 768K ≤ w*base → 尾部收缩成一块
        let (s, e) = allocator.take(0).unwrap();
        assert_eq!(s, 256 * 1024);
        assert_eq!(e, 1024 * 1024 - 1, "尾部收缩应让单块直接覆盖到文件尾");
        // 领完为止
        assert!(allocator.take(0).is_none());
    }

    #[test]
    fn elastic_allocator_base_block_clamped() {
        // 未知速度 → 用 chunk_size；超大速度 → 封顶 4MB
        let allocator = ElasticAllocator::new(100 * 1024 * 1024, 0, 2, 512 * 1024, vec![]);
        let (_, e) = allocator.take(0).unwrap();
        assert_eq!(e + 1, 512 * 1024, "未知速度沿用主池 chunk_size");
        let allocator = ElasticAllocator::new(100 * 1024 * 1024, 0, 2, 512 * 1024, vec![]);
        let (_, e) = allocator.take(100 * 1024 * 1024).unwrap();
        assert_eq!(e + 1, MAX_ELASTIC_BLOCK, "快连接单块封顶 4MB");
    }

    #[test]
    fn seg_range_parsing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seg_1024_2047.part");
        assert_eq!(parse_seg_range(&path), Some((1024, 2047)));
        let bad = dir.path().join("seg_abc.part");
        assert_eq!(parse_seg_range(&bad), None);
        let not_seg = dir.path().join("part_0");
        assert_eq!(parse_seg_range(&not_seg), None);
    }

    #[test]
    fn sanitize_resume_chunks_drops_invalid_overlapping_and_residual() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        assert!(!has_residual_chunks(d));
        // 主池: 2 片 × 100 字节 → [0, 100), [100, 200); 弹性区: [200, 500)
        std::fs::write(d.join("part_0"), vec![0u8; 60]).unwrap();
        std::fs::write(d.join("part_1"), vec![0u8; 150]).unwrap(); // 超长（>100）应删除
        std::fs::write(d.join("part_2"), vec![0u8; 10]).unwrap(); // 计划外应删除
        std::fs::write(d.join("part_bad"), vec![0u8; 10]).unwrap(); // 非法命名应删除
        // 弹性分片
        std::fs::write(d.join("seg_100_199.part"), vec![0u8; 100]).unwrap(); // 落在主池区应删除
        std::fs::write(d.join("seg_200_299.part"), vec![0u8; 100]).unwrap(); // 合法保留
        std::fs::write(d.join("seg_250_349.part"), vec![0u8; 100]).unwrap(); // 与 200..299 重叠应删除
        std::fs::write(d.join("seg_350_399.part"), vec![0u8; 20]).unwrap(); // 不完整应删除
        std::fs::write(d.join("seg_400_599.part"), vec![0u8; 200]).unwrap(); // 越界应删除
        std::fs::write(d.join("seg_bad.part"), vec![0u8; 10]).unwrap(); // 命名异常应删除
        assert!(has_residual_chunks(d));

        let (completed, downloaded) = sanitize_resume_chunks(1, d, 500, 100, 2, 200);
        assert_eq!(completed, vec![(200, 299)]);
        assert_eq!(downloaded, 160);
        assert!(d.join("part_0").exists());
        assert!(!d.join("part_1").exists());
        assert!(!d.join("part_2").exists());
        assert!(!d.join("part_bad").exists());
        assert!(!d.join("seg_100_199.part").exists());
        assert!(d.join("seg_200_299.part").exists());
        assert!(!d.join("seg_250_349.part").exists());
        assert!(!d.join("seg_350_399.part").exists());
        assert!(!d.join("seg_400_599.part").exists());
        assert!(!d.join("seg_bad.part").exists());

        // final_chunk_files 忽略非法命名的 seg_bad.part
        std::fs::write(d.join("seg_bad.part"), vec![0u8; 5]).unwrap();
        let merged = final_chunk_files(d, 2);
        let names: Vec<String> = merged
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["part_0", "part_1", "seg_200_299.part"]);
    }

    #[test]
    fn direct_plan_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("file.yunx-1.part");
        let plan = DirectPlan { total: 1000, chunk_count: 4, chunk_size: 250 };
        assert!(write_direct_plan(&part, &plan));
        assert_eq!(read_direct_plan(&part), Some(plan));
        append_direct_done(&part, 0, &"a".repeat(64));
        append_direct_done(&part, 2, &"b".repeat(64));
        let done = read_direct_done(&part);
        assert_eq!(done.len(), 2);
        assert_eq!(done.get(&0).map(String::as_str), Some("a".repeat(64).as_str()));
        let mut rewritten = HashMap::new();
        rewritten.insert(1, "c".repeat(64));
        rewrite_direct_done(&part, &rewritten);
        assert_eq!(read_direct_done(&part).len(), 1);
        // 坏行 / 短 hash 忽略
        std::fs::write(direct_done_file(&part), "xx short\n1 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n").unwrap();
        let done = read_direct_done(&part);
        assert_eq!(done.len(), 1);
    }

    #[test]
    fn hash_range_matches_sha256() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("data.bin");
        let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&file, &data).unwrap();
        let expected = crate::security::sha256_hex(&data[100..300]);
        assert_eq!(hash_range(&file, 100, 200).as_deref(), Some(expected.as_str()));
        // 越界读取返回 None
        assert_eq!(hash_range(&file, 900, 100000), None);
    }

    #[test]
    fn timestamped_name_dedup() {
        let first = timestamped_name("a.apk", 0);
        let second = timestamped_name("a.apk", 1);
        assert!(first.starts_with("a_") && first.ends_with(".apk"));
        assert!(second.starts_with("a_") && second.ends_with(".apk"));
        assert_ne!(first, second);
    }

    /// 引擎类测试共用进程全局单例，必须串行执行。
    static ENGINE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 回环 HTTP 服务器：支持 Range 的多线程下载测试夹具。
    async fn spawn_range_server(data: Vec<u8>) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>, Arc<AtomicI64>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let served = Arc::new(AtomicI64::new(0));
        let served_for_task = served.clone();
        let handle = crate::client::spawn_core(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let data = data.clone();
                let served = served_for_task.clone();
                tokio::spawn(async move {
                    let mut req = vec![0u8; 4096];
                    let n = socket.read(&mut req).await.unwrap_or(0);
                    let text = String::from_utf8_lossy(&req[..n]).to_string();
                    // HEAD（大小探测）只回头部 —— 多写 body 会污染连接池、破坏后续请求
                    let is_head = text.lines().next().is_some_and(|l| l.starts_with("HEAD "));
                    let range_line = text
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|l| l.split_once('='))
                        .map(|(_, v)| v.trim().to_string());
                    let (start, end) = match &range_line {
                        Some(spec) => {
                            let mut parts = spec.split('-');
                            let start = parts.next().and_then(|s| s.parse::<usize>().ok()).unwrap_or(0);
                            let end = parts
                                .next()
                                .and_then(|s| s.parse::<usize>().ok())
                                .unwrap_or(usize::MAX)
                                .min(data.len().saturating_sub(1));
                            (start, end)
                        }
                        None => (0, data.len().saturating_sub(1)),
                    };
                    if start >= data.len() {
                        let head = "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\n\r\n";
                        let _ = socket.write_all(head.as_bytes()).await;
                        return;
                    }
                    if !is_head {
                        served.fetch_add((end - start + 1) as i64, Ordering::SeqCst);
                    }
                    let slice = &data[start..=end];
                    let head = format!(
                        "HTTP/1.1 {} {}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n{}\r\n",
                        if range_line.is_some() { 206 } else { 200 },
                        if range_line.is_some() { "Partial Content" } else { "OK" },
                        slice.len(),
                        if range_line.is_some() {
                            // ★ Content-Range 行自带 \r\n（头末统一补空行；少了它 hyper 永远等不到头结束）
                            format!("Content-Range: bytes {}-{}/{}\r\n", start, end, data.len())
                        } else {
                            String::new()
                        }
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    if !is_head {
                        let _ = socket.write_all(slice).await;
                    }
                });
            }
        });
        (addr, handle, served)
    }

    // =====================================================================
    // 终审测试矩阵：端到端回环补强（平台/大小持久化、抢占回归、Range 忽略回退、
    // 未知大小流式、C2 多源、直写、DASH 合轨、MotionPhoto、on_complete 三路径、限速）
    // =====================================================================

    /// 测试专用设置仓库：指向 cfg(test) 数据根（与引擎全局同源）。
    fn test_settings() -> crate::settings::SettingsRepository {
        crate::settings::SettingsRepository::new()
    }

    /// 等 DB 里任务到达终态（COMPLETED / FAILED），返回最终任务。
    async fn wait_terminal(id: i64) -> DownloadTaskEntity {
        for _ in 0..600 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if let Some(t) = crate::db::global().task_get(id).ok().flatten() {
                if t.status == DownloadTaskEntity::STATUS_COMPLETED
                    || t.status == DownloadTaskEntity::STATUS_FAILED
                {
                    return t;
                }
            }
        }
        panic!("任务 {id} 应在 60s 内到达终态");
    }

    #[tokio::test]
    async fn enqueue_persists_platform_and_size_and_save_dir_fallback() {
        ensure_test_env();
        let _guard = ENGINE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_engine_for_test();
        let data: Vec<u8> = (0..(64u32 * 1024)).map(|i| (i % 251) as u8).collect();
        let (addr, _srv, _served) = spawn_range_server(data.clone()).await;
        // 全局下载目录设置（save_dir 空时应回退到这里）
        let global_dir = tempfile::tempdir().unwrap();
        test_settings().set_download_dir_uri(Some(&global_dir.path().to_string_lossy()));
        let id = enqueue(EnqueueArgs {
            url: format!("http://{addr}/f.bin"),
            file_name: "plat.bin".to_string(),
            size: data.len() as i64,
            platform: "xunlei".to_string(),
            save_dir: String::new(), // 空 = 回退全局设置
            ..Default::default()
        })
        .await
        .unwrap();
        // ★ 平台与已知大小必须落库（迅雷 8 线程上限 / total 列 / 调试页都依赖）
        let task = crate::db::global().task_get(id).unwrap().unwrap();
        assert_eq!(task.platform, "xunlei", "platform 必须持久化");
        assert_eq!(task.total_size, data.len() as i64, "已知大小必须持久化");
        let done = wait_terminal(id).await;
        assert_eq!(done.status, DownloadTaskEntity::STATUS_COMPLETED, "{}", done.error_msg);
        // 产物落在全局设置目录（effective_save_dir 回退生效）
        let saved = std::fs::read(&done.save_path).unwrap();
        assert_eq!(saved, data);
        assert!(
            Path::new(&done.save_path).starts_with(global_dir.path()),
            "空 save_dir 应回退全局下载目录设置：{}",
            done.save_path
        );
        test_settings().set_download_dir_uri(None);
    }

    /// 慢连接强制重连回归（终审 Bug #4）：首连接发一段后挂住，force_preempt_chunk
    /// 掐断后新连接无缝续传直至完成 —— 证明抢占标志正确清零、无无限重连。
    #[tokio::test]
    async fn loopback_force_preempt_resumes_and_completes() {
        ensure_test_env();
        let _guard = ENGINE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_engine_for_test();
        let data: Vec<u8> = (0..(256u32 * 1024)).map(|i| (i % 241) as u8).collect();
        // 服务器：首个「大区间 GET 分片」只发 8KB 后挂 60s（HEAD 探测与小探测不挂）；后续正常
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stuck_large = Arc::new(AtomicI64::new(0));
        let stuck_for_task = stuck_large.clone();
        let data_for_task = data.clone();
        let _srv = crate::client::spawn_core(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                let stuck = stuck_for_task.clone();
                let data = data_for_task.clone();
                tokio::spawn(async move {
                    let mut req = vec![0u8; 4096];
                    let n = socket.read(&mut req).await.unwrap_or(0);
                    let text = String::from_utf8_lossy(&req[..n]).to_string();
                    let is_head = text.lines().next().is_some_and(|l| l.starts_with("HEAD "));
                    let (start, end) = text
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|l| l.split_once('='))
                        .map(|(_, v)| v.trim().to_string())
                        .and_then(|spec| {
                            let mut it = spec.split('-');
                            let s = it.next().and_then(|x| x.parse::<usize>().ok()).unwrap_or(0);
                            let e = it.next().and_then(|x| x.parse::<usize>().ok()).unwrap_or(usize::MAX);
                            Some((s, e.min(data.len().saturating_sub(1))))
                        })
                        .unwrap_or((0, data.len().saturating_sub(1)));
                    let slice = &data[start..=end];
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {}-{}/{}\r\n\r\n",
                        slice.len(), start, end, data.len()
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    // 只挂「首个大区间的数据 GET」：探测（HEAD/小 Range）照常服务
                    let should_stick = !is_head
                        && slice.len() > 16 * 1024
                        && stuck.fetch_add(1, Ordering::SeqCst) == 0;
                    if should_stick {
                        let _ = socket.write_all(&slice[..8192]).await;
                        tokio::time::sleep(Duration::from_secs(60)).await;
                    } else if is_head {
                        // HEAD：只回头
                    } else {
                        let _ = socket.write_all(slice).await;
                    }
                });
            }
        });
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("d")).unwrap();
        let id = enqueue(EnqueueArgs {
            url: format!("http://{addr}/slow.bin"),
            file_name: "slow.bin".to_string(),
            platform: "generic".to_string(),
            save_dir: dir.path().join("d").to_string_lossy().to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
        // 等首连接写出一些字节（在飞表出现条目）
        let mut key = None;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let chunks = chunk_debug_snapshot(id);
            if let Some(first) = chunks.first() {
                key = Some(first.key.clone());
                break;
            }
        }
        let key = key.expect("应出现至少一路在飞分片");
        // 手动强制重连：掐断挂住的首连接
        let preempted = force_preempt_chunk(id, &key).await;
        assert!(preempted, "在飞分片应可被强制重连：{key}");
        let done = wait_terminal(id).await;
        assert_eq!(done.status, DownloadTaskEntity::STATUS_COMPLETED, "抢占后应无缝续传完成：{}", done.error_msg);
        let saved = std::fs::read(&done.save_path).unwrap();
        assert_eq!(saved, data, "续传产物字节必须 100% 一致");
    }

    /// 服务器忽略 Range（恒 200 全量）→ 引擎容忍 3 次后回退单流。
    #[tokio::test]
    async fn loopback_range_ignored_falls_back_to_single_stream() {
        ensure_test_env();
        let _guard = ENGINE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_engine_for_test();
        let data: Vec<u8> = (0..(128u32 * 1024)).map(|i| (i % 239) as u8).collect();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let data_for_task = data.clone();
        let _srv = crate::client::spawn_core(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                let data = data_for_task.clone();
                tokio::spawn(async move {
                    let mut req = vec![0u8; 4096];
                    let _n = socket.read(&mut req).await.unwrap_or(0);
                    // 无视 Range 头，恒 200 + 全量
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n\r\n",
                        data.len()
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&data).await;
                });
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let id = enqueue(EnqueueArgs {
            url: format!("http://{addr}/no-range.bin"),
            file_name: "no-range.bin".to_string(),
            platform: "generic".to_string(),
            save_dir: dir.path().to_string_lossy().to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
        let done = wait_terminal(id).await;
        assert_eq!(done.status, DownloadTaskEntity::STATUS_COMPLETED, "{}", done.error_msg);
        assert_eq!(std::fs::read(&done.save_path).unwrap(), data);
    }

    /// 未知总大小（无 Content-Length、连接关闭定界）流式下载。
    #[tokio::test]
    async fn loopback_unknown_size_streams_to_completion() {
        ensure_test_env();
        let _guard = ENGINE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_engine_for_test();
        let data: Vec<u8> = (0..(100u32 * 1024)).map(|i| (i % 199) as u8).collect();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let data_for_task = data.clone();
        let _srv = crate::client::spawn_core(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                let data = data_for_task.clone();
                tokio::spawn(async move {
                    let mut req = vec![0u8; 4096];
                    let _n = socket.read(&mut req).await.unwrap_or(0);
                    // 200 + 无 Content-Length + 写完即关（close-delimited body）
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n";
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&data).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let id = enqueue(EnqueueArgs {
            url: format!("http://{addr}/stream.bin"),
            file_name: "stream.bin".to_string(),
            platform: "generic".to_string(),
            save_dir: dir.path().to_string_lossy().to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
        let done = wait_terminal(id).await;
        assert_eq!(done.status, DownloadTaskEntity::STATUS_COMPLETED, "{}", done.error_msg);
        assert_eq!(std::fs::read(&done.save_path).unwrap(), data);
    }

    /// C2 多源轮换：主源 + 1 个备选源，两源都应服务过部分字节且产物一致。
    #[tokio::test]
    async fn loopback_multi_source_round_robin() {
        ensure_test_env();
        let _guard = ENGINE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_engine_for_test();
        let data: Vec<u8> = (0..(512u32 * 1024)).map(|i| (i % 251) as u8).collect();
        let (main_addr, _s1, main_served) = spawn_range_server(data.clone()).await;
        let (alt_addr, _s2, alt_served) = spawn_range_server(data.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let id = enqueue(EnqueueArgs {
            url: format!("http://{main_addr}/multi.bin"),
            file_name: "multi.bin".to_string(),
            platform: "quark".to_string(),
            save_dir: dir.path().to_string_lossy().to_string(),
            alt_sources: vec![(format!("http://{alt_addr}/multi.bin"), HashMap::new())],
            ..Default::default()
        })
        .await
        .unwrap();
        let done = wait_terminal(id).await;
        assert_eq!(done.status, DownloadTaskEntity::STATUS_COMPLETED, "{}", done.error_msg);
        assert_eq!(std::fs::read(&done.save_path).unwrap(), data);
        // 两源都实际服务过（分片在源间轮转）
        assert!(main_served.load(Ordering::SeqCst) > 0, "主源应服务过分片");
        assert!(alt_served.load(Ordering::SeqCst) > 0, "备选源应服务过分片");
    }

    /// 完成路径的 on_complete 触发 + 资源计数归零（终审 Bug #5/#6 回归）。
    #[tokio::test]
    async fn loopback_on_complete_fires_and_resources_drain_on_success() {
        ensure_test_env();
        let _guard = ENGINE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_engine_for_test();
        let data: Vec<u8> = (0..(64u32 * 1024)).map(|i| (i % 251) as u8).collect();
        let (addr, _srv, _served) = spawn_range_server(data.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let fired = Arc::new(AtomicI64::new(0));
        let fired_cb = fired.clone();
        let id = enqueue(EnqueueArgs {
            url: format!("http://{addr}/cb.bin"),
            file_name: "cb.bin".to_string(),
            platform: "generic".to_string(),
            save_dir: dir.path().to_string_lossy().to_string(),
            on_complete: Some(Arc::new(move || {
                fired_cb.fetch_add(1, Ordering::SeqCst);
            })),
            ..Default::default()
        })
        .await
        .unwrap();
        let done = wait_terminal(id).await;
        assert_eq!(done.status, DownloadTaskEntity::STATUS_COMPLETED);
        // 回调可能异步于状态落库，给一小段缓冲
        for _ in 0..50 {
            if fired.load(Ordering::SeqCst) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(fired.load(Ordering::SeqCst), 1, "完成路径必须触发一次 on_complete");
        // 资源计数归零（jobs 不泄漏、在飞计数不虚高）
        for _ in 0..50 {
            let snap = resource_debug_snapshot();
            if snap.as_ref().is_some_and(|r| r.active_tasks == 0 && r.inflight_used == 0) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let snap = resource_debug_snapshot().expect("资源快照");
        assert_eq!(snap.active_tasks, 0, "完成后 active_tasks 应归零");
        assert_eq!(snap.inflight_used, 0, "完成后 inflight_used 应归零");
    }

    /// 永久失败路径（404 + 重试 0）同样触发 on_complete（终审 Bug #5 回归）。
    #[tokio::test]
    async fn loopback_on_complete_fires_on_permanent_failure() {
        ensure_test_env();
        let _guard = ENGINE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_engine_for_test();
        // 直接 404 的服务器
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _srv = crate::client::spawn_core(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                tokio::spawn(async move {
                    let mut req = vec![0u8; 4096];
                    let _n = socket.read(&mut req).await.unwrap_or(0);
                    let _ = socket.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                });
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let prefs = crate::kv::named("settings");
        let old_retry = prefs.get("download_retry_count");
        prefs.put_int("download_retry_count", 0);
        let fired = Arc::new(AtomicI64::new(0));
        let fired_cb = fired.clone();
        let id = enqueue(EnqueueArgs {
            url: format!("http://{addr}/missing.bin"),
            file_name: "missing.bin".to_string(),
            platform: "generic".to_string(),
            save_dir: dir.path().to_string_lossy().to_string(),
            on_complete: Some(Arc::new(move || {
                fired_cb.fetch_add(1, Ordering::SeqCst);
            })),
            ..Default::default()
        })
        .await
        .unwrap();
        let done = wait_terminal(id).await;
        // ★ 先恢复重试设置再断言（防 panic 污染后续测试）
        match &old_retry {
            Some(v) => prefs.put("download_retry_count", v),
            None => prefs.remove("download_retry_count"),
        }
        assert_eq!(done.status, DownloadTaskEntity::STATUS_FAILED, "404 且重试 0 应最终失败");
        for _ in 0..50 {
            if fired.load(Ordering::SeqCst) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(fired.load(Ordering::SeqCst), 1, "最终失败路径必须触发 on_complete（清理云盘临时目录）");
    }

    /// DASH 双轨端到端：回环提供最小合法 fMP4 视频/音轨 → 合轨 → 输出合法 MP4。
    #[tokio::test]
    async fn loopback_dash_merge_end_to_end() {
        ensure_test_env();
        let _guard = ENGINE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_engine_for_test();
        use crate::download::dash_muxer::tests::{build_fragmented, moof_mdat};
        let video_frag = moof_mdat(1, 4, 10, 0x20, 0, 0x0200_0000, 0x100 | 0x200, 100, &(0..40u8).collect::<Vec<_>>());
        let audio_frag = moof_mdat(2, 4, 6, 0x20, 0, 0x0200_0000, 0x100 | 0x200, 100, &(100..124u8).collect::<Vec<_>>());
        let video = build_fragmented("vide", &[video_frag]);
        let audio = build_fragmented("soun", &[audio_frag]);
        let (v_addr, _s1, _) = spawn_range_server(video.clone()).await;
        let (a_addr, _s2, _) = spawn_range_server(audio.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let id = enqueue(EnqueueArgs {
            url: format!("http://{v_addr}/video.m4s"),
            file_name: "dash.mp4".to_string(),
            platform: "video_bilibili".to_string(),
            save_dir: dir.path().to_string_lossy().to_string(),
            merge_audio_url: format!("http://{a_addr}/audio.m4s"),
            ..Default::default()
        })
        .await
        .unwrap();
        let done = wait_terminal(id).await;
        assert_eq!(done.status, DownloadTaskEntity::STATUS_COMPLETED, "{}", done.error_msg);
        let out = std::fs::read(&done.save_path).unwrap();
        // 合法 MP4：ftyp 开头 + 含 moov + 两轨的样本字节序列都进了产物（box 结构允许与输入不同）
        assert_eq!(&out[4..8], b"ftyp", "产物应以 ftyp box 开头");
        assert!(out.windows(4).any(|w| w == b"moov"), "产物应含 moov box");
        let video_samples: Vec<u8> = (0..40u8).collect();
        let audio_samples: Vec<u8> = (100..124u8).collect();
        assert!(
            out.windows(video_samples.len()).any(|w| w == video_samples.as_slice()),
            "产物应包含视频轨全部样本字节"
        );
        assert!(
            out.windows(audio_samples.len()).any(|w| w == audio_samples.as_slice()),
            "产物应包含音轨全部样本字节"
        );
    }

    /// MotionPhoto 端到端：静图 + 动图合成动态照片（XMP + OPPO Exif + 尾部视频）。
    #[tokio::test]
    async fn loopback_motion_photo_end_to_end() {
        ensure_test_env();
        let _guard = ENGINE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_engine_for_test();
        // 静图：真实小 JPEG（image crate 生成）
        let img = image::RgbImage::from_fn(12, 10, |x, y| image::Rgb([(x * 8) as u8, (y * 8) as u8, 0x80]));
        let mut still = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut still), image::ImageFormat::Jpeg)
            .unwrap();
        // 动图：ftyp 开头的伪 MP4（needs_mp4_remux 认 ftyp 即当作 MP4 直传）
        let mut motion: Vec<u8> = Vec::new();
        motion.extend_from_slice(&12u32.to_be_bytes());
        motion.extend_from_slice(b"ftypisom");
        motion.extend(std::iter::repeat(0xA5u8).take(2048));
        let (s_addr, _s1, _) = spawn_range_server(still.clone()).await;
        let (m_addr, _s2, _) = spawn_range_server(motion.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let id = enqueue(EnqueueArgs {
            url: format!("http://{s_addr}/still.jpg"),
            file_name: "photo.jpg".to_string(),
            platform: "video_weibo".to_string(),
            save_dir: dir.path().to_string_lossy().to_string(),
            motion_url: format!("http://{m_addr}/motion.mp4"),
            ..Default::default()
        })
        .await
        .unwrap();
        let done = wait_terminal(id).await;
        assert_eq!(done.status, DownloadTaskEntity::STATUS_COMPLETED, "{}", done.error_msg);
        let out = std::fs::read(&done.save_path).unwrap();
        // JPEG 开头（SOI）
        assert_eq!(&out[..2], &[0xFF, 0xD8], "动态照片应以 JPEG SOI 开头");
        // 含 XMP MotionPhoto 目录（GCamera 命名空间标记）
        assert!(out.windows(22).any(|w| w.starts_with(b"GCamera:MotionPhoto")), "应含 XMP MotionPhoto 目录");
        // XMP + OPPO Exif 插入段确实存在：产物比「静图 + 动图」拼接连更长
        assert!(out.len() > still.len() + motion.len(), "XMP/Exif 插入段应存在（{} > {} + {}）", out.len(), still.len(), motion.len());
        // 尾部完整追加动图字节
        assert_eq!(&out[out.len() - motion.len()..], &motion[..], "动图视频应完整追加在尾部");
    }

    /// MotionPhoto 降级：动图 404 → 只存静图、任务仍完成。
    #[tokio::test]
    async fn loopback_motion_photo_fallback_on_missing_motion() {
        ensure_test_env();
        let _guard = ENGINE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_engine_for_test();
        let img = image::RgbImage::from_fn(8, 8, |x, _| image::Rgb([(x * 20) as u8, 0x40, 0x90]));
        let mut still = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut still), image::ImageFormat::Jpeg)
            .unwrap();
        let (s_addr, _s1, _) = spawn_range_server(still.clone()).await;
        // 动图服务器恒 404
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let m_addr = listener.local_addr().unwrap();
        let _s2 = crate::client::spawn_core(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                tokio::spawn(async move {
                    let mut req = vec![0u8; 4096];
                    let _n = socket.read(&mut req).await.unwrap_or(0);
                    let _ = socket.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                });
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let id = enqueue(EnqueueArgs {
            url: format!("http://{s_addr}/still2.jpg"),
            file_name: "photo2.jpg".to_string(),
            platform: "video_weibo".to_string(),
            save_dir: dir.path().to_string_lossy().to_string(),
            motion_url: format!("http://{m_addr}/gone.mp4"),
            ..Default::default()
        })
        .await
        .unwrap();
        let done = wait_terminal(id).await;
        assert_eq!(done.status, DownloadTaskEntity::STATUS_COMPLETED, "动图 404 应降级静图并完成：{}", done.error_msg);
        let out = std::fs::read(&done.save_path).unwrap();
        assert_eq!(&out[..2], &[0xFF, 0xD8]);
        assert!(out.len() >= still.len(), "至少包含完整静图");
    }

    /// 全局限速：256KB/s 下下载 512KB 至少耗时 ~1.5s（令牌桶生效且不卡死）。
    #[tokio::test]
    async fn loopback_global_speed_limit_throttles() {
        ensure_test_env();
        let _guard = ENGINE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_engine_for_test();
        let prefs = crate::kv::named("settings");
        let old_limit = prefs.get("download_speed_limit");
        let limit_bps: i64 = 256 * 1024;
        prefs.put_long("download_speed_limit", limit_bps);
        SPEED_LIMIT_BPS.store(limit_bps, Ordering::Relaxed);
        let data: Vec<u8> = (0..(512u32 * 1024)).map(|i| (i % 251) as u8).collect();
        let (addr, _srv, _served) = spawn_range_server(data.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        let id = enqueue(EnqueueArgs {
            url: format!("http://{addr}/limited.bin"),
            file_name: "limited.bin".to_string(),
            platform: "generic".to_string(),
            save_dir: dir.path().to_string_lossy().to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
        let done = wait_terminal(id).await;
        let elapsed = started.elapsed();
        // ★ 先恢复全局限速与设置再断言：断言失败 panic 时也不能把 256KB/s 留给后续测试
        SPEED_LIMIT_BPS.store(0, Ordering::Relaxed);
        match &old_limit {
            Some(v) => prefs.put("download_speed_limit", v),
            None => prefs.remove("download_speed_limit"),
        }
        assert_eq!(done.status, DownloadTaskEntity::STATUS_COMPLETED, "{}", done.error_msg);
        assert_eq!(std::fs::read(&done.save_path).unwrap(), data);
        // 512KB @ 256KB/s 理论 ≥ 2s；并发批量跑存在令牌补偿与调度抖动，
        // 阈值取理论值一半（1.0s）—— 仍能稳定区分「不限速」（本地回环 <0.5s）
        assert!(
            elapsed.as_secs_f64() >= 1.0,
            "限速应显著约束下载耗时（实际 {:.2}s）",
            elapsed.as_secs_f64()
        );
    }

    /// 实验性单线程直写：.part/.plan/.done 全流程 + 产物一致 + 临时清单清理。
    #[tokio::test]
    async fn loopback_direct_write_single_thread() {
        ensure_test_env();
        let _guard = ENGINE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_engine_for_test();
        let prefs = crate::kv::named("settings");
        let old_single = prefs.get("direct_write_single_thread");
        prefs.put_bool("direct_write_single_thread", true);
        let data: Vec<u8> = (0..(128u32 * 1024)).map(|i| (i % 233) as u8).collect();
        let (addr, _srv, _served) = spawn_range_server(data.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let save = dir.path().join("dw");
        std::fs::create_dir_all(&save).unwrap();
        let id = enqueue(EnqueueArgs {
            url: format!("http://{addr}/dw1.bin"),
            file_name: "dw1.bin".to_string(),
            platform: "generic".to_string(),
            save_dir: save.to_string_lossy().to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
        let done = wait_terminal(id).await;
        match &old_single {
            Some(v) => prefs.put("direct_write_single_thread", v),
            None => prefs.put_bool("direct_write_single_thread", false),
        }
        assert_eq!(done.status, DownloadTaskEntity::STATUS_COMPLETED, "{}", done.error_msg);
        assert_eq!(std::fs::read(&done.save_path).unwrap(), data);
        // 直写临时清单（.plan/.done）应随完成清理
        let part = PathBuf::from(&done.save_path).with_extension("yunx-1.part");
        assert!(!direct_done_file(&part).exists(), ".done 清单应清理");
    }

    /// 实验性多线程直写：>1 线程直写 .part + 逐片校验 + 产物一致。
    #[tokio::test]
    async fn loopback_direct_write_multi_thread() {
        ensure_test_env();
        let _guard = ENGINE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_engine_for_test();
        let prefs = crate::kv::named("settings");
        let old_multi = prefs.get("direct_write_multi_thread");
        let old_threads = prefs.get("download_threads");
        prefs.put_bool("direct_write_multi_thread", true);
        prefs.put_int("download_threads", 4);
        let data: Vec<u8> = (0..(512u32 * 1024)).map(|i| (i % 239) as u8).collect();
        let (addr, _srv, _served) = spawn_range_server(data.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let save = dir.path().join("dwm");
        std::fs::create_dir_all(&save).unwrap();
        let id = enqueue(EnqueueArgs {
            url: format!("http://{addr}/dw4.bin"),
            file_name: "dw4.bin".to_string(),
            size: data.len() as i64, // 直写多线程要求 total 已知（未知大小的流式不直写）
            platform: "generic".to_string(),
            save_dir: save.to_string_lossy().to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
        let done = wait_terminal(id).await;
        match &old_multi {
            Some(v) => prefs.put("direct_write_multi_thread", v),
            None => prefs.put_bool("direct_write_multi_thread", false),
        }
        match &old_threads {
            Some(v) => prefs.put("download_threads", v),
            None => prefs.remove("download_threads"),
        }
        assert_eq!(done.status, DownloadTaskEntity::STATUS_COMPLETED, "{}", done.error_msg);
        assert_eq!(std::fs::read(&done.save_path).unwrap(), data);
        let part = PathBuf::from(&done.save_path).with_extension("yunx-1.part");
        assert!(!part.exists(), "完成后 .part 临时文件应清理");
    }

        /// 真实回环 HTTP Range 多分片下载：enqueue → 轮询 DB 到完成 → 校验字节一致。
    #[tokio::test]
    async fn loopback_range_download_completes() {
        ensure_test_env();
        let _guard = ENGINE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let data: Vec<u8> = (0..(1024u32 * 512)).map(|i| (i % 251) as u8).collect(); // 512KB
        let (addr, _server, served) = spawn_range_server(data.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        // 引擎状态复位（并发测试互不污染）
        reset_engine_for_test();
        let save_dir = dir.path().join("downloads");
        std::fs::create_dir_all(&save_dir).unwrap();
        let id = enqueue(EnqueueArgs {
            url: format!("http://{addr}/file.bin"),
            file_name: "loopback.bin".to_string(),
            platform: "generic".to_string(),
            save_dir: save_dir.to_string_lossy().to_string(),
            ..Default::default()
        })
        .await
        .expect("入队应成功");
        // 轮询 DB 到完成（上限 30s）
        let mut task = None;
        for _ in 0..300 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if let Some(t) = crate::db::global().task_get(id).ok().flatten() {
                if t.status == DownloadTaskEntity::STATUS_COMPLETED {
                    task = Some(t);
                    break;
                }
                if t.status == DownloadTaskEntity::STATUS_FAILED {
                    panic!("任务失败：{}", t.error_msg);
                }
            }
        }
        let task = task.expect("任务应在 30s 内完成");
        assert!(!task.save_path.is_empty(), "完成时应有保存路径");
        let saved = std::fs::read(&task.save_path).expect("产物应可读");
        assert_eq!(saved, data, "产物字节应与源一致");
        assert_eq!(task.total_size, data.len() as i64);
        assert_eq!(task.downloaded_size, data.len() as i64);
        // 分片目录已清空
        assert!(!chunk_dir_of(id).exists());
        // 服务器确实分段服务过（多分片）
        let bytes_served = served.load(Ordering::SeqCst);
        assert!(bytes_served >= data.len() as i64, "至少完整服务一遍（实际 {bytes_served}）");
    }

    /// 暂停 → 续传：分片保留不重下（服务器累计发送量 ≈ 一份 + 暂停后增量）。
    #[tokio::test]
    async fn loopback_pause_resume_keeps_parts() {
        ensure_test_env();
        let _guard = ENGINE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // 2MB 数据：足够切出多分片，暂停时任务必然还在跑
        let data: Vec<u8> = (0..(1024u32 * 1024 * 2)).map(|i| (i % 251) as u8).collect();
        let (addr, _server, served) = spawn_range_server(data.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        reset_engine_for_test();
        let save_dir = dir.path().join("downloads");
        std::fs::create_dir_all(&save_dir).unwrap();
        let id = enqueue(EnqueueArgs {
            url: format!("http://{addr}/file.bin"),
            file_name: "pause_resume.bin".to_string(),
            platform: "generic".to_string(),
            save_dir: save_dir.to_string_lossy().to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
        // 等下载真正开始（磁盘上出现分片文件 —— served>0 只能证明探测请求已发生）
        let mut started = false;
        for _ in 0..200 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let has_parts = std::fs::read_dir(chunk_dir_of(id))
                .map(|it| {
                    it.flatten().any(|e| {
                        let name = e.file_name().to_string_lossy().to_string();
                        name.starts_with("part_") || (name.starts_with("seg_") && name.ends_with(".part"))
                    })
                })
                .unwrap_or(false);
            if has_parts && served.load(Ordering::SeqCst) > 0 {
                started = true;
                break;
            }
        }
        assert!(started, "下载应已开始");
        let result = pause(id).await;
        assert!(matches!(result, PauseResult::Paused));
        // 暂停后任务 PAUSED，分片目录仍在（有 part/seg 文件）
        let task = crate::db::global().task_get(id).ok().flatten().expect("任务应在库");
        assert_eq!(task.status, DownloadTaskEntity::STATUS_PAUSED);
        let chunk_dir = chunk_dir_of(id);
        let part_files: Vec<_> = std::fs::read_dir(&chunk_dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        let name = p.file_name().unwrap_or_default().to_string_lossy().to_string();
                        name.starts_with("part_") || (name.starts_with("seg_") && name.ends_with(".part"))
                    })
                    .collect()
            })
            .unwrap_or_default();
        assert!(!part_files.is_empty(), "暂停后应保留分片文件");
        let served_at_pause = served.load(Ordering::SeqCst);
        let disk_at_pause: i64 = part_files.iter().map(|p| p.metadata().map(|m| m.len() as i64).unwrap_or(0)).sum();
        assert!(disk_at_pause > 0, "磁盘上应有已收字节");
        // 已完成不可暂停 / 不存在不可暂停
        assert!(matches!(pause(id).await, PauseResult::AlreadyIdle | PauseResult::Paused));
        assert!(matches!(pause(999999).await, PauseResult::NotFound));
        // 续传：从已有分片继续，最终字节一致
        assert!(matches!(start(id).await, ResumeResult::Started));
        let mut done = None;
        for _ in 0..300 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if let Some(t) = crate::db::global().task_get(id).ok().flatten() {
                if t.status == DownloadTaskEntity::STATUS_COMPLETED {
                    done = Some(t);
                    break;
                }
                if t.status == DownloadTaskEntity::STATUS_FAILED {
                    panic!("续传失败：{}", t.error_msg);
                }
            }
        }
        let done = done.expect("续传后任务应完成");
        let saved = std::fs::read(&done.save_path).expect("产物应可读");
        assert_eq!(saved, data, "续传后产物字节应与源一致");
        // 断点生效：续传阶段服务器新发送的字节明显小于整份（至少省掉暂停前已收的一半）
        let served_after = served.load(Ordering::SeqCst);
        let resume_delta = served_after - served_at_pause;
        assert!(
            resume_delta < data.len() as i64 - disk_at_pause / 2,
            "续传不应重下整个文件（增量 {resume_delta}，整份 {}，暂停时磁盘 {disk_at_pause}）",
            data.len()
        );
        // 已完成任务拒绝重跑
        assert!(matches!(start(id).await, ResumeResult::AlreadyCompleted));
        // redownload 探测直链有效 → 新建任务成功
        assert!(redownload(id).await);
    }

    /// 任务不存在 / 删除清理。
    #[tokio::test]
    async fn start_missing_task_returns_not_found() {
        ensure_test_env();
        let _guard = ENGINE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_engine_for_test();
        assert!(matches!(start(987654321).await, ResumeResult::NotFound));
        remove(987654321, false).await;
    }

    fn reset_engine_for_test() {
        // 清内存态（jobs/chunk_maps/alt/callbacks）；等待既有任务退出
        if let Ok(mut jobs) = engine().jobs.lock() {
            for (_, job) in jobs.iter() {
                job.cancel.store(true, Ordering::SeqCst);
                job.handle.abort();
            }
            jobs.clear();
        }
        if let Ok(mut maps) = engine().chunk_maps.lock() {
            maps.clear();
        }
        if let Ok(mut forced) = engine().force_cache.lock() {
            forced.clear();
        }
        if let Ok(mut finalized) = engine().finalized.lock() {
            finalized.clear();
        }
        if let Ok(mut alts) = engine().alt_sources.lock() {
            alts.clear();
        }
        if let Ok(mut cbs) = engine().callbacks.lock() {
            cbs.clear();
        }
    }
}
