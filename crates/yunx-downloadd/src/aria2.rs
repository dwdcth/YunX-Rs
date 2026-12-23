use std::fs::OpenOptions;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use rand::RngCore;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::db::{Db, Task, STATUS_ACTIVE, STATUS_DONE, STATUS_ERROR, STATUS_PAUSED, STATUS_PENDING};

/// aria2 bin 路径探测缓存 TTL：高频 status() 不再反复扫描 $PATH，路径设置变更最迟 30s 后生效
const BIN_CACHE_TTL: Duration = Duration::from_secs(30);

/// 批量轮询 tellStatus 只取所需字段，减小 RPC 响应体积
const STATUS_KEYS: &[&str] = &[
    "gid",
    "status",
    "totalLength",
    "completedLength",
    "downloadSpeed",
    "errorCode",
    "errorMessage",
    "files",
    // ★ 磁力/种子元数据下载完成后，aria2 在 followedBy 里给出派生新 gid（真实文件下载），
    //   缺它会把元数据完成误判成任务完成
    "followedBy",
];

pub type KvGetFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;
pub type DefaultDirFn = Arc<dyn Fn() -> String + Send + Sync>;
pub type TrackerFn = Arc<dyn Fn() -> String + Send + Sync>;
pub type IgnoreSslFn = Arc<dyn Fn() -> bool + Send + Sync>;
pub type OnEventFn = Arc<dyn Fn() + Send + Sync>;

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct Aria2FileEntry {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub length: String,
    #[serde(default, rename = "completedLength")]
    pub completed_length: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct Aria2Status {
    #[serde(default)]
    pub gid: String,
    #[serde(default)]
    pub status: String,
    #[serde(default, rename = "totalLength")]
    pub total_length: String,
    #[serde(default, rename = "completedLength")]
    pub completed_length: String,
    #[serde(default, rename = "downloadSpeed")]
    pub download_speed: String,
    #[serde(default, rename = "errorCode")]
    pub error_code: String,
    #[serde(default, rename = "errorMessage")]
    pub error_message: String,
    #[serde(default, rename = "infoHash")]
    pub info_hash: String,
    /// 元数据（磁力/.torrent/.metalink 被 follow）完成后派生的新 gid 列表；其余字段是 String，此字段是数组
    #[serde(default, rename = "followedBy")]
    pub followed_by: Vec<String>,
    #[serde(default)]
    pub files: Vec<Aria2FileEntry>,
}

struct RuntimeState {
    child: Option<Child>,
    running: bool,
    stopped: bool,
    port: u16,
    secret: String,
    bin_path: String,
    found: bool,
    /// 运行期版本号缓存：进程拉起就绪后写入，status() 运行中零额外 RPC
    version: String,
    /// (bin 路径, 是否找到, 采样时间)：TTL 缓存避免高频 status() 反复扫 PATH
    bin_cache: Option<(String, bool, Instant)>,
}

pub struct Aria2 {
    state: Arc<Mutex<RuntimeState>>,
    db: Arc<Db>,
    data_dir: PathBuf,
    kv_get: Option<KvGetFn>,
    default_dir: Option<DefaultDirFn>,
    tracker_fn: Option<TrackerFn>,
    ignore_ssl_fn: Option<IgnoreSslFn>,
    on_exit: Option<OnEventFn>,
    on_ready: Option<OnEventFn>,
    client: Client,
    poll_once: Once,
    poll_quit: Arc<AtomicBool>,
}

impl Aria2 {
    pub fn new(
        db: Arc<Db>,
        data_dir: PathBuf,
        kv_get: Option<KvGetFn>,
        default_dir: Option<DefaultDirFn>,
        tracker_fn: Option<TrackerFn>,
        ignore_ssl_fn: Option<IgnoreSslFn>,
        on_exit: Option<OnEventFn>,
        on_ready: Option<OnEventFn>,
    ) -> Self {
        let client = Client::builder()
            .timeout(Duration::from_secs(10))
            .no_proxy()
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            state: Arc::new(Mutex::new(RuntimeState {
                child: None,
                running: false,
                stopped: false,
                port: 0,
                secret: String::new(),
                bin_path: String::new(),
                found: false,
                version: String::new(),
                bin_cache: None,
            })),
            db,
            data_dir,
            kv_get,
            default_dir,
            tracker_fn,
            ignore_ssl_fn,
            on_exit,
            on_ready,
            client,
            poll_once: Once::new(),
            poll_quit: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn find_binary(&self) -> (String, bool) {
        let exe = aria2_exe_name();
        // 1. Explicit KV setting `settings.aria2Path` (with legacy `aria2.binPath` fallback)
        if let Some(ref kv) = self.kv_get {
            for key in ["settings.aria2Path", "aria2.binPath"] {
                if let Some(p) = kv(key)
                    && !p.is_empty()
                    && Path::new(&p).is_file()
                {
                    return (p, true);
                }
            }
        }
        // 2. Environment variable
        if let Ok(p) = std::env::var("YUNX_ARIA2_BIN")
            && !p.is_empty()
            && Path::new(&p).is_file()
        {
            return (p, true);
        }
        // 3. Bundled sibling `aria2-next` next to `yunx` / `yunx-web` executable
        if let Some(p) = find_bundled_next_to_exe() {
            return (p.to_string_lossy().into_owned(), true);
        }
        // 4. PATH `aria2-next`
        if let Some(p) = find_in_path("aria2-next") {
            return (p, true);
        }
        // 5. Shared tools dir
        if let Some(home) = std::env::var_os("HOME") {
            let p = PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("yunx-desktop")
                .join("tools")
                .join(exe);
            if p.is_file() {
                return (p.to_string_lossy().into_owned(), true);
            }
        }
        // 6. Data dir tools
        let p = self.data_dir.join("tools").join(exe);
        if p.is_file() {
            return (p.to_string_lossy().into_owned(), true);
        }
        // 7. Fallback hint: `aria2c` in PATH
        if let Some(p) = find_in_path("aria2c") {
            return (p, true);
        }
        (String::new(), false)
    }

    pub fn running(&self) -> bool {
        self.state.lock().map(|s| s.running).unwrap_or(false)
    }

    pub fn status(&self) -> (bool, u16, String, String, bool) {
        let now = Instant::now();
        {
            // 快路径：bin 缓存未过期时直接返回（含运行期 version 缓存，零 RPC、零 PATH 扫描）
            let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((bin, found, at)) = g.bin_cache.as_ref()
                && now.duration_since(*at) < BIN_CACHE_TTL
            {
                return (g.running, g.port, g.version.clone(), bin.clone(), *found);
            }
        }
        // 缓存未命中/过期：真实探测一次并回填
        let (bin, found) = self.find_binary();
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.bin_cache = Some((bin.clone(), found, now));
        (g.running, g.port, g.version.clone(), bin, found)
    }

    pub fn ensure_running(&self) -> Result<(), String> {
        {
            let mut g = self.state.lock().map_err(|_| "aria2 锁损坏".to_string())?;
            if g.stopped {
                return Err("aria2 已随应用停止".to_string());
            }
            if g.running {
                if let Some(child) = g.child.as_mut()
                    && matches!(child.try_wait(), Ok(None))
                {
                    return Ok(());
                }
                g.running = false;
                g.child = None;
            }
            let (bin, found) = self.find_binary();
            g.bin_path = bin.clone();
            g.found = found;
            // 拉起进程时同步刷新路径缓存（KV 路径设置变更立即生效）
            g.bin_cache = Some((bin.clone(), found, Instant::now()));
            if !found {
                return Err("未找到 aria2-next / aria2c，请在设置中配置路径或安装到 PATH".to_string());
            }

            let port = pick_free_port(6900, 6999)?;
            let mut secret_bytes = [0u8; 16];
            rand::rng().fill_bytes(&mut secret_bytes);
            let secret = hex::encode(secret_bytes);

            let state_dir = self.data_dir.join("aria2");
            let _ = std::fs::create_dir_all(&state_dir);
            let dir = self
                .default_dir
                .as_ref()
                .map(|f| f())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| self.data_dir.to_string_lossy().into_owned());

            let log_file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.data_dir.join("aria2.log"))
                .map_err(|e| format!("打开 aria2 日志失败: {e}"))?;
            let log_err = log_file
                .try_clone()
                .map_err(|e| format!("克隆 aria2 日志句柄失败: {e}"))?;

            let mut cmd = Command::new(&bin);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                cmd.creation_flags(CREATE_NO_WINDOW);
            }
            cmd.arg("--enable-rpc")
                .arg(format!("--rpc-listen-port={port}"))
                .arg("--rpc-listen-all=false")
                .arg(format!("--rpc-secret={secret}"))
                .arg(format!("--dir={dir}"))
                .arg("--continue=true")
                .arg("--allow-overwrite=false")
                .arg("--auto-file-renaming=false");

            // aria2-next uses --state-dir, upstream aria2c does not support it.
            let is_aria2c = Path::new(&bin)
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("aria2c"))
                .unwrap_or(false);
            if !is_aria2c {
                cmd.arg(format!("--state-dir={}", state_dir.display()));
            }
            // Do NOT pass --all-proxy (breaks raw TCP BT peer traffic under TUN/Fake-IP).
            if let Some(ref tr_fn) = self.tracker_fn {
                let tr = tr_fn();
                if !tr.is_empty() {
                    cmd.arg(format!("--bt-tracker={tr}"));
                }
            }
            if self.ignore_ssl_fn.as_ref().map(|f| f()).unwrap_or(false) {
                cmd.arg("--check-certificate=false");
            }
            cmd.stdout(Stdio::from(log_file)).stderr(Stdio::from(log_err));

            let child = cmd
                .spawn()
                .map_err(|e| format!("启动 aria2 ({bin}) 失败: {e}"))?;
            g.child = Some(child);
            g.port = port;
            g.secret = secret;
            g.running = true;
        }

        let (url, secret) = self.rpc_target()?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(res) = self.post_rpc(&url, &secret, "aria2.getVersion", vec![]) {
                // 就绪探测成功即缓存版本号，运行期 status() 零额外 RPC
                {
                    let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    g.version = res
                        .get("version")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                }
                self.start_polling_once();
                if let Some(cb) = self.on_ready.clone() {
                    std::thread::spawn(move || cb());
                }
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }

        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut child) = g.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        g.running = false;
        g.version.clear();
        if let Some(ref cb) = self.on_exit {
            cb();
        }
        Err("aria2 RPC 就绪超时".to_string())
    }

    pub fn shutdown(&self) {
        self.poll_quit.store(true, Ordering::Relaxed);
        let child_opt = {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            g.stopped = true;
            g.running = false;
            g.version.clear();
            g.child.take()
        };
        if let Some(mut child) = child_opt {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn rpc_target(&self) -> Result<(String, String), String> {
        let g = self.state.lock().map_err(|_| "aria2 锁损坏".to_string())?;
        if !g.running {
            return Err("aria2 未运行".to_string());
        }
        Ok((format!("http://127.0.0.1:{}/jsonrpc", g.port), g.secret.clone()))
    }

    fn post_rpc(
        &self,
        url: &str,
        secret: &str,
        method: &str,
        mut params: Vec<Value>,
    ) -> Result<Value, String> {
        let mut all = Vec::with_capacity(params.len() + 1);
        all.push(json!(format!("token:{secret}")));
        all.append(&mut params);
        let body = json!({
            "jsonrpc": "2.0",
            "id": "yunx",
            "method": method,
            "params": all,
        });
        let resp = self
            .client
            .post(url)
            .json(&body)
            .send()
            .map_err(|e| format!("RPC 请求失败: {e}"))?;
        let env: Value = resp
            .json()
            .map_err(|e| format!("RPC 响应解析失败: {e}"))?;
        if let Some(err) = env.get("error") {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            return Err(format!("aria2: {msg}"));
        }
        Ok(env.get("result").cloned().unwrap_or(Value::Null))
    }

    pub fn call(&self, method: &str, params: Vec<Value>) -> Result<Value, String> {
        self.ensure_running()?;
        let (url, secret) = self.rpc_target()?;
        self.post_rpc(&url, &secret, method, params)
    }

    pub fn get_version(&self) -> Result<String, String> {
        let res = self.call("aria2.getVersion", vec![])?;
        Ok(res
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string())
    }

    pub fn add_uri(&self, uris: &[String], options: Value) -> Result<String, String> {
        let sanitized: Vec<String> = uris
            .iter()
            .map(|u| {
                if u.to_ascii_lowercase().starts_with("magnet:") {
                    crate::magnet::sanitize_magnet(u)
                } else {
                    u.clone()
                }
            })
            .collect();
        let res = self.call("aria2.addUri", vec![json!(sanitized), options])?;
        res.as_str()
            .map(ToOwned::to_owned)
            .ok_or_else(|| "aria2 addUri 未返回 gid".to_string())
    }

    pub fn add_torrent(&self, torrent_b64: &str, options: Value) -> Result<String, String> {
        let res = self.call(
            "aria2.addTorrent",
            vec![json!(torrent_b64), json!([]), options],
        )?;
        res.as_str()
            .map(ToOwned::to_owned)
            .ok_or_else(|| "aria2 addTorrent 未返回 gid".to_string())
    }

    pub fn add_metalink(&self, metalink_b64: &str, options: Value) -> Result<Vec<String>, String> {
        let res = self.call("aria2.addMetalink", vec![json!(metalink_b64), options])?;
        serde_json::from_value(res).map_err(|e| format!("解析 addMetalink gid 失败: {e}"))
    }

    pub fn pause(&self, gid: &str) -> Result<(), String> {
        let _ = self.call("aria2.pause", vec![json!(gid)])?;
        Ok(())
    }

    pub fn unpause(&self, gid: &str) -> Result<(), String> {
        let _ = self.call("aria2.unpause", vec![json!(gid)])?;
        Ok(())
    }

    pub fn remove(&self, gid: &str) -> Result<(), String> {
        if self.call("aria2.remove", vec![json!(gid)]).is_err() {
            let _ = self.call("aria2.forceRemove", vec![json!(gid)]);
        }
        Ok(())
    }

    pub fn remove_download_file(&self, gid: &str) -> Result<(), String> {
        let _ = self.call("aria2.removeDownloadFile", vec![json!(gid)])?;
        Ok(())
    }

    pub fn pause_all(&self) -> Result<(), String> {
        let _ = self.call("aria2.pauseAll", vec![])?;
        Ok(())
    }

    pub fn unpause_all(&self) -> Result<(), String> {
        let _ = self.call("aria2.unpauseAll", vec![])?;
        Ok(())
    }

    pub fn change_global_option(&self, opts: Value) -> Result<(), String> {
        let _ = self.call("aria2.changeGlobalOption", vec![opts])?;
        Ok(())
    }

    pub fn tell_status(&self, gid: &str) -> Result<Aria2Status, String> {
        let res = self.call("aria2.tellStatus", vec![json!(gid)])?;
        serde_json::from_value(res).map_err(|e| format!("解析 tellStatus 失败: {e}"))
    }

    pub fn find_by_info_hash(&self, hash: &str) -> String {
        if hash.is_empty() || !self.running() {
            return String::new();
        }
        let target = hash.to_ascii_lowercase();
        for method in ["aria2.tellActive", "aria2.tellWaiting", "aria2.tellStopped"] {
            let params = if method == "aria2.tellActive" {
                vec![]
            } else {
                vec![json!(0), json!(200)]
            };
            if let Ok(res) = self.call(method, params)
                && let Ok(list) = serde_json::from_value::<Vec<Aria2Status>>(res)
            {
                for st in list {
                    if st.info_hash.to_ascii_lowercase() == target {
                        return st.gid;
                    }
                }
            }
        }
        String::new()
    }

    fn start_polling_once(&self) {
        let db = self.db.clone();
        let state = self.state.clone();
        let quit = self.poll_quit.clone();
        let client = self.client.clone();
        let on_exit = self.on_exit.clone();
        self.poll_once.call_once(move || {
            std::thread::Builder::new()
                .name("yunx-aria2-poll".to_string())
                .spawn(move || {
                    // 有活动任务时 1s 轮询；空闲退避至 3s。首周期按 1s 起步让新增任务尽快出进度。
                    let mut had_tasks = true;
                    while !quit.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_secs(if had_tasks { 1 } else { 3 }));
                        let (running, port, secret) = {
                            let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(child) = g.child.as_mut()
                                && !matches!(child.try_wait(), Ok(None))
                            {
                                g.running = false;
                                g.child = None;
                                g.version.clear();
                                if let Some(ref cb) = on_exit {
                                    cb();
                                }
                            }
                            (g.running, g.port, g.secret.clone())
                        };
                        if !running {
                            continue;
                        }
                        // 只查非终态 aria2 任务（走 engine+status 索引），空闲时不再全表 list_tasks()
                        let Ok(tasks) = db.list_active_aria2_tasks() else { continue };
                        if tasks.is_empty() {
                            had_tasks = false;
                            continue;
                        }
                        had_tasks = true;
                        let url = format!("http://127.0.0.1:{port}/jsonrpc");
                        // 单次 system.multicall 批量拉取全部任务状态，替代逐任务 HTTP RPC
                        let gids: Vec<&str> = tasks.iter().map(|t| t.gid.as_str()).collect();
                        let body = build_status_multicall(&secret, &gids);
                        let Ok(resp) = client.post(&url).json(&body).send() else { continue };
                        let Ok(env) = resp.json::<Value>() else { continue };
                        let Some(per_task) = extract_multicall_statuses(&env) else { continue };
                        for (t, st) in tasks.iter().zip(per_task) {
                            if let Some(st) = st {
                                apply_aria2_status(&db, t, &st);
                            }
                        }
                    }
                })
                .ok();
        });
    }
}

/// 组装 system.multicall 批量 tellStatus 请求体（纯函数，便于单测）。
/// 协议：params = [token, [{methodName:"aria2.tellStatus", params:[gid, keys]}, ...]]，
/// 响应 result 为与请求同序的 [{result}|{error}] 数组。
fn build_status_multicall(secret: &str, gids: &[&str]) -> Value {
    let keys: Vec<&str> = STATUS_KEYS.to_vec();
    let calls: Vec<Value> = gids
        .iter()
        .map(|gid| {
            json!({
                "methodName": "aria2.tellStatus",
                // ★ aria2/aria2-next 规范：token:<secret> 必须放在**每个子调用**的 params 首位
                "params": [format!("token:{secret}"), gid, keys.clone()],
            })
        })
        .collect();
    json!({
        "jsonrpc": "2.0",
        "id": "poll",
        "method": "system.multicall",
        // ★ 外层 params 只接受 [calls] 单元素数组（放 token 会被 aria2 拒绝）
        "params": [calls],
    })
}

/// 解析 system.multicall 响应：按请求顺序返回各项 tellStatus。
/// ★ aria2 规范：成功项是**单元素数组** `[{ "gid": ... }]`（不是 `{"result": {...}}`）；
///   失败项是 `{"code": 1, "message": "..."}`（非数组 → 按跳过处理）。
/// 单项出错（如 gid 已被 aria2 移除）对应位置为 None；整体缺少 result 时返回 None。
fn extract_multicall_statuses(env: &Value) -> Option<Vec<Option<Aria2Status>>> {
    let arr = env.get("result")?.as_array()?;
    arr.iter()
        .map(|item| {
            Some(
                item.as_array()
                    .and_then(|a| a.first())
                    .and_then(|r| serde_json::from_value::<Aria2Status>(r.clone()).ok()),
            )
        })
        .collect()
}

/// 将单条 aria2 任务状态落库（进度/保存路径/任务名/错误信息），从轮询线程抽出便于复用。
fn apply_aria2_status(db: &Db, t: &Task, st: &Aria2Status) {
    let status = match st.status.as_str() {
        "active" => STATUS_ACTIVE,
        "waiting" => STATUS_PENDING,
        "paused" => STATUS_PAUSED,
        "complete" => STATUS_DONE,
        "error" => STATUS_ERROR,
        "removed" => STATUS_PAUSED,
        _ => return,
    };
    // ★ 磁力/种子接力：aria2 下载完磁力元数据（或被 follow 的 .torrent/.metalink）后会派生新 gid
    //   （followedBy）承载真实文件下载——这一轮 complete 只代表元数据就绪，不代表任务完成。
    //   切换 gid、清空元数据阶段的临时进度/路径/名称并保持 ACTIVE（在 update_gid 内完成），
    //   下一轮轮询用新 gid 的真实文件名与进度覆盖；本轮不落进度。
    if status == STATUS_DONE && !st.followed_by.is_empty() {
        let _ = db.update_gid(t.id, &st.followed_by[0]);
        return;
    }
    let size: i64 = st.total_length.parse().unwrap_or(t.size);
    let done: i64 = st.completed_length.parse().unwrap_or(t.downloaded);
    let speed: i64 = st.download_speed.parse().unwrap_or(0);
    let save_path = st
        .files
        .first()
        .map(|f| f.path.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| t.save_path.clone());
    let name = if t.name.is_empty() && !save_path.is_empty() {
        Path::new(&save_path)
            .file_name()
            .and_then(|n| n.to_str())
            .map(ToOwned::to_owned)
    } else {
        None
    };
    let _ = db.update_progress(
        t.id,
        done,
        size,
        if status == STATUS_ACTIVE { speed } else { 0 },
        status,
        &save_path,
        name.as_deref(),
    );
    if status == STATUS_ERROR {
        let msg = if st.error_message.is_empty() {
            format!("errorCode={}", st.error_code)
        } else {
            st.error_message.clone()
        };
        let _ = db.set_status(t.id, STATUS_ERROR, &msg);
    }
}

fn aria2_exe_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "aria2-next.exe"
    } else {
        "aria2-next"
    }
}

fn find_bundled_in_dir(dir: &Path) -> Option<PathBuf> {
    let exe = aria2_exe_name();
    for cand in [
        dir.join(exe),
        dir.join("bin").join(exe),
        dir.join("tools").join(exe),
    ] {
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn find_bundled_next_to_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    if let Some(dir) = exe.parent()
        && let Some(found) = find_bundled_in_dir(dir)
    {
        return Some(found);
    }
    if let Ok(canon) = std::fs::canonicalize(&exe)
        && canon != exe
        && let Some(dir) = canon.parent()
        && let Some(found) = find_bundled_in_dir(dir)
    {
        return Some(found);
    }
    None
}

fn find_in_path(name: &str) -> Option<String> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let p = dir.join(name);
        if p.is_file() {
            return Some(p.to_string_lossy().into_owned());
        }
        #[cfg(target_os = "windows")]
        {
            let pe = dir.join(format!("{name}.exe"));
            if pe.is_file() {
                return Some(pe.to_string_lossy().into_owned());
            }
        }
    }
    None
}

fn pick_free_port(lo: u16, hi: u16) -> Result<u16, String> {
    for p in lo..=hi {
        if TcpListener::bind(("127.0.0.1", p)).is_ok() {
            return Ok(p);
        }
    }
    Err(format!("端口 {lo}-{hi} 均被占用"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ENGINE_ARIA2;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn bundled_binary_discovery_checks_sibling_and_subdirs() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(find_bundled_in_dir(tmp.path()).is_none());

        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let nested = bin_dir.join(aria2_exe_name());
        std::fs::write(&nested, b"stub").unwrap();
        assert_eq!(find_bundled_in_dir(tmp.path()).as_deref(), Some(nested.as_path()));

        let direct = tmp.path().join(aria2_exe_name());
        std::fs::write(&direct, b"stub").unwrap();
        assert_eq!(find_bundled_in_dir(tmp.path()).as_deref(), Some(direct.as_path()));
    }

    #[test]
    fn status_multicall_body_structure() {
        // ★ 按 aria2 JSON-RPC 2.0 真实规范校验：外层 params 只能是 [calls]；
        //   token:<secret> 在每个子调用的 params 首位
        let body = build_status_multicall("s3cret", &["gid1", "gid2"]);
        assert_eq!(body["jsonrpc"], "2.0");
        assert_eq!(body["method"], "system.multicall");
        let params = body["params"].as_array().unwrap();
        assert_eq!(params.len(), 1, "外层 params 只能是 [calls] 单元素数组");
        let calls = params[0].as_array().unwrap();
        assert_eq!(calls.len(), 2);
        for (i, gid) in ["gid1", "gid2"].iter().enumerate() {
            assert_eq!(calls[i]["methodName"], "aria2.tellStatus");
            let p = calls[i]["params"].as_array().unwrap();
            assert_eq!(p[0], json!("token:s3cret"), "token 必须在子调用 params 首位");
            assert_eq!(p[1], json!(*gid));
            let keys = p[2].as_array().unwrap();
            for k in STATUS_KEYS {
                assert!(keys.contains(&json!(*k)), "缺少字段 {k}");
            }
        }
    }

    #[test]
    fn status_multicall_extract_skips_error_items() {
        // ★ 真实 aria2 响应格式：成功项是单元素数组 [{...}]；失败项是 {"code":..,"message":..}
        let env = json!({
            "jsonrpc": "2.0",
            "id": "poll",
            "result": [
                [ { "gid": "g1", "status": "active", "totalLength": "100",
                    "completedLength": "40", "downloadSpeed": "10" } ],
                { "code": 1, "message": "GID g2 is not found" },
            ]
        });
        let out = extract_multicall_statuses(&env).unwrap();
        assert_eq!(out.len(), 2);
        let first = out[0].as_ref().unwrap();
        assert_eq!(first.gid, "g1");
        assert_eq!(first.completed_length, "40");
        // 未在 keys 中的字段走 serde 默认值
        assert_eq!(first.info_hash, "");
        assert!(out[1].is_none(), "单项 error 应跳过");

        // 整体 error / 缺 result / 非数组 result → None
        assert!(extract_multicall_statuses(&json!({"error": {"message": "x"}})).is_none());
        assert!(extract_multicall_statuses(&json!({"result": "ok"})).is_none());
    }

    #[test]
    fn status_bin_cache_hits_within_ttl_and_refreshes_after_expiry() {
        let tmp = tempfile::tempdir().unwrap();
        let bin_a = tmp.path().join("aria2-next");
        std::fs::write(&bin_a, b"stub").unwrap();
        let bin_b = tmp.path().join("aria2-next-b");
        std::fs::write(&bin_b, b"stub").unwrap();
        let probe_count = Arc::new(AtomicUsize::new(0));
        let path_cell = Arc::new(Mutex::new(bin_a.to_string_lossy().into_owned()));
        let counter = probe_count.clone();
        let cell = path_cell.clone();
        let kv: KvGetFn = Arc::new(move |key| {
            if key == "settings.aria2Path" {
                counter.fetch_add(1, Ordering::SeqCst);
                return Some(cell.lock().unwrap().clone());
            }
            None
        });
        let a2 = Aria2::new(
            Arc::new(Db::open(tmp.path()).unwrap()),
            tmp.path().to_path_buf(),
            Some(kv),
            None,
            None,
            None,
            None,
            None,
        );

        // 首次调用：真实探测一次
        let (_, _, _, bin, found) = a2.status();
        assert!(found);
        assert_eq!(bin, bin_a.to_string_lossy());
        assert_eq!(probe_count.load(Ordering::SeqCst), 1);

        // TTL 内再调：命中缓存，零探测
        let (_, _, _, bin2, found2) = a2.status();
        assert!(found2);
        assert_eq!(bin2, bin_a.to_string_lossy());
        assert_eq!(probe_count.load(Ordering::SeqCst), 1);

        // 切换路径设置并把缓存采样时间倒拨过 TTL：应重新探测并拿到新值
        *path_cell.lock().unwrap() = bin_b.to_string_lossy().into_owned();
        {
            let mut g = a2.state.lock().unwrap();
            let (_, _, at) = g.bin_cache.as_mut().unwrap();
            *at = Instant::now() - BIN_CACHE_TTL - Duration::from_millis(50);
        }
        let (_, _, _, bin3, found3) = a2.status();
        assert!(found3);
        assert_eq!(bin3, bin_b.to_string_lossy());
        assert_eq!(probe_count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn followed_by_field_parses_from_real_rpc_shape() {
        // ★ aria2 真实响应：followedBy 是字符串数组；普通完成时字段缺省 → 空数组
        let st: Aria2Status = serde_json::from_value(json!({
            "gid": "g1", "status": "complete",
            "totalLength": "4096", "completedLength": "4096",
            "followedBy": ["g2", "g3"],
        }))
        .unwrap();
        assert_eq!(st.followed_by, vec!["g2".to_string(), "g3".to_string()]);
        assert!(serde_json::from_value::<Aria2Status>(json!({"gid": "g", "status": "complete"}))
            .unwrap()
            .followed_by
            .is_empty());
    }

    #[test]
    fn apply_status_magnet_metadata_complete_hands_off_to_followed_gid() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path()).unwrap();
        let mut t = Task {
            engine: ENGINE_ARIA2.into(),
            gid: "meta-gid".into(),
            url: "magnet:?xt=urn:btih:abc".into(),
            save_dir: "/tmp".into(),
            status: STATUS_PENDING.into(),
            ..Default::default()
        };
        db.insert_task(&mut t).unwrap();
        // 模拟元数据 active 阶段先落过一轮临时进度（4KB 元数据文件）
        db.update_progress(t.id, 4096, 4096, 0, STATUS_ACTIVE, "/tmp/meta.torrent", Some("meta.torrent"))
            .unwrap();
        let cur = db.get_task(t.id).unwrap().unwrap();

        // complete + followedBy → 接力：切 gid、保持 ACTIVE、不落本轮进度
        let st = Aria2Status {
            gid: "meta-gid".into(),
            status: "complete".into(),
            total_length: "4096".into(),
            completed_length: "4096".into(),
            files: vec![Aria2FileEntry {
                path: "/tmp/meta.torrent".into(),
                length: "4096".into(),
                completed_length: "4096".into(),
            }],
            followed_by: vec!["real-gid".into()],
            ..Default::default()
        };
        apply_aria2_status(&db, &cur, &st);

        let after = db.get_task(t.id).unwrap().unwrap();
        assert_eq!(after.gid, "real-gid", "gid 应切换到 followedBy 派生的真实下载");
        assert_eq!(after.status, STATUS_ACTIVE, "元数据完成不应把任务标为完成");
        assert_ne!(after.status, STATUS_DONE);
        assert_eq!(after.progress, 0, "本轮不应落下 4KB=100% 的元数据进度");
        assert_eq!(after.save_path, "", "元数据临时路径应清空");
        assert!(db
            .list_active_aria2_tasks()
            .unwrap()
            .iter()
            .any(|x| x.gid == "real-gid"));
    }

    #[test]
    fn apply_status_plain_complete_still_marks_done() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path()).unwrap();
        let mut t = Task {
            engine: ENGINE_ARIA2.into(),
            gid: "g9".into(),
            url: "https://example.com/a.zip".into(),
            save_dir: "/tmp".into(),
            status: STATUS_ACTIVE.into(),
            ..Default::default()
        };
        db.insert_task(&mut t).unwrap();
        let cur = db.get_task(t.id).unwrap().unwrap();

        // 普通 HTTP 完成没有 followedBy → 照旧标 DONE、进度 100%
        let st = Aria2Status {
            gid: "g9".into(),
            status: "complete".into(),
            total_length: "1024".into(),
            completed_length: "1024".into(),
            files: vec![Aria2FileEntry {
                path: "/tmp/a.zip".into(),
                length: "1024".into(),
                completed_length: "1024".into(),
            }],
            ..Default::default()
        };
        apply_aria2_status(&db, &cur, &st);

        let after = db.get_task(t.id).unwrap().unwrap();
        assert_eq!(after.status, STATUS_DONE);
        assert_eq!(after.progress, 100);
        assert_eq!(after.gid, "g9", "无 followedBy 时 gid 不应变化");
    }

    #[test]
    fn status_returns_cached_version_without_rpc() {
        let tmp = tempfile::tempdir().unwrap();
        let a2 = Aria2::new(
            Arc::new(Db::open(tmp.path()).unwrap()),
            tmp.path().to_path_buf(),
            None,
            None,
            None,
            None,
            None,
            None,
        );
        {
            let mut g = a2.state.lock().unwrap();
            g.running = true;
            g.port = 6901;
            g.version = "1.37.0-test".to_string();
        }
        // 运行中直接读缓存版本号：无真实 aria2 进程也不会发起 RPC
        let (running, port, version, _, _) = a2.status();
        assert!(running);
        assert_eq!(port, 6901);
        assert_eq!(version, "1.37.0-test");

        // 停止后版本缓存应清空
        a2.shutdown();
        let (running, _, version, _, _) = a2.status();
        assert!(!running);
        assert_eq!(version, "");
    }
}
