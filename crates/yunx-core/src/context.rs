//! 应用上下文门面（AppContext.kt 的 Rust 移植）。
//!
//! 目录分三层（后两层可在「设置 → 储存目录」里改，改完需重启生效）：
//! 1. `data_dir` 数据根目录：默认 `<用户目录>/.yunx-desktop`，可用 `YUNX_DESKTOP_DATA_DIR` 覆盖；
//! 2. `db_dir` 数据库目录：默认＝data_dir，放 `yunx.db` 与 `credential.key`（两者必须同处一地）；
//! 3. `cache_dir` 缓存根目录：默认＝`<dataDir>/cache`。
//!
//! 目录配置存在 settings KV（宿主提供，与数据目录无关）——否则「把数据目录搬走」之后就再也
//! 读不到「该去哪找数据」。启动时只读一次，改动天然是「重启后生效」。

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

use crate::kv::KeyValueStore;

#[derive(Debug, Clone)]
pub struct CtxDirs {
    pub data_dir: PathBuf,
    pub db_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub download_tmp_dir: PathBuf,
    pub merge_dir: PathBuf,
    pub files_dir: PathBuf,
    pub app_root_dir: PathBuf,
}

/// 偏好键（与 SettingsRepository 的 storage* 属性一一对应）。
pub const KEY_DB_DIR: &str = "storage_db_dir";
pub const KEY_CACHE_DIR: &str = "storage_cache_dir";
/// 迁移完成后待清理的旧目录（下次启动时删掉旧库文件 / 旧缓存目录）。
pub const KEY_DB_MIGRATED_FROM: &str = "storage_db_migrated_from";
pub const KEY_CACHE_MIGRATED_FROM: &str = "storage_cache_migrated_from";

static CTX: OnceLock<Arc<CtxDirs>> = OnceLock::new();

/// 数据根目录（未初始化全局上下文时也可安全求值）：环境变量优先，测试隔离靠它。
pub fn raw_data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("YUNX_DESKTOP_DATA_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    // 单测兜底：并行测试里 unsafe set_var 有 UB 风险、且可能晚于 CTX 初始化，
    // 这里保证 cfg(test) 下**绝不**落到宿主真实的 ~/.yunx-desktop
    if cfg!(test) {
        let fallback = std::env::temp_dir().join(format!("yunx-core-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&fallback);
        return fallback;
    }
    home_dir().join(".yunx-desktop")
}

fn home_dir() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// 初始化全局上下文（幂等；引擎启动时调用）。读取环境变量 + settings KV，建目录、
/// 迁移旧数据目录、清理「储存目录」搬迁后的旧位置残留。
pub fn init() -> &'static Arc<CtxDirs> {
    CTX.get_or_init(|| Arc::new(build_ctx()))
}

/// 获取全局上下文（未显式 init 时按同规则惰性构建）。
pub fn ctx() -> &'static Arc<CtxDirs> {
    init()
}

/// 测试辅助：直接指定数据根目录构建（不触碰真实用户目录）。
pub fn build_for_data_dir(data_dir: &Path) -> CtxDirs {
    let settings = crate::kv::named_at_data_dir("settings", data_dir);
    let db_dir = resolve_configured_dir(&settings, KEY_DB_DIR, &data_dir.to_path_buf());
    let cache_default = data_dir.join("cache");
    let cache_dir = resolve_configured_dir(&settings, KEY_CACHE_DIR, &cache_default);
    CtxDirs {
        download_tmp_dir: cache_dir.join("download_tmp"),
        merge_dir: cache_dir.join("merge"),
        files_dir: data_dir.join("files"),
        app_root_dir: app_root_dir(),
        data_dir: data_dir.to_path_buf(),
        db_dir,
        cache_dir,
    }
}

fn build_ctx() -> CtxDirs {
    let data_dir = raw_data_dir();
    migrate_legacy_data_dir(&data_dir);
    let dirs = build_for_data_dir(&data_dir);
    for d in [
        &dirs.data_dir,
        &dirs.db_dir,
        &dirs.cache_dir,
        &dirs.download_tmp_dir,
        &dirs.merge_dir,
        &dirs.files_dir,
    ] {
        let _ = std::fs::create_dir_all(d);
    }
    cleanup_migrated_storage(&dirs);
    dirs
}

/// 读取配置的目录；未配置或目录不可用（被删/无权限）时回退默认值，绝不让应用起不来。
fn resolve_configured_dir(settings: &Arc<KeyValueStore>, key: &str, default_dir: &Path) -> PathBuf {
    let raw = settings.get(key).unwrap_or_default().trim().to_string();
    if raw.is_empty() {
        return default_dir.to_path_buf();
    }
    let configured = PathBuf::from(&raw);
    if configured.is_dir() {
        return configured;
    }
    if std::fs::create_dir_all(&configured).is_ok() {
        return configured;
    }
    default_dir.to_path_buf()
}

/// 旧数据目录迁移：`~/.yunx-pc` → `~/.yunx-desktop`。仅在新目录不存在且未用环境变量覆盖时执行；
/// 整体改名（不复制，下载分片可能很大），改名失败则退回使用新建的空目录。
fn migrate_legacy_data_dir(data_dir: &Path) {
    if std::env::var("YUNX_DESKTOP_DATA_DIR").is_ok() {
        return;
    }
    if data_dir.exists() {
        return;
    }
    let legacy = home_dir().join(".yunx-pc");
    if !legacy.exists() {
        return;
    }
    if std::fs::rename(&legacy, data_dir).is_err() {
        return;
    }
    // 日志文件一并改名，避免迁移后旧日志成为游离文件
    let old_log = data_dir.join("files").join("yunx-pc.log");
    if old_log.is_file() {
        let _ = std::fs::rename(&old_log, data_dir.join("files").join("yunx-desktop.log"));
    }
}

/// 清理「储存目录」迁移后留下的旧文件（只在**下一次启动**做：搬迁当下旧库仍被本进程占用）。
/// 安全前提：只有新位置**确实可用**时才删旧位置；没删干净时保留「待清理」标记下次重试。
fn cleanup_migrated_storage(dirs: &CtxDirs) {
    let misc = crate::kv::named_at_data_dir("misc", &dirs.data_dir);
    // ---- 旧数据库位置：只删库文件与凭证密钥，绝不删目录 ----
    if let Some(old_db_raw) = misc.get(KEY_DB_MIGRATED_FROM) {
        let old_db_raw = old_db_raw.trim().to_string();
        if !old_db_raw.is_empty() {
            let old_dir = PathBuf::from(&old_db_raw);
            if same_dir(&old_dir, &dirs.db_dir) {
                let _ = misc.remove(KEY_DB_MIGRATED_FROM);
            } else if dirs.db_dir.join("yunx.db").is_file() && old_dir.join("yunx.db").is_file() {
                // 安全前提：新位置确实已就位（有 yunx.db）才允许删旧位置的库文件
                for name in ["yunx.db", "yunx.db-wal", "yunx.db-shm", "credential.key"] {
                    let _ = std::fs::remove_file(old_dir.join(name));
                }
                if !old_dir.join("yunx.db").exists() && !old_dir.join("credential.key").exists() {
                    let _ = misc.remove(KEY_DB_MIGRATED_FROM);
                }
            }
        }
    }
    // ---- 旧缓存位置：下载分片等，整棵删除（仅当确属本应用独占的缓存目录）----
    if let Some(old_cache_raw) = misc.get(KEY_CACHE_MIGRATED_FROM) {
        let old_cache_raw = old_cache_raw.trim().to_string();
        if !old_cache_raw.is_empty() {
            let old_dir = PathBuf::from(&old_cache_raw);
            let new_ready = dirs.cache_dir.is_dir() && dir_non_empty(&dirs.cache_dir);
            if same_dir(&old_dir, &dirs.cache_dir) {
                let _ = misc.remove(KEY_CACHE_MIGRATED_FROM);
            } else if old_dir.is_dir() && new_ready && can_delete_old_cache_dir(&old_dir, dirs) {
                if std::fs::remove_dir_all(&old_dir).is_ok() {
                    let _ = misc.remove(KEY_CACHE_MIGRATED_FROM);
                }
            } else if old_dir.is_dir() && new_ready {
                // 旧位置是盘符根 / 新目录的祖先 / 混着用户自己的文件：宁可留着旧缓存
                let _ = misc.remove(KEY_CACHE_MIGRATED_FROM);
            }
        }
    }
}

fn dir_non_empty(p: &Path) -> bool {
    std::fs::read_dir(p).map(|mut it| it.next().is_some()).unwrap_or(false)
}

/// 两个路径是否指向同一位置（canonicalize 失败时退回绝对路径比较）。
pub fn same_dir(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a.absolutize_fallback() == b.absolutize_fallback(),
    }
}

trait Absolutize {
    fn absolutize_fallback(&self) -> PathBuf;
}

impl Absolutize for Path {
    fn absolutize_fallback(&self) -> PathBuf {
        if self.is_absolute() {
            self.to_path_buf()
        } else {
            std::env::current_dir().unwrap_or_default().join(self)
        }
    }
}

/// 旧缓存目录能否整棵删除：不是盘符根、不是当前缓存/数据根/用户主目录/应用根目录的祖先、
/// 且顶层条目全部属于本应用（混着用户自己的文件就只保留）。
fn can_delete_old_cache_dir(old_dir: &Path, dirs: &CtxDirs) -> bool {
    let Ok(old_path) = old_dir.canonicalize() else {
        return false;
    };
    if old_path.parent().is_none() {
        return false;
    }
    let must_keep = [
        dirs.cache_dir.canonicalize().ok(),
        dirs.data_dir.canonicalize().ok(),
        home_dir().canonicalize().ok(),
        dirs.app_root_dir.canonicalize().ok(),
    ];
    if must_keep.iter().flatten().any(|p| p.starts_with(&old_path)) {
        return false;
    }
    match std::fs::read_dir(&old_path) {
        Ok(mut entries) => entries.all(|e| {
            e.map(|e| crate::security::is_owned_cache_entry(&e.file_name().to_string_lossy()))
                .unwrap_or(false)
        }),
        Err(_) => false,
    }
}

/// 应用根目录：便携版 = exe 所在目录；开发运行 = 工作目录。
fn app_root_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|p| p.to_path_buf()))
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

/// 便捷访问（对齐 Kotlin AppContext 属性）。
pub fn data_dir() -> PathBuf {
    ctx().data_dir.clone()
}
pub fn db_dir() -> PathBuf {
    ctx().db_dir.clone()
}
pub fn cache_dir() -> PathBuf {
    ctx().cache_dir.clone()
}
pub fn download_tmp_dir() -> PathBuf {
    ctx().download_tmp_dir.clone()
}
pub fn merge_dir() -> PathBuf {
    ctx().merge_dir.clone()
}
pub fn files_dir() -> PathBuf {
    ctx().files_dir.clone()
}

/// 独立的告警钩子（供测试观察目录清理行为；生产为空）。
pub static CLEANUP_LOG: OnceLock<RwLock<Vec<String>>> = OnceLock::new();

/// 「应用所在目录」预设对应的目标目录：`<应用根>/data`。
pub fn app_data_dir_preset() -> PathBuf {
    ctx().app_root_dir.join("data")
}

/// 「应用所在目录」预设对应的缓存目录：`<应用根>/data/cache`。
pub fn app_cache_dir_preset() -> PathBuf {
    ctx().app_root_dir.join("data").join("cache")
}

/// 供 StorageMigrator 记「旧位置待清理」用的 misc 存储。
pub fn misc_store() -> Arc<KeyValueStore> {
    crate::kv::named_at_data_dir("misc", &ctx().data_dir)
}

/// 迁移成功后记录「旧位置待清理」。
pub fn remember_cleanup_for_database(old_dir: &Path) {
    misc_store().put(KEY_DB_MIGRATED_FROM, &old_dir.to_string_lossy());
}

pub fn remember_cleanup_for_cache(old_dir: &Path) {
    misc_store().put(KEY_CACHE_MIGRATED_FROM, &old_dir.to_string_lossy());
}
