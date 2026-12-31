use std::path::PathBuf;
use std::sync::{Arc, OnceLock, RwLock, mpsc};
use std::time::Duration;

use serde_json::{Value, json};

use crate::gate::ImportGate;
use crate::types::*;

/// Callback invoked by the core for headless browser extraction (CDP `--headless=new`).
/// Must NEVER re-enter the core command channel on the same thread.
pub type HeadlessWebHandler = Arc<dyn Fn(&str) -> Option<String> + Send + Sync + 'static>;

static HEADLESS_HANDLER: OnceLock<RwLock<Option<HeadlessWebHandler>>> = OnceLock::new();

fn handler_slot() -> &'static RwLock<Option<HeadlessWebHandler>> {
    HEADLESS_HANDLER.get_or_init(|| RwLock::new(None))
}

/// Register (or replace) the host headless web extraction handler used by the video parsers.
pub fn register_headless_web_handler(handler: HeadlessWebHandler) {
    if let Ok(mut guard) = handler_slot().write() {
        *guard = Some(handler);
    }
}

/// 调用宿主注册的无头网页提取（抖音 acrawler 挑战、迅雷网页凭证等「纯 HTTP 拿不到」的兜底通道）。
/// 返回 None = 宿主未注册 / 提取失败。
pub(crate) fn invoke_headless_web(payload_json: &str) -> Option<String> {
    let handler = handler_slot().read().ok()?.clone()?;
    let raw = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler(payload_json))).ok()??;
    let obj: Value = serde_json::from_str(&raw).ok()?;
    if !obj.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    let result = obj.get("result").and_then(Value::as_str)?;
    (!result.is_empty()).then(|| result.to_string())
}

/// Whether a headless web handler is currently registered.
pub fn has_headless_web_handler() -> bool {
    handler_slot()
        .read()
        .ok()
        .and_then(|g| g.as_ref().map(|_| ()))
        .is_some()
}

#[derive(Debug, Clone)]
pub enum CoreError {
    EngineUninitialized,
    ChannelClosed,
    Json(String),
    CoreReturnedError(String),
}

impl std::fmt::Display for CoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EngineUninitialized => f.write_str("核心引擎初始化失败"),
            Self::ChannelClosed => f.write_str("核心任务线程已退出"),
            Self::Json(s) => write!(f, "JSON 解析失败: {s}"),
            Self::CoreReturnedError(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for CoreError {}

/// 进程级全局 Tokio 运行时：`yunx-web` 在 `spawn_blocking` 里调本 crate、`yunx-app` 在 UI
/// 工作线程调、`yunx-cli` 在同步 `main()` 调——同步 `CoreClient` 方法一律经
/// `handle().spawn(...)` + `sync_channel(1)` 派发异步工作，**绝不**在调用方线程 `block_on`。
fn global_runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("构建全局 Tokio 运行时失败")
    })
}

/// Pure-Rust 内置核心的标识路径（上层保留 `find_core_library` 调用点的兼容返回值）。
pub fn find_core_library() -> PathBuf {
    PathBuf::from("builtin-rust-core")
}

/// 在核心全局运行时上调度一段异步工作（供下载完成回调等同步上下文派发异步清理，
/// 不占用调用方线程）。
pub fn spawn_core<F>(fut: F) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    global_runtime().handle().spawn(fut)
}

/// High-level thread-safe client for the pure-Rust core engine with lazy initialization and import gate support.
#[derive(Clone)]
pub struct CoreClient {
    gate: ImportGate,
    init_hook: Arc<OnceLock<()>>,
    on_first_open: Arc<RwLock<Option<Arc<dyn Fn(&CoreClient) + Send + Sync>>>>,
}

impl Default for CoreClient {
    fn default() -> Self {
        Self::new(ImportGate::new())
    }
}

impl CoreClient {
    pub fn new(gate: ImportGate) -> Self {
        Self {
            gate,
            init_hook: Arc::new(OnceLock::new()),
            on_first_open: Arc::new(RwLock::new(None)),
        }
    }

    /// Set a callback executed directly once the engine is initialized (used for host defaults:
    /// machine id, proxy, ffmpeg). Inside this callback, call `call_direct` to avoid re-entry.
    pub fn set_on_first_open(&self, f: impl Fn(&CoreClient) + Send + Sync + 'static) {
        if let Ok(mut g) = self.on_first_open.write() {
            *g = Some(Arc::new(f));
        }
    }

    pub fn gate(&self) -> &ImportGate {
        &self.gate
    }

    /// Ensure the core engine is initialized (waits on import gate if armed).
    pub fn ensure_open(&self) -> Result<(), CoreError> {
        if self.gate.is_armed() {
            let _ = self.gate.wait_timeout(Duration::from_secs(600));
        }
        crate::engine::boot();
        self.init_hook.get_or_init(|| {
            if let Ok(guard) = self.on_first_open.read()
                && let Some(cb) = guard.clone()
            {
                drop(guard);
                cb(self);
            }
        });
        Ok(())
    }

    /// Whether the host registered a headless web extraction handler.
    pub fn has_headless_web_cb(&self) -> bool {
        has_headless_web_handler()
    }

    pub fn ping(&self) -> Result<i32, CoreError> {
        self.ensure_open()?;
        Ok(42)
    }

    /// Direct call bypassing `ensure_open` init hook (for use inside `on_first_open`).
    pub fn call_direct(&self, request_json: &str) -> Result<String, CoreError> {
        crate::engine::boot();
        let rt = global_runtime();
        let (tx, rx) = mpsc::sync_channel(1);
        let req = request_json.to_string();
        rt.handle().spawn(async move {
            let res = crate::engine::handle(&req).await;
            let _ = tx.send(res);
        });
        rx.recv().map_err(|_| CoreError::ChannelClosed)
    }

    /// Call the core JSON command channel, ensuring initialization first.
    pub fn call_raw(&self, request_json: &str) -> Result<String, CoreError> {
        self.ensure_open()?;
        self.call_direct(request_json)
    }

    pub fn call_json(&self, req: Value) -> Result<Value, CoreError> {
        let raw = self.call_raw(&req.to_string())?;
        serde_json::from_str(&raw).map_err(|e| CoreError::Json(format!("{e}: {raw}")))
    }

    pub fn call_direct_json(&self, req: Value) -> Result<Value, CoreError> {
        let raw = self.call_direct(&req.to_string())?;
        serde_json::from_str(&raw).map_err(|e| CoreError::Json(format!("{e}: {raw}")))
    }

    // ---- Typed helpers mirroring the DllFacade commands ----

    pub fn version(&self) -> Result<VersionInfo, CoreError> {
        let v = self.call_json(json!({"cmd": "version"}))?;
        if !json_ok(&v) {
            return Err(CoreError::CoreReturnedError(json_error(&v)));
        }
        serde_json::from_value(v).map_err(|e| CoreError::Json(e.to_string()))
    }

    pub fn parse_share(&self, text: &str) -> Result<ParseShareResult, CoreError> {
        let v = self.call_json(json!({"cmd": "parse_share", "text": text}))?;
        serde_json::from_value(v).map_err(|e| CoreError::Json(e.to_string()))
    }

    pub fn kv_get(&self, key: &str) -> Option<String> {
        let v = self
            .call_json(json!({"cmd": "kv_get", "key": key}))
            .ok()?;
        if !json_ok(&v) {
            return None;
        }
        v.get("value").and_then(Value::as_str).map(ToOwned::to_owned)
    }

    pub fn kv_get_direct(&self, key: &str) -> Option<String> {
        let v = self
            .call_direct_json(json!({"cmd": "kv_get", "key": key}))
            .ok()?;
        if !json_ok(&v) {
            return None;
        }
        v.get("value").and_then(Value::as_str).map(ToOwned::to_owned)
    }

    pub fn kv_put(&self, key: &str, value: &str) -> Result<(), CoreError> {
        let v = self.call_json(json!({"cmd": "kv_put", "key": key, "value": value}))?;
        if json_ok(&v) {
            Ok(())
        } else {
            Err(CoreError::CoreReturnedError(json_error(&v)))
        }
    }

    pub fn key_roundtrip(&self, dir: Option<&str>) -> Result<Value, CoreError> {
        let req = match dir {
            Some(d) if !d.is_empty() => json!({"cmd": "key_roundtrip", "dir": d}),
            _ => json!({"cmd": "key_roundtrip"}),
        };
        self.call_json(req)
    }

    pub fn settings_list(&self) -> Result<AppSettings, CoreError> {
        let v = self.call_json(json!({"cmd": "settings_list"}))?;
        if !json_ok(&v) {
            return Err(CoreError::CoreReturnedError(json_error(&v)));
        }
        let settings = v.get("settings").cloned().unwrap_or_else(|| json!({}));
        serde_json::from_value(settings).map_err(|e| CoreError::Json(e.to_string()))
    }

    pub fn settings_list_raw(&self) -> Result<Value, CoreError> {
        self.call_json(json!({"cmd": "settings_list"}))
    }

    pub fn settings_set(&self, key: &str, value: &str) -> Result<(), CoreError> {
        let v = self.call_json(json!({"cmd": "settings_set", "key": key, "value": value}))?;
        if json_ok(&v) {
            Ok(())
        } else {
            Err(CoreError::CoreReturnedError(json_error(&v)))
        }
    }

    pub fn settings_set_platform(
        &self,
        key: &str,
        platform: &str,
        value: &str,
    ) -> Result<(), CoreError> {
        let v = self.call_json(json!({
            "cmd": "settings_set",
            "key": key,
            "platform": platform,
            "value": value,
        }))?;
        if json_ok(&v) {
            Ok(())
        } else {
            Err(CoreError::CoreReturnedError(json_error(&v)))
        }
    }

    pub fn storage_migrate_db(&self, target_dir: &str) -> Result<StorageMigrateResult, CoreError> {
        let v = self.call_json(json!({"cmd": "storage_migrate_db", "targetDir": target_dir}))?;
        serde_json::from_value(v).map_err(|e| CoreError::Json(e.to_string()))
    }

    pub fn storage_apply_encryption(&self, level: &str) -> Result<Value, CoreError> {
        self.call_json(json!({"cmd": "storage_apply_encryption", "level": level}))
    }

    pub fn auth_export(&self, path: &str, password: &str) -> Result<Value, CoreError> {
        self.call_json(json!({"cmd": "auth_export", "path": path, "password": password}))
    }

    pub fn auth_import(&self, path: &str, password: &str) -> Result<Value, CoreError> {
        self.call_json(json!({"cmd": "auth_import", "path": path, "password": password}))
    }

    pub fn download_list(&self) -> Result<DownloadListResponse, CoreError> {
        let v = self.call_json(json!({"cmd": "download_list"}))?;
        serde_json::from_value(v).map_err(|e| CoreError::Json(e.to_string()))
    }

    pub fn download_submit(
        &self,
        url: &str,
        file_name: &str,
        save_dir: &str,
        platform: Option<&str>,
    ) -> Result<Value, CoreError> {
        let mut req = json!({
            "cmd": "download_submit",
            "url": url,
            "fileName": file_name,
            "saveDir": save_dir,
        });
        if let Some(p) = platform {
            req["platform"] = json!(p);
        }
        self.call_json(req)
    }

    pub fn download_pause(&self, task_id: i64) -> Result<Value, CoreError> {
        self.call_json(json!({"cmd": "download_pause", "taskId": task_id}))
    }

    pub fn download_resume(&self, task_id: i64) -> Result<Value, CoreError> {
        self.call_json(json!({"cmd": "download_resume", "taskId": task_id}))
    }

    pub fn download_remove(&self, task_id: i64, delete_local: bool) -> Result<Value, CoreError> {
        self.call_json(json!({
            "cmd": "download_remove",
            "taskId": task_id,
            "deleteLocal": delete_local,
        }))
    }

    pub fn download_pause_all(&self) -> Result<Value, CoreError> {
        self.call_json(json!({"cmd": "download_pause_all"}))
    }

    pub fn download_resume_all(&self) -> Result<Value, CoreError> {
        self.call_json(json!({"cmd": "download_resume_all"}))
    }

    pub fn download_remove_all(&self, delete_local: bool) -> Result<Value, CoreError> {
        self.call_json(json!({"cmd": "download_remove_all", "deleteLocal": delete_local}))
    }

    pub fn download_remove_completed(&self, delete_local: bool) -> Result<Value, CoreError> {
        self.call_json(json!({
            "cmd": "download_remove_completed",
            "deleteLocal": delete_local,
        }))
    }

    pub fn download_redownload(&self, task_id: i64) -> Result<Value, CoreError> {
        self.call_json(json!({"cmd": "download_redownload", "taskId": task_id}))
    }

    pub fn download_get_link(&self, task_id: i64) -> Result<Value, CoreError> {
        self.call_json(json!({"cmd": "download_get_link", "taskId": task_id}))
    }

    pub fn download_debug_info(&self, task_id: i64, limit: i32) -> Result<DebugInfo, CoreError> {
        let v = self.call_json(json!({
            "cmd": "download_debug_info",
            "taskId": task_id,
            "limit": limit,
        }))?;
        serde_json::from_value(v).map_err(|e| CoreError::Json(e.to_string()))
    }

    pub fn download_debug_export(&self, task_id: i64) -> Result<Value, CoreError> {
        self.call_json(json!({"cmd": "download_debug_export", "taskId": task_id}))
    }

    pub fn download_debug_preempt(&self, task_id: i64, key: &str) -> Result<Value, CoreError> {
        self.call_json(json!({
            "cmd": "download_debug_preempt",
            "taskId": task_id,
            "key": key,
        }))
    }

    pub fn accounts_list(&self) -> Result<Vec<AccountEntry>, CoreError> {
        let v = self.call_json(json!({"cmd": "accounts_list"}))?;
        if !json_ok(&v) {
            return Err(CoreError::CoreReturnedError(json_error(&v)));
        }
        let arr = v.get("accounts").cloned().unwrap_or_else(|| json!([]));
        serde_json::from_value(arr).map_err(|e| CoreError::Json(e.to_string()))
    }

    pub fn account_set_primary(&self, platform: &str, id: &str) -> Result<Value, CoreError> {
        self.call_json(json!({"cmd": "account_set_primary", "platform": platform, "id": id}))
    }

    pub fn account_set_remark(
        &self,
        platform: &str,
        id: &str,
        remark: &str,
    ) -> Result<Value, CoreError> {
        self.call_json(json!({
            "cmd": "account_set_remark",
            "platform": platform,
            "id": id,
            "remark": remark,
        }))
    }

    pub fn account_remove(&self, platform: &str, id: &str) -> Result<Value, CoreError> {
        self.call_json(json!({"cmd": "account_remove", "platform": platform, "id": id}))
    }

    pub fn account_login_cookie(
        &self,
        platform: &str,
        credential: &str,
        new_account: bool,
    ) -> Result<Value, CoreError> {
        self.call_json(json!({
            "cmd": "account_login_cookie",
            "platform": platform,
            "credential": credential,
            "newAccount": new_account,
        }))
    }

    pub fn account_login_password(
        &self,
        platform: &str,
        account: &str,
        password: &str,
    ) -> Result<Value, CoreError> {
        self.call_json(json!({
            "cmd": "account_login_password",
            "platform": platform,
            "account": account,
            "password": password,
        }))
    }

    pub fn share_resolve(&self, url: &str, pwd: &str) -> Result<ShareDetail, CoreError> {
        let v = self.call_json(json!({"cmd": "share_resolve", "url": url, "pwd": pwd}))?;
        serde_json::from_value(v).map_err(|e| CoreError::Json(e.to_string()))
    }

    pub fn share_list(&self, dir_fid: &str) -> Result<Vec<ShareFile>, CoreError> {
        let v = self.call_json(json!({"cmd": "share_list", "dirFid": dir_fid}))?;
        if !json_ok(&v) {
            return Err(CoreError::CoreReturnedError(json_error(&v)));
        }
        let arr = v.get("files").cloned().unwrap_or_else(|| json!([]));
        serde_json::from_value(arr).map_err(|e| CoreError::Json(e.to_string()))
    }

    pub fn share_link(&self, f: &ShareFile) -> Result<DirectLinkResult, CoreError> {
        let v = self.call_json(json!({
            "cmd": "share_link",
            "fid": f.fid,
            "fname": f.fname,
            "fsize": f.fsize,
            "fidToken": f.fid_token,
            "isdir": f.isdir,
            "sourceFid": f.source_fid,
        }))?;
        serde_json::from_value(v).map_err(|e| CoreError::Json(e.to_string()))
    }

    pub fn share_download(&self, f: &ShareFile, save_dir: &str) -> Result<Value, CoreError> {
        self.call_json(json!({
            "cmd": "share_download",
            "fid": f.fid,
            "fname": f.fname,
            "fsize": f.fsize,
            "fidToken": f.fid_token,
            "sourceFid": f.source_fid,
            "saveDir": save_dir,
        }))
    }

    pub fn share_folder_download(
        &self,
        fid: &str,
        fname: &str,
        save_dir: &str,
    ) -> Result<Value, CoreError> {
        self.call_json(json!({
            "cmd": "share_folder_download",
            "fid": fid,
            "fname": fname,
            "saveDir": save_dir,
        }))
    }

    pub fn share_transfer_batch(
        &self,
        files: &[ShareFile],
        to_dir_fid: &str,
    ) -> Result<Value, CoreError> {
        let items: Vec<Value> = files
            .iter()
            .map(|f| {
                json!({
                    "fid": f.fid,
                    "fname": f.fname,
                    "fsize": f.fsize,
                    "fidToken": f.fid_token,
                    "isdir": f.isdir,
                    "sourceFid": f.source_fid,
                })
            })
            .collect();
        self.call_json(json!({
            "cmd": "share_transfer_batch",
            "toDirFid": to_dir_fid,
            "files": items,
        }))
    }

    pub fn batch_list(&self) -> Result<Vec<BatchTask>, CoreError> {
        let v = self.call_json(json!({"cmd": "batch_list"}))?;
        let arr = v.get("batches").cloned().unwrap_or_else(|| json!([]));
        serde_json::from_value(arr).map_err(|e| CoreError::Json(e.to_string()))
    }

    pub fn cloud_list(&self, platform: &str, dir_fid: &str) -> Result<CloudListResult, CoreError> {
        let v = self.call_json(json!({
            "cmd": "cloud_list",
            "platform": platform,
            "dirFid": dir_fid,
        }))?;
        serde_json::from_value(v).map_err(|e| CoreError::Json(e.to_string()))
    }

    pub fn cloud_mkdir(&self, platform: &str, name: &str, dir_fid: &str) -> Result<Value, CoreError> {
        self.call_json(json!({
            "cmd": "cloud_mkdir",
            "platform": platform,
            "name": name,
            "dirFid": dir_fid,
        }))
    }

    pub fn cloud_rename(
        &self,
        platform: &str,
        f: &ShareFile,
        new_name: &str,
    ) -> Result<Value, CoreError> {
        self.call_json(json!({
            "cmd": "cloud_rename",
            "platform": platform,
            "fid": f.fid,
            "fname": f.fname,
            "isdir": f.isdir,
            "fidToken": f.fid_token,
            "newName": new_name,
        }))
    }

    pub fn cloud_move(
        &self,
        platform: &str,
        files: &[ShareFile],
        target_fid: &str,
        target_path: &str,
    ) -> Result<Value, CoreError> {
        let items: Vec<Value> = files
            .iter()
            .map(|f| {
                json!({
                    "fid": f.fid,
                    "fname": f.fname,
                    "isdir": f.isdir,
                    "fidToken": f.fid_token,
                })
            })
            .collect();
        self.call_json(json!({
            "cmd": "cloud_move",
            "platform": platform,
            "targetFid": target_fid,
            "targetPath": target_path,
            "files": items,
        }))
    }

    pub fn cloud_delete(&self, platform: &str, files: &[ShareFile]) -> Result<Value, CoreError> {
        let items: Vec<Value> = files
            .iter()
            .map(|f| {
                json!({
                    "fid": f.fid,
                    "fname": f.fname,
                    "isdir": f.isdir,
                    "fidToken": f.fid_token,
                })
            })
            .collect();
        self.call_json(json!({
            "cmd": "cloud_delete",
            "platform": platform,
            "files": items,
        }))
    }

    pub fn cloud_quota(&self) -> Result<std::collections::HashMap<String, Option<CloudQuota>>, CoreError> {
        let v = self.call_json(json!({"cmd": "cloud_quota"}))?;
        let quotas = v.get("quotas").cloned().unwrap_or_else(|| json!({}));
        serde_json::from_value(quotas).map_err(|e| CoreError::Json(e.to_string()))
    }

    pub fn cloud_download(
        &self,
        platform: &str,
        f: &ShareFile,
        save_dir: &str,
    ) -> Result<Value, CoreError> {
        self.call_json(json!({
            "cmd": "cloud_download",
            "platform": platform,
            "fid": f.fid,
            "fname": f.fname,
            "fsize": f.fsize,
            "fidToken": f.fid_token,
            "saveDir": save_dir,
        }))
    }

    pub fn cloud_link(
        &self,
        platform: &str,
        f: &ShareFile,
    ) -> Result<DirectLinkResult, CoreError> {
        let v = self.call_json(json!({
            "cmd": "cloud_link",
            "platform": platform,
            "fid": f.fid,
            "fname": f.fname,
            "fsize": f.fsize,
            "fidToken": f.fid_token,
        }))?;
        serde_json::from_value(v).map_err(|e| CoreError::Json(e.to_string()))
    }

    pub fn cloud_stream_start(
        &self,
        platform: &str,
        f: &ShareFile,
    ) -> Result<Value, CoreError> {
        self.call_json(json!({
            "cmd": "cloud_stream_start",
            "platform": platform,
            "fid": f.fid,
            "fname": f.fname,
            "fsize": f.fsize,
            "fidToken": f.fid_token,
        }))
    }

    pub fn cloud_share(
        &self,
        platform: &str,
        fids: &[String],
        title: &str,
        passcode: &str,
        expired_type: Option<i32>,
    ) -> Result<Value, CoreError> {
        let mut req = json!({
            "cmd": "cloud_share",
            "platform": platform,
            "fids": fids,
            "title": title,
            "passcode": passcode,
        });
        if let Some(et) = expired_type {
            req["expiredType"] = json!(et);
        }
        self.call_json(req)
    }

    pub fn link_history_list(&self) -> Result<Vec<LinkHistoryItem>, CoreError> {
        let v = self.call_json(json!({"cmd": "link_history_list"}))?;
        let arr = v.get("history").cloned().unwrap_or_else(|| json!([]));
        serde_json::from_value(arr).map_err(|e| CoreError::Json(e.to_string()))
    }

    pub fn link_history_add(
        &self,
        url: &str,
        title: &str,
        platform: &str,
        pwd: &str,
    ) -> Result<Value, CoreError> {
        self.call_json(json!({
            "cmd": "link_history_add",
            "url": url,
            "title": title,
            "platform": platform,
            "pwd": pwd,
        }))
    }

    pub fn link_history_delete(&self, id: i64) -> Result<Value, CoreError> {
        self.call_json(json!({"cmd": "link_history_delete", "id": id}))
    }

    pub fn link_history_clear(&self) -> Result<Value, CoreError> {
        self.call_json(json!({"cmd": "link_history_clear"}))
    }

    pub fn bookmark_list(&self) -> Result<Vec<BookmarkItem>, CoreError> {
        let v = self.call_json(json!({"cmd": "bookmark_list"}))?;
        let arr = v.get("bookmarks").cloned().unwrap_or_else(|| json!([]));
        serde_json::from_value(arr).map_err(|e| CoreError::Json(e.to_string()))
    }

    pub fn bookmark_add(
        &self,
        link: &str,
        title: &str,
        platform: &str,
        pwd: &str,
        category: &str,
    ) -> Result<Value, CoreError> {
        let mut req = json!({
            "cmd": "bookmark_add",
            "link": link,
            "title": title,
            "platform": platform,
            "pwd": pwd,
        });
        if !category.is_empty() {
            req["category"] = json!(category);
        }
        self.call_json(req)
    }

    pub fn bookmark_update_category(&self, id: i64, category: &str) -> Result<Value, CoreError> {
        self.call_json(json!({
            "cmd": "bookmark_update_category",
            "id": id,
            "category": category,
        }))
    }

    pub fn bookmark_delete(&self, id: i64) -> Result<Value, CoreError> {
        self.call_json(json!({"cmd": "bookmark_delete", "id": id}))
    }

    pub fn github_resolve(&self, url: &str) -> Result<GithubResolveResult, CoreError> {
        let v = self.call_json(json!({"cmd": "github_resolve", "url": url}))?;
        serde_json::from_value(v).map_err(|e| CoreError::Json(e.to_string()))
    }

    pub fn github_download(
        &self,
        url: &str,
        file_name: &str,
        save_dir: &str,
    ) -> Result<Value, CoreError> {
        self.call_json(json!({
            "cmd": "github_download",
            "url": url,
            "fileName": file_name,
            "saveDir": save_dir,
        }))
    }

    pub fn video_accounts_list(&self) -> Result<Vec<VideoAccount>, CoreError> {
        let v = self.call_json(json!({"cmd": "video_accounts_list"}))?;
        let arr = v.get("accounts").cloned().unwrap_or_else(|| json!([]));
        serde_json::from_value(arr).map_err(|e| CoreError::Json(e.to_string()))
    }

    pub fn video_login_cookie(&self, platform: &str, cookie: &str) -> Result<Value, CoreError> {
        self.call_json(json!({
            "cmd": "video_login_cookie",
            "platform": platform,
            "cookie": cookie,
        }))
    }

    pub fn video_parse(&self, url: &str, quality_id: &str) -> Result<VideoParseResult, CoreError> {
        let req = if quality_id.is_empty() {
            json!({"cmd": "video_parse", "url": url})
        } else {
            json!({"cmd": "video_parse_quality", "url": url, "qualityId": quality_id})
        };
        let v = self.call_json(req)?;
        serde_json::from_value(v).map_err(|e| CoreError::Json(e.to_string()))
    }

    pub fn video_download(
        &self,
        url: &str,
        quality_id: &str,
        save_dir: &str,
        mode: &str,
    ) -> Result<Value, CoreError> {
        self.call_json(json!({
            "cmd": "video_download",
            "url": url,
            "qualityId": quality_id,
            "saveDir": save_dir,
            "mode": mode,
        }))
    }

    pub fn announcements_list(&self, page: i32) -> Result<AnnouncementListResult, CoreError> {
        let v = self.call_json(json!({"cmd": "announcements_list", "page": page}))?;
        serde_json::from_value(v).map_err(|e| CoreError::Json(e.to_string()))
    }

    pub fn announcement_detail(&self, id: &str) -> Result<AnnouncementDetailResult, CoreError> {
        let v = self.call_json(json!({"cmd": "announcement_detail", "id": id}))?;
        serde_json::from_value(v).map_err(|e| CoreError::Json(e.to_string()))
    }

    pub fn announcement_mark_read(&self, id: &str) -> Result<Value, CoreError> {
        self.call_json(json!({"cmd": "announcement_mark_read", "id": id}))
    }

    pub fn update_check(&self) -> Result<UpdateInfo, CoreError> {
        let v = self.call_json(json!({"cmd": "update_check"}))?;
        serde_json::from_value(v).map_err(|e| CoreError::Json(e.to_string()))
    }

    pub fn github_mirror_refresh(&self) -> Result<Value, CoreError> {
        self.call_json(json!({"cmd": "github_mirror_refresh"}))
    }

    pub fn host_set_machine_id_direct(&self, id: &str) -> Result<Value, CoreError> {
        self.call_direct_json(json!({"cmd": "host_set_machine_id", "id": id}))
    }

    pub fn host_set_proxy_direct(&self, host: Option<&str>, port: i32) -> Result<Value, CoreError> {
        self.call_direct_json(json!({
            "cmd": "host_set_proxy",
            "host": host,
            "port": port,
        }))
    }

    pub fn host_set_ffmpeg_direct(&self, path: &str) -> Result<Value, CoreError> {
        self.call_direct_json(json!({"cmd": "host_set_ffmpeg", "path": path}))
    }
}
