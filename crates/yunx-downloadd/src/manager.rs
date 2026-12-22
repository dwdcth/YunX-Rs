use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::aria2::{Aria2, KvGetFn};
use crate::classify::{Kind, classify_with_options};
use crate::db::{
    Db, ENGINE_ARIA2, ENGINE_FTP, STATUS_DONE, STATUS_ERROR, STATUS_PAUSED, STATUS_PENDING, Task,
};
use crate::ftp::FtpEngine;
use crate::metalink3::{convert_metalink3_to_v4, is_metalink_v3, marshal_metalink4, parse_metalink_v4};

pub const DEFAULT_TRACKERS: &str = "http://tracker.opentrackr.org:1337/announce,udp://tracker.opentrackr.org:1337/announce,udp://open.tracker.cl:1337/announce,udp://tracker.openbittorrent.com:6969/announce,http://tracker.openbittorrent.com:6969/announce,udp://exodus.desync.com:6969/announce,udp://tracker.torrent.eu.org:451/announce,wss://tracker.openwebtorrent.com";

pub type CallFn = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;

#[derive(Clone, Default)]
pub struct Hooks {
    pub kv_get: Option<KvGetFn>,
    pub call: Option<CallFn>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IfExists {
    #[default]
    Ask,
    Overwrite,
    Rename,
    Skip,
}

impl IfExists {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "overwrite" => Self::Overwrite,
            "rename" => Self::Rename,
            "skip" => Self::Skip,
            _ => Self::Ask,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SubmitOpts {
    pub if_exists: IfExists,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SubmitResult {
    pub task_id: i64,
    pub task_ids: Vec<i64>,
    pub engine: String,
    pub name: String,
    #[serde(default)]
    pub exists: bool,
    #[serde(default)]
    pub existing_path: String,
    #[serde(default)]
    pub skipped: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Aria2StatusInfo {
    pub running: bool,
    pub version: String,
    pub port: u16,
    pub bin_path: String,
    pub found: bool,
}

pub struct Manager {
    pub(crate) data_dir: PathBuf,
    pub(crate) db: Arc<Db>,
    pub(crate) aria2: Arc<Aria2>,
    ftp: FtpEngine,
    hooks: Hooks,
    opts_applied: Arc<AtomicBool>,
    ignore_ssl_override: Arc<Mutex<Option<bool>>>,
    ssl_cache: Arc<Mutex<(bool, Option<Instant>)>>,
    dir_cache: Mutex<(String, Option<Instant>)>,
}

impl Manager {
    pub fn init(data_dir: PathBuf, hooks: Hooks) -> Result<Arc<Self>, String> {
        std::fs::create_dir_all(&data_dir).map_err(|e| format!("创建数据目录失败: {e}"))?;
        let db = Arc::new(Db::open(&data_dir)?);
        let opts_applied = Arc::new(AtomicBool::new(false));
        let ftp = FtpEngine::new(db.clone());

        let call_for_tr = hooks.call.clone();
        let tracker_fn = Arc::new(move || {
            if let Some(ref call) = call_for_tr
                && let Ok(raw) = call(r#"{"cmd":"settings_list"}"#)
                && let Ok(v) = serde_json::from_str::<Value>(&raw)
                && let Some(tr) = v
                    .get("settings")
                    .and_then(|s| s.get("btTrackers"))
                    .and_then(Value::as_str)
            {
                let norm = normalize_tracker_list(tr);
                if !norm.is_empty() {
                    return norm;
                }
            }
            DEFAULT_TRACKERS.to_string()
        });

        let call_for_lim = hooks.call.clone();
        let lim_cache = Arc::new(Mutex::new((0i64, None::<Instant>)));
        ftp.set_speed_limit_fn(Arc::new(move || {
            if let Ok(g) = lim_cache.lock()
                && let Some(at) = g.1
                && at.elapsed() < Duration::from_secs(30)
            {
                return g.0;
            }
            let val = call_for_lim
                .as_ref()
                .and_then(|c| c(r#"{"cmd":"settings_list"}"#).ok())
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .and_then(|v| {
                    v.get("settings")
                        .and_then(|s| s.get("downloadSpeedLimit"))
                        .and_then(Value::as_i64)
                })
                .unwrap_or(0);
            if let Ok(mut g) = lim_cache.lock() {
                *g = (val, Some(Instant::now()));
            }
            val
        }));

        let call_for_ssl = hooks.call.clone();
        let ignore_ssl_override: Arc<Mutex<Option<bool>>> = Arc::new(Mutex::new(None));
        let ssl_cache: Arc<Mutex<(bool, Option<Instant>)>> = Arc::new(Mutex::new((false, None)));
        let ov_c = ignore_ssl_override.clone();
        let cache_c = ssl_cache.clone();
        let ignore_ssl_fn: crate::aria2::IgnoreSslFn = Arc::new(move || {
            if let Ok(g) = ov_c.lock()
                && let Some(v) = *g
            {
                return v;
            }
            if let Ok(g) = cache_c.lock()
                && let Some(at) = g.1
                && at.elapsed() < Duration::from_secs(30)
            {
                return g.0;
            }
            let val = call_for_ssl
                .as_ref()
                .and_then(|c| c(r#"{"cmd":"settings_list"}"#).ok())
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .and_then(|v| {
                    v.get("settings")
                        .and_then(|s| s.get("ignoreSslCert"))
                        .and_then(Value::as_bool)
                })
                .unwrap_or(false);
            if let Ok(mut g) = cache_c.lock() {
                *g = (val, Some(Instant::now()));
            }
            val
        });
        ftp.set_ignore_ssl_fn(ignore_ssl_fn.clone());

        let opts_exit = opts_applied.clone();
        let on_exit = Arc::new(move || {
            opts_exit.store(false, Ordering::Relaxed);
        });

        let mgr_weak = Arc::new(Mutex::new(None::<std::sync::Weak<Manager>>));
        let mgr_weak_ready = mgr_weak.clone();
        let on_ready = Arc::new(move || {
            if let Ok(g) = mgr_weak_ready.lock()
                && let Some(w) = g.as_ref()
                && let Some(m) = w.upgrade()
            {
                m.apply_options_once();
            }
        });

        let call_for_dir = hooks.call.clone();
        let dd_fallback = data_dir.clone();
        let default_dir_fn = Arc::new(move || resolve_default_dir(call_for_dir.as_ref(), &dd_fallback));

        let aria2 = Arc::new(Aria2::new(
            db.clone(),
            data_dir.clone(),
            hooks.kv_get.clone(),
            Some(default_dir_fn),
            Some(tracker_fn),
            Some(ignore_ssl_fn),
            Some(on_exit),
            Some(on_ready),
        ));

        let mgr = Arc::new(Self {
            data_dir,
            db,
            aria2,
            ftp,
            hooks,
            opts_applied,
            ignore_ssl_override,
            ssl_cache,
            dir_cache: Mutex::new((String::new(), None)),
        });
        if let Ok(mut g) = mgr_weak.lock() {
            *g = Some(Arc::downgrade(&mgr));
        }
        Ok(mgr)
    }

    pub fn close(&self) {
        self.aria2.shutdown();
        self.ftp.stop();
    }

    pub fn set_ignore_ssl(&self, ignore: bool) {
        if let Ok(mut g) = self.ignore_ssl_override.lock() {
            *g = Some(ignore);
        }
        if let Ok(mut g) = self.ssl_cache.lock() {
            *g = (ignore, Some(Instant::now()));
        }
        if self.aria2.running() {
            let val = if ignore { "false" } else { "true" };
            let _ = self
                .aria2
                .change_global_option(json!({ "check-certificate": val }));
        }
    }

    pub(crate) fn ignore_ssl(&self) -> bool {
        if let Ok(g) = self.ignore_ssl_override.lock()
            && let Some(v) = *g
        {
            return v;
        }
        if let Ok(g) = self.ssl_cache.lock()
            && let Some(at) = g.1
            && at.elapsed() < Duration::from_secs(30)
        {
            return g.0;
        }
        let val = self
            .hooks
            .call
            .as_ref()
            .and_then(|c| c(r#"{"cmd":"settings_list"}"#).ok())
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|v| {
                v.get("settings")
                    .and_then(|s| s.get("ignoreSslCert"))
                    .and_then(Value::as_bool)
            })
            .unwrap_or(false);
        if let Ok(mut g) = self.ssl_cache.lock() {
            *g = (val, Some(Instant::now()));
        }
        val
    }

    pub fn default_dir(&self) -> String {
        if let Ok(g) = self.dir_cache.lock()
            && let Some(at) = g.1
            && at.elapsed() < Duration::from_secs(30)
            && !g.0.is_empty()
        {
            return g.0.clone();
        }
        let dir = resolve_default_dir(self.hooks.call.as_ref(), &self.data_dir);
        if let Ok(mut g) = self.dir_cache.lock() {
            *g = (dir.clone(), Some(Instant::now()));
        }
        dir
    }

    pub(crate) fn apply_options_once(&self) {
        if self.opts_applied.swap(true, Ordering::Relaxed) {
            return;
        }
        let _ = self.apply_global_options();
    }

    pub fn apply_global_options(&self) -> Result<(), String> {
        let Some(ref call) = self.hooks.call else {
            return Ok(());
        };
        if !self.aria2.running() {
            return Ok(());
        }
        let raw = call(r#"{"cmd":"settings_list"}"#)?;
        let env: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        let Some(settings) = env.get("settings") else {
            return Ok(());
        };
        let opts = global_options_from_settings(settings);
        for (k, v) in opts {
            if let Err(e) = self.aria2.change_global_option(json!({ k: v }))
                && !e.contains("Unknown option")
                && !e.contains("Inval")
            {
                return Err(e);
            }
        }
        Ok(())
    }

    pub fn submit_opts(
        &self,
        source: &str,
        save_dir: &str,
        opts: SubmitOpts,
    ) -> Result<SubmitResult, String> {
        let ignore_ssl = self.ignore_ssl();
        let mut c = classify_with_options(source, ignore_ssl);
        if !c.err.is_empty() {
            return Err(c.err);
        }
        let dir = if save_dir.is_empty() {
            self.default_dir()
        } else {
            save_dir.to_string()
        };
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建保存目录失败: {e}"))?;

        if !c.name.is_empty() && c.kind != Kind::Ftp && c.kind != Kind::Ftps {
            let target = PathBuf::from(&dir).join(sanitize_file_name(&c.name));
            if target.exists() {
                match opts.if_exists {
                    IfExists::Overwrite => {
                        let _ = std::fs::remove_file(&target);
                    }
                    IfExists::Skip => {
                        return Ok(SubmitResult {
                            skipped: true,
                            name: c.name,
                            ..Default::default()
                        });
                    }
                    IfExists::Rename => {
                        c.name = auto_rename(Path::new(&dir), &c.name);
                    }
                    IfExists::Ask => {
                        return Ok(SubmitResult {
                            exists: true,
                            existing_path: target.to_string_lossy().into_owned(),
                            name: c.name,
                            ..Default::default()
                        });
                    }
                }
            }
        }

        match c.kind {
            Kind::Ftp | Kind::Ftps => {
                let id = self.ftp.submit(&c.url, &dir, &c.name)?;
                Ok(SubmitResult {
                    task_id: id,
                    task_ids: vec![id],
                    engine: ENGINE_FTP.to_string(),
                    name: c.name,
                    ..Default::default()
                })
            }
            Kind::Magnet | Kind::Http | Kind::Sftp => {
                let check_cert = if ignore_ssl { "false" } else { "true" };
                let gid = self
                    .aria2
                    .add_uri(&[c.url.clone()], json!({ "dir": dir, "check-certificate": check_cert }))?;
                self.apply_options_once();
                let mut t = Task {
                    engine: ENGINE_ARIA2.to_string(),
                    gid,
                    url: c.url,
                    name: c.name.clone(),
                    save_dir: dir,
                    status: STATUS_PENDING.to_string(),
                    ..Default::default()
                };
                self.db.insert_task(&mut t)?;
                Ok(SubmitResult {
                    task_id: t.id,
                    task_ids: vec![t.id],
                    engine: ENGINE_ARIA2.to_string(),
                    name: c.name,
                    ..Default::default()
                })
            }
            Kind::Torrent => {
                let check_cert = if ignore_ssl { "false" } else { "true" };
                let b64 = base64::engine::general_purpose::STANDARD.encode(&c.torrent_data);
                let gid = self
                    .aria2
                    .add_torrent(&b64, json!({ "dir": dir, "check-certificate": check_cert }))?;
                self.apply_options_once();
                let mut t = Task {
                    engine: ENGINE_ARIA2.to_string(),
                    gid,
                    url: source.to_string(),
                    name: c.name.clone(),
                    save_dir: dir,
                    status: STATUS_PENDING.to_string(),
                    ..Default::default()
                };
                self.db.insert_task(&mut t)?;
                Ok(SubmitResult {
                    task_id: t.id,
                    task_ids: vec![t.id],
                    engine: ENGINE_ARIA2.to_string(),
                    name: c.name,
                    ..Default::default()
                })
            }
            Kind::Metalink => self.submit_metalink(source, &c.metalink_data, &dir),
            Kind::Invalid => Err("不支持的下载类型".to_string()),
        }
    }

    fn submit_metalink(
        &self,
        source: &str,
        data: &[u8],
        save_dir: &str,
    ) -> Result<SubmitResult, String> {
        let (v4, converted) = if is_metalink_v3(data) {
            (convert_metalink3_to_v4(data)?, true)
        } else {
            match parse_metalink_v4(data) {
                Ok(m) => (m, false),
                Err(_) => (convert_metalink3_to_v4(data)?, true),
            }
        };
        let names: Vec<String> = v4
            .files
            .iter()
            .filter(|f| !f.urls.is_empty())
            .map(|f| f.name.clone())
            .collect();
        if names.is_empty() {
            return Err("metalink 中没有可下载的文件".to_string());
        }
        let payload = if converted {
            let out = marshal_metalink4(&v4);
            let cache_dir = self.data_dir.join("cache");
            let _ = std::fs::create_dir_all(&cache_dir);
            let ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let _ = std::fs::write(cache_dir.join(format!("metalink4-{ms}.meta4")), &out);
            out
        } else {
            data.to_vec()
        };
        let b64 = base64::engine::general_purpose::STANDARD.encode(&payload);
        let check_cert = if self.ignore_ssl() { "false" } else { "true" };
        let gids = self
            .aria2
            .add_metalink(&b64, json!({ "dir": save_dir, "check-certificate": check_cert }))?;
        self.apply_options_once();
        let mut ids = Vec::new();
        for (i, gid) in gids.into_iter().enumerate() {
            let name = names.get(i).cloned().unwrap_or_default();
            let mut t = Task {
                engine: ENGINE_ARIA2.to_string(),
                gid,
                url: source.to_string(),
                name,
                save_dir: save_dir.to_string(),
                status: STATUS_PENDING.to_string(),
                ..Default::default()
            };
            self.db.insert_task(&mut t)?;
            ids.push(t.id);
        }
        Ok(SubmitResult {
            task_id: ids.first().copied().unwrap_or(0),
            task_ids: ids,
            engine: ENGINE_ARIA2.to_string(),
            name: names.first().cloned().unwrap_or_default(),
            ..Default::default()
        })
    }

    pub fn list(&self) -> Result<Vec<Task>, String> {
        self.db.list_tasks()
    }

    pub fn pause(&self, id: i64) -> Result<(), String> {
        let t = self
            .db
            .get_task(id)?
            .ok_or_else(|| "任务不存在".to_string())?;
        if t.is_terminal() {
            return Err("任务已结束".to_string());
        }
        if t.engine == ENGINE_FTP {
            return self.ftp.pause(id);
        }
        if !t.gid.is_empty()
            && let Err(e) = self.aria2.pause(&t.gid)
            && !tolerable_aria2_err(&e)
        {
            return Err(e);
        }
        self.db.set_status(id, STATUS_PAUSED, "")
    }

    pub fn resume(&self, id: i64) -> Result<(), String> {
        let t = self
            .db
            .get_task(id)?
            .ok_or_else(|| "任务不存在".to_string())?;
        if t.status != STATUS_PAUSED && t.status != STATUS_ERROR {
            return Err(format!("任务当前状态({})不可恢复", t.status));
        }
        if t.engine == ENGINE_FTP {
            return self.ftp.resume(id);
        }
        if t.status == STATUS_ERROR {
            return self.retry_aria2(&t);
        }
        if !t.gid.is_empty()
            && let Err(e) = self.aria2.unpause(&t.gid)
        {
            // Only re-submit when GID is genuinely gone ("is not found"); avoid losing progress on transient errors.
            if e.contains("is not found") {
                return self.retry_aria2(&t);
            }
            if !tolerable_aria2_err(&e) {
                return Err(e);
            }
        }
        self.db.set_status(id, STATUS_PENDING, "")
    }

    fn retry_aria2(&self, t: &Task) -> Result<(), String> {
        if !t.gid.is_empty() {
            let _ = self.aria2.remove(&t.gid);
        }
        self.apply_options_once();
        let ignore_ssl = self.ignore_ssl();
        let check_cert = if ignore_ssl { "false" } else { "true" };
        let c = classify_with_options(&t.url, ignore_ssl);
        if !c.err.is_empty() {
            return Err(format!("原链接无法重新分类: {}", c.err));
        }
        let gid = match c.kind {
            Kind::Magnet | Kind::Http | Kind::Sftp => {
                self.aria2.add_uri(&[c.url], json!({ "dir": t.save_dir, "check-certificate": check_cert }))?
            }
            Kind::Torrent => {
                let b64 = base64::engine::general_purpose::STANDARD.encode(&c.torrent_data);
                self.aria2.add_torrent(&b64, json!({ "dir": t.save_dir, "check-certificate": check_cert }))?
            }
            Kind::Metalink => {
                let _ = self.submit_opts(
                    &t.url,
                    &t.save_dir,
                    SubmitOpts {
                        if_exists: IfExists::Rename,
                    },
                )?;
                return Ok(());
            }
            _ => return Err("该类型暂不支持重试".to_string()),
        };
        let mut updated = t.clone();
        updated.gid = gid;
        updated.status = STATUS_PENDING.to_string();
        updated.err.clear();
        updated.speed = 0;
        self.db.update_task(&updated)
    }

    pub fn remove(&self, id: i64) -> Result<(), String> {
        let Some(t) = self.db.get_task(id)? else {
            return Ok(());
        };
        if t.engine == ENGINE_FTP {
            return self.ftp.remove(id);
        }
        if !t.gid.is_empty()
            && !t.is_terminal()
            && let Err(e) = self.aria2.remove(&t.gid)
            && !tolerable_aria2_err(&e)
        {
            return Err(e);
        }
        self.db.delete_task(id)
    }

    pub fn remove_file(&self, id: i64) -> Result<(), String> {
        let Some(t) = self.db.get_task(id)? else {
            return Ok(());
        };
        if t.engine == ENGINE_FTP {
            self.ftp.remove(id)?;
            self.wait_task_row_gone(id, Duration::from_secs(5));
            return remove_local_file(&t.save_path);
        }
        if !t.gid.is_empty()
            && !t.is_terminal()
            && let Err(e) = self.aria2.remove(&t.gid)
            && !tolerable_aria2_err(&e)
        {
            return Err(e);
        }
        let file_err = if !t.gid.is_empty() && self.aria2.running() {
            if self.aria2.remove_download_file(&t.gid).is_ok() {
                Ok(())
            } else {
                remove_local_file(&t.save_path)
            }
        } else {
            remove_local_file(&t.save_path)
        };
        self.db.delete_task(id)?;
        file_err
    }

    /// Delete all completed normal download tasks (optionally deleting local files too, PR #146).
    pub fn remove_completed(&self, delete_local: bool) -> Result<usize, String> {
        let tasks = self.db.list_tasks()?;
        let mut removed = 0usize;
        for t in tasks {
            if t.status != STATUS_DONE {
                continue;
            }
            if delete_local {
                let _ = self.remove_file(t.id);
            } else {
                let _ = self.remove(t.id);
            }
            removed += 1;
        }
        Ok(removed)
    }

    fn wait_task_row_gone(&self, id: i64, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if matches!(self.db.get_task(id), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(120));
        }
    }

    pub fn pause_all(&self) {
        let _ = self.aria2.pause_all();
        self.ftp.pause_all();
        if let Ok(tasks) = self.db.list_tasks() {
            for t in tasks {
                if t.engine == ENGINE_ARIA2
                    && (t.status == STATUS_PENDING || t.status == crate::db::STATUS_ACTIVE)
                {
                    let _ = self.db.set_status(t.id, STATUS_PAUSED, "");
                }
            }
        }
    }

    pub fn resume_all(&self) {
        let _ = self.aria2.unpause_all();
        self.ftp.resume_all();
        if let Ok(tasks) = self.db.list_tasks() {
            for t in tasks {
                if t.engine == ENGINE_ARIA2
                    && (t.status == STATUS_PAUSED || t.status == STATUS_ERROR)
                {
                    let _ = self.db.set_status(t.id, STATUS_PENDING, "");
                }
            }
        }
    }

    pub fn remove_all(&self) {
        if let Ok(tasks) = self.db.list_tasks() {
            for t in tasks {
                let _ = self.remove(t.id);
            }
        }
    }

    pub fn aria2_status(&self) -> Aria2StatusInfo {
        let (running, port, version, bin_path, found) = self.aria2.status();
        Aria2StatusInfo {
            running,
            version,
            port,
            bin_path,
            found,
        }
    }
}

pub fn normalize_tracker_list(v: &str) -> String {
    let mut seen = HashSet::new();
    let mut parts = Vec::new();
    for line in v.split(['\n', '\r', ',']) {
        let t = line.trim();
        if t.is_empty() || !seen.insert(t.to_string()) {
            continue;
        }
        parts.push(t.to_string());
    }
    parts.join(",")
}

pub fn global_options_from_settings(s: &Value) -> Vec<(String, String)> {
    let mut opts = Vec::new();
    if let Some(b) = s.get("btDhtEnabled").and_then(Value::as_bool) {
        opts.push(("bt-enable-dht".to_string(), b.to_string()));
    }
    let tr = s
        .get("btTrackers")
        .and_then(Value::as_str)
        .map(normalize_tracker_list)
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| DEFAULT_TRACKERS.to_string());
    opts.push(("bt-tracker".to_string(), tr));
    if let Some(n) = s.get("maxConcurrentDownloads").and_then(Value::as_i64)
        && n > 0
    {
        opts.push(("max-concurrent-downloads".to_string(), n.to_string()));
    }
    if let Some(lim) = s.get("downloadSpeedLimit").and_then(Value::as_i64) {
        opts.push((
            "max-overall-download-limit".to_string(),
            lim.max(0).to_string(),
        ));
    }
    let ignore_ssl = s
        .get("ignoreSslCert")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    opts.push((
        "check-certificate".to_string(),
        if ignore_ssl { "false" } else { "true" }.to_string(),
    ));
    opts
}

fn resolve_default_dir(call: Option<&CallFn>, data_dir: &Path) -> String {
    if let Some(c) = call
        && let Ok(raw) = c(r#"{"cmd":"settings_list"}"#)
        && let Ok(v) = serde_json::from_str::<Value>(&raw)
        && let Some(dir) = v
            .get("settings")
            .and_then(|s| s.get("downloadDirUri"))
            .and_then(Value::as_str)
    {
        let stripped = dir.strip_prefix("file://").unwrap_or(dir);
        if !stripped.is_empty() {
            return stripped.to_string();
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let dl = PathBuf::from(home).join("Downloads");
        return dl.to_string_lossy().into_owned();
    }
    data_dir.join("downloads").to_string_lossy().into_owned()
}

pub fn sanitize_file_name(name: &str) -> String {
    let base = Path::new(name)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("download");
    let cleaned: String = base
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    if cleaned.is_empty() {
        "download".to_string()
    } else {
        cleaned
    }
}

fn auto_rename(dir: &Path, name: &str) -> String {
    let p = Path::new(name);
    let stem = p
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(name);
    let ext = p
        .extension()
        .and_then(|s| s.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    for i in 1.. {
        let cand = format!("{stem}({i}){ext}");
        if !dir.join(&cand).exists() {
            return cand;
        }
    }
    name.to_string()
}

fn remove_local_file(save_path: &str) -> Result<(), String> {
    if save_path.is_empty() {
        return Ok(());
    }
    let p = Path::new(save_path);
    if !p.exists() {
        return Ok(());
    }
    if p.is_dir() {
        std::fs::remove_dir_all(p)
            .map_err(|e| format!("删除本地目录失败({save_path}): {e}"))
    } else {
        std::fs::remove_file(p)
            .map_err(|e| format!("删除本地文件失败({save_path}): {e}"))
    }
}

fn tolerable_aria2_err(err: &str) -> bool {
    [
        "cannot be paused",
        "cannot be unpaused",
        "cannot be removed",
        "is not found",
        "GID",
        "already",
    ]
    .iter()
    .any(|k| err.contains(k))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_options_includes_check_certificate() {
        let on = global_options_from_settings(&json!({ "ignoreSslCert": true }));
        assert!(on.contains(&("check-certificate".to_string(), "false".to_string())));

        let off = global_options_from_settings(&json!({ "ignoreSslCert": false }));
        assert!(off.contains(&("check-certificate".to_string(), "true".to_string())));

        let missing = global_options_from_settings(&json!({}));
        assert!(missing.contains(&("check-certificate".to_string(), "true".to_string())));
    }
}
