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

use crate::db::{Db, ENGINE_ARIA2, STATUS_ACTIVE, STATUS_DONE, STATUS_ERROR, STATUS_PAUSED, STATUS_PENDING};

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
        let (running, port) = {
            let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (g.running, g.port)
        };
        let (bin, found) = self.find_binary();
        let version = if running {
            self.get_version().unwrap_or_default()
        } else {
            String::new()
        };
        (running, port, version, bin, found)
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
            if self.post_rpc(&url, &secret, "aria2.getVersion", vec![]).is_ok() {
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
                    while !quit.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_secs(1));
                        let (running, port, secret) = {
                            let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(child) = g.child.as_mut()
                                && !matches!(child.try_wait(), Ok(None))
                            {
                                g.running = false;
                                g.child = None;
                                if let Some(ref cb) = on_exit {
                                    cb();
                                }
                            }
                            (g.running, g.port, g.secret.clone())
                        };
                        if !running {
                            continue;
                        }
                        let Ok(tasks) = db.list_tasks() else { continue };
                        let url = format!("http://127.0.0.1:{port}/jsonrpc");
                        for t in tasks {
                            if t.engine != ENGINE_ARIA2 || t.gid.is_empty() || t.is_terminal() {
                                continue;
                            }
                            let body = json!({
                                "jsonrpc": "2.0",
                                "id": "poll",
                                "method": "aria2.tellStatus",
                                "params": [format!("token:{secret}"), t.gid],
                            });
                            let Ok(resp) = client.post(&url).json(&body).send() else { continue };
                            let Ok(env) = resp.json::<Value>() else { continue };
                            let Some(res) = env.get("result") else { continue };
                            let Ok(st) = serde_json::from_value::<Aria2Status>(res.clone()) else {
                                continue;
                            };
                            let status = match st.status.as_str() {
                                "active" => STATUS_ACTIVE,
                                "waiting" => STATUS_PENDING,
                                "paused" => STATUS_PAUSED,
                                "complete" => STATUS_DONE,
                                "error" => STATUS_ERROR,
                                "removed" => STATUS_PAUSED,
                                _ => continue,
                            };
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
                                    st.error_message
                                };
                                let _ = db.set_status(t.id, STATUS_ERROR, &msg);
                            }
                        }
                    }
                })
                .ok();
        });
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
}
