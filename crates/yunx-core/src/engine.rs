//! 纯 Rust 核心引擎（DllFacade.kt + ResolveGateway.kt + CloudGateway.kt + ExtraGateway.kt
//! 的合并移植）。
//!
//! 协议：请求/响应都是 UTF-8 JSON 字符串。请求 `{"cmd": "<命令>", ...参数}`；
//! 响应 `{"ok": true, ...结果}` 或 `{"ok": false, "error": "..."}`。
//!
//! `boot()` 幂等装配（对齐 Kotlin DllFacade init + 桌面 Main.kt 启动装配）：
//! 目录初始化/迁移清理 → HTTP 客户端按设置生效 → 打开数据库并把中断任务标记为暂停 →
//! 下载调优与调试日志。`handle()` 为全量命令分发（async；由 client 经全局 Tokio 运行时派发）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{Value, json};

use crate::cloud;
use crate::db::{self, DownloadTaskEntity};
use crate::security::{self, DbEncryptionLevel, DbEncryptionManager, DbKeyStore, StorageMigrator};
use crate::settings::SettingsRepository;
use crate::share_link::{CloudFile, SharePlatform};

// ---------------------------------------------------------------------------
// 启动装配
// ---------------------------------------------------------------------------

static BOOTED: OnceLock<()> = OnceLock::new();

/// 幂等启动装配（client.ensure_open / call_direct 每次都会调，首跑后零开销）。
pub fn boot() {
    BOOTED.get_or_init(|| {
        // 目录初始化：建目录 + 旧数据目录迁移 + 「储存目录」搬迁后旧位置残留清理
        let _ = crate::context::init();
        // HTTP 客户端按设置生效（HTTP/2 + 忽略证书；代理由宿主 host_set_proxy 注入）
        let settings = SettingsRepository::new();
        crate::http::set_http2_enabled(settings.http2_enabled());
        crate::http::set_ignore_ssl(settings.ignore_ssl_cert());
        // 数据库：打开单例，中断任务标记为暂停、完成任务的进度修复
        let database = db::global();
        let _ = database.task_mark_interrupted_as_paused();
        let _ = database.task_repair_completed_progress();
        // 下载引擎：调优 + 调试日志按持久化开关装上
        crate::download::apply_tuning();
        crate::download::install_debug_log();
    });
}

// ---------------------------------------------------------------------------
// 请求/响应小工具
// ---------------------------------------------------------------------------

fn error_json(msg: impl Into<String>) -> String {
    json!({"ok": false, "error": msg.into()}).to_string()
}

fn ok_json(v: Value) -> Value {
    let mut o = v;
    if let Some(obj) = o.as_object_mut() {
        obj.insert("ok".into(), json!(true));
    }
    o
}

fn req_str(req: &Value, key: &str) -> String {
    req.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

fn req_opt_str(req: &Value, key: &str) -> Option<String> {
    let v = req.get(key)?;
    if v.is_null() {
        return None;
    }
    v.as_str().map(|s| s.to_string())
}

fn req_bool(req: &Value, key: &str, def: bool) -> bool {
    req.get(key).and_then(Value::as_bool).unwrap_or(def)
}

fn req_i64(req: &Value, key: &str, def: i64) -> i64 {
    req.get(key)
        .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
        .unwrap_or(def)
}

fn opt_share_platform(req: &Value) -> Option<SharePlatform> {
    SharePlatform::from_name(&req_str(req, "platform"))
}

/// 两个路径是否指向同一位置（canonicalize 失败退回绝对路径比较）。
fn same_path(a: &Path, b: &Path) -> bool {
    crate::context::same_dir(a, b)
}

/// 解析历史写入（对齐桌面 recordLinkHistory：同 URL 1 小时内不重复记）。
fn record_link_history(url: &str, title: &str, platform: &str, pwd: Option<&str>) {
    let database = db::global();
    let last = database
        .history_list()
        .ok()
        .and_then(|rows| rows.into_iter().find(|h| h.url == url));
    let fresh = match last {
        None => true,
        Some(last) => db::now_millis() - last.create_time > 3_600_000,
    };
    if fresh {
        let _ = database.history_insert(&db::LinkHistoryEntity {
            id: 0,
            url: url.to_string(),
            title: title.to_string(),
            platform: platform.to_string(),
            pwd: pwd.unwrap_or("").to_string(),
            create_time: db::now_millis(),
        });
    }
}

/// cloud_move/cloud_delete 的 files:[{fid,fname?,fsize?,isdir?,fidToken?}] 解析。
fn files_from_req(req: &Value) -> Vec<CloudFile> {
    let Some(arr) = req.get("files").and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .map(|o| CloudFile {
            fid: o.get("fid").and_then(Value::as_str).unwrap_or("").to_string(),
            fname: o.get("fname").and_then(Value::as_str).unwrap_or("").to_string(),
            fsize: o.get("fsize").and_then(Value::as_i64).unwrap_or(0),
            isdir: o.get("isdir").and_then(Value::as_bool).unwrap_or(false),
            pdir_fid: o.get("pdirFid").and_then(Value::as_str).unwrap_or("").to_string(),
            fid_token: o.get("fidToken").and_then(Value::as_str).unwrap_or("").to_string(),
            modify_time: String::new(),
            source_fid: o.get("sourceFid").and_then(Value::as_str).unwrap_or("").to_string(),
        })
        .collect()
}

/// 请求里单文件参数 → CloudFile（share_link / share_download / cloud_download 等）。
fn file_from_req(req: &Value, default_size: i64) -> CloudFile {
    CloudFile {
        fid: req_str(req, "fid"),
        fname: req_str(req, "fname"),
        fsize: req.get("fsize").and_then(Value::as_i64).unwrap_or(default_size),
        isdir: req_bool(req, "isdir", false),
        pdir_fid: String::new(),
        fid_token: req_str(req, "fidToken"),
        modify_time: String::new(),
        source_fid: req_str(req, "sourceFid"),
    }
}

fn headers_to_json(headers: &HashMap<String, String>) -> Value {
    let mut o = serde_json::Map::new();
    for (k, v) in headers {
        o.insert(k.clone(), json!(v));
    }
    Value::Object(o)
}

/// 多源备选源计数（download_debug_info 的 sourceCount）：解密 `download.altSources`
/// 只数条数，绝不透出直链/Cookie。密文损坏/解不开按 0（单源）处理。
fn count_alt_sources(stored: &str) -> usize {
    if stored.trim().is_empty() {
        return 0;
    }
    let text = security::credential_try_decrypt(stored, "download.altSources")
        .unwrap_or_else(|| stored.to_string());
    serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| v.as_array().map(|a| a.len()))
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// 公告缓存（announcements_list 绝不同步走网络：缓存立即回，刷新丢后台）
// ---------------------------------------------------------------------------

static ANNOUNCE_CACHE: OnceLock<Mutex<HashMap<i32, Value>>> = OnceLock::new();
static ANNOUNCE_FETCHING: Mutex<bool> = Mutex::new(false);

fn announce_cache() -> &'static Mutex<HashMap<i32, Value>> {
    ANNOUNCE_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn refresh_announce_async(page: i32) {
    // 单飞：已在刷新就不再起第二个
    if let Ok(mut guard) = ANNOUNCE_FETCHING.lock() {
        if *guard {
            return;
        }
        *guard = true;
    } else {
        return;
    }
    tokio::spawn(async move {
        let result = crate::misc::announcement_api::fetch_page(page).await;
        if let Ok(page_data) = result {
            let arr: Vec<Value> = page_data
                .list
                .iter()
                .map(|a| {
                    json!({
                        "id": a.id,
                        "title": a.title,
                        "summary": a.summary,
                        "publishAt": a.publish_at,
                        "isPinned": a.is_pinned,
                    })
                })
                .collect();
            let cached = json!({
                "total": page_data.total,
                "page": page_data.page,
                "hasMore": page_data.has_more,
                "announcements": arr,
            });
            if let Ok(mut cache) = announce_cache().lock() {
                cache.insert(page, cached);
            }
        }
        // 刷新失败保缓存；下次调用再试
        if let Ok(mut guard) = ANNOUNCE_FETCHING.lock() {
            *guard = false;
        }
    });
}

// ---------------------------------------------------------------------------
// 命令分发
// ---------------------------------------------------------------------------

/// 处理一条 JSON 命令，返回 JSON 响应文本。未知命令返回 `{"ok":false,"error":...}`。
pub async fn handle(request_json: &str) -> String {
    let req: Value = match serde_json::from_str(request_json) {
        Ok(v) => v,
        Err(e) => return error_json(format!("JsonSyntaxException: {e}")),
    };
    let cmd = req_str(&req, "cmd");
    match dispatch(&cmd, &req).await {
        Ok(v) => ok_json(v).to_string(),
        Err(msg) => error_json(msg),
    }
}

type CmdResult = Result<Value, String>;

async fn dispatch(cmd: &str, req: &Value) -> CmdResult {
    match cmd {
        // ---- 基础 ----
        "version" => Ok(json!({
            "version": crate::APP_VERSION,
            "preview": crate::app_is_preview(),
        })),
        "parse_share" => {
            let text = req.get("text").and_then(Value::as_str).unwrap_or("");
            match crate::share_link::parse_share(text) {
                None => Ok(json!({"found": false})),
                Some(parsed) => Ok(json!({
                    "found": true,
                    "platform": parsed.platform.name(),
                    "shareId": parsed.share_id,
                    "pwd": parsed.pwd,
                })),
            }
        }
        "kv_put" => {
            crate::kv::named("dll").put(&req_str(req, "key"), &req_str(req, "value"));
            Ok(json!({"stored": true}))
        }
        "kv_get" => {
            let v = crate::kv::named("dll").get(&req_str(req, "key"));
            Ok(json!({"value": v}))
        }
        "key_roundtrip" => {
            let dir = req_opt_str(req, "dir")
                .filter(|d| !d.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::temp_dir().join("yunx-core-smoke"));
            let _ = std::fs::create_dir_all(&dir);
            let file = dir.join(security::KEY_FILE_NAME);
            let k1 = DbKeyStore::load_or_create(&file, DbEncryptionLevel::Loose)?;
            let k2 = DbKeyStore::load_or_create(&file, DbEncryptionLevel::Loose)?;
            Ok(json!({
                "consistent": k1 == k2,
                "keyBytes": k1.len(),
                "wrapped": DbKeyStore::is_wrapped(&file),
            }))
        }

        // ---- 宿主注入 ----
        "host_set_machine_id" => {
            let id = req_str(req, "id");
            if id.trim().is_empty() {
                return Err("machine id must not be blank".into());
            }
            security::set_host_machine_id(&id);
            Ok(json!({"applied": true, "idLength": id.chars().count()}))
        }
        "host_set_proxy" => {
            // host 为 null/空 = 直连；端口仅在有 host 时有意义。设置后新请求即时走新代理。
            let host = req_opt_str(req, "host").filter(|h| !h.trim().is_empty());
            let port = req_i64(req, "port", 0) as i32;
            crate::http::set_proxy(host.as_deref(), port);
            Ok(json!({
                "applied": true,
                "host": host,
                "port": if host.is_some() { port } else { 0 },
            }))
        }
        "host_set_ffmpeg" => {
            let path = req_str(req, "path");
            if path.trim().is_empty() {
                crate::download::ffmpeg_muxer::set_external_ffmpeg(None);
                crate::download::ffmpeg_muxer::invalidate();
                return Ok(json!({"cleared": true}));
            }
            let f = PathBuf::from(&path);
            if !f.is_file() {
                return Err(format!("ffmpeg not found: {path}"));
            }
            crate::download::ffmpeg_muxer::set_external_ffmpeg(Some(f.clone()));
            crate::download::ffmpeg_muxer::invalidate();
            Ok(json!({"applied": f.to_string_lossy()}))
        }

        // ---- 内置下载引擎 ----
        "download_submit" => {
            let headers: HashMap<String, String> = req
                .get("headers")
                .and_then(Value::as_object)
                .map(|obj| {
                    obj.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                        .collect()
                })
                .unwrap_or_default();
            let id = crate::download::enqueue(crate::download::EnqueueArgs {
                url: req_str(req, "url"),
                file_name: req_str(req, "fileName"),
                headers,
                platform: req_str(req, "platform"),
                save_dir: req_str(req, "saveDir"),
                ..Default::default()
            })
            .await?;
            Ok(json!({"taskId": id}))
        }
        "download_list" => {
            let database = db::global();
            let tasks = database.task_list_all()?;
            let stats = crate::download::stats_snapshot();
            let arr: Vec<Value> = tasks
                .iter()
                .map(|t| {
                    let s = stats.get(&t.id);
                    json!({
                        "taskId": t.id,
                        "fileName": t.file_name,
                        // 创建时间（Unix 秒）：前端页签/时间排序用
                        "createdAt": t.create_time / 1000,
                        "status": t.status,
                        "statusText": DownloadTaskEntity::status_text(t.status),
                        "total": t.total_size,
                        "downloaded": t.downloaded_size,
                        "speed": s.map(|s| s.speed).unwrap_or(0),
                        "remainMillis": s.map(|s| s.remain_millis).unwrap_or(-1),
                        "avgSpeed": t.avg_speed,
                        "savePath": if t.save_path.is_empty() { Value::Null } else { json!(t.save_path) },
                        "platform": t.platform,
                        "error": if t.error_msg.is_empty() { Value::Null } else { json!(t.error_msg) },
                    })
                })
                .collect();
            // 合并/校验阶段进度（修复「完成后最后阶段像卡死」）：取所有任务里最大的合并进度
            let merging_pct = stats
                .values()
                .map(|s| s.merge_percent)
                .filter(|p| (0..=100).contains(p))
                .max()
                .unwrap_or(0);
            Ok(json!({
                "tasks": arr,
                "stats": {"mergePercent": merging_pct},
            }))
        }
        "download_pause" => {
            let id = req_i64(req, "taskId", 0);
            match crate::download::pause(id).await {
                crate::download::PauseResult::Paused => Ok(json!({"paused": true})),
                crate::download::PauseResult::AlreadyCompleted => {
                    Ok(json!({"paused": false, "completed": true}))
                }
                crate::download::PauseResult::AlreadyIdle => Ok(json!({"paused": false, "idle": true})),
                crate::download::PauseResult::NotFound => Err(format!("任务不存在：{id}")),
            }
        }
        "download_resume" => {
            let id = req_i64(req, "taskId", 0);
            match crate::download::start(id).await {
                crate::download::ResumeResult::Started
                | crate::download::ResumeResult::AlreadyRunning => Ok(json!({"resumed": true})),
                crate::download::ResumeResult::AlreadyCompleted => {
                    Ok(json!({"resumed": false, "completed": true}))
                }
                crate::download::ResumeResult::NotFound => Err(format!("任务不存在：{id}")),
            }
        }
        "download_remove" => {
            let id = req_i64(req, "taskId", 0);
            crate::download::remove(id, req_bool(req, "deleteLocal", false)).await;
            Ok(json!({"removed": true}))
        }

        // ---- 设置 ----
        "settings_list" => settings_list(),
        "settings_set" => settings_set(req),

        // ---- 储存目录 ----
        "storage_migrate_db" => storage_migrate_db(req),
        "storage_apply_encryption" => {
            let level_id = req_str(req, "level");
            let target = match level_id.as_str() {
                "loose" => DbEncryptionLevel::Loose,
                "normal" => DbEncryptionLevel::Normal,
                "strict" => DbEncryptionLevel::Strict,
                "strictest" => DbEncryptionLevel::Strictest,
                _ => {
                    return Err(format!(
                        "未知加密等级：{level_id}（可用：loose/normal/strict/strictest）"
                    ))
                }
            };
            let previous = DbEncryptionManager::switch_to(target).map_err(|e| {
                format!("切换加密等级失败，仍保持原档位：{e}")
            })?;
            Ok(json!({
                "applied": target.id(),
                "label": target.label(),
                "effectiveLevel": DbEncryptionManager::effective_level().id(),
                "previousEffective": previous.map(|p| p.id()),
            }))
        }

        // ---- 账号目录 ----
        "accounts_list" => {
            let database = db::global();
            let mut arr = Vec::new();
            for platform in SharePlatform::all_drive() {
                for (id, nickname, is_primary, remark, updated_at) in
                    database.directory_list(platform.id())?
                {
                    arr.push(json!({
                        "platform": platform.id(),
                        "id": id,
                        "nickname": nickname,
                        "remark": remark,
                        "isPrimary": is_primary,
                        "updatedAt": updated_at,
                    }));
                }
            }
            Ok(json!({"accounts": arr}))
        }
        "account_set_primary" => {
            db::global().directory_set_primary(&req_str(req, "platform"), &req_str(req, "id"))?;
            Ok(json!({}))
        }
        "account_set_remark" => {
            db::global().directory_set_remark(
                &req_str(req, "platform"),
                &req_str(req, "id"),
                &req_str(req, "remark"),
            )?;
            Ok(json!({}))
        }
        "account_remove" => {
            db::global().directory_remove(&req_str(req, "platform"), &req_str(req, "id"))?;
            Ok(json!({}))
        }

        // ---- 认证备份 ----
        "auth_backup_name" => {
            let encrypted = req_bool(req, "encrypted", true);
            Ok(json!({"name": crate::backup::AuthBackupManager::default_backup_file_name(encrypted)}))
        }
        "auth_export" => {
            let path = req_str(req, "path");
            if path.trim().is_empty() {
                return Err("path must not be blank".into());
            }
            let password = req_opt_str(req, "password").filter(|p| !p.trim().is_empty());
            let only_logged_in = req_bool(req, "onlyLoggedIn", true);
            let content = match &password {
                Some(p) => crate::backup::AuthBackupManager::export(p, only_logged_in)?,
                None => crate::backup::AuthBackupManager::export_json(only_logged_in)?,
            };
            let target = PathBuf::from(&path);
            if !crate::backup::AuthBackupManager::save_to(&content, &target) {
                return Err(format!("写入备份文件失败: {path}"));
            }
            Ok(json!({
                "path": target.to_string_lossy(),
                "bytes": content.len(),
                "encrypted": password.is_some(),
            }))
        }
        "auth_import" => {
            let path = req_str(req, "path");
            let file = PathBuf::from(&path);
            if !file.is_file() {
                return Err(format!("备份文件不存在: {path}"));
            }
            let content = std::fs::read_to_string(&file)
                .map_err(|e| format!("读取备份文件失败: {e}"))?;
            let password = req_opt_str(req, "password").filter(|p| !p.trim().is_empty());
            let imported = crate::backup::AuthBackupManager::import(
                &content,
                password.as_deref(),
            )?;
            Ok(json!({"imported": imported}))
        }

        // ---- 分享解析（单会话模型）----
        "share_resolve" => {
            let url = req_str(req, "url");
            let pwd = req_opt_str(req, "pwd").filter(|p| !p.trim().is_empty());
            let outcome = cloud::resolve_share(&url, pwd.as_deref()).await?;
            record_link_history(&url, &outcome.session.title, outcome.platform.name(), pwd.as_deref());
            Ok(json!({
                "platform": outcome.platform.name(),
                "title": outcome.session.title,
                "shareId": outcome.session.share_id,
                "guest": outcome.guest,
                "dirFid": cloud::share_root_dir_for(outcome.platform),
                "files": cloud::files_json(&outcome.files),
            }))
        }
        "share_list" => {
            let Some((platform, session)) = cloud::current_session() else {
                return Err("尚未解析任何分享".into());
            };
            let dir_fid = req_str(req, "dirFid");
            let cred = cloud::credential_for(platform).await;
            let files = cloud::list_files(platform, &session, &dir_fid, &cred)
                .await
                .map_err(|e| format!("列目录失败：{e}"))?;
            Ok(json!({
                "dirFid": dir_fid,
                "files": cloud::files_json(&files),
            }))
        }
        "share_link" | "share_download" => {
            let Some((platform, session)) = cloud::current_session() else {
                return Err("尚未解析任何分享".into());
            };
            let file = file_from_req(req, -1);
            let (link, effective_cred, headers, guest) =
                cloud::share_download_link_full(platform, &session, &file).await?;
            if cmd == "share_link" {
                Ok(json!({
                    "url": link.download_url,
                    "filename": link.filename,
                    "size": link.size,
                    "isHls": link.is_hls,
                    "guest": guest,
                    "headers": headers_to_json(&headers),
                }))
            } else {
                // 备选源 = 同账号多 CDN 镜像（BaiduPCS locate 返回，配同份请求头做
                // 分片轮询与慢节点自动切换）+ C1/C2 多账号源（两个开关同时开且平台
                // 受支持时其他账号各自重新取链；游客链路不建）
                let mut alt_sources: Vec<(String, HashMap<String, String>)> = link
                    .mirror_urls
                    .iter()
                    .cloned()
                    .map(|u| (u, headers.clone()))
                    .collect();
                if !guest {
                    alt_sources.extend(cloud::build_alt_sources(platform, &session, &file, &effective_cred).await);
                }
                // 下载完成（或失败落定）后清理转存临时目录（对齐桌面 onComplete）
                let cleanup = link
                    .cleanup_dir_fid
                    .clone()
                    .filter(|f| !f.is_empty())
                    .map(|dir_fid| {
                        let cred = effective_cred.clone();
                        let plat = platform;
                        Arc::new(move || {
                            // 在引擎的全局运行时上调度清理（回调在下载完成路径被同步调用）
                            let dir_fid = dir_fid.clone();
                            let cred = cred.clone();
                            let _ = crate::client::spawn_core(async move {
                                let _ = cloud::cleanup_temp_dir(plat, &dir_fid, &cred).await;
                            });
                        })
                            as crate::download::OnComplete
                    });
                let task_id = crate::download::enqueue(crate::download::EnqueueArgs {
                    url: link.download_url,
                    file_name: link.filename.clone(),
                    headers,
                    size: link.size,
                    platform: platform.id().to_string(),
                    alt_sources,
                    save_dir: req_str(req, "saveDir"),
                    on_complete: cleanup,
                    ..Default::default()
                })
                .await?;
                Ok(json!({
                    "taskId": task_id,
                    "filename": link.filename,
                    "size": link.size,
                }))
            }
        }

        // ---- 解析历史与收藏 ----
        "link_history_list" => {
            let rows = db::global().history_list()?;
            let arr: Vec<Value> = rows
                .iter()
                .take(50)
                .map(|h| {
                    json!({
                        "id": h.id, "url": h.url, "title": h.title,
                        "platform": h.platform, "pwd": h.pwd, "createTime": h.create_time,
                    })
                })
                .collect();
            Ok(json!({"history": arr}))
        }
        "link_history_add" => {
            let pwd = req_opt_str(req, "pwd").filter(|p| !p.trim().is_empty());
            record_link_history(
                &req_str(req, "url"),
                &req_str(req, "title"),
                &req_str(req, "platform"),
                pwd.as_deref(),
            );
            Ok(json!({"stored": true}))
        }
        "link_history_delete" => {
            db::global().history_delete(req_i64(req, "id", 0))?;
            Ok(json!({"deleted": true}))
        }
        "link_history_clear" => {
            db::global().history_clear()?;
            Ok(json!({"cleared": true}))
        }
        "bookmark_list" => {
            let rows = db::global().bookmark_list()?;
            let arr: Vec<Value> = rows
                .iter()
                .map(|b| {
                    json!({
                        "id": b.id, "link": b.link, "title": b.title,
                        "platform": b.platform, "pwd": b.pwd,
                        "category": b.category, "createTime": b.create_time,
                    })
                })
                .collect();
            Ok(json!({"bookmarks": arr}))
        }
        "bookmark_add" => {
            let id = db::global().bookmark_insert(&db::BookmarkEntity {
                id: 0,
                link: req_str(req, "link"),
                title: req_str(req, "title"),
                platform: req_str(req, "platform"),
                pwd: req_str(req, "pwd"),
                category: {
                    let c = req_str(req, "category");
                    if c.is_empty() {
                        db::BookmarkEntity::DEFAULT_CATEGORY.to_string()
                    } else {
                        c
                    }
                },
                create_time: db::now_millis(),
            })?;
            Ok(json!({"id": id}))
        }
        "bookmark_update_category" => {
            let id = req_i64(req, "id", 0);
            let category = req_str(req, "category");
            if id <= 0 || category.trim().is_empty() {
                return Err("参数无效：缺少收藏 ID 或分类名".into());
            }
            let updated = db::global().bookmark_update_category(id, category.trim())?;
            if updated == 0 {
                return Err("收藏条目不存在，可能已被删除".into());
            }
            Ok(json!({"updated": true}))
        }
        "bookmark_delete" => {
            db::global().bookmark_delete(req_i64(req, "id", 0))?;
            Ok(json!({"deleted": true}))
        }

        // ---- 云盘文件操作 ----
        "cloud_list" => {
            let platform = opt_share_platform(req)
                .ok_or_else(|| format!("未知平台：{}", req_str(req, "platform")))?;
            let root = cloud::cloud_root_dir_for(platform).to_string();
            let dir_fid = {
                let d = req_str(req, "dirFid");
                if d.trim().is_empty() { root.clone() } else { d }
            };
            let files = cloud::cloud_list(platform, &dir_fid).await?;
            Ok(json!({
                "dirFid": dir_fid,
                "rootFid": root,
                "files": cloud::files_json(&files),
            }))
        }
        "cloud_mkdir" => {
            let platform = opt_share_platform(req).ok_or("未知平台")?;
            let dir_fid = {
                let d = req_str(req, "dirFid");
                if d.trim().is_empty() {
                    cloud::cloud_root_dir_for(platform).to_string()
                } else {
                    d
                }
            };
            cloud::cloud_mkdir(platform, &dir_fid, &req_str(req, "name")).await?;
            Ok(json!({"created": true}))
        }
        "cloud_rename" => {
            let platform = opt_share_platform(req).ok_or("未知平台")?;
            let file = file_from_req(req, 0);
            cloud::cloud_rename(platform, &file, &req_str(req, "newName")).await?;
            Ok(json!({"renamed": true}))
        }
        "cloud_move" => {
            let platform = opt_share_platform(req).ok_or("未知平台")?;
            let files = files_from_req(req);
            let count = files.len();
            let target_path = req_opt_str(req, "targetPath").filter(|p| !p.trim().is_empty());
            cloud::cloud_move(platform, &files, &req_str(req, "targetFid"), target_path.as_deref())
                .await?;
            Ok(json!({"moved": count}))
        }
        "cloud_delete" => {
            let platform = opt_share_platform(req).ok_or("未知平台")?;
            let files = files_from_req(req);
            let count = files.len();
            cloud::cloud_delete(platform, &files).await?;
            Ok(json!({"deleted": count}))
        }
        "cloud_quota" => {
            let quotas = cloud::cloud_quota_all().await;
            let mut q = serde_json::Map::new();
            for p in SharePlatform::all_drive() {
                let entry = match quotas.get(p.id()) {
                    Some(Some(info)) => json!({"used": info.used, "total": info.total}),
                    _ => Value::Null,
                };
                q.insert(p.id().to_string(), entry);
            }
            Ok(json!({"quotas": Value::Object(q)}))
        }
        "cloud_download" => {
            let platform = opt_share_platform(req).ok_or("未知平台")?;
            let file = file_from_req(req, -1);
            let link = cloud::cloud_download_link(platform, &file).await?;
            let cred = cloud::credential_for(platform).await;
            let final_url = cloud::fastest_url(platform, &link.download_url, &cred).await;
            let headers = cloud::download_headers(platform, &cred, &link);
            // 百度等多 CDN 镜像：配同份请求头进备选源（分片轮询 + 慢节点切换）
            let alt_sources: Vec<(String, HashMap<String, String>)> = link
                .mirror_urls
                .iter()
                .cloned()
                .map(|u| (u, headers.clone()))
                .collect();
            let task_id = crate::download::enqueue(crate::download::EnqueueArgs {
                url: final_url,
                file_name: link.filename.clone(),
                headers,
                size: link.size,
                platform: platform.id().to_string(),
                alt_sources,
                save_dir: req_str(req, "saveDir"),
                ..Default::default()
            })
            .await?;
            Ok(json!({
                "taskId": task_id,
                "filename": link.filename,
                "size": link.size,
            }))
        }
        "cloud_link" => {
            let platform = opt_share_platform(req).ok_or("未知平台")?;
            let file = file_from_req(req, -1);
            let link = cloud::cloud_download_link(platform, &file).await?;
            let cred = cloud::credential_for(platform).await;
            let final_url = cloud::fastest_url(platform, &link.download_url, &cred).await;
            let headers = cloud::download_headers(platform, &cred, &link);
            Ok(json!({
                "url": final_url,
                "filename": link.filename,
                "size": link.size,
                "headers": headers_to_json(&headers),
            }))
        }
        "cloud_stream_start" => {
            let platform = opt_share_platform(req).ok_or("未知平台")?;
            let file = file_from_req(req, -1);
            let link = cloud::cloud_download_link(platform, &file).await?;
            let cred = cloud::credential_for(platform).await;
            let final_url = cloud::fastest_url(platform, &link.download_url, &cred).await;
            let headers = cloud::download_headers(platform, &cred, &link);
            let relay_url = crate::http::start_stream_relay_named(&final_url, headers, &link.filename).await?;
            Ok(json!({
                "url": relay_url,
                "filename": link.filename,
                "size": link.size,
            }))
        }

        // ---- 转存 ----
        "share_transfer" => {
            let Some((platform, session)) = cloud::current_session() else {
                return Err("尚未解析任何分享".into());
            };
            let cred = cloud::credential_for(platform).await;
            if cred.trim().is_empty() {
                return Err(format!("转存需要登录{}，请先在网盘页登录", platform.name()));
            }
            let file = file_from_req(req, 0);
            let to_dir_fid = req_str(req, "toDirFid");
            // 夸克在 cloud::transfer_file 内部走 save_to_cloud 语义（含临时目录与清理记账）
            let transferred_fid = cloud::transfer_file(platform, &session, &file, &to_dir_fid, &cred, false)
                .await
                .map_err(|e| format!("转存失败：{e}"))?;
            Ok(json!({
                "transferredFid": transferred_fid,
                "transferred": true,
            }))
        }
        "share_transfer_batch" => {
            let Some((platform, session)) = cloud::current_session() else {
                return Err("尚未解析任何分享".into());
            };
            let cred = cloud::credential_for(platform).await;
            if cred.trim().is_empty() {
                return Err(format!("转存需要登录{}，请先在网盘页登录", platform.name()));
            }
            let files = files_from_req(req);
            if files.is_empty() {
                return Err("批量转存列表为空".into());
            }
            let to_dir_fid = req_str(req, "toDirFid");
            // ①整批空间预算只查一次，不够整批中止
            let sizes: Vec<i64> = files.iter().map(|f| f.fsize).collect();
            cloud::ensure_batch_space(platform, &sizes, &cred).await?;
            // ②逐项 skip_space_check=true 免二次配额校验；单项失败不中断其余
            let mut ok_count = 0usize;
            let mut failures: Vec<Value> = Vec::new();
            for f in &files {
                match cloud::transfer_file(platform, &session, f, &to_dir_fid, &cred, true).await {
                    Ok(_) => ok_count += 1,
                    Err(e) => failures.push(json!({"fid": f.fid, "error": e})),
                }
            }
            Ok(json!({
                "transferred": ok_count,
                "total": files.len(),
                "failures": failures,
            }))
        }

        // ---- 登录 ----
        "account_login_cookie" => {
            let platform = opt_share_platform(req).ok_or("未知平台")?;
            let credential = req_str(req, "credential");
            if credential.trim().is_empty() {
                return Err("凭据不能为空".into());
            }
            let new_account = req_bool(req, "newAccount", false);
            let ok = cloud::login_cookie(platform, &credential, new_account).await?;
            if ok {
                Ok(json!({"loggedIn": true}))
            } else {
                Err("凭据校验失败（可能已过期），请检查后重试".into())
            }
        }
        "account_login_password" => {
            let platform = opt_share_platform(req).ok_or("未知平台")?;
            if !matches!(
                platform,
                SharePlatform::Pan123 | SharePlatform::Guangya | SharePlatform::ILanzou | SharePlatform::Xunlei
            ) {
                return Err("该平台暂不支持账号密码登录".into());
            }
            let account = req_str(req, "account");
            let password = req_str(req, "password");
            if account.trim().is_empty() || password.trim().is_empty() {
                return Err("账号或密码不能为空".into());
            }
            cloud::login_password(platform, &account, &password).await?;
            Ok(json!({"loggedIn": true}))
        }

        // ---- 批量下载 ----
        "share_folder_download" => {
            let batch_id = cloud::start_folder_download(
                &req_str(req, "fid"),
                &req_str(req, "fname"),
                &req_str(req, "saveDir"),
            )
            .await?;
            Ok(json!({"batchId": batch_id}))
        }
        "batch_list" => Ok(json!({"batches": cloud::batches_json()})),

        // ---- 创建分享 ----
        "cloud_share" => {
            let platform = opt_share_platform(req).ok_or("未知平台")?;
            let fids: Vec<String> = req
                .get("fids")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            if fids.is_empty() {
                return Err("fids 不能为空".into());
            }
            let title = req_str(req, "title");
            let passcode = req_str(req, "passcode");
            // 有效期为 UI 中性码（缺省 = 永久）；各平台必须经 ShareExpire 转换，禁止直传
            let expired_type = req
                .get("expiredType")
                .filter(|v| !v.is_null())
                .and_then(Value::as_i64)
                .unwrap_or(crate::share_link::share_expire::FOREVER as i64) as i32;
            let share_url = cloud::cloud_create_share(
                platform,
                &fids,
                &title,
                &passcode,
                expired_type,
            )
            .await?;
            Ok(json!({"shareUrl": share_url}))
        }

        // ---- GitHub ----
        "github_resolve" => {
            let url = req_str(req, "url");
            let parsed = crate::github::parse_github_link(&url)
                .ok_or("无法识别的 GitHub 链接")?;
            let crate::github::GitHubLink::Repository { owner, repo } = parsed;
            let latest = crate::github::latest_release(&owner, &repo)
                .await?
                .ok_or("获取 Release 失败（网络/镜像不可用）")?;
            let assets: Vec<Value> = latest
                .assets
                .iter()
                .map(|a| json!({"name": a.name, "size": a.size, "url": a.download_url}))
                .collect();
            Ok(json!({
                "repo": format!("{owner}/{repo}"),
                "tag": latest.tag_name,
                "assets": assets,
            }))
        }
        "github_download" => {
            let page_url = req_str(req, "url");
            let want_name = req_str(req, "fileName");
            let parsed = crate::github::parse_github_link(&page_url)
                .ok_or("无法识别的 GitHub 链接")?;
            let crate::github::GitHubLink::Repository { owner, repo } = parsed;
            let latest = crate::github::latest_release(&owner, &repo)
                .await?
                .ok_or("获取 Release 失败（网络/镜像不可用）")?;
            let asset = latest
                .assets
                .iter()
                .find(|a| a.name == want_name)
                .or_else(|| latest.assets.first())
                .ok_or("该 Release 没有可下载附件")?;
            let file_name = if want_name.is_empty() {
                asset.name.clone()
            } else {
                want_name
            };
            // 私有仓库 Release 附件走 api.github.com 资产端点直连下载（不走镜像，Authorization 仅在请求期注入）
            let download_url = if crate::github::is_private_repo(&owner, &repo).await
                && !asset.api_url.is_empty()
            {
                asset.api_url.clone()
            } else {
                asset.download_url.clone()
            };
            let task_id = crate::download::enqueue(crate::download::EnqueueArgs {
                url: download_url.clone(),
                file_name,
                platform: "github".to_string(),
                save_dir: req_str(req, "saveDir"),
                ..Default::default()
            })
            .await?;
            Ok(json!({"taskId": task_id, "url": download_url}))
        }

        // ---- 视频账号与解析 ----
        "video_accounts_list" => {
            let arr: Vec<Value> = db::global()
                .video_accounts()?
                .iter()
                .map(|a| {
                    json!({
                        "platform": a.platform,
                        "id": a.id,
                        "nickname": a.nickname,
                        "isPrimary": a.is_primary,
                        "remark": a.remark,
                        "updatedAt": a.updated_at,
                    })
                })
                .collect();
            Ok(json!({"accounts": arr}))
        }
        "video_login_cookie" => {
            let platform = crate::video::VideoPlatform::from_name(&req_str(req, "platform"))
                .ok_or_else(|| format!("未知视频平台：{}", req_str(req, "platform")))?;
            let cookie = req_str(req, "cookie");
            let trimmed = cookie.trim();
            if trimmed.is_empty() {
                return Err("Cookie 不能为空".into());
            }
            // 落位规则照抄 resolveAccountSlot：该平台没有账号 ⇒ 平台常量主键 + 主账号；
            // 否则覆盖当前账号行（继承主账号标记与备注）
            let database = db::global();
            let existing = database.video_active(platform.name());
            let (id, is_primary, remark) = match existing {
                None => (platform.name().to_string(), true, String::new()),
                Some(e) => (e.id, e.is_primary, e.remark),
            };
            database.video_upsert(&db::VideoAccount {
                id,
                platform: platform.name().to_string(),
                cookie: trimmed.to_string(),
                nickname: String::new(),
                updated_at: db::now_millis(),
                is_primary,
                remark,
            })?;
            Ok(json!({"loggedIn": true}))
        }
        "video_parse" | "video_parse_quality" => {
            let url = req_str(req, "url");
            let quality_id = req_str(req, "qualityId");
            let quality_qn = if quality_id.trim().is_empty() {
                None
            } else {
                quality_id.trim().parse::<i64>().ok()
            };
            // 抖音解析依赖宿主无头网页引擎：未注册时明确告知（对齐 ExtraGateway）
            if let Some(detected) = crate::video::detect_video_link(&url)
                && detected.platform == crate::video::VideoPlatform::Douyin
                && !crate::client::has_headless_web_handler()
            {
                return Err("抖音解析需网页引擎（未检测到宿主 CDP 无头回调 / 系统浏览器）".into());
            }
            let result = crate::video::parse_video(&url, quality_qn).await?;
            let mut out = crate::video::parse_result_to_json(&result);
            if let Some(obj) = out.as_object_mut() {
                obj.insert("ok".into(), json!(true));
            }
            Ok(out)
        }
        "video_download" => enqueue_video_download(req).await,

        // ---- 下载长尾命令 ----
        "download_redownload" => {
            let ok = crate::download::redownload(req_i64(req, "taskId", 0)).await;
            if ok {
                Ok(json!({"redownloaded": true}))
            } else {
                Err("直链已失效或任务不存在，无法重新下载".into())
            }
        }
        "download_pause_all" => {
            // 只暂停「下载中」的任务；等待中的任务没有协程在跑，无需暂停
            let tasks = db::global().task_list_all()?;
            let mut paused = 0;
            for t in tasks
                .iter()
                .filter(|t| t.status == DownloadTaskEntity::STATUS_DOWNLOADING)
            {
                if crate::download::pause(t.id).await == crate::download::PauseResult::Paused {
                    paused += 1;
                }
            }
            Ok(json!({"paused": paused}))
        }
        "download_resume_all" => {
            // 暂停(2)与失败(4)同一入口恢复；已完成任务在 start 内被拒绝
            let tasks = db::global().task_list_all()?;
            let mut resumed = 0;
            for t in tasks.iter().filter(|t| {
                t.status == DownloadTaskEntity::STATUS_PAUSED
                    || t.status == DownloadTaskEntity::STATUS_FAILED
            }) {
                if crate::download::start(t.id).await == crate::download::ResumeResult::Started {
                    resumed += 1;
                }
            }
            Ok(json!({"resumed": resumed}))
        }
        "download_remove_all" => {
            let delete_local = req_bool(req, "deleteLocal", false);
            let tasks = db::global().task_list_all()?;
            let count = tasks.len();
            for t in tasks {
                crate::download::remove(t.id, delete_local).await;
            }
            Ok(json!({"removed": count}))
        }
        "download_remove_completed" => {
            let delete_local = req_bool(req, "deleteLocal", false);
            let tasks = db::global().task_list_all()?;
            let completed: Vec<_> = tasks
                .into_iter()
                .filter(|t| t.status == DownloadTaskEntity::STATUS_COMPLETED)
                .collect();
            let count = completed.len();
            for t in completed {
                crate::download::remove(t.id, delete_local).await;
            }
            Ok(json!({"removed": count}))
        }
        "download_get_link" => {
            let id = req_i64(req, "taskId", 0);
            let task = db::global()
                .task_get(id)?
                .ok_or_else(|| format!("任务不存在：{id}"))?;
            let mut headers = serde_json::Map::new();
            let stored = task.request_headers_json;
            if !stored.trim().is_empty() {
                let text = security::credential_try_decrypt(&stored, "download.requestHeaders")
                    .unwrap_or(stored);
                if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&text) {
                    for (k, v) in obj {
                        if let Some(s) = v.as_str() {
                            headers.insert(k, json!(s));
                        }
                    }
                }
            }
            Ok(json!({
                "url": task.url,
                "fileName": task.file_name,
                "headers": Value::Object(headers),
            }))
        }

        // ---- 下载调试 ----
        "download_debug_info" => {
            let id = req_i64(req, "taskId", 0);
            let task = db::global()
                .task_get(id)?
                .ok_or_else(|| format!("任务不存在：{id}"))?;
            let stats = crate::download::stats_snapshot();
            let s = stats.get(&id);
            let chunks = crate::download::chunk_debug_snapshot(id);
            let resources = crate::download::resource_debug_snapshot();
            let all_logs = crate::download::debug_log::entries(id);
            let log_total = all_logs.len();
            let limit = (req_i64(req, "limit", 200) as usize).clamp(1, 2000);
            let logs: Vec<String> = if log_total > limit {
                all_logs[log_total - limit..].to_vec()
            } else {
                all_logs
            };
            // 多源（实验性 C2）只报源数：解密 altSources 计数，绝不透出直链/Cookie
            let alt_count = count_alt_sources(&task.alt_sources_json);
            let env = crate::download::debug_log::environment_snapshot();
            let task_json = json!({
                "id": task.id,
                "fileName": task.file_name,
                "status": task.status,
                "statusText": DownloadTaskEntity::status_text(task.status),
                "total": task.total_size,
                "downloaded": task.downloaded_size,
                "platform": task.platform,
                "engine": task.engine_task_id,
                "chunkCount": task.chunk_count,
                "avgSpeed": task.avg_speed,
                "error": task.error_msg,
                "sourceCount": 1 + alt_count,
            });
            let stats_json = match s {
                Some(s) => json!({
                    "speed": s.speed,
                    "remainMillis": s.remain_millis,
                    "chunkCount": s.chunk_count,
                    "mergePercent": s.merge_percent,
                }),
                None => Value::Null,
            };
            let chunks_arr: Vec<Value> = chunks
                .iter()
                .map(|c| {
                    json!({
                        "key": c.key,
                        "start": c.start,
                        "size": c.size,
                        "worker": c.worker,
                        "received": c.received,
                        "bps": c.bps,
                        "elapsedMs": c.elapsed_ms,
                        "idleMs": c.idle_ms,
                        "preemptCount": c.preempt_count,
                        "preempting": c.preempting,
                    })
                })
                .collect();
            let resources_json = match &resources {
                Some(r) => json!({
                    "inflightCap": r.inflight_cap,
                    "inflightUsed": r.inflight_used,
                    "activeTasks": r.active_tasks,
                    "heapUsed": r.heap_used,
                    "heapMax": r.heap_max,
                    "poolSize": r.pool_size,
                    "poolActive": r.pool_active,
                    "poolQueue": r.pool_queue,
                }),
                None => Value::Null,
            };
            let snapshot = build_debug_snapshot_text(&task, s, &chunks, resources.as_ref(), &env);
            Ok(json!({
                "task": task_json,
                "stats": stats_json,
                "chunks": chunks_arr,
                "resources": resources_json,
                "sourceCount": 1 + alt_count,
                "logs": logs,
                "logTotal": log_total,
                "enabled": crate::download::debug_log::is_enabled(),
                "env": env,
                "snapshot": snapshot,
            }))
        }
        "download_debug_export" => {
            let id = req_i64(req, "taskId", 0);
            let _task = db::global()
                .task_get(id)?
                .ok_or_else(|| format!("任务不存在：{id}"))?;
            let file = crate::download::debug_log::export_to_file(id)
                .ok_or("导出日志失败（目录不可写？稍后重试）")?;
            Ok(json!({
                "path": file.to_string_lossy(),
                "fileName": file.file_name().map(|n| n.to_string_lossy()).unwrap_or_default(),
            }))
        }
        "download_debug_preempt" => {
            let id = req_i64(req, "taskId", 0);
            let key = req_str(req, "key");
            if key.trim().is_empty() {
                return Err("key 不能为空".into());
            }
            let task = db::global()
                .task_get(id)?
                .ok_or_else(|| format!("任务不存在：{id}"))?;
            let preempted = crate::download::force_preempt_chunk(task.id, &key).await;
            if preempted {
                Ok(json!({"preempted": key}))
            } else {
                Err(format!("分片不在活跃集（未在下载或 key 不匹配）：{key}"))
            }
        }

        // ---- 公告与更新 ----
        "announcements_list" => {
            let page = req_i64(req, "page", 1) as i32;
            let read_ids = crate::misc::announcement_read_store::read_ids();
            let cached = announce_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&page)
                .cloned();
            let resp = match cached {
                Some(cached) => {
                    let mut c = cached;
                    if let Some(arr) = c.get_mut("announcements").and_then(Value::as_array_mut) {
                        for item in arr.iter_mut() {
                            let id = item.get("id").and_then(Value::as_str).map(|s| s.to_string());
                            let read = id.map(|i| read_ids.contains(&i)).unwrap_or(false);
                            if let Some(obj) = item.as_object_mut() {
                                obj.insert("read".into(), json!(read));
                            }
                        }
                    }
                    let mut o = c;
                    if let Some(obj) = o.as_object_mut() {
                        obj.insert("fromCache".into(), json!(true));
                    }
                    o
                }
                None => {
                    // 首跑无缓存：立即回空列表（不占通道），后台刷新后前端再来取
                    json!({
                        "total": 0,
                        "page": page,
                        "hasMore": false,
                        "fromCache": false,
                        "announcements": [],
                    })
                }
            };
            refresh_announce_async(page);
            Ok(resp)
        }
        "announcement_detail" => {
            let id = req_str(req, "id");
            let detail = crate::misc::announcement_api::fetch_detail(&id)
                .await
                .map_err(|e| format!("公告详情失败：{e}"))?;
            crate::misc::announcement_read_store::mark_read(&detail.id);
            Ok(json!({
                "id": detail.id,
                "title": detail.title,
                "content": detail.content,
                "publishAt": detail.publish_at,
                "viewCount": detail.view_count,
            }))
        }
        "announcement_mark_read" => {
            crate::misc::announcement_read_store::mark_read(&req_str(req, "id"));
            Ok(json!({"marked": true}))
        }
        "update_check" => {
            let latest = crate::github::latest_release("tidain", "YunX-Desktop")
                .await?
                .ok_or("获取最新版本失败（网络/镜像不可用）")?;
            let current = crate::APP_VERSION;
            let has_update = crate::misc::update_checker::compare_versions(current, &latest.tag_name) < 0;
            Ok(json!({
                "current": current,
                "latest": latest.tag_name,
                "hasUpdate": has_update,
                "prerelease": latest.prerelease,
                "url": format!("https://github.com/tidain/YunX-Desktop/releases/tag/{}", latest.tag_name),
                "notes": latest.name,
            }))
        }
        "github_mirror_refresh" => {
            crate::github::github_mirror::refresh().await;
            Ok(json!({"triggered": true}))
        }

        _ => Err(format!("unknown cmd: {cmd}")),
    }
}

// ---------------------------------------------------------------------------
// settings_list / settings_set
// ---------------------------------------------------------------------------

fn settings_list() -> CmdResult {
    let s = SettingsRepository::new();
    let dirs = crate::context::ctx();
    Ok(json!({
        "settings": {
            "darkMode": s.dark_mode(),
            "themeColorMode": s.theme_color_mode(),
            "themeSeedColor": s.theme_seed_color(),
            "reduceMotion": s.reduce_motion(),
            "downloadThreads": s.download_threads(),
            "downloadDirUri": s.download_dir_uri(),
            "maxConcurrentDownloads": s.max_concurrent_downloads(),
            "downloadSpeedLimit": s.download_speed_limit(),
            "downloadRetryCount": s.download_retry_count(),
            "keepAwakeWhileDownloading": s.keep_awake_while_downloading(),
            "shutdownWhenDownloadsComplete": s.shutdown_when_downloads_complete(),
            "notificationShowSpeed": s.notification_show_speed(),
            "clipboardLinkDetection": s.clipboard_link_detection(),
            "closeBehavior": s.close_behavior(),
            "proxyMode": s.proxy_mode(),
            "proxyHost": s.proxy_host(),
            "proxyPort": s.proxy_port(),
            "http2Enabled": s.http2_enabled(),
            "downloadEngine": s.download_engine(),
            "baiduEngine": s.baidu_engine(),
            "btDhtEnabled": s.bt_dht_enabled(),
            "btTrackers": s.bt_trackers(),
            "quarkNoSaveDownload": s.quark_no_save_download(),
            "multiAccountDownload": s.multi_account_download(),
            "multiSourceDownload": s.multi_source_download(),
            "directWriteSingleThread": s.direct_write_single_thread(),
            "directWriteMultiThread": s.direct_write_multi_thread(),
            "downloadBufferSize": s.download_buffer_size(),
            "slowPreemptEnabled": s.slow_preempt_enabled(),
            "slowPreemptMinBps": s.slow_preempt_min_bps(),
            "slowPreemptMinAgeMs": s.slow_preempt_min_age_ms(),
            "previewEngine": s.preview_engine(),
            "diagnosticMode": s.diagnostic_mode(),
            "downloadDebug": s.download_debug(),
            "fullFileSha256": s.full_file_sha256(),
            "ignoreSslCert": s.ignore_ssl_cert(),
            "dbEncryptionLevel": s.db_encryption_level(),
            "storageDbDir": s.storage_db_dir(),
            "storageCacheDir": s.storage_cache_dir(),
            // ---- 储存目录只读快照（「当前生效」展示；改动重启后才变）----
            "storageDataDir": dirs.data_dir.to_string_lossy(),
            "storageDbDirEffective": dirs.db_dir.to_string_lossy(),
            "storageCacheDirEffective": dirs.cache_dir.to_string_lossy(),
            // 加密实际档位：以 credential.key 里实际的封装格式为准
            "dbEncryptionEffectiveLevel": DbEncryptionManager::effective_level().id(),
            "onboardingShown": crate::kv::named("misc").get_bool("onboarding_shown", false),
        }
    }))
}

fn settings_set(req: &Value) -> CmdResult {
    let key = req_str(req, "key");
    let value = req_str(req, "value");
    let s = SettingsRepository::new();
    let prefs = crate::kv::named("settings");
    let as_bool = || value.trim().eq_ignore_ascii_case("true");
    let as_i32 = || value.trim().parse::<i32>().unwrap_or(0);
    let as_i64 = || value.trim().parse::<i64>().unwrap_or(0);
    match key.as_str() {
        "darkMode" => prefs.put_int("dark_mode", as_i32().clamp(0, 2)),
        "themeColorMode" => prefs.put_int("theme_color_mode", as_i32().clamp(0, 2)),
        "themeSeedColor" => prefs.put_long("theme_seed_color", as_i64()),
        "reduceMotion" => prefs.put_bool("reduce_motion", as_bool()),
        "downloadThreads" => s.set_download_threads("generic", as_i32()),
        "downloadThreadsFor" => {
            let platform = req_str(req, "platform");
            if platform.trim().is_empty() {
                return Err("platform must not be blank".into());
            }
            s.set_download_threads(&platform, as_i32())
        }
        "downloadDirUri" => s.set_download_dir_uri(if value.trim().is_empty() {
            None
        } else {
            Some(&value)
        }),
        "maxConcurrentDownloads" => s.set_max_concurrent_downloads(as_i32()),
        "downloadSpeedLimit" => prefs.put_long("download_speed_limit", as_i64().max(0)),
        "downloadRetryCount" => prefs.put_int("download_retry_count", as_i32().clamp(0, 20)),
        "keepAwakeWhileDownloading" => prefs.put_bool("keep_awake_downloading", as_bool()),
        "shutdownWhenDownloadsComplete" => prefs.put_bool("shutdown_when_downloads_complete", as_bool()),
        "notificationShowSpeed" => prefs.put_bool("notification_show_speed", as_bool()),
        "clipboardLinkDetection" => prefs.put_bool("clipboard_link_detection", as_bool()),
        "closeBehavior" => prefs.put("close_behavior", &value),
        "proxyMode" => prefs.put("proxy_mode", &value),
        "proxyHost" => prefs.put("proxy_host", &value),
        "proxyPort" => prefs.put_int("proxy_port", as_i32().clamp(1, 65535)),
        "http2Enabled" => prefs.put_bool("http2_enabled", as_bool()),
        "downloadEngine" => prefs.put("download_engine", &value),
        "baiduEngine" => {
            s.set_baidu_engine(&value);
            crate::cloud::baidu::clear_session_cache();
        }
        "btDhtEnabled" => prefs.put_bool("bt_dht_enabled", as_bool()),
        "btTrackers" => s.set_bt_trackers(&value),
        "quarkNoSaveDownload" => prefs.put_bool("quark_no_save_download", as_bool()),
        "multiAccountDownload" => prefs.put_bool("multi_account_download", as_bool()),
        "multiSourceDownload" => prefs.put_bool("multi_source_download", as_bool()),
        // 实验性直写（download 引擎已读取这两个键；UI「高级引擎选项」经此通道落库）
        "directWriteSingleThread" => prefs.put_bool("direct_write_single_thread", as_bool()),
        "directWriteMultiThread" => prefs.put_bool("direct_write_multi_thread", as_bool()),
        "downloadBufferSize" => prefs.put_int(
            "download_buffer_size",
            as_i32().clamp(crate::settings::MIN_DOWNLOAD_BUFFER_SIZE, crate::settings::MAX_DOWNLOAD_BUFFER_SIZE),
        ),
        "slowPreemptEnabled" => prefs.put_bool("slow_preempt_enabled", as_bool()),
        "slowPreemptMinBps" => prefs.put_long(
            "slow_preempt_min_bps",
            as_i64().clamp(crate::settings::MIN_SLOW_PREEMPT_MIN_BPS, crate::settings::MAX_SLOW_PREEMPT_MIN_BPS),
        ),
        "slowPreemptMinAgeMs" => prefs.put_long(
            "slow_preempt_min_age_ms",
            as_i64().clamp(crate::settings::MIN_SLOW_PREEMPT_MIN_AGE_MS, crate::settings::MAX_SLOW_PREEMPT_MIN_AGE_MS),
        ),
        "previewEngine" => prefs.put("preview_engine", &value),
        "diagnosticMode" => prefs.put_bool("diagnostic_mode", as_bool()),
        "downloadDebug" => prefs.put_bool("download_debug", as_bool()),
        "fullFileSha256" => prefs.put_bool("download_full_sha256", as_bool()),
        "ignoreSslCert" => prefs.put_bool("ignore_ssl_cert", as_bool()),
        // ---- 储存目录三项（改动需重启生效；空串 = 恢复默认）----
        "storageCacheDir" => s.set_storage_cache_dir(if value.trim().is_empty() {
            None
        } else {
            Some(&value)
        }),
        "storageDbDir" => s.set_storage_db_dir(if value.trim().is_empty() {
            None
        } else {
            Some(&value)
        }),
        // 只写偏好档位；真正的切档动作走 storage_apply_encryption
        "dbEncryptionLevel" => prefs.put("db_encryption_level", &value),
        "onboardingShown" => crate::kv::named("misc").put_bool("onboarding_shown", as_bool()),
        _ => return Err(format!("unknown settings key: {key}")),
    }
    // 运行时联动（对齐 Kotlin DllFacade.settings_set 尾部 + 计划硬规则）
    match key.as_str() {
        "http2Enabled" => crate::http::set_http2_enabled(s.http2_enabled()),
        // ignoreSslCert 必须立即生效（硬规则：settings_set 即时更新 HttpClients）
        "ignoreSslCert" => crate::http::set_ignore_ssl(s.ignore_ssl_cert()),
        // 下载调试：开启即时开始记录；关闭即清空全部日志
        "downloadDebug" => crate::download::debug_log::set_enabled(s.download_debug()),
        // 关闭 C1（多账号）时强制关掉 C2（多源依赖 C1，对齐 Kotlin 联动）
        "multiAccountDownload" if !as_bool() => s.disable_multi_source(),
        _ => {}
    }
    crate::download::apply_tuning();
    Ok(json!({"stored": key}))
}

// ---------------------------------------------------------------------------
// storage_migrate_db
// ---------------------------------------------------------------------------

fn storage_migrate_db(req: &Value) -> CmdResult {
    let raw = req_str(req, "targetDir");
    if raw.trim().is_empty() {
        return Err("targetDir must not be blank".into());
    }
    let target = PathBuf::from(&raw);
    let dirs = crate::context::ctx();
    let source = dirs.db_dir.clone();
    let settings = SettingsRepository::new();
    let configured = settings
        .storage_db_dir()
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs.data_dir.clone());
    if same_path(&target, &configured) {
        // 目标 = 已配置目录：无事可做
        return Ok(json!({
            "migrated": false,
            "reason": "already-configured",
            "target": target.to_string_lossy(),
        }));
    }
    if same_path(&target, &source) {
        // 目标 = 当前正在用的目录：不搬数据，只把配置写回去
        let target_str = target.to_string_lossy().to_string();
        settings.set_storage_db_dir(if same_path(&target, &dirs.data_dir) {
            None
        } else {
            Some(target_str.as_str())
        });
        return Ok(json!({
            "migrated": false,
            "reason": "target-is-effective",
            "target": target.to_string_lossy(),
        }));
    }
    // 目标已存在 yunx.db 一律拒绝（防止两套数据混在一起）+ 探针文件验可写
    if let Some(err) = StorageMigrator::check_database_target(&target) {
        return Err(err);
    }
    let report = StorageMigrator::migrate_database(&source, &target)
        .map_err(|e| format!("搬迁失败，目录设置未改动：{e}"))?;
    // 迁移成功才记待清理 + 写配置（默认位置存 null，跟随数据根目录）
    crate::context::remember_cleanup_for_database(&source);
    let target_str = target.to_string_lossy().to_string();
    settings.set_storage_db_dir(if same_path(&target, &dirs.data_dir) {
        None
    } else {
        Some(target_str.as_str())
    });
    Ok(json!({
        "migrated": true,
        "copiedFiles": report.copied_files,
        "copiedBytes": report.copied_bytes,
        "skipped": report.skipped,
        "skippedCount": report.skipped.len(),
        "source": source.to_string_lossy(),
        "target": target.to_string_lossy(),
        "restartRequired": true,
    }))
}

// ---------------------------------------------------------------------------
// 视频下载入队（对齐 ExtraGateway.enqueueVideoDownload）
// ---------------------------------------------------------------------------

const IMAGE_EXTS: [&str; 5] = ["jpg", "jpeg", "png", "webp", "gif"];
const VIDEO_EXTS: [&str; 6] = ["mp4", "mov", "mkv", "webm", "flv", "ts"];
const AUDIO_EXTS: [&str; 6] = ["mp3", "m4a", "aac", "flac", "wav", "ogg"];

/// 文件名清洗（DownloadPathPolicy.sanitizeName）：非法字符替换为 _，超 120 截断。
fn sanitize_file_name(name: &str) -> String {
    let mut cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_control() || "\\/:*?\"<>|".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect::<String>()
        .trim()
        .to_string();
    if cleaned.chars().count() > 120 {
        let chars: Vec<char> = cleaned.chars().collect();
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
            chars.into_iter().take(120).collect()
        };
    }
    cleaned
}

/// 媒体扩展名推断（VideoDownloads.extensionOf）：HLS 固定 ts，其余按 URL 后缀 + 类型兜底。
fn media_extension(media: &crate::video::VideoMedia) -> String {
    use crate::video::VideoMediaKind;
    if media.is_hls {
        return "ts".to_string();
    }
    let from_url = media
        .url
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_lowercase();
    match media.kind {
        Some(VideoMediaKind::Image) => {
            if IMAGE_EXTS.contains(&from_url.as_str()) {
                from_url
            } else {
                "jpg".to_string()
            }
        }
        Some(VideoMediaKind::Audio) => {
            if AUDIO_EXTS.contains(&from_url.as_str()) {
                from_url
            } else {
                "m4a".to_string()
            }
        }
        _ => {
            if VIDEO_EXTS.contains(&from_url.as_str()) {
                from_url
            } else {
                "mp4".to_string()
            }
        }
    }
}

/// 视频媒体 → 下载文件名（VideoDownloads.fileNameFor）：
/// `标题[_清晰度][_序号].扩展名`。
fn video_file_name(
    result: &crate::video::VideoParseResult,
    media: &crate::video::VideoMedia,
    index: usize,
    total: usize,
) -> String {
    let title = {
        let t = sanitize_file_name(result.title.trim());
        let platform_name = result
            .platform
            .map(|p| p.display_name().to_string())
            .unwrap_or_default();
        if t.is_empty() {
            platform_name
        } else {
            t
        }
    };
    let quality = {
        let q = media.quality.trim();
        if q.is_empty() {
            String::new()
        } else {
            format!("_{}", sanitize_file_name(q))
        }
    };
    let order = if total > 1 {
        format!("_{}", index + 1)
    } else {
        String::new()
    };
    format!("{title}{quality}{order}.{}", media_extension(media))
}

#[derive(Clone, Copy, PartialEq)]
enum StreamMode {
    Merge,
    Audio,
    Video,
    Separate,
}

/// 入队一路视频媒体（空 URL 返回 -1 = 跳过，不产生空任务）。
async fn enqueue_video_one(
    platform: &str,
    save_dir: &str,
    url: &str,
    file_name: &str,
    headers: &HashMap<String, String>,
    size: i64,
    merge_audio_url: &str,
    merge_audio_headers: &HashMap<String, String>,
    motion_url: &str,
) -> crate::ApiResult<i64> {
    if url.trim().is_empty() {
        return Ok(-1);
    }
    crate::download::enqueue(crate::download::EnqueueArgs {
        url: url.to_string(),
        file_name: file_name.to_string(),
        headers: headers.clone(),
        size,
        platform: platform.to_string(),
        save_dir: save_dir.to_string(),
        merge_audio_url: merge_audio_url.to_string(),
        merge_audio_headers: merge_audio_headers.clone(),
        motion_url: motion_url.to_string(),
        ..Default::default()
    })
    .await
}

async fn enqueue_video_download(req: &Value) -> CmdResult {
    let url = req_str(req, "url");
    let quality_id = req_str(req, "qualityId");
    let quality_qn = if quality_id.trim().is_empty() {
        None
    } else {
        quality_id.trim().parse::<i64>().ok()
    };
    let save_dir = req_str(req, "saveDir");
    let mode_str = req_str(req, "mode");
    let stream_mode = match mode_str.trim().to_lowercase().as_str() {
        "" | "merge" => StreamMode::Merge,
        "audio" => StreamMode::Audio,
        "video" => StreamMode::Video,
        "separate" => StreamMode::Separate,
        other => return Err(format!("未知下载模式：{other}（可选 merge/audio/video/separate）")),
    };
    if let Some(detected) = crate::video::detect_video_link(&url)
        && detected.platform == crate::video::VideoPlatform::Douyin
        && !crate::client::has_headless_web_handler()
    {
        return Err("抖音解析需网页引擎（未检测到宿主 CDP 无头回调 / 系统浏览器）".into());
    }
    let result = crate::video::parse_video(&url, quality_qn).await?;
    if result.medias.is_empty() {
        return Err("该作品没有可下载的媒体".into());
    }
    // 任务来源平台标识：video_<平台小写>（设置里可按平台单独配下载线程数）
    let platform = result
        .platform
        .map(|p| p.download_platform_id().to_string())
        .unwrap_or_else(|| "video".to_string());
    let mut task_ids: Vec<i64> = Vec::new();
    let mut first_base_name = String::new();
    let mut first_size = -1i64;
    let total = result.medias.len();
    for (index, media) in result.medias.iter().enumerate() {
        let base_name = video_file_name(&result, media, index, total);
        let (stem, ext) = match base_name.rsplit_once('.') {
            Some((s, e)) if !e.is_empty() => (s.to_string(), e.to_string()),
            _ => (base_name.clone(), "mp4".to_string()),
        };
        let dash = !media.audio_url.is_empty();
        let mut ids: Vec<i64> = Vec::new();
        if !dash || stream_mode == StreamMode::Merge {
            // 非分轨媒体（或用户选「合并」）：单文件直链，分轨时附音轨合轨、动图附 motionUrl
            if first_base_name.is_empty() {
                first_base_name = base_name.clone();
                first_size = media.size;
            }
            ids.push(
                enqueue_video_one(
                    &platform,
                    &save_dir,
                    &media.url,
                    &base_name,
                    &media.headers,
                    media.size,
                    &media.audio_url,
                    &media.audio_headers,
                    &media.motion_url,
                )
                .await?,
            );
        } else if stream_mode == StreamMode::Audio {
            // 仅音频：只下音轨，存 .m4a（大小未知，-1 由下载器探测）
            if first_base_name.is_empty() {
                first_base_name = format!("{stem}-audio.m4a");
                first_size = -1;
            }
            ids.push(
                enqueue_video_one(
                    &platform,
                    &save_dir,
                    &media.audio_url,
                    &format!("{stem}-audio.m4a"),
                    &media.audio_headers,
                    -1,
                    "",
                    &HashMap::new(),
                    "",
                )
                .await?,
            );
        } else if stream_mode == StreamMode::Video {
            // 仅视频：只下视频轨（无声）
            if first_base_name.is_empty() {
                first_base_name = format!("{stem}-video.{ext}");
                first_size = media.size;
            }
            ids.push(
                enqueue_video_one(
                    &platform,
                    &save_dir,
                    &media.url,
                    &format!("{stem}-video.{ext}"),
                    &media.headers,
                    media.size,
                    "",
                    &HashMap::new(),
                    "",
                )
                .await?,
            );
        } else {
            // 分别保存：两轨各一个任务，不合轨（视频轨在前、音轨在后）
            if first_base_name.is_empty() {
                first_base_name = format!("{stem}-video.{ext}");
                first_size = media.size;
            }
            ids.push(
                enqueue_video_one(
                    &platform,
                    &save_dir,
                    &media.url,
                    &format!("{stem}-video.{ext}"),
                    &media.headers,
                    media.size,
                    "",
                    &HashMap::new(),
                    "",
                )
                .await?,
            );
            ids.push(
                enqueue_video_one(
                    &platform,
                    &save_dir,
                    &media.audio_url,
                    &format!("{stem}-audio.m4a"),
                    &media.audio_headers,
                    -1,
                    "",
                    &HashMap::new(),
                    "",
                )
                .await?,
            );
        }
        task_ids.extend(ids.into_iter().filter(|&id| id > 0));
    }
    if task_ids.is_empty() {
        return Err("没有可入队的下载任务".into());
    }
    Ok(json!({
        "taskId": task_ids[0],
        "fileName": first_base_name,
        "size": first_size,
        "queued": task_ids.len(),
        "taskIds": task_ids,
    }))
}

// ---------------------------------------------------------------------------
// 调试快照文本（原版 DownloadDebugScreen.buildSnapshotText 同款）
// ---------------------------------------------------------------------------

fn dbg_size(bytes: i64) -> String {
    if bytes <= 0 {
        return "0 B".to_string();
    }
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut i = 0;
    while value >= 1024.0 && i < units.len() - 1 {
        value /= 1024.0;
        i += 1;
    }
    format!("{value:.1} {}", units[i])
}

fn dbg_speed(bytes_per_sec: i64) -> String {
    if bytes_per_sec > 0 {
        format!("{}/s", dbg_size(bytes_per_sec))
    } else {
        "0 B/s".to_string()
    }
}

fn dbg_remain(millis: i64) -> String {
    if millis < 0 {
        return "计算中".to_string();
    }
    let sec = millis / 1000;
    match sec {
        s if s < 60 => format!("{s}秒"),
        s if s < 3600 => format!("{}分{}秒", s / 60, s % 60),
        s => format!("{}时{}分", s / 3600, (s % 3600) / 60),
    }
}

fn build_debug_snapshot_text(
    task: &DownloadTaskEntity,
    stats: Option<&crate::download::TaskStats>,
    chunks: &[crate::download::ChunkDebug],
    resources: Option<&crate::download::ResourceDebug>,
    env: &str,
) -> String {
    let mut out = String::new();
    out.push_str("云析 YunX-Desktop 下载调试快照\n");
    out.push_str(&format!("任务 id：{}　文件名：{}\n", task.id, task.file_name));
    out.push_str(&format!(
        "状态：{}　平台：{}\n",
        DownloadTaskEntity::status_text(task.status),
        if task.platform.is_empty() { "-" } else { &task.platform }
    ));
    out.push_str(&format!(
        "执行器：{}\n",
        if task.engine_task_id.is_empty() {
            "内置分片下载器"
        } else {
            &task.engine_task_id
        }
    ));
    out.push_str(&format!(
        "大小：{} / {} 字节\n",
        task.downloaded_size, task.total_size
    ));
    out.push_str(&format!("环境：{env}\n"));
    if let Some(s) = stats {
        out.push_str(&format!(
            "实时：{}　剩余 {}　{} 线程\n",
            dbg_speed(s.speed),
            dbg_remain(s.remain_millis),
            s.chunk_count
        ));
    }
    if !task.error_msg.is_empty() {
        out.push_str(&format!("失败原因：{}\n", task.error_msg));
    }
    out.push_str("\n");
    out.push_str(&format!("---------- 在飞分片（{}）----------\n", chunks.len()));
    if chunks.is_empty() {
        out.push_str("（无）\n");
    } else {
        for c in chunks {
            out.push_str(&format!(
                "{} | worker#{} | 区间 {}-{} | 已收 {}/{} | 瞬时 {}B/s | 已跑 {}ms | 抢占 {} 次{}\n",
                c.key,
                c.worker,
                c.start,
                c.start + c.size - 1,
                c.received,
                c.size,
                c.bps,
                c.elapsed_ms,
                c.preempt_count,
                if c.preempting { "（待换连接）" } else { "" }
            ));
        }
    }
    out.push_str("\n");
    out.push_str("---------- 全局资源 ----------\n");
    match resources {
        None => out.push_str("（读取中）\n"),
        Some(r) => {
            out.push_str(&format!("在飞分片：{}/{}\n", r.inflight_used, r.inflight_cap));
            out.push_str(&format!("活跃任务：{}\n", r.active_tasks));
            out.push_str(&format!(
                "分片 IO 线程池：线程 {} · 忙 {} · 队列 {}\n",
                r.pool_size, r.pool_active, r.pool_queue
            ));
            out.push_str(&format!(
                "堆内存：{}MB / {}MB\n",
                r.heap_used / 1024 / 1024,
                r.heap_max / 1024 / 1024
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unknown_cmd_and_version_shape() {
        // 未知命令
        let resp = handle(r#"{"cmd":"nope"}"#).await;
        assert!(resp.contains(r#""ok":false"#));
        // 版本命令（不 boot 也能响应纯命令）
        let resp = handle(r#"{"cmd":"version"}"#).await;
        assert!(resp.contains(r#""ok":true"#));
        assert!(resp.contains("version"));
    }

    #[tokio::test]
    async fn parse_share_command() {
        let resp = handle(r#"{"cmd":"parse_share","text":"https://pan.quark.cn/s/abc123 提取码：a1b2"}"#).await;
        assert!(resp.contains(r#""found":true"#));
        assert!(resp.contains("QUARK"));
        assert!(resp.contains("abc123"));
    }

    #[tokio::test]
    async fn bad_json_returns_error() {
        let resp = handle("not json").await;
        assert!(resp.contains(r#""ok":false"#));
    }
}
