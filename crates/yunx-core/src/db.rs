//! 桌面版数据库（AppDatabase.kt + Daos/Entities/SecureAccountDaos 的 Rust 移植）。
//!
//! 库文件：`<dbDir>/yunx.db`，schema 即 Room v13 的最终形态（14 张表 + 全部 ALTER TABLE 迁移）。
//! 凭证列经 `FileCredentialCipher` AES-256-GCM 加密落库；解密失败**绝不删数据**（上游 #179），
//! 按 None 跳过该行；存量明文读出后透明重加密。

use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use rusqlite::Connection;

use crate::security::{CipherResult, DbEncryptionLevel, FileCredentialCipher};

// ---------------------------------------------------------------------------
// 实体（与 Kotlin Entities.kt 字段一一对应）
// ---------------------------------------------------------------------------

pub fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

macro_rules! cookie_account {
    ($name:ident) => {
        #[derive(Debug, Clone, Default, PartialEq)]
        pub struct $name {
            pub id: String,
            pub cookie: String,
            pub nickname: String,
            pub updated_at: i64,
            pub is_primary: bool,
            pub remark: String,
        }

        impl $name {
            pub fn new(id: &str, cookie: &str, nickname: &str) -> Self {
                Self {
                    id: id.to_string(),
                    cookie: cookie.to_string(),
                    nickname: nickname.to_string(),
                    updated_at: now_millis(),
                    is_primary: true,
                    remark: String::new(),
                }
            }
        }
    };
}

cookie_account!(QuarkAccount);
cookie_account!(UcAccount);
cookie_account!(BaiduAccount);
cookie_account!(Pan115Account);
cookie_account!(LanzouAccount);

#[derive(Debug, Clone, Default, PartialEq)]
pub struct XunleiAccount {
    pub id: String,
    pub access_token: String,
    pub refresh_token: String,
    pub device_id: String,
    pub captcha_token: String,
    pub nickname: String,
    /// 登录方式：空串 = App 通道；`webToken` = 网页登录（刷新必须换网页 OAuth 客户端）
    pub auth_type: String,
    pub updated_at: i64,
    pub is_primary: bool,
    pub remark: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct C139Account {
    pub id: String,
    pub cookie: String,
    pub nickname: String,
    pub authorization: String,
    pub updated_at: i64,
    pub is_primary: bool,
    pub remark: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Pan123Account {
    pub id: String,
    pub access_token: String,
    pub account: String,
    pub nickname: String,
    pub updated_at: i64,
    pub is_primary: bool,
    pub remark: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct GuangYaAccount {
    pub id: String,
    pub access_token: String,
    pub refresh_token: String,
    pub device_id: String,
    pub device_sign: String,
    pub account: String,
    pub nickname: String,
    pub updated_at: i64,
    pub is_primary: bool,
    pub remark: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ILanzouAccount {
    pub id: String,
    pub app_token: String,
    pub uuid: String,
    pub account: String,
    pub password: String,
    pub user_id: String,
    pub nickname: String,
    pub updated_at: i64,
    pub is_primary: bool,
    pub remark: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VideoAccount {
    pub id: String,
    pub platform: String,
    pub cookie: String,
    pub nickname: String,
    pub updated_at: i64,
    pub is_primary: bool,
    pub remark: String,
}

/// 下载任务（download_task 表，字段与 DownloadTaskEntity 一致）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DownloadTaskEntity {
    pub id: i64,
    pub url: String,
    pub file_name: String,
    pub total_size: i64,
    pub downloaded_size: i64,
    pub status: i32,
    pub error_msg: String,
    pub save_path: String,
    pub request_headers_json: String,
    pub chunk_count: i32,
    pub planned_total_size: i64,
    pub cleanup_id: String,
    pub platform: String,
    pub share_url: String,
    pub avg_speed: i64,
    pub engine_task_id: String,
    pub alt_sources_json: String,
    pub save_dir: String,
    pub direct_part: String,
    pub direct_mode: i32,
    pub merge_audio_url: String,
    pub merge_audio_headers_json: String,
    pub motion_url: String,
    pub threads: i32,
    pub create_time: i64,
}

impl DownloadTaskEntity {
    pub const STATUS_PENDING: i32 = 0;
    pub const STATUS_DOWNLOADING: i32 = 1;
    pub const STATUS_PAUSED: i32 = 2;
    pub const STATUS_COMPLETED: i32 = 3;
    pub const STATUS_FAILED: i32 = 4;

    pub fn status_text(status: i32) -> &'static str {
        match status {
            Self::STATUS_PENDING => "等待中",
            Self::STATUS_DOWNLOADING => "下载中",
            Self::STATUS_PAUSED => "已暂停",
            Self::STATUS_COMPLETED => "已完成",
            Self::STATUS_FAILED => "失败",
            _ => "未知",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct BookmarkEntity {
    pub id: i64,
    pub link: String,
    pub title: String,
    pub platform: String,
    pub pwd: String,
    pub category: String,
    pub create_time: i64,
}

impl BookmarkEntity {
    pub const DEFAULT_CATEGORY: &'static str = "未分类";
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LinkHistoryEntity {
    pub id: i64,
    pub url: String,
    pub title: String,
    pub platform: String,
    pub pwd: String,
    pub create_time: i64,
}

// ---------------------------------------------------------------------------
// Room v13 DDL（全新库直接建最终形态）
// ---------------------------------------------------------------------------

const ACCOUNT_TABLES: [&str; 10] = [
    "quark_account",
    "uc_account",
    "xunlei_account",
    "baidu_account",
    "c139_account",
    "pan123_account",
    "pan115_account",
    "guangya_account",
    "ilanzou_account",
    "lanzou_account",
];

const DDL: [&str; 14] = [
    "CREATE TABLE IF NOT EXISTS quark_account (id TEXT PRIMARY KEY NOT NULL, cookie TEXT NOT NULL, nickname TEXT NOT NULL, updatedAt INTEGER NOT NULL, isPrimary INTEGER NOT NULL DEFAULT 1, remark TEXT NOT NULL DEFAULT '')",
    "CREATE TABLE IF NOT EXISTS uc_account (id TEXT PRIMARY KEY NOT NULL, cookie TEXT NOT NULL, nickname TEXT NOT NULL, updatedAt INTEGER NOT NULL, isPrimary INTEGER NOT NULL DEFAULT 1, remark TEXT NOT NULL DEFAULT '')",
    "CREATE TABLE IF NOT EXISTS xunlei_account (id TEXT PRIMARY KEY NOT NULL, accessToken TEXT NOT NULL, refreshToken TEXT NOT NULL, deviceId TEXT NOT NULL, captchaToken TEXT NOT NULL, nickname TEXT NOT NULL, authType TEXT NOT NULL DEFAULT '', updatedAt INTEGER NOT NULL, isPrimary INTEGER NOT NULL DEFAULT 1, remark TEXT NOT NULL DEFAULT '')",
    "CREATE TABLE IF NOT EXISTS baidu_account (id TEXT PRIMARY KEY NOT NULL, cookie TEXT NOT NULL, nickname TEXT NOT NULL, updatedAt INTEGER NOT NULL, isPrimary INTEGER NOT NULL DEFAULT 1, remark TEXT NOT NULL DEFAULT '')",
    "CREATE TABLE IF NOT EXISTS c139_account (id TEXT PRIMARY KEY NOT NULL, cookie TEXT NOT NULL, nickname TEXT NOT NULL, authorization TEXT NOT NULL, updatedAt INTEGER NOT NULL, isPrimary INTEGER NOT NULL DEFAULT 1, remark TEXT NOT NULL DEFAULT '')",
    "CREATE TABLE IF NOT EXISTS pan123_account (id TEXT PRIMARY KEY NOT NULL, accessToken TEXT NOT NULL, account TEXT NOT NULL, nickname TEXT NOT NULL, updatedAt INTEGER NOT NULL, isPrimary INTEGER NOT NULL DEFAULT 1, remark TEXT NOT NULL DEFAULT '')",
    "CREATE TABLE IF NOT EXISTS pan115_account (id TEXT PRIMARY KEY NOT NULL, cookie TEXT NOT NULL, nickname TEXT NOT NULL, updatedAt INTEGER NOT NULL, isPrimary INTEGER NOT NULL DEFAULT 1, remark TEXT NOT NULL DEFAULT '')",
    "CREATE TABLE IF NOT EXISTS guangya_account (id TEXT PRIMARY KEY NOT NULL, accessToken TEXT NOT NULL, refreshToken TEXT NOT NULL, deviceId TEXT NOT NULL, deviceSign TEXT NOT NULL, account TEXT NOT NULL, nickname TEXT NOT NULL, updatedAt INTEGER NOT NULL, isPrimary INTEGER NOT NULL DEFAULT 1, remark TEXT NOT NULL DEFAULT '')",
    "CREATE TABLE IF NOT EXISTS ilanzou_account (id TEXT PRIMARY KEY NOT NULL, appToken TEXT NOT NULL, uuid TEXT NOT NULL, account TEXT NOT NULL, password TEXT NOT NULL, userId TEXT NOT NULL, nickname TEXT NOT NULL, updatedAt INTEGER NOT NULL, isPrimary INTEGER NOT NULL DEFAULT 1, remark TEXT NOT NULL DEFAULT '')",
    "CREATE TABLE IF NOT EXISTS lanzou_account (id TEXT PRIMARY KEY NOT NULL, cookie TEXT NOT NULL, nickname TEXT NOT NULL, updatedAt INTEGER NOT NULL, isPrimary INTEGER NOT NULL DEFAULT 1, remark TEXT NOT NULL DEFAULT '')",
    "CREATE TABLE IF NOT EXISTS video_account (id TEXT PRIMARY KEY NOT NULL, platform TEXT NOT NULL, cookie TEXT NOT NULL, nickname TEXT NOT NULL, updatedAt INTEGER NOT NULL, isPrimary INTEGER NOT NULL DEFAULT 1, remark TEXT NOT NULL DEFAULT '')",
    "CREATE TABLE IF NOT EXISTS download_task (id INTEGER PRIMARY KEY AUTOINCREMENT, url TEXT NOT NULL, fileName TEXT NOT NULL, totalSize INTEGER NOT NULL, downloadedSize INTEGER NOT NULL, status INTEGER NOT NULL, errorMsg TEXT NOT NULL, savePath TEXT NOT NULL, requestHeadersJson TEXT NOT NULL DEFAULT '{}', chunkCount INTEGER NOT NULL DEFAULT 0, plannedTotalSize INTEGER NOT NULL DEFAULT 0, cleanupId TEXT NOT NULL DEFAULT '', platform TEXT NOT NULL DEFAULT '', shareUrl TEXT NOT NULL DEFAULT '', avgSpeed INTEGER NOT NULL DEFAULT 0, engineTaskId TEXT NOT NULL DEFAULT '', altSourcesJson TEXT NOT NULL DEFAULT '', saveDir TEXT NOT NULL DEFAULT '', directPart TEXT NOT NULL DEFAULT '', directMode INTEGER NOT NULL DEFAULT 0, mergeAudioUrl TEXT NOT NULL DEFAULT '', mergeAudioHeadersJson TEXT NOT NULL DEFAULT '', motionUrl TEXT NOT NULL DEFAULT '', threads INTEGER NOT NULL DEFAULT 0, createTime INTEGER NOT NULL)",
    "CREATE TABLE IF NOT EXISTS bookmark (id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL, link TEXT NOT NULL, title TEXT NOT NULL, platform TEXT NOT NULL, pwd TEXT NOT NULL, category TEXT NOT NULL, createTime INTEGER NOT NULL)",
    "CREATE TABLE IF NOT EXISTS link_history (id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL, url TEXT NOT NULL, title TEXT NOT NULL, platform TEXT NOT NULL, pwd TEXT NOT NULL, createTime INTEGER NOT NULL)",
];

/// 高频查询列的二级索引（增量幂等：`CREATE INDEX IF NOT EXISTS`，不动表结构，
/// 对已存在的库与原版只读导入库均安全）。
/// - 任务/书签/历史的 createTime DESC：列表页按创建时间倒序是默认排序；
/// - download_task.status：状态分栏（下载中/已完成/失败）过滤；
/// - video_account(platform, isPrimary DESC, updatedAt DESC)：按平台取活跃账号。
const SECONDARY_INDEXES: [&str; 5] = [
    "CREATE INDEX IF NOT EXISTS idx_download_task_create_time ON download_task(createTime DESC)",
    "CREATE INDEX IF NOT EXISTS idx_download_task_status ON download_task(status)",
    "CREATE INDEX IF NOT EXISTS idx_bookmark_create_time ON bookmark(createTime DESC)",
    "CREATE INDEX IF NOT EXISTS idx_link_history_create_time ON link_history(createTime DESC)",
    "CREATE INDEX IF NOT EXISTS idx_video_account_platform_primary ON video_account(platform, isPrimary DESC, updatedAt DESC)",
];

/// 旧库缺列时的兜底 ALTER（已存在时忽略 duplicate column 错误）。
const MIGRATION_ALTERS: [&str; 11] = [
    "ALTER TABLE download_task ADD COLUMN shareUrl TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE download_task ADD COLUMN engineTaskId TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE download_task ADD COLUMN altSourcesJson TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE download_task ADD COLUMN saveDir TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE download_task ADD COLUMN directPart TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE download_task ADD COLUMN directMode INTEGER NOT NULL DEFAULT 0",
    "ALTER TABLE download_task ADD COLUMN mergeAudioUrl TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE download_task ADD COLUMN mergeAudioHeadersJson TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE download_task ADD COLUMN motionUrl TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE download_task ADD COLUMN threads INTEGER NOT NULL DEFAULT 0",
    "ALTER TABLE xunlei_account ADD COLUMN authType TEXT NOT NULL DEFAULT ''",
];

// ---------------------------------------------------------------------------
// AppDatabase
// ---------------------------------------------------------------------------

pub struct AppDatabase {
    conn: Arc<Mutex<Connection>>,
    cipher: FileCredentialCipher,
}

static GLOBAL_DB: OnceLock<Arc<AppDatabase>> = OnceLock::new();

/// 进程级单例（引擎用；目录来自全局 context）。
pub fn global() -> Arc<AppDatabase> {
    GLOBAL_DB.get_or_init(|| {
        let dirs = crate::context::ctx();
        Arc::new(
            open_with_legacy(&dirs.db_dir, &dirs.data_dir)
                .expect("打开 yunx.db 失败"),
        )
    })
    .clone()
}

/// 测试/隔离用：在指定目录打开（目录不存在则创建）。
/// legacy_data_dir 同传 db_dir —— 隔离库绝不回退读真实用户数据根的 credential.key。
pub fn open_at(db_dir: &Path) -> CipherResult<AppDatabase> {
    open_with_legacy(db_dir, db_dir)
}

/// 显式指定旧密钥回退目录的打开入口（global() 用 data_dir 兜底兼容老版本布局）。
pub fn open_with_legacy(db_dir: &Path, legacy_data_dir: &Path) -> CipherResult<AppDatabase> {
    let db_file = db_dir.join("yunx.db");
    if let Some(parent) = db_file.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建数据库目录失败: {e}"))?;
    }
    let path = db_file.to_string_lossy().to_string();

    // 3 次自愈打开：attempt 0 删 -shm；attempt 1 先备份 db/-wal 到 .bak-<ts> 再删 -wal。
    let mut last_error: Option<String> = None;
    for attempt in 0..3 {
        match open_connection(&path) {
            Ok(conn) => {
                return Ok(AppDatabase {
                    conn: Arc::new(Mutex::new(conn)),
                    cipher: FileCredentialCipher::at_dirs(
                        db_dir,
                        legacy_data_dir,
                        DbEncryptionLevel::from_id(
                            &crate::kv::named_at_data_dir("settings", legacy_data_dir)
                                .get_or("db_encryption_level", "normal"),
                        ),
                    ),
                });
            }
            Err(e) => {
                last_error = Some(e.clone());
                match attempt {
                    0 => {
                        let _ = std::fs::remove_file(format!("{path}-shm"));
                    }
                    1 => {
                        let ts = now_millis();
                        let _ = std::fs::copy(&path, format!("{path}.bak-{ts}"));
                        let _ = std::fs::copy(format!("{path}-wal"), format!("{path}-wal.bak-{ts}"));
                        let _ = std::fs::remove_file(format!("{path}-shm"));
                        let _ = std::fs::remove_file(format!("{path}-wal"));
                    }
                    _ => {}
                }
                std::thread::sleep(std::time::Duration::from_millis(300 * (attempt as u64 + 1)));
            }
        }
    }
    Err(last_error.unwrap_or_else(|| "database open failed".into()))
}

fn open_connection(path: &str) -> CipherResult<Connection> {
    let conn = Connection::open(path).map_err(|e| format!("打开数据库失败: {e}"))?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA busy_timeout=5000;
         PRAGMA synchronous=NORMAL;
         -- ★ wal_autocheckpoint=1 会每写 1 个 4KB 页就全量 checkpoint（写放大数倍）；
         --   1000 页（~4MB）才触发一次，StorageMigrator 拷贝前另有显式 TRUNCATE 兜底
         PRAGMA wal_autocheckpoint=1000;
         PRAGMA temp_store=MEMORY;
         PRAGMA cache_size=-16000;",
    )
    .map_err(|e| format!("设置 PRAGMA 失败: {e}"))?;
    for sql in DDL {
        conn.execute(sql, []).map_err(|e| format!("建表失败: {e}"))?;
    }
    for sql in SECONDARY_INDEXES {
        conn.execute(sql, [])
            .map_err(|e| format!("建索引失败: {e}"))?;
    }
    for sql in MIGRATION_ALTERS {
        // 列已存在（duplicate column）忽略
        let _ = conn.execute(sql, []);
    }
    for table in ACCOUNT_TABLES {
        let _ = conn.execute(&format!("ALTER TABLE {table} ADD COLUMN isPrimary INTEGER NOT NULL DEFAULT 1"), []);
        let _ = conn.execute(&format!("ALTER TABLE {table} ADD COLUMN remark TEXT NOT NULL DEFAULT ''"), []);
    }
    let _ = conn.execute("ALTER TABLE video_account ADD COLUMN isPrimary INTEGER NOT NULL DEFAULT 1", []);
    let _ = conn.execute("ALTER TABLE video_account ADD COLUMN remark TEXT NOT NULL DEFAULT ''", []);
    Ok(conn)
}

/// 把 WAL 里的已提交事务落回主库并截断（StorageMigrator 拷贝前用）。
pub fn checkpoint_wal_at(db_file: &Path) -> CipherResult<()> {
    let conn = Connection::open(db_file).map_err(|e| e.to_string())?;
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .map_err(|e| e.to_string())
}

impl AppDatabase {
    pub fn cipher(&self) -> &FileCredentialCipher {
        &self.cipher
    }

    fn with_conn<T>(&self, f: impl FnOnce(&Connection) -> CipherResult<T>) -> CipherResult<T> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        f(&guard)
    }

    pub fn checkpoint(&self) {
        let _ = self.with_conn(|c| {
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .map_err(|e| e.to_string())
        });
    }

    // ---------------- 通用账号表操作（加密装饰器内联在各方法里） ----------------

    /// 逐行解密；解密失败的行跳过（保留数据，按未登录处理），
    /// 存量明文行读出后透明重加密（对齐 SecureAccountDaos）。
    fn decrypt_field(&self, stored: &str, purpose: &str) -> Option<String> {
        if !FileCredentialCipher::is_encrypted(stored) {
            return Some(stored.to_string());
        }
        self.cipher.decrypt(stored, purpose).ok()
    }

    fn needs_reencrypt(stored: &str) -> bool {
        !FileCredentialCipher::is_encrypted(stored)
    }

    /// 通用 cookie 账号表读取（quark/uc/baidu/pan115/lanzou）。
    /// 先读原始行再在锁外解密/重加密（避免同线程重复加锁死锁）。
    fn load_cookie_accounts(&self, table: &str, purpose: &str) -> CipherResult<Vec<QuarkAccount>> {
        let raw: Vec<QuarkAccount> = self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(&format!("SELECT id, cookie, nickname, updatedAt, isPrimary, remark FROM `{table}` ORDER BY isPrimary DESC, updatedAt DESC"))
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(QuarkAccount {
                        id: row.get::<_, String>(0)?,
                        cookie: row.get::<_, String>(1)?,
                        nickname: row.get::<_, String>(2)?,
                        updated_at: row.get::<_, i64>(3)?,
                        is_primary: row.get::<_, i64>(4).map(|v| v != 0).unwrap_or(true),
                        remark: row.get::<_, String>(5).unwrap_or_default(),
                    })
                })
                .map_err(|e| e.to_string())?;
            Ok(rows.flatten().collect())
        })?;
        let mut out = Vec::new();
        for stored in raw {
            let needs = Self::needs_reencrypt(&stored.cookie);
            let Some(cookie) = self.decrypt_field(&stored.cookie, purpose) else {
                continue;
            };
            let mut plain = stored;
            plain.cookie = cookie;
            if needs {
                let _ = self.upsert_cookie_account(table, purpose, &plain);
            }
            out.push(plain);
        }
        Ok(out)
    }

    fn upsert_cookie_account(&self, table: &str, purpose: &str, account: &QuarkAccount) -> CipherResult<()> {
        let encrypted = if account.cookie.is_empty() {
            String::new()
        } else {
            self.cipher.encrypt(&account.cookie, purpose)?
        };
        self.with_conn(|conn| {
            if account.is_primary {
                let _ = conn.execute(&format!("UPDATE `{table}` SET isPrimary = 0"), []);
            }
            conn.execute(
                &format!(
                    "INSERT OR REPLACE INTO `{table}` (id, cookie, nickname, updatedAt, isPrimary, remark) VALUES (?,?,?,?,?,?)"
                ),
                rusqlite::params![
                    account.id,
                    encrypted,
                    account.nickname,
                    account.updated_at,
                    account.is_primary as i64,
                    account.remark
                ],
            )
            .map_err(|e| e.to_string())?;
            Self::ensure_primary_exists(conn, table, None)?;
            Ok(())
        })
    }

    fn ensure_primary_exists(conn: &Connection, table: &str, platform: Option<&str>) -> CipherResult<()> {
        let has_primary = if let Some(p) = platform {
            conn.query_row(
                &format!("SELECT COUNT(*) FROM `{table}` WHERE platform = ?1 AND isPrimary = 1"),
                rusqlite::params![p],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n > 0)
            .unwrap_or(false)
        } else {
            conn.query_row(
                &format!("SELECT COUNT(*) FROM `{table}` WHERE isPrimary = 1"),
                [],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n > 0)
            .unwrap_or(false)
        };
        if has_primary {
            return Ok(());
        }
        if let Some(p) = platform {
            conn.execute(
                &format!(
                    "UPDATE `{table}` SET isPrimary = 1 WHERE platform = ?1 AND id = (SELECT id FROM `{table}` WHERE platform = ?1 ORDER BY updatedAt DESC LIMIT 1)"
                ),
                rusqlite::params![p],
            )
            .map_err(|e| e.to_string())?;
        } else {
            conn.execute(
                &format!(
                    "UPDATE `{table}` SET isPrimary = 1 WHERE id = (SELECT id FROM `{table}` ORDER BY updatedAt DESC LIMIT 1)"
                ),
                [],
            )
            .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn set_primary(conn: &Connection, table: &str, id: &str, platform: Option<&str>) -> CipherResult<()> {
        if let Some(p) = platform {
            conn.execute(
                &format!("UPDATE `{table}` SET isPrimary = 0 WHERE platform = ?1"),
                rusqlite::params![p],
            )
            .map_err(|e| e.to_string())?;
            conn.execute(
                &format!("UPDATE `{table}` SET isPrimary = 1 WHERE platform = ?1 AND id = ?2"),
                rusqlite::params![p, id],
            )
            .map_err(|e| e.to_string())?;
        } else {
            conn.execute(&format!("UPDATE `{table}` SET isPrimary = 0"), [])
                .map_err(|e| e.to_string())?;
            conn.execute(
                &format!("UPDATE `{table}` SET isPrimary = 1 WHERE id = ?1"),
                rusqlite::params![id],
            )
            .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn update_remark_raw(conn: &Connection, table: &str, id: &str, remark: &str) -> CipherResult<()> {
        conn.execute(
            &format!("UPDATE `{table}` SET remark = ?1 WHERE id = ?2"),
            rusqlite::params![remark, id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn delete_by_id_raw(conn: &Connection, table: &str, id: &str) -> CipherResult<()> {
        conn.execute(
            &format!("DELETE FROM `{table}` WHERE id = ?1"),
            rusqlite::params![id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn primary_of(accounts: &[QuarkAccount]) -> Option<QuarkAccount> {
        accounts
            .iter()
            .find(|a| a.is_primary)
            .or_else(|| accounts.first())
            .cloned()
    }

    // ---- 夸克 ----
    pub fn quark_accounts(&self) -> CipherResult<Vec<QuarkAccount>> {
        self.load_cookie_accounts("quark_account", "quark.cookie")
    }
    pub fn quark_primary(&self) -> Option<QuarkAccount> {
        Self::primary_of(&self.quark_accounts().ok()?)
    }
    pub fn quark_upsert(&self, account: &QuarkAccount) -> CipherResult<()> {
        self.upsert_cookie_account("quark_account", "quark.cookie", account)
    }

    // ---- UC ----
    pub fn uc_accounts(&self) -> CipherResult<Vec<QuarkAccount>> {
        self.load_cookie_accounts("uc_account", "uc.cookie")
    }
    pub fn uc_primary(&self) -> Option<QuarkAccount> {
        Self::primary_of(&self.uc_accounts().ok()?)
    }
    pub fn uc_upsert(&self, account: &QuarkAccount) -> CipherResult<()> {
        self.upsert_cookie_account("uc_account", "uc.cookie", account)
    }

    // ---- 百度 ----
    pub fn baidu_accounts(&self) -> CipherResult<Vec<QuarkAccount>> {
        self.load_cookie_accounts("baidu_account", "baidu.cookie")
    }
    pub fn baidu_primary(&self) -> Option<QuarkAccount> {
        Self::primary_of(&self.baidu_accounts().ok()?)
    }
    pub fn baidu_upsert(&self, account: &QuarkAccount) -> CipherResult<()> {
        self.upsert_cookie_account("baidu_account", "baidu.cookie", account)
    }

    // ---- 115 ----
    pub fn pan115_accounts(&self) -> CipherResult<Vec<QuarkAccount>> {
        self.load_cookie_accounts("pan115_account", "pan115.cookie")
    }
    pub fn pan115_primary(&self) -> Option<QuarkAccount> {
        Self::primary_of(&self.pan115_accounts().ok()?)
    }
    pub fn pan115_upsert(&self, account: &QuarkAccount) -> CipherResult<()> {
        self.upsert_cookie_account("pan115_account", "pan115.cookie", account)
    }

    // ---- 蓝奏云 ----
    pub fn lanzou_accounts(&self) -> CipherResult<Vec<QuarkAccount>> {
        self.load_cookie_accounts("lanzou_account", "lanzou.cookie")
    }
    pub fn lanzou_primary(&self) -> Option<QuarkAccount> {
        Self::primary_of(&self.lanzou_accounts().ok()?)
    }
    pub fn lanzou_upsert(&self, account: &QuarkAccount) -> CipherResult<()> {
        self.upsert_cookie_account("lanzou_account", "lanzou.cookie", account)
    }

    // ---- 迅雷（4 个加密字段）----
    pub fn xunlei_accounts(&self) -> CipherResult<Vec<XunleiAccount>> {
        let raw: Vec<XunleiAccount> = self.with_conn(|conn| {
            let mut stmt = conn
                .prepare("SELECT id, accessToken, refreshToken, deviceId, captchaToken, nickname, authType, updatedAt, isPrimary, remark FROM xunlei_account ORDER BY isPrimary DESC, updatedAt DESC")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(XunleiAccount {
                        id: row.get(0)?,
                        access_token: row.get(1)?,
                        refresh_token: row.get(2)?,
                        device_id: row.get(3)?,
                        captcha_token: row.get(4)?,
                        nickname: row.get(5)?,
                        auth_type: row.get::<_, String>(6).unwrap_or_default(),
                        updated_at: row.get(7)?,
                        is_primary: row.get::<_, i64>(8).map(|v| v != 0).unwrap_or(true),
                        remark: row.get::<_, String>(9).unwrap_or_default(),
                    })
                })
                .map_err(|e| e.to_string())?;
            Ok(rows.flatten().collect())
        })?;
        let mut out = Vec::new();
        for stored in raw {
            let needs = Self::needs_reencrypt(&stored.access_token)
                || Self::needs_reencrypt(&stored.refresh_token)
                || Self::needs_reencrypt(&stored.device_id)
                || Self::needs_reencrypt(&stored.captcha_token);
            let (Some(at), Some(rt), Some(dev), Some(cap)) = (
                self.decrypt_field(&stored.access_token, "xunlei.accessToken"),
                self.decrypt_field(&stored.refresh_token, "xunlei.refreshToken"),
                self.decrypt_field(&stored.device_id, "xunlei.deviceId"),
                self.decrypt_field(&stored.captcha_token, "xunlei.captchaToken"),
            ) else {
                continue;
            };
            let mut plain = stored;
            plain.access_token = at;
            plain.refresh_token = rt;
            plain.device_id = dev;
            plain.captcha_token = cap;
            if needs {
                let _ = self.xunlei_upsert(&plain);
            }
            out.push(plain);
        }
        Ok(out)
    }

    pub fn xunlei_primary(&self) -> Option<XunleiAccount> {
        let accounts = self.xunlei_accounts().ok()?;
        accounts
            .iter()
            .find(|a| a.is_primary)
            .or_else(|| accounts.first())
            .cloned()
    }

    pub fn xunlei_upsert(&self, account: &XunleiAccount) -> CipherResult<()> {
        let enc = |v: &str, p: &str| -> CipherResult<String> {
            if v.is_empty() {
                Ok(String::new())
            } else {
                self.cipher.encrypt(v, p)
            }
        };
        let at = enc(&account.access_token, "xunlei.accessToken")?;
        let rt = enc(&account.refresh_token, "xunlei.refreshToken")?;
        let dev = enc(&account.device_id, "xunlei.deviceId")?;
        let cap = enc(&account.captcha_token, "xunlei.captchaToken")?;
        self.with_conn(|conn| {
            if account.is_primary {
                let _ = conn.execute("UPDATE xunlei_account SET isPrimary = 0", []);
            }
            conn.execute(
                "INSERT OR REPLACE INTO xunlei_account (id, accessToken, refreshToken, deviceId, captchaToken, nickname, authType, updatedAt, isPrimary, remark) VALUES (?,?,?,?,?,?,?,?,?,?)",
                rusqlite::params![
                    account.id,
                    at,
                    rt,
                    dev,
                    cap,
                    account.nickname,
                    account.auth_type,
                    account.updated_at,
                    account.is_primary as i64,
                    account.remark
                ],
            )
            .map_err(|e| e.to_string())?;
            Self::ensure_primary_exists(conn, "xunlei_account", None)?;
            Ok(())
        })
    }

    // ---- 139（cookie + authorization 双加密字段）----
    pub fn c139_accounts(&self) -> CipherResult<Vec<C139Account>> {
        let raw: Vec<C139Account> = self.with_conn(|conn| {
            let mut stmt = conn
                .prepare("SELECT id, cookie, nickname, authorization, updatedAt, isPrimary, remark FROM c139_account ORDER BY isPrimary DESC, updatedAt DESC")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(C139Account {
                        id: row.get(0)?,
                        cookie: row.get(1)?,
                        nickname: row.get(2)?,
                        authorization: row.get(3)?,
                        updated_at: row.get(4)?,
                        is_primary: row.get::<_, i64>(5).map(|v| v != 0).unwrap_or(true),
                        remark: row.get::<_, String>(6).unwrap_or_default(),
                    })
                })
                .map_err(|e| e.to_string())?;
            Ok(rows.flatten().collect())
        })?;
        let mut out = Vec::new();
        for stored in raw {
            let needs =
                Self::needs_reencrypt(&stored.cookie) || Self::needs_reencrypt(&stored.authorization);
            let (Some(cookie), Some(auth)) = (
                self.decrypt_field(&stored.cookie, "c139.cookie"),
                self.decrypt_field(&stored.authorization, "c139.authorization"),
            ) else {
                continue;
            };
            let mut plain = stored;
            plain.cookie = cookie;
            plain.authorization = auth;
            if needs {
                let _ = self.c139_upsert(&plain);
            }
            out.push(plain);
        }
        Ok(out)
    }

    pub fn c139_primary(&self) -> Option<C139Account> {
        let accounts = self.c139_accounts().ok()?;
        accounts
            .iter()
            .find(|a| a.is_primary)
            .or_else(|| accounts.first())
            .cloned()
    }

    pub fn c139_upsert(&self, account: &C139Account) -> CipherResult<()> {
        let enc = |v: &str, p: &str| -> CipherResult<String> {
            if v.is_empty() {
                Ok(String::new())
            } else {
                self.cipher.encrypt(v, p)
            }
        };
        let cookie = enc(&account.cookie, "c139.cookie")?;
        let auth = enc(&account.authorization, "c139.authorization")?;
        self.with_conn(|conn| {
            if account.is_primary {
                let _ = conn.execute("UPDATE c139_account SET isPrimary = 0", []);
            }
            conn.execute(
                "INSERT OR REPLACE INTO c139_account (id, cookie, nickname, authorization, updatedAt, isPrimary, remark) VALUES (?,?,?,?,?,?,?)",
                rusqlite::params![
                    account.id,
                    cookie,
                    account.nickname,
                    auth,
                    account.updated_at,
                    account.is_primary as i64,
                    account.remark
                ],
            )
            .map_err(|e| e.to_string())?;
            Self::ensure_primary_exists(conn, "c139_account", None)?;
            Ok(())
        })
    }

    // ---- 123 云盘 ----
    pub fn pan123_accounts(&self) -> CipherResult<Vec<Pan123Account>> {
        let raw: Vec<Pan123Account> = self.with_conn(|conn| {
            let mut stmt = conn
                .prepare("SELECT id, accessToken, account, nickname, updatedAt, isPrimary, remark FROM pan123_account ORDER BY isPrimary DESC, updatedAt DESC")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(Pan123Account {
                        id: row.get(0)?,
                        access_token: row.get(1)?,
                        account: row.get(2)?,
                        nickname: row.get(3)?,
                        updated_at: row.get(4)?,
                        is_primary: row.get::<_, i64>(5).map(|v| v != 0).unwrap_or(true),
                        remark: row.get::<_, String>(6).unwrap_or_default(),
                    })
                })
                .map_err(|e| e.to_string())?;
            Ok(rows.flatten().collect())
        })?;
        let mut out = Vec::new();
        for stored in raw {
            let needs = Self::needs_reencrypt(&stored.access_token);
            let Some(token) = self.decrypt_field(&stored.access_token, "pan123.accessToken") else {
                continue;
            };
            let mut plain = stored;
            plain.access_token = token;
            if needs {
                let _ = self.pan123_upsert(&plain);
            }
            out.push(plain);
        }
        Ok(out)
    }

    pub fn pan123_primary(&self) -> Option<Pan123Account> {
        let accounts = self.pan123_accounts().ok()?;
        accounts
            .iter()
            .find(|a| a.is_primary)
            .or_else(|| accounts.first())
            .cloned()
    }

    pub fn pan123_upsert(&self, account: &Pan123Account) -> CipherResult<()> {
        let token = if account.access_token.is_empty() {
            String::new()
        } else {
            self.cipher.encrypt(&account.access_token, "pan123.accessToken")?
        };
        self.with_conn(|conn| {
            if account.is_primary {
                let _ = conn.execute("UPDATE pan123_account SET isPrimary = 0", []);
            }
            conn.execute(
                "INSERT OR REPLACE INTO pan123_account (id, accessToken, account, nickname, updatedAt, isPrimary, remark) VALUES (?,?,?,?,?,?,?)",
                rusqlite::params![
                    account.id,
                    token,
                    account.account,
                    account.nickname,
                    account.updated_at,
                    account.is_primary as i64,
                    account.remark
                ],
            )
            .map_err(|e| e.to_string())?;
            Self::ensure_primary_exists(conn, "pan123_account", None)?;
            Ok(())
        })
    }

    // ---- 光鸭（4 个加密字段）----
    pub fn guangya_accounts(&self) -> CipherResult<Vec<GuangYaAccount>> {
        let raw: Vec<GuangYaAccount> = self.with_conn(|conn| {
            let mut stmt = conn
                .prepare("SELECT id, accessToken, refreshToken, deviceId, deviceSign, account, nickname, updatedAt, isPrimary, remark FROM guangya_account ORDER BY isPrimary DESC, updatedAt DESC")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(GuangYaAccount {
                        id: row.get(0)?,
                        access_token: row.get(1)?,
                        refresh_token: row.get(2)?,
                        device_id: row.get(3)?,
                        device_sign: row.get(4)?,
                        account: row.get(5)?,
                        nickname: row.get(6)?,
                        updated_at: row.get(7)?,
                        is_primary: row.get::<_, i64>(8).map(|v| v != 0).unwrap_or(true),
                        remark: row.get::<_, String>(9).unwrap_or_default(),
                    })
                })
                .map_err(|e| e.to_string())?;
            Ok(rows.flatten().collect())
        })?;
        let mut out = Vec::new();
        for stored in raw {
            let needs = Self::needs_reencrypt(&stored.access_token)
                || Self::needs_reencrypt(&stored.refresh_token)
                || Self::needs_reencrypt(&stored.device_id)
                || Self::needs_reencrypt(&stored.device_sign);
            let (Some(at), Some(rt), Some(dev), Some(sign)) = (
                self.decrypt_field(&stored.access_token, "guangya.accessToken"),
                self.decrypt_field(&stored.refresh_token, "guangya.refreshToken"),
                self.decrypt_field(&stored.device_id, "guangya.deviceId"),
                self.decrypt_field(&stored.device_sign, "guangya.deviceSign"),
            ) else {
                continue;
            };
            let mut plain = stored;
            plain.access_token = at;
            plain.refresh_token = rt;
            plain.device_id = dev;
            plain.device_sign = sign;
            if needs {
                let _ = self.guangya_upsert(&plain);
            }
            out.push(plain);
        }
        Ok(out)
    }

    pub fn guangya_primary(&self) -> Option<GuangYaAccount> {
        let accounts = self.guangya_accounts().ok()?;
        accounts
            .iter()
            .find(|a| a.is_primary)
            .or_else(|| accounts.first())
            .cloned()
    }

    pub fn guangya_upsert(&self, account: &GuangYaAccount) -> CipherResult<()> {
        let enc = |v: &str, p: &str| -> CipherResult<String> {
            if v.is_empty() {
                Ok(String::new())
            } else {
                self.cipher.encrypt(v, p)
            }
        };
        let at = enc(&account.access_token, "guangya.accessToken")?;
        let rt = enc(&account.refresh_token, "guangya.refreshToken")?;
        let dev = enc(&account.device_id, "guangya.deviceId")?;
        let sign = enc(&account.device_sign, "guangya.deviceSign")?;
        self.with_conn(|conn| {
            if account.is_primary {
                let _ = conn.execute("UPDATE guangya_account SET isPrimary = 0", []);
            }
            conn.execute(
                "INSERT OR REPLACE INTO guangya_account (id, accessToken, refreshToken, deviceId, deviceSign, account, nickname, updatedAt, isPrimary, remark) VALUES (?,?,?,?,?,?,?,?,?,?)",
                rusqlite::params![
                    account.id,
                    at,
                    rt,
                    dev,
                    sign,
                    account.account,
                    account.nickname,
                    account.updated_at,
                    account.is_primary as i64,
                    account.remark
                ],
            )
            .map_err(|e| e.to_string())?;
            Self::ensure_primary_exists(conn, "guangya_account", None)?;
            Ok(())
        })
    }

    // ---- 蓝奏云优享版（appToken + password 加密）----
    pub fn ilanzou_accounts(&self) -> CipherResult<Vec<ILanzouAccount>> {
        let raw: Vec<ILanzouAccount> = self.with_conn(|conn| {
            let mut stmt = conn
                .prepare("SELECT id, appToken, uuid, account, password, userId, nickname, updatedAt, isPrimary, remark FROM ilanzou_account ORDER BY isPrimary DESC, updatedAt DESC")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(ILanzouAccount {
                        id: row.get(0)?,
                        app_token: row.get(1)?,
                        uuid: row.get(2)?,
                        account: row.get(3)?,
                        password: row.get(4)?,
                        user_id: row.get(5)?,
                        nickname: row.get(6)?,
                        updated_at: row.get(7)?,
                        is_primary: row.get::<_, i64>(8).map(|v| v != 0).unwrap_or(true),
                        remark: row.get::<_, String>(9).unwrap_or_default(),
                    })
                })
                .map_err(|e| e.to_string())?;
            Ok(rows.flatten().collect())
        })?;
        let mut out = Vec::new();
        for stored in raw {
            let needs = Self::needs_reencrypt(&stored.app_token) || Self::needs_reencrypt(&stored.password);
            let (Some(app_token), Some(password)) = (
                self.decrypt_field(&stored.app_token, "ilanzou.appToken"),
                self.decrypt_field(&stored.password, "ilanzou.password"),
            ) else {
                continue;
            };
            let mut plain = stored;
            plain.app_token = app_token;
            plain.password = password;
            if needs {
                let _ = self.ilanzou_upsert(&plain);
            }
            out.push(plain);
        }
        Ok(out)
    }

    pub fn ilanzou_primary(&self) -> Option<ILanzouAccount> {
        let accounts = self.ilanzou_accounts().ok()?;
        accounts
            .iter()
            .find(|a| a.is_primary)
            .or_else(|| accounts.first())
            .cloned()
    }

    pub fn ilanzou_upsert(&self, account: &ILanzouAccount) -> CipherResult<()> {
        let enc = |v: &str, p: &str| -> CipherResult<String> {
            if v.is_empty() {
                Ok(String::new())
            } else {
                self.cipher.encrypt(v, p)
            }
        };
        let app_token = enc(&account.app_token, "ilanzou.appToken")?;
        let password = enc(&account.password, "ilanzou.password")?;
        self.with_conn(|conn| {
            if account.is_primary {
                let _ = conn.execute("UPDATE ilanzou_account SET isPrimary = 0", []);
            }
            conn.execute(
                "INSERT OR REPLACE INTO ilanzou_account (id, appToken, uuid, account, password, userId, nickname, updatedAt, isPrimary, remark) VALUES (?,?,?,?,?,?,?,?,?,?)",
                rusqlite::params![
                    account.id,
                    app_token,
                    account.uuid,
                    account.account,
                    password,
                    account.user_id,
                    account.nickname,
                    account.updated_at,
                    account.is_primary as i64,
                    account.remark
                ],
            )
            .map_err(|e| e.to_string())?;
            Self::ensure_primary_exists(conn, "ilanzou_account", None)?;
            Ok(())
        })
    }

    // ---- 视频账号（一表多平台，主账号按平台维护）----
    pub fn video_accounts(&self) -> CipherResult<Vec<VideoAccount>> {
        let raw: Vec<VideoAccount> = self.with_conn(|conn| {
            let mut stmt = conn
                .prepare("SELECT id, platform, cookie, nickname, updatedAt, isPrimary, remark FROM video_account ORDER BY platform ASC, isPrimary DESC, updatedAt DESC")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(VideoAccount {
                        id: row.get(0)?,
                        platform: row.get(1)?,
                        cookie: row.get(2)?,
                        nickname: row.get(3)?,
                        updated_at: row.get(4)?,
                        is_primary: row.get::<_, i64>(5).map(|v| v != 0).unwrap_or(false),
                        remark: row.get::<_, String>(6).unwrap_or_default(),
                    })
                })
                .map_err(|e| e.to_string())?;
            Ok(rows.flatten().collect())
        })?;
        let mut out = Vec::new();
        for stored in raw {
            let needs = Self::needs_reencrypt(&stored.cookie);
            let Some(cookie) = self.decrypt_field(&stored.cookie, "video.cookie") else {
                continue;
            };
            let mut plain = stored;
            plain.cookie = cookie;
            if needs {
                let _ = self.video_upsert(&plain);
            }
            out.push(plain);
        }
        Ok(out)
    }

    pub fn video_accounts_of(&self, platform: &str) -> CipherResult<Vec<VideoAccount>> {
        Ok(self
            .video_accounts()?
            .into_iter()
            .filter(|a| a.platform == platform)
            .collect())
    }

    pub fn video_active(&self, platform: &str) -> Option<VideoAccount> {
        let accounts = self.video_accounts_of(platform).ok()?;
        accounts
            .iter()
            .find(|a| a.is_primary)
            .or_else(|| accounts.first())
            .cloned()
    }

    pub fn video_upsert(&self, account: &VideoAccount) -> CipherResult<()> {
        let cookie = if account.cookie.is_empty() {
            String::new()
        } else {
            self.cipher.encrypt(&account.cookie, "video.cookie")?
        };
        self.with_conn(|conn| {
            if account.is_primary {
                let _ = conn.execute(
                    "UPDATE video_account SET isPrimary = 0 WHERE platform = ?1",
                    rusqlite::params![account.platform],
                );
            }
            conn.execute(
                "INSERT OR REPLACE INTO video_account (id, platform, cookie, nickname, updatedAt, isPrimary, remark) VALUES (?,?,?,?,?,?,?)",
                rusqlite::params![
                    account.id,
                    account.platform,
                    cookie,
                    account.nickname,
                    account.updated_at,
                    account.is_primary as i64,
                    account.remark
                ],
            )
            .map_err(|e| e.to_string())?;
            Self::ensure_primary_exists(conn, "video_account", Some(&account.platform))?;
            Ok(())
        })
    }

    pub fn video_set_primary(&self, platform: &str, id: &str) -> CipherResult<()> {
        self.with_conn(|conn| Self::set_primary(conn, "video_account", id, Some(platform)))
    }

    pub fn video_update_remark(&self, id: &str, remark: &str) -> CipherResult<()> {
        self.with_conn(|conn| Self::update_remark_raw(conn, "video_account", id, remark))
    }

    pub fn video_delete(&self, id: &str) -> CipherResult<()> {
        self.with_conn(|conn| {
            let platform: Option<String> = conn
                .query_row("SELECT platform FROM video_account WHERE id = ?1", rusqlite::params![id], |r| r.get(0))
                .ok();
            Self::delete_by_id_raw(conn, "video_account", id)?;
            if let Some(p) = platform {
                Self::ensure_primary_exists(conn, "video_account", Some(&p))?;
            }
            Ok(())
        })
    }

    pub fn video_clear_platform(&self, platform: &str) -> CipherResult<()> {
        self.with_conn(|conn| {
            conn.execute("DELETE FROM video_account WHERE platform = ?1", rusqlite::params![platform])
                .map_err(|e| e.to_string())?;
            Ok(())
        })
    }

    // ---- 通用账号目录（AccountDirectory：accounts_list / set_primary / remark / remove）----
    pub fn account_table_of(platform: &str) -> Option<&'static str> {
        Some(match platform {
            "quark" => "quark_account",
            "uc" => "uc_account",
            "xunlei" => "xunlei_account",
            "baidu" => "baidu_account",
            "c139" => "c139_account",
            "pan123" => "pan123_account",
            "pan115" => "pan115_account",
            "guangya" => "guangya_account",
            "ilanzou" => "ilanzou_account",
            "lanzou" => "lanzou_account",
            _ => return None,
        })
    }

    /// 账号目录行（公共字段；不暴露凭证）。
    pub fn directory_list(&self, platform: &str) -> CipherResult<Vec<(String, String, bool, String, i64)>> {
        let table = Self::account_table_of(platform).ok_or_else(|| format!("未知平台：{platform}"))?;
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT id, nickname, isPrimary, remark, updatedAt FROM `{table}` ORDER BY isPrimary DESC, updatedAt DESC"
                ))
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1).unwrap_or_default(),
                        row.get::<_, i64>(2).map(|v| v != 0).unwrap_or(true),
                        row.get::<_, String>(3).unwrap_or_default(),
                        row.get::<_, i64>(4)?,
                    ))
                })
                .map_err(|e| e.to_string())?;
            Ok(rows.flatten().collect())
        })
    }

    pub fn directory_set_primary(&self, platform: &str, id: &str) -> CipherResult<()> {
        let table = Self::account_table_of(platform).ok_or_else(|| format!("未知平台：{platform}"))?;
        self.with_conn(|conn| Self::set_primary(conn, table, id, None))
    }

    pub fn directory_set_remark(&self, platform: &str, id: &str, remark: &str) -> CipherResult<()> {
        let table = Self::account_table_of(platform).ok_or_else(|| format!("未知平台：{platform}"))?;
        self.with_conn(|conn| Self::update_remark_raw(conn, table, id, remark))
    }

    pub fn directory_remove(&self, platform: &str, id: &str) -> CipherResult<()> {
        let table = Self::account_table_of(platform).ok_or_else(|| format!("未知平台：{platform}"))?;
        self.with_conn(|conn| {
            Self::delete_by_id_raw(conn, table, id)?;
            Self::ensure_primary_exists(conn, table, None)?;
            Ok(())
        })
    }

    // ---------------- 下载任务 ----------------

    fn row_to_task(row: &rusqlite::Row<'_>) -> rusqlite::Result<DownloadTaskEntity> {
        Ok(DownloadTaskEntity {
            id: row.get("id")?,
            url: row.get("url")?,
            file_name: row.get("fileName")?,
            total_size: row.get("totalSize")?,
            downloaded_size: row.get("downloadedSize")?,
            status: row.get("status")?,
            error_msg: row.get("errorMsg")?,
            save_path: row.get("savePath")?,
            request_headers_json: row.get("requestHeadersJson")?,
            chunk_count: row.get("chunkCount")?,
            planned_total_size: row.get("plannedTotalSize")?,
            cleanup_id: row.get("cleanupId")?,
            platform: row.get("platform")?,
            share_url: row.get("shareUrl")?,
            avg_speed: row.get("avgSpeed")?,
            engine_task_id: row.get("engineTaskId")?,
            alt_sources_json: row.get("altSourcesJson")?,
            save_dir: row.get("saveDir")?,
            direct_part: row.get("directPart")?,
            direct_mode: row.get("directMode")?,
            merge_audio_url: row.get("mergeAudioUrl")?,
            merge_audio_headers_json: row.get("mergeAudioHeadersJson")?,
            motion_url: row.get("motionUrl")?,
            threads: row.get("threads")?,
            create_time: row.get("createTime")?,
        })
    }

    pub fn task_insert(&self, task: &DownloadTaskEntity) -> CipherResult<i64> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO download_task(url,fileName,totalSize,downloadedSize,status,errorMsg,savePath,requestHeadersJson,chunkCount,plannedTotalSize,cleanupId,platform,shareUrl,avgSpeed,engineTaskId,altSourcesJson,saveDir,directPart,directMode,mergeAudioUrl,mergeAudioHeadersJson,motionUrl,threads,createTime) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
                rusqlite::params![
                    task.url,
                    task.file_name,
                    task.total_size,
                    task.downloaded_size,
                    task.status,
                    task.error_msg,
                    task.save_path,
                    task.request_headers_json,
                    task.chunk_count,
                    task.planned_total_size,
                    task.cleanup_id,
                    task.platform,
                    task.share_url,
                    task.avg_speed,
                    task.engine_task_id,
                    task.alt_sources_json,
                    task.save_dir,
                    task.direct_part,
                    task.direct_mode,
                    task.merge_audio_url,
                    task.merge_audio_headers_json,
                    task.motion_url,
                    task.threads,
                    task.create_time
                ],
            )
            .map_err(|e| e.to_string())?;
            Ok(conn.last_insert_rowid())
        })
    }

    pub fn task_get(&self, id: i64) -> CipherResult<Option<DownloadTaskEntity>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare("SELECT * FROM download_task WHERE id = ?1")
                .map_err(|e| e.to_string())?;
            let mut rows = stmt.query(rusqlite::params![id]).map_err(|e| e.to_string())?;
            match rows.next().map_err(|e| e.to_string())? {
                Some(row) => Ok(Some(Self::row_to_task(row).map_err(|e| e.to_string())?)),
                None => Ok(None),
            }
        })
    }

    pub fn task_list_all(&self) -> CipherResult<Vec<DownloadTaskEntity>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare("SELECT * FROM download_task ORDER BY createTime DESC")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |row| Self::row_to_task(row))
                .map_err(|e| e.to_string())?;
            Ok(rows.flatten().collect())
        })
    }

    pub fn task_update_progress(&self, id: i64, status: i32, downloaded: i64, total: i64) -> CipherResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE download_task SET status = ?1, downloadedSize = ?2, totalSize = ?3 WHERE id = ?4",
                rusqlite::params![status, downloaded, total, id],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
        })
    }

    pub fn task_update_plan(&self, id: i64, chunk_count: i32, total: i64) -> CipherResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE download_task SET chunkCount = ?1, plannedTotalSize = ?2 WHERE id = ?3",
                rusqlite::params![chunk_count, total, id],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
        })
    }

    pub fn task_update_request_headers(&self, id: i64, headers_json: &str) -> CipherResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE download_task SET requestHeadersJson = ?1 WHERE id = ?2",
                rusqlite::params![headers_json, id],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
        })
    }

    pub fn task_mark_interrupted_as_paused(&self) -> CipherResult<()> {
        self.with_conn(|conn| {
            conn.execute("UPDATE download_task SET status = 2 WHERE status = 1 OR status = 0", [])
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }

    pub fn task_update_status(&self, id: i64, status: i32) -> CipherResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE download_task SET status = ?1 WHERE id = ?2",
                rusqlite::params![status, id],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
        })
    }

    pub fn task_update_error(&self, id: i64, error_msg: &str) -> CipherResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE download_task SET errorMsg = ?1 WHERE id = ?2",
                rusqlite::params![error_msg, id],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
        })
    }

    pub fn task_complete(&self, id: i64, status: i32, save_path: &str, avg_speed: i64) -> CipherResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE download_task SET status = ?1, savePath = ?2, avgSpeed = ?3, downloadedSize = CASE WHEN totalSize > 0 THEN totalSize ELSE downloadedSize END WHERE id = ?4",
                rusqlite::params![status, save_path, avg_speed, id],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
        })
    }

    pub fn task_delete(&self, id: i64) -> CipherResult<()> {
        self.with_conn(|conn| {
            conn.execute("DELETE FROM download_task WHERE id = ?1", rusqlite::params![id])
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }

    pub fn task_update_engine_task_id(&self, id: i64, engine_task_id: &str) -> CipherResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE download_task SET engineTaskId = ?1 WHERE id = ?2",
                rusqlite::params![engine_task_id, id],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
        })
    }

    pub fn task_update_direct(&self, id: i64, part_path: &str, mode: i32) -> CipherResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE download_task SET directPart = ?1, directMode = ?2 WHERE id = ?3",
                rusqlite::params![part_path, mode, id],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
        })
    }

    pub fn task_update_file_name(&self, id: i64, name: &str) -> CipherResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE download_task SET fileName = ?1 WHERE id = ?2",
                rusqlite::params![name, id],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
        })
    }

    pub fn task_repair_completed_progress(&self) -> CipherResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE download_task SET downloadedSize = totalSize WHERE status = 3 AND totalSize > 0 AND downloadedSize < totalSize",
                [],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
        })
    }

    // ---------------- 收藏与历史 ----------------

    pub fn bookmark_list(&self) -> CipherResult<Vec<BookmarkEntity>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare("SELECT id, link, title, platform, pwd, category, createTime FROM bookmark ORDER BY createTime DESC")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(BookmarkEntity {
                        id: row.get(0)?,
                        link: row.get(1)?,
                        title: row.get(2)?,
                        platform: row.get(3)?,
                        pwd: row.get(4)?,
                        category: row.get(5)?,
                        create_time: row.get(6)?,
                    })
                })
                .map_err(|e| e.to_string())?;
            Ok(rows.flatten().collect())
        })
    }

    pub fn bookmark_insert(&self, bookmark: &BookmarkEntity) -> CipherResult<i64> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO bookmark(link,title,platform,pwd,category,createTime) VALUES(?,?,?,?,?,?)",
                rusqlite::params![
                    bookmark.link,
                    bookmark.title,
                    bookmark.platform,
                    bookmark.pwd,
                    bookmark.category,
                    bookmark.create_time
                ],
            )
            .map_err(|e| e.to_string())?;
            Ok(conn.last_insert_rowid())
        })
    }

    pub fn bookmark_update_category(&self, id: i64, category: &str) -> CipherResult<usize> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE bookmark SET category = ?1 WHERE id = ?2",
                rusqlite::params![category, id],
            )
            .map_err(|e| e.to_string())
        })
    }

    pub fn bookmark_delete(&self, id: i64) -> CipherResult<()> {
        self.with_conn(|conn| {
            conn.execute("DELETE FROM bookmark WHERE id = ?1", rusqlite::params![id])
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }

    pub fn history_list(&self) -> CipherResult<Vec<LinkHistoryEntity>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare("SELECT id, url, title, platform, pwd, createTime FROM link_history ORDER BY createTime DESC")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(LinkHistoryEntity {
                        id: row.get(0)?,
                        url: row.get(1)?,
                        title: row.get(2)?,
                        platform: row.get(3)?,
                        pwd: row.get(4)?,
                        create_time: row.get(5)?,
                    })
                })
                .map_err(|e| e.to_string())?;
            Ok(rows.flatten().collect())
        })
    }

    pub fn history_insert(&self, entity: &LinkHistoryEntity) -> CipherResult<i64> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO link_history(url,title,platform,pwd,createTime) VALUES(?,?,?,?,?)",
                rusqlite::params![
                    entity.url,
                    entity.title,
                    entity.platform,
                    entity.pwd,
                    entity.create_time
                ],
            )
            .map_err(|e| e.to_string())?;
            Ok(conn.last_insert_rowid())
        })
    }

    pub fn history_delete(&self, id: i64) -> CipherResult<()> {
        self.with_conn(|conn| {
            conn.execute("DELETE FROM link_history WHERE id = ?1", rusqlite::params![id])
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }

    pub fn history_clear(&self) -> CipherResult<()> {
        self.with_conn(|conn| {
            conn.execute("DELETE FROM link_history", [])
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }
}

#[cfg(test)]
mod db_tests {
    use super::*;

    #[test]
    fn open_create_and_account_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_at(dir.path()).unwrap();
        // 明文 cookie 落库 → 读出后应被加密重写并成功解密
        db.quark_upsert(&QuarkAccount::new("quark", "__puus=abc; k=v", "测试用户"))
            .unwrap();
        let accounts = db.quark_accounts().unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].cookie, "__puus=abc; k=v");
        assert_eq!(accounts[0].nickname, "测试用户");
        assert!(accounts[0].is_primary);
        // 库里实际是密文
        let stored: String = db
            .with_conn(|c| {
                c.query_row("SELECT cookie FROM quark_account", [], |r| r.get(0))
                    .map_err(|e| e.to_string())
            })
            .unwrap();
        assert!(stored.starts_with("yunx:v1:"), "cookie 落库必须加密: {stored}");

        // 多账号 + 设主账号
        db.quark_upsert(&QuarkAccount {
            id: "quark-2".into(),
            cookie: "c2".into(),
            nickname: "二号".into(),
            is_primary: true,
            ..Default::default()
        })
        .unwrap();
        db.directory_set_primary("quark", "quark").unwrap();
        let list = db.directory_list("quark").unwrap();
        assert_eq!(list.len(), 2);
        assert!(list.iter().find(|(id, ..)| id == "quark").unwrap().2);
        // 删主账号后自动补主
        db.directory_remove("quark", "quark").unwrap();
        let list2 = db.directory_list("quark").unwrap();
        assert_eq!(list2.len(), 1);
        assert!(list2[0].2);
    }

    #[test]
    fn corrupted_cipher_row_is_skipped_not_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_at(dir.path()).unwrap();
        // 直接塞一条解不开的密文行
        db.with_conn(|c| {
            c.execute(
                "INSERT INTO quark_account (id, cookie, nickname, updatedAt, isPrimary, remark) VALUES ('quark','yunx:v1:AAAA:BBBB','n',0,1,'')",
                [],
            )
            .map_err(|e| e.to_string())
        })
        .unwrap();
        let accounts = db.quark_accounts().unwrap();
        assert!(accounts.is_empty(), "解不开的行按未登录跳过");
        // 行还在（#179：绝不删数据）
        let count: i64 = db
            .with_conn(|c| c.query_row("SELECT COUNT(*) FROM quark_account", [], |r| r.get(0)).map_err(|e| e.to_string()))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn download_task_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_at(dir.path()).unwrap();
        let task = DownloadTaskEntity {
            url: "https://example.com/a.bin".into(),
            file_name: "a.bin".into(),
            total_size: 100,
            platform: "generic".into(),
            create_time: now_millis(),
            ..Default::default()
        };
        let id = db.task_insert(&task).unwrap();
        assert!(id > 0);
        db.task_update_progress(id, 1, 50, 100).unwrap();
        let got = db.task_get(id).unwrap().unwrap();
        assert_eq!(got.downloaded_size, 50);
        assert_eq!(got.status, 1);
        db.task_complete(id, 3, "/tmp/a.bin", 12345).unwrap();
        let got = db.task_get(id).unwrap().unwrap();
        assert_eq!(got.downloaded_size, 100, "完成后已下载量补到总大小");
        assert_eq!(got.save_path, "/tmp/a.bin");
        // 中断标记只作用于 进行中(1)/等待中(0)：已完成(3)的任务保持完成态
        let pending_id = db
            .task_insert(&DownloadTaskEntity {
                url: "https://example.com/b.bin".into(),
                file_name: "b.bin".into(),
                platform: "generic".into(),
                create_time: now_millis(),
                status: DownloadTaskEntity::STATUS_DOWNLOADING,
                ..Default::default()
            })
            .unwrap();
        db.task_mark_interrupted_as_paused().unwrap();
        assert_eq!(db.task_get(id).unwrap().unwrap().status, 3);
        assert_eq!(db.task_get(pending_id).unwrap().unwrap().status, 2);
    }

    #[test]
    fn secondary_indexes_created_and_used_by_query_plans() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_at(dir.path()).unwrap();
        let index_names: Vec<String> = db
            .with_conn(|c| {
                let mut stmt = c
                    .prepare("SELECT name FROM sqlite_master WHERE type='index'")
                    .map_err(|e| e.to_string())?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(|e| e.to_string())?;
                Ok(rows.flatten().collect())
            })
            .unwrap();
        for idx in [
            "idx_download_task_create_time",
            "idx_download_task_status",
            "idx_bookmark_create_time",
            "idx_link_history_create_time",
            "idx_video_account_platform_primary",
        ] {
            assert!(index_names.iter().any(|n| n == idx), "缺少二级索引 {idx}");
        }

        let query_plan = |sql: &str| -> Vec<String> {
            db.with_conn(|c| {
                let mut stmt = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).map_err(|e| e.to_string())?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(3))
                    .map_err(|e| e.to_string())?;
                Ok(rows.flatten().collect())
            })
            .unwrap()
        };
        let plan = query_plan("SELECT * FROM download_task ORDER BY createTime DESC");
        assert!(
            plan.iter().any(|d| d.contains("USING INDEX idx_download_task_create_time")),
            "任务列表默认排序应走 createTime 索引，实际 plan: {plan:?}"
        );
        let plan = query_plan(
            "SELECT id, platform FROM video_account ORDER BY platform ASC, isPrimary DESC, updatedAt DESC",
        );
        assert!(
            plan.iter().any(|d| d.contains("USING INDEX idx_video_account_platform_primary")),
            "平台活跃账号排序应走复合索引，实际 plan: {plan:?}"
        );

        // 幂等：对已有索引的库重复打开不报错（CREATE INDEX IF NOT EXISTS）
        drop(db);
        let db2 = open_at(dir.path()).unwrap();
        let count: i64 = db2
            .with_conn(|c| {
                c.query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_download_task_status'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| e.to_string())
            })
            .unwrap();
        assert_eq!(count, 1, "重复打开后索引仍恰好一份");
    }

    #[test]
    fn connection_pragmas_effective() {
        // 性能 PRAGMA 落库验证：wal_autocheckpoint 必须 ≥1000（防每页全量 checkpoint 写放大）
        let dir = tempfile::tempdir().unwrap();
        let db = open_at(dir.path()).unwrap();
        let read = |key: &str| -> String {
            db.with_conn(|c| {
                c.query_row(&format!("PRAGMA {key}"), [], |r| r.get::<_, i64>(0))
                    .map(|v| v.to_string())
                    .map_err(|e| e.to_string())
            })
            .unwrap()
        };
        assert_eq!(read("busy_timeout"), "5000");
        let wal = read("wal_autocheckpoint");
        assert!(
            wal.parse::<i64>().unwrap() >= 1000,
            "wal_autocheckpoint 应 ≥1000，实际 {wal}"
        );
        assert_eq!(read("temp_store"), "2", "temp_store 应为 MEMORY(2)");
        let cache = read("cache_size").parse::<i64>().unwrap();
        assert!(cache <= -8000, "cache_size 应为负数 KB 形式 ≥8000KB，实际 {cache}");
        assert_eq!(read("synchronous"), "1", "synchronous 应为 NORMAL(1)");
    }

    #[test]
    fn all_platform_account_upsert_roundtrip() {
        // 全部平台账号表 upsert → 读出往返（曾因 pan123 VALUES 少一个占位符而炸）
        let dir = tempfile::tempdir().unwrap();
        let db = open_at(dir.path()).unwrap();
        let now = now_millis();

        db.quark_upsert(&QuarkAccount::new("quark", "k=v", "夸克用户")).unwrap();
        assert_eq!(db.quark_primary().unwrap().cookie, "k=v");

        db.uc_upsert(&QuarkAccount::new("uc", "uck=v", "UC用户")).unwrap();
        assert_eq!(db.uc_primary().unwrap().cookie, "uck=v");

        db.xunlei_upsert(&XunleiAccount {
            id: "xunlei".into(),
            access_token: "at".into(),
            refresh_token: "rt".into(),
            device_id: "dev".into(),
            captcha_token: "cap".into(),
            nickname: "迅雷用户".into(),
            auth_type: "webToken".into(),
            updated_at: now,
            ..Default::default()
        })
        .unwrap();
        let x = db.xunlei_primary().unwrap();
        assert_eq!((x.access_token.as_str(), x.refresh_token.as_str(), x.device_id.as_str(), x.captcha_token.as_str(), x.auth_type.as_str()), ("at", "rt", "dev", "cap", "webToken"));

        db.baidu_upsert(&QuarkAccount::new("baidu", "bdk=v", "百度用户")).unwrap();
        assert_eq!(db.baidu_primary().unwrap().cookie, "bdk=v");

        db.c139_upsert(&C139Account {
            id: "c139".into(),
            cookie: "c139k=v".into(),
            nickname: "移动用户".into(),
            authorization: "Bearer x".into(),
            updated_at: now,
            ..Default::default()
        })
        .unwrap();
        let c = db.c139_primary().unwrap();
        assert_eq!((c.cookie.as_str(), c.authorization.as_str()), ("c139k=v", "Bearer x"));

        db.pan123_upsert(&Pan123Account {
            id: "pan123".into(),
            access_token: "jwt".into(),
            account: "a@b.c".into(),
            nickname: "123用户".into(),
            updated_at: now,
            ..Default::default()
        })
        .unwrap();
        let p = db.pan123_primary().unwrap();
        assert_eq!((p.access_token.as_str(), p.account.as_str()), ("jwt", "a@b.c"));

        db.pan115_upsert(&QuarkAccount::new("pan115", "115k=v", "115用户")).unwrap();
        assert_eq!(db.pan115_primary().unwrap().cookie, "115k=v");

        db.guangya_upsert(&GuangYaAccount {
            id: "guangya".into(),
            access_token: "gy-at".into(),
            refresh_token: "gy-rt".into(),
            device_id: "gy-dev".into(),
            device_sign: "gy-sign".into(),
            account: "a@b.c".into(),
            nickname: "光鸭用户".into(),
            updated_at: now,
            ..Default::default()
        })
        .unwrap();
        let g = db.guangya_primary().unwrap();
        assert_eq!((g.access_token.as_str(), g.refresh_token.as_str(), g.device_id.as_str(), g.device_sign.as_str()), ("gy-at", "gy-rt", "gy-dev", "gy-sign"));

        db.ilanzou_upsert(&ILanzouAccount {
            id: "ilanzou".into(),
            app_token: "ilz-token".into(),
            uuid: "uuid-1".into(),
            account: "a@b.c".into(),
            password: "pw".into(),
            user_id: "42".into(),
            nickname: "蓝奏优享用户".into(),
            updated_at: now,
            ..Default::default()
        })
        .unwrap();
        let il = db.ilanzou_primary().unwrap();
        assert_eq!((il.app_token.as_str(), il.uuid.as_str(), il.account.as_str(), il.password.as_str(), il.user_id.as_str()), ("ilz-token", "uuid-1", "a@b.c", "pw", "42"));

        db.lanzou_upsert(&QuarkAccount::new("lanzou", "lzk=v", "蓝奏用户")).unwrap();
        assert_eq!(db.lanzou_primary().unwrap().cookie, "lzk=v");

        db.video_upsert(&VideoAccount {
            id: "BILIBILI".into(),
            platform: "BILIBILI".into(),
            cookie: "sess=1".into(),
            nickname: "B站用户".into(),
            updated_at: now,
            is_primary: true,
            remark: String::new(),
        })
        .unwrap();
        assert_eq!(db.video_active("BILIBILI").unwrap().cookie, "sess=1");
    }
}
