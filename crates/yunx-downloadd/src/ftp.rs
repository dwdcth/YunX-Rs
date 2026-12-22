use std::collections::{HashMap, VecDeque};
use std::fs::OpenOptions;
use std::io::{BufWriter, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use suppaftp::types::{FileType, Mode};
use suppaftp::{FtpError, RustlsConnector, RustlsFtpStream};
use url::Url;

use crate::db::{
    Db, ENGINE_FTP, STATUS_ACTIVE, STATUS_DONE, STATUS_ERROR, STATUS_PAUSED, STATUS_PENDING, Task,
};

const FTP_WORKERS: usize = 2;
const FTP_DIAL_TIMEOUT: Duration = Duration::from_secs(15);
const FTPS_IMPLICIT_PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const FTP_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const FTP_TOTAL_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// 读缓冲 256KB：降低高频小读的系统调用开销
const FTP_READ_BUF: usize = 256 * 1024;
/// 写盘缓冲 256KB：所有退出路径统一 flush，保证断点续传字节精确
const FTP_WRITE_BUF: usize = 256 * 1024;
/// 限速值刷新间隔：热路径不逐块锁回调闭包，约每 250ms 取一次当前限速
const SPEED_LIMIT_REFRESH: Duration = Duration::from_millis(250);
/// 单次限速等待上限：保证暂停/取消信号的最大响应延迟
const THROTTLE_MAX_SLEEP: Duration = Duration::from_secs(1);

struct TaskCtl {
    cancel: Arc<AtomicBool>,
    pause: Arc<AtomicBool>,
    remove: Arc<AtomicBool>,
}

struct SharedState {
    queue: VecDeque<i64>,
    running: HashMap<i64, TaskCtl>,
    stop: bool,
}

pub type SpeedLimitFn = Arc<dyn Fn() -> i64 + Send + Sync>;
pub type IgnoreSslFn = Arc<dyn Fn() -> bool + Send + Sync>;

pub struct FtpEngine {
    db: Arc<Db>,
    state: Arc<(Mutex<SharedState>, Condvar)>,
    speed_limit_fn: Arc<Mutex<Option<SpeedLimitFn>>>,
    ignore_ssl_fn: Arc<Mutex<Option<IgnoreSslFn>>>,
    workers: Mutex<Vec<std::thread::JoinHandle<()>>>,
}

impl FtpEngine {
    pub fn new(db: Arc<Db>) -> Self {
        let state = Arc::new((
            Mutex::new(SharedState {
                queue: VecDeque::new(),
                running: HashMap::new(),
                stop: false,
            }),
            Condvar::new(),
        ));
        let speed_limit_fn: Arc<Mutex<Option<SpeedLimitFn>>> = Arc::new(Mutex::new(None));
        let ignore_ssl_fn: Arc<Mutex<Option<IgnoreSslFn>>> = Arc::new(Mutex::new(None));
        let mut workers = Vec::with_capacity(FTP_WORKERS);
        for i in 0..FTP_WORKERS {
            let db_c = db.clone();
            let st_c = state.clone();
            let lim_c = speed_limit_fn.clone();
            let ssl_c = ignore_ssl_fn.clone();
            if let Ok(h) = std::thread::Builder::new()
                .name(format!("yunx-ftp-{i}"))
                .spawn(move || worker_loop(db_c, st_c, lim_c, ssl_c))
            {
                workers.push(h);
            }
        }
        Self {
            db,
            state,
            speed_limit_fn,
            ignore_ssl_fn,
            workers: Mutex::new(workers),
        }
    }

    pub fn set_speed_limit_fn(&self, f: SpeedLimitFn) {
        if let Ok(mut g) = self.speed_limit_fn.lock() {
            *g = Some(f);
        }
    }

    pub fn set_ignore_ssl_fn(&self, f: IgnoreSslFn) {
        if let Ok(mut g) = self.ignore_ssl_fn.lock() {
            *g = Some(f);
        }
    }

    pub fn submit(&self, raw_url: &str, save_dir: &str, name: &str) -> Result<i64, String> {
        let fname = if name.is_empty() {
            crate::classify::name_from_url_path(raw_url)
        } else {
            name.to_string()
        };
        let fname = if fname.is_empty() {
            "ftp_download".to_string()
        } else {
            crate::manager::sanitize_file_name(&fname)
        };
        let save_path = PathBuf::from(save_dir).join(&fname);
        let mut t = Task {
            engine: ENGINE_FTP.to_string(),
            url: raw_url.to_string(),
            name: fname,
            save_dir: save_dir.to_string(),
            save_path: save_path.to_string_lossy().into_owned(),
            status: STATUS_PENDING.to_string(),
            ..Default::default()
        };
        self.db.insert_task(&mut t)?;
        self.enqueue(t.id);
        Ok(t.id)
    }

    fn enqueue(&self, id: i64) {
        let (lock, cv) = &*self.state;
        if let Ok(mut g) = lock.lock()
            && !g.queue.contains(&id)
        {
            g.queue.push_back(id);
            cv.notify_one();
        }
    }

    pub fn pause(&self, id: i64) -> Result<(), String> {
        let (lock, _) = &*self.state;
        let mut is_running = false;
        if let Ok(mut g) = lock.lock() {
            g.queue.retain(|&x| x != id);
            if let Some(ctl) = g.running.get(&id) {
                ctl.pause.store(true, Ordering::Relaxed);
                ctl.cancel.store(true, Ordering::Relaxed);
                is_running = true;
            }
        }
        if !is_running {
            self.db.set_status(id, STATUS_PAUSED, "")?;
        }
        Ok(())
    }

    pub fn resume(&self, id: i64) -> Result<(), String> {
        self.db.set_status(id, STATUS_PENDING, "")?;
        self.enqueue(id);
        Ok(())
    }

    pub fn remove(&self, id: i64) -> Result<(), String> {
        let (lock, _) = &*self.state;
        let mut is_running = false;
        if let Ok(mut g) = lock.lock() {
            g.queue.retain(|&x| x != id);
            if let Some(ctl) = g.running.get(&id) {
                ctl.remove.store(true, Ordering::Relaxed);
                ctl.cancel.store(true, Ordering::Relaxed);
                is_running = true;
            }
        }
        if !is_running {
            self.db.delete_task(id)?;
        }
        Ok(())
    }

    pub fn pause_all(&self) {
        if let Ok(tasks) = self.db.list_tasks() {
            for t in tasks {
                if t.engine == ENGINE_FTP && (t.status == STATUS_PENDING || t.status == STATUS_ACTIVE) {
                    let _ = self.pause(t.id);
                }
            }
        }
    }

    pub fn resume_all(&self) {
        if let Ok(tasks) = self.db.list_tasks() {
            for t in tasks {
                if t.engine == ENGINE_FTP && (t.status == STATUS_PAUSED || t.status == STATUS_ERROR) {
                    let _ = self.resume(t.id);
                }
            }
        }
    }

    pub fn stop(&self) {
        let (lock, cv) = &*self.state;
        if let Ok(mut g) = lock.lock() {
            g.stop = true;
            for ctl in g.running.values() {
                ctl.pause.store(true, Ordering::Relaxed);
                ctl.cancel.store(true, Ordering::Relaxed);
            }
            cv.notify_all();
        }
        if let Ok(mut ws) = self.workers.lock() {
            for h in ws.drain(..) {
                let _ = h.join();
            }
        }
    }
}

fn worker_loop(
    db: Arc<Db>,
    state: Arc<(Mutex<SharedState>, Condvar)>,
    speed_limit_fn: Arc<Mutex<Option<SpeedLimitFn>>>,
    ignore_ssl_fn: Arc<Mutex<Option<IgnoreSslFn>>>,
) {
    loop {
        let (id, cancel, pause, remove) = {
            let (lock, cv) = &*state;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            while g.queue.is_empty() && !g.stop {
                g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
            }
            if g.stop {
                return;
            }
            let Some(id) = g.queue.pop_front() else { continue };
            let cancel = Arc::new(AtomicBool::new(false));
            let pause = Arc::new(AtomicBool::new(false));
            let remove = Arc::new(AtomicBool::new(false));
            g.running.insert(
                id,
                TaskCtl {
                    cancel: cancel.clone(),
                    pause: pause.clone(),
                    remove: remove.clone(),
                },
            );
            (id, cancel, pause, remove)
        };

        let result = run_ftp_task(&db, id, &cancel, &speed_limit_fn, &ignore_ssl_fn);

        {
            let (lock, _) = &*state;
            if let Ok(mut g) = lock.lock() {
                g.running.remove(&id);
            }
        }

        if remove.load(Ordering::Relaxed) {
            let _ = db.delete_task(id);
        } else if pause.load(Ordering::Relaxed) {
            let _ = db.set_status(id, STATUS_PAUSED, "");
        } else if let Err(err) = result {
            let _ = db.set_status(id, STATUS_ERROR, &err);
        }
    }
}

fn run_ftp_task(
    db: &Db,
    id: i64,
    cancel: &AtomicBool,
    speed_limit_fn: &Mutex<Option<SpeedLimitFn>>,
    ignore_ssl_fn: &Mutex<Option<IgnoreSslFn>>,
) -> Result<(), String> {
    let task = db
        .get_task(id)?
        .ok_or_else(|| "任务不存在".to_string())?;
    let parsed = Url::parse(&task.url).map_err(|e| format!("无效 FTP URL: {e}"))?;
    let is_ftps = parsed.scheme().eq_ignore_ascii_case("ftps");
    if !is_ftps && !parsed.scheme().eq_ignore_ascii_case("ftp") {
        return Err(format!("不支持的协议: {}", parsed.scheme()));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "FTP URL 缺主机名".to_string())?
        .trim_matches(['[', ']']);
    let explicit_port = parsed.port();
    let user = if parsed.username().is_empty() {
        "anonymous".to_string()
    } else {
        percent_decode(parsed.username())
    };
    let pass = parsed
        .password()
        .map(percent_decode)
        .unwrap_or_else(|| "anonymous@".to_string());
    let remote_path = percent_decode(parsed.path());

    let ignore_ssl = ignore_ssl_fn
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .map(|f| f())
        .unwrap_or(false);

    let mut ftp = connect_ftp(host, explicit_port, is_ftps, ignore_ssl)?;
    ftp.set_passive_nat_workaround(true);
    ftp.set_mode(Mode::ExtendedPassive);
    ftp.login(&user, &pass)
        .map_err(|e| format!("FTP 登录失败: {e}"))?;
    let _ = ftp.transfer_type(FileType::Binary);
    let total_size = ftp.size(&remote_path).map(|s| s as i64).unwrap_or(0);

    let save_path = if task.save_path.is_empty() {
        PathBuf::from(&task.save_dir).join(&task.name)
    } else {
        PathBuf::from(&task.save_path)
    };
    if let Some(parent) = save_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {e}"))?;
    }
    let existing_len = save_path.metadata().map(|m| m.len() as i64).unwrap_or(0);
    if total_size > 0 && existing_len >= total_size {
        let _ = ftp.quit();
        db.update_progress(
            id,
            existing_len,
            total_size,
            0,
            STATUS_DONE,
            &save_path.to_string_lossy(),
            None,
        )?;
        return Ok(());
    }

    let open_retr = |ftp: &mut RustlsFtpStream| match ftp.retr_as_stream(&remote_path) {
        Ok(s) => Ok(s),
        Err(FtpError::UnexpectedResponse(_)) => {
            ftp.set_mode(Mode::Passive);
            ftp.retr_as_stream(&remote_path)
                .map_err(|e| format!("FTP RETR 失败: {e}"))
        }
        Err(e) => Err(format!("FTP RETR 失败: {e}")),
    };

    let mut offset = 0i64;
    let mut data_stream = if existing_len > 0 {
        let _ = ftp.resume_transfer(existing_len as usize);
        match open_retr(&mut ftp) {
            Ok(s) => {
                offset = existing_len;
                s
            }
            Err(_) => {
                // Server rejected REST or EPSV with offset; retry cleanly from byte 0.
                let _ = ftp.resume_transfer(0);
                open_retr(&mut ftp)?
            }
        }
    } else {
        open_retr(&mut ftp)?
    };
    let _ = data_stream
        .get_ref()
        .get_ref()
        .set_read_timeout(Some(FTP_IDLE_TIMEOUT));

    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .append(offset > 0)
        .truncate(offset == 0)
        .open(&save_path)
        .map_err(|e| format!("打开目标文件失败: {e}"))?;
    // 写盘走 256KB BufWriter；暂停/中断/错误路径统一 flush 保证断点续传字节精确
    let mut writer = BufWriter::with_capacity(FTP_WRITE_BUF, file);

    let mut downloaded = offset;
    db.update_progress(
        id,
        downloaded,
        total_size,
        0,
        STATUS_ACTIVE,
        &save_path.to_string_lossy(),
        None,
    )?;

    let started = Instant::now();
    let mut last_report = Instant::now();
    let mut window_bytes = 0i64;
    let mut buf = vec![0u8; FTP_READ_BUF];
    // 限速回调引用只在循环外克隆一次；循环内每 ~250ms 刷新当前限速值
    let speed_fn: Option<SpeedLimitFn> = speed_limit_fn.lock().ok().and_then(|g| g.clone());
    let mut cur_limit: i64 = speed_fn.as_ref().map(|f| f()).unwrap_or(0);
    let mut last_limit_at = Instant::now();

    let read_res: Result<(), String> = loop {
        if cancel.load(Ordering::Relaxed) {
            break Err("已中断".to_string());
        }
        if started.elapsed() > FTP_TOTAL_TIMEOUT {
            break Err("FTP 下载总时长超时（30 分钟）".to_string());
        }
        match data_stream.read(&mut buf) {
            Ok(0) => break Ok(()),
            Ok(n) => {
                if let Err(e) = writer.write_all(&buf[..n]) {
                    break Err(format!("写入文件失败: {e}"));
                }
                downloaded += n as i64;
                window_bytes += n as i64;

                // 每 ~250ms 刷新一次限速值，避免每个数据块都 lock+clone 回调闭包
                if last_limit_at.elapsed() >= SPEED_LIMIT_REFRESH {
                    cur_limit = speed_fn.as_ref().map(|f| f()).unwrap_or(0);
                    last_limit_at = Instant::now();
                }
                // 复用 1s 进度上报窗口做平滑节流：窗口内平均速率不超过当前限速
                if let Some(wait) = throttle_wait(window_bytes, last_report.elapsed(), cur_limit) {
                    std::thread::sleep(wait);
                }

                if last_report.elapsed() >= Duration::from_secs(1) {
                    let elapsed_s = last_report.elapsed().as_secs_f64().max(0.001);
                    let speed = (window_bytes as f64 / elapsed_s) as i64;
                    let _ = db.update_progress(
                        id,
                        downloaded,
                        total_size,
                        speed,
                        STATUS_ACTIVE,
                        &save_path.to_string_lossy(),
                        None,
                    );
                    last_report = Instant::now();
                    window_bytes = 0;
                }
            }
            Err(e) => break Err(format!("FTP 读取数据失败: {e}")),
        }
    };
    // 显式落盘：正常结束与中断/错误路径都保证缓冲字节写入磁盘（断点续传字节精确）
    let read_res = match writer.flush() {
        Ok(()) => read_res,
        Err(e) => read_res.and(Err(format!("刷新文件缓冲失败: {e}"))),
    };

    if let Err(err) = read_res {
        let _ = ftp.abort(data_stream);
        let _ = ftp.quit();
        return Err(err);
    }

    if let Err(e) = data_stream.finish() {
        let _ = ftp.quit();
        return Err(format!("FTP 结束传输失败: {e}"));
    }
    let _ = ftp.quit();

    if total_size > 0 && downloaded < total_size {
        return Err(format!("FTP 下载不完整：{downloaded}/{total_size}"));
    }
    db.update_progress(
        id,
        downloaded,
        total_size.max(downloaded),
        0,
        STATUS_DONE,
        &save_path.to_string_lossy(),
        None,
    )?;
    Ok(())
}

fn connect_ftp(
    host: &str,
    explicit_port: Option<u16>,
    is_ftps: bool,
    ignore_ssl: bool,
) -> Result<RustlsFtpStream, String> {
    if !is_ftps {
        let port = explicit_port.unwrap_or(21);
        return connect_plain(host, port, FTP_DIAL_TIMEOUT);
    }

    let tls_cfg = build_tls_config(ignore_ssl);
    match explicit_port {
        Some(990) => connect_implicit_ftps(host, 990, tls_cfg, FTP_DIAL_TIMEOUT),
        Some(21) => {
            // Port 21: try Explicit FTPS (`AUTH TLS` + `PBSZ 0` + `PROT P`) first, then Implicit FTPS.
            match connect_explicit_ftps(host, 21, tls_cfg.clone(), FTP_DIAL_TIMEOUT) {
                Ok(s) => Ok(s),
                Err(exp_err) => {
                    connect_implicit_ftps(host, 21, tls_cfg, FTP_DIAL_TIMEOUT).map_err(|imp_err| {
                        format!("FTPS 连接失败（显式: {exp_err}; 隐式: {imp_err}）")
                    })
                }
            }
        }
        Some(port) => {
            // Custom port: probe Implicit FTPS first (plaintext `220` fails TLS in <1ms), then Explicit FTPS.
            match connect_implicit_ftps(host, port, tls_cfg.clone(), FTP_DIAL_TIMEOUT) {
                Ok(s) => Ok(s),
                Err(imp_err) => {
                    connect_explicit_ftps(host, port, tls_cfg, FTP_DIAL_TIMEOUT).map_err(|exp_err| {
                        format!("FTPS 连接失败（隐式: {imp_err}; 显式: {exp_err}）")
                    })
                }
            }
        }
        None => {
            // No explicit port: probe Implicit FTPS on 990 first, then fall back to Explicit FTPS on 21.
            match connect_implicit_ftps(host, 990, tls_cfg.clone(), FTPS_IMPLICIT_PROBE_TIMEOUT) {
                Ok(s) => Ok(s),
                Err(imp_err) => {
                    connect_explicit_ftps(host, 21, tls_cfg, FTP_DIAL_TIMEOUT).map_err(|exp_err| {
                        format!("FTPS 连接失败（990 隐式: {imp_err}; 21 显式: {exp_err}）")
                    })
                }
            }
        }
    }
}

fn resolve_addr(host: &str, port: u16) -> Result<std::net::SocketAddr, String> {
    (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("解析 FTP 主机失败: {e}"))?
        .next()
        .ok_or_else(|| "无法解析 FTP 主机".to_string())
}

fn apply_passive_builder(ftp: RustlsFtpStream) -> RustlsFtpStream {
    ftp.passive_stream_builder(|addr| {
        let s = TcpStream::connect_timeout(&addr, FTP_DIAL_TIMEOUT)
            .map_err(FtpError::ConnectionError)?;
        let _ = s.set_read_timeout(Some(FTP_IDLE_TIMEOUT));
        let _ = s.set_write_timeout(Some(FTP_DIAL_TIMEOUT));
        Ok(s)
    })
}

fn apply_ctrl_timeouts(ftp: &RustlsFtpStream, timeout: Duration) {
    let sock = ftp.get_ref();
    let _ = sock.set_read_timeout(Some(timeout));
    let _ = sock.set_write_timeout(Some(timeout));
}

fn connect_plain(host: &str, port: u16, timeout: Duration) -> Result<RustlsFtpStream, String> {
    let addr = resolve_addr(host, port)?;
    let ftp = RustlsFtpStream::connect_timeout(addr, timeout)
        .map_err(|e| format!("连接 FTP 服务器失败: {e}"))?;
    apply_ctrl_timeouts(&ftp, FTP_DIAL_TIMEOUT);
    Ok(apply_passive_builder(ftp))
}

fn connect_explicit_ftps(
    host: &str,
    port: u16,
    tls_cfg: Arc<ClientConfig>,
    timeout: Duration,
) -> Result<RustlsFtpStream, String> {
    let addr = resolve_addr(host, port)?;
    let tcp = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| format!("连接 FTPS 服务器失败: {e}"))?;
    let _ = tcp.set_read_timeout(Some(FTP_DIAL_TIMEOUT));
    let _ = tcp.set_write_timeout(Some(FTP_DIAL_TIMEOUT));
    let plain = RustlsFtpStream::connect_with_stream(tcp)
        .map_err(|e| format!("读取 FTPS 欢迎消息失败: {e}"))?;
    apply_ctrl_timeouts(&plain, FTP_DIAL_TIMEOUT);
    let connector = RustlsConnector::from(tls_cfg);
    let secured = plain
        .into_secure(connector, host)
        .map_err(|e| format!("FTPS 显式 TLS 握手失败: {e}"))?;
    apply_ctrl_timeouts(&secured, FTP_DIAL_TIMEOUT);
    Ok(apply_passive_builder(secured))
}

fn connect_implicit_ftps(
    host: &str,
    port: u16,
    tls_cfg: Arc<ClientConfig>,
    timeout: Duration,
) -> Result<RustlsFtpStream, String> {
    let addr = resolve_addr(host, port)?;
    let tcp = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| format!("连接隐式 FTPS 服务器失败: {e}"))?;
    let _ = tcp.set_read_timeout(Some(FTP_DIAL_TIMEOUT));
    let _ = tcp.set_write_timeout(Some(FTP_DIAL_TIMEOUT));
    let connector = RustlsConnector::from(tls_cfg);
    let secured = RustlsFtpStream::connect_secure_implicit_with_stream(tcp, connector, host)
        .map_err(|e| format!("FTPS 隐式 TLS 握手失败: {e}"))?;
    apply_ctrl_timeouts(&secured, FTP_DIAL_TIMEOUT);
    Ok(apply_passive_builder(secured))
}

fn build_tls_config(ignore_ssl: bool) -> Arc<ClientConfig> {
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .expect("default rustls protocol versions");
    let cfg = if ignore_ssl {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoCertVerifier { provider }))
            .with_no_client_auth()
    } else {
        let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        builder.with_root_certificates(roots).with_no_client_auth()
    };
    Arc::new(cfg)
}

#[derive(Debug)]
struct NoCertVerifier {
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for NoCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 限速平滑窗口节流决策（纯函数，便于单测）：
/// 给定当前 1s 窗口内已传输字节数、窗口时长与当前限速（字节/秒），
/// 返回为不超速还需补足的睡眠时长（None 表示无需等待）；单次等待不超过 1s 以保持取消响应性。
fn throttle_wait(window_bytes: i64, window_elapsed: Duration, limit: i64) -> Option<Duration> {
    if limit <= 0 || window_bytes <= 0 {
        return None;
    }
    let max_s = THROTTLE_MAX_SLEEP.as_secs_f64();
    let elapsed_s = window_elapsed.as_secs_f64();
    if elapsed_s <= 0.0 {
        // 窗口刚开始就出现突发：按整窗字节计算等待
        return Some(Duration::from_secs_f64(
            (window_bytes as f64 / limit as f64).min(max_s),
        ));
    }
    let allowed = limit as f64 * elapsed_s;
    if (window_bytes as f64) <= allowed {
        return None;
    }
    let wait = (window_bytes as f64 - allowed) / limit as f64;
    Some(Duration::from_secs_f64(wait.min(max_s)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::PrivateKeyDer;
    use rustls::{ServerConfig, ServerConnection, StreamOwned};
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    // Self-signed EC P-256 certificate for CN=localhost, SAN=DNS:localhost,IP:127.0.0.1 (valid 100y).
    const TEST_CERT_PEM: &str = "\
-----BEGIN CERTIFICATE-----
MIIBmzCCAUGgAwIBAgIUCZp2vcoot7EyEpymqMLk4UwVlakwCgYIKoZIzj0EAwIw
FDESMBAGA1UEAwwJbG9jYWxob3N0MCAXDTI2MTIyMjA2MzI0MVoYDzIxMjYxMTI4
MDYzMjQxWjAUMRIwEAYDVQQDDAlsb2NhbGhvc3QwWTATBgcqhkjOPQIBBggqhkjO
PQMBBwNCAAQe6iHkFzBh3XlsqQpp4JT0hs41mYWxFmxrlIOWD0k4YDcVYq7HuQdn
ngIpVLT+1iNIR6Q/rFqIBeYHxVyV57Dzo28wbTAdBgNVHQ4EFgQUJRbT57ug/ZwP
zdddGaB/p+l8f4gwHwYDVR0jBBgwFoAUJRbT57ug/ZwPzdddGaB/p+l8f4gwDwYD
VR0TAQH/BAUwAwEB/zAaBgNVHREEEzARgglsb2NhbGhvc3SHBH8AAAEwCgYIKoZI
zj0EAwIDSAAwRQIhANCWNq/G7e7LaH7SRULk68Z0ZVvJI4Nlq2VGsAhULZAzAiAZ
AG0JTvi5/sCImLLeTRCytHKVmHOuNdjZrNnab5G4Ng==
-----END CERTIFICATE-----
";

    const TEST_KEY_PEM: &str = "\
-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgmfmOVEBnA6lV/tMm
F6Kx6dJeVZs2YdFpSi7CVNPkO+qhRANCAAQe6iHkFzBh3XlsqQpp4JT0hs41mYWx
FmxrlIOWD0k4YDcVYq7HuQdnngIpVLT+1iNIR6Q/rFqIBeYHxVyV57Dz
-----END PRIVATE KEY-----
";

    fn test_server_config() -> Arc<ServerConfig> {
        let cert = CertificateDer::from_pem_slice(TEST_CERT_PEM.as_bytes()).expect("cert pem");
        let key = PrivateKeyDer::from_pem_slice(TEST_KEY_PEM.as_bytes()).expect("key pem");
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let cfg = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .expect("server config");
        Arc::new(cfg)
    }

    enum MockMode {
        Plain,
        ImplicitTls,
    }

    trait ReadWrite: Read + Write {}
    impl<T: Read + Write> ReadWrite for T {}

    fn spawn_mock_ftp(mode: MockMode, payload: Vec<u8>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv_cfg = test_server_config();

        std::thread::spawn(move || {
            let Ok((tcp, _)) = listener.accept() else { return };
            let _ = tcp.set_read_timeout(Some(Duration::from_secs(10)));
            let _ = tcp.set_write_timeout(Some(Duration::from_secs(10)));

            let mut tls_active = false;
            let mut conn: Box<dyn ReadWrite> = match mode {
                MockMode::ImplicitTls => {
                    tls_active = true;
                    let sc = ServerConnection::new(srv_cfg.clone()).unwrap();
                    Box::new(StreamOwned::new(sc, tcp))
                }
                _ => Box::new(tcp),
            };
            let _ = conn.write_all(b"220 mock-ftp ready\r\n");
            let _ = conn.flush();

            let mut pending_data: Option<TcpListener> = None;
            let mut restart_offset = 0usize;
            let mut reader = BufReader::new(conn);

            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let trimmed = line.trim();
                let (cmd, arg) = trimmed
                    .split_once(' ')
                    .map(|(c, a)| (c.to_ascii_uppercase(), a.trim().to_string()))
                    .unwrap_or_else(|| (trimmed.to_ascii_uppercase(), String::new()));

                match cmd.as_str() {
                    "PBSZ" | "PROT" | "TYPE" => {
                        let _ = reader.get_mut().write_all(b"200 OK\r\n");
                        let _ = reader.get_mut().flush();
                    }
                    "USER" => {
                        let _ = reader.get_mut().write_all(b"331 Password required\r\n");
                        let _ = reader.get_mut().flush();
                    }
                    "PASS" => {
                        let _ = reader.get_mut().write_all(b"230 Logged in\r\n");
                        let _ = reader.get_mut().flush();
                    }
                    "SIZE" => {
                        let _ = reader
                            .get_mut()
                            .write_all(format!("213 {}\r\n", payload.len()).as_bytes());
                        let _ = reader.get_mut().flush();
                    }
                    "EPSV" => {
                        let dl = TcpListener::bind("127.0.0.1:0").unwrap();
                        let dp = dl.local_addr().unwrap().port();
                        pending_data = Some(dl);
                        let _ = reader
                            .get_mut()
                            .write_all(format!("229 Entering Extended Passive Mode (|||{dp}|)\r\n").as_bytes());
                        let _ = reader.get_mut().flush();
                    }
                    "PASV" => {
                        let dl = TcpListener::bind("127.0.0.1:0").unwrap();
                        let dp = dl.local_addr().unwrap().port();
                        pending_data = Some(dl);
                        let _ = reader.get_mut().write_all(
                            format!("227 Entering Passive Mode (127,0,0,1,{},{})\r\n", dp / 256, dp % 256)
                                .as_bytes(),
                        );
                        let _ = reader.get_mut().flush();
                    }
                    "REST" => {
                        restart_offset = arg.parse::<usize>().unwrap_or(0);
                        let _ = reader
                            .get_mut()
                            .write_all(format!("350 Restarting at {restart_offset}\r\n").as_bytes());
                        let _ = reader.get_mut().flush();
                    }
                    "RETR" => {
                        let _ = reader.get_mut().write_all(b"150 Opening data connection\r\n");
                        let _ = reader.get_mut().flush();
                        if let Some(dl) = pending_data.take()
                            && let Ok((dtcp, _)) = dl.accept()
                        {
                            let slice = &payload[restart_offset.min(payload.len())..];
                            if tls_active {
                                let sc = ServerConnection::new(srv_cfg.clone()).unwrap();
                                let mut ds = StreamOwned::new(sc, dtcp);
                                let _ = ds.write_all(slice);
                                let _ = ds.flush();
                                ds.conn.send_close_notify();
                                let _ = ds.flush();
                            } else {
                                let mut ds = dtcp;
                                let _ = ds.write_all(slice);
                                let _ = ds.flush();
                            }
                        }
                        restart_offset = 0;
                        let _ = reader.get_mut().write_all(b"226 Transfer complete\r\n");
                        let _ = reader.get_mut().flush();
                    }
                    "QUIT" => {
                        let _ = reader.get_mut().write_all(b"221 Bye\r\n");
                        let _ = reader.get_mut().flush();
                        break;
                    }
                    _ => {
                        let _ = reader.get_mut().write_all(b"500 Unknown command\r\n");
                        let _ = reader.get_mut().flush();
                    }
                }
            }
        });
        port
    }

    fn spawn_mock_explicit_ftps(payload: Vec<u8>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv_cfg = test_server_config();

        std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((tcp, _)) = listener.accept() else { return };
                let _ = tcp.set_read_timeout(Some(Duration::from_secs(10)));
                let _ = tcp.set_write_timeout(Some(Duration::from_secs(10)));

                let mut plain_reader = BufReader::new(tcp);
                let _ = plain_reader.get_mut().write_all(b"220 mock-ftps ready\r\n");
                let _ = plain_reader.get_mut().flush();

                // Wait for AUTH TLS (first connection may be an implicit TLS probe that disconnects on `220`)
                let mut auth_line = String::new();
                if plain_reader.read_line(&mut auth_line).unwrap_or(0) == 0 {
                    continue;
                }
                if !auth_line.trim().to_ascii_uppercase().starts_with("AUTH") {
                    continue;
                }
                let _ = plain_reader.get_mut().write_all(b"234 Proceed with TLS\r\n");
                let _ = plain_reader.get_mut().flush();
                let raw_tcp = plain_reader.into_inner();

                let sc = ServerConnection::new(srv_cfg.clone()).unwrap();
                let mut tls_reader = BufReader::new(StreamOwned::new(sc, raw_tcp));

                let mut pending_data: Option<TcpListener> = None;
                let mut restart_offset = 0usize;
                loop {
                    let mut line = String::new();
                    match tls_reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    let trimmed = line.trim();
                    let (cmd, arg) = trimmed
                        .split_once(' ')
                        .map(|(c, a)| (c.to_ascii_uppercase(), a.trim().to_string()))
                        .unwrap_or_else(|| (trimmed.to_ascii_uppercase(), String::new()));

                    match cmd.as_str() {
                        "PBSZ" | "PROT" | "TYPE" => {
                            let _ = tls_reader.get_mut().write_all(b"200 OK\r\n");
                            let _ = tls_reader.get_mut().flush();
                        }
                        "USER" => {
                            let _ = tls_reader.get_mut().write_all(b"331 Password required\r\n");
                            let _ = tls_reader.get_mut().flush();
                        }
                        "PASS" => {
                            let _ = tls_reader.get_mut().write_all(b"230 Logged in\r\n");
                            let _ = tls_reader.get_mut().flush();
                        }
                        "SIZE" => {
                            let _ = tls_reader
                                .get_mut()
                                .write_all(format!("213 {}\r\n", payload.len()).as_bytes());
                            let _ = tls_reader.get_mut().flush();
                        }
                        "EPSV" => {
                            let dl = TcpListener::bind("127.0.0.1:0").unwrap();
                            let dp = dl.local_addr().unwrap().port();
                            pending_data = Some(dl);
                            let _ = tls_reader.get_mut().write_all(
                                format!("229 Entering Extended Passive Mode (|||{dp}|)\r\n")
                                    .as_bytes(),
                            );
                            let _ = tls_reader.get_mut().flush();
                        }
                        "PASV" => {
                            let dl = TcpListener::bind("127.0.0.1:0").unwrap();
                            let dp = dl.local_addr().unwrap().port();
                            pending_data = Some(dl);
                            let _ = tls_reader.get_mut().write_all(
                                format!(
                                    "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                                    dp / 256,
                                    dp % 256
                                )
                                .as_bytes(),
                            );
                            let _ = tls_reader.get_mut().flush();
                        }
                        "REST" => {
                            restart_offset = arg.parse::<usize>().unwrap_or(0);
                            let _ = tls_reader.get_mut().write_all(
                                format!("350 Restarting at {restart_offset}\r\n").as_bytes(),
                            );
                            let _ = tls_reader.get_mut().flush();
                        }
                        "RETR" => {
                            let _ = tls_reader
                                .get_mut()
                                .write_all(b"150 Opening data connection\r\n");
                            let _ = tls_reader.get_mut().flush();
                            if let Some(dl) = pending_data.take()
                                && let Ok((dtcp, _)) = dl.accept()
                            {
                                let slice = &payload[restart_offset.min(payload.len())..];
                                let sc = ServerConnection::new(srv_cfg.clone()).unwrap();
                                let mut ds = StreamOwned::new(sc, dtcp);
                                let _ = ds.write_all(slice);
                                let _ = ds.flush();
                                ds.conn.send_close_notify();
                                let _ = ds.flush();
                            }
                            restart_offset = 0;
                            let _ = tls_reader.get_mut().write_all(b"226 Transfer complete\r\n");
                            let _ = tls_reader.get_mut().flush();
                        }
                        "QUIT" => {
                            let _ = tls_reader.get_mut().write_all(b"221 Bye\r\n");
                            let _ = tls_reader.get_mut().flush();
                            return;
                        }
                        _ => {
                            let _ = tls_reader.get_mut().write_all(b"500 Unknown command\r\n");
                            let _ = tls_reader.get_mut().flush();
                        }
                    }
                }
                return;
            }
        });
        port
    }

    fn run_one(url: &str, dir: &std::path::Path, ignore_ssl: bool) -> Result<PathBuf, String> {
        let db = Db::open(dir)?;
        let mut t = Task {
            engine: ENGINE_FTP.to_string(),
            url: url.to_string(),
            name: "test.bin".to_string(),
            save_dir: dir.to_string_lossy().into_owned(),
            save_path: dir.join("test.bin").to_string_lossy().into_owned(),
            status: STATUS_PENDING.to_string(),
            ..Default::default()
        };
        db.insert_task(&mut t)?;
        let cancel = AtomicBool::new(false);
        let lim = Mutex::new(None);
        let ssl: Mutex<Option<IgnoreSslFn>> = Mutex::new(Some(Arc::new(move || ignore_ssl)));
        run_ftp_task(&db, t.id, &cancel, &lim, &ssl)?;
        let after = db.get_task(t.id)?.unwrap();
        assert_eq!(after.status, STATUS_DONE);
        Ok(PathBuf::from(after.save_path))
    }

    #[test]
    fn plain_ftp_download_exact_bytes() {
        let payload = b"hello plain ftp world!".repeat(256);
        let port = spawn_mock_ftp(MockMode::Plain, payload.clone());
        let dir = tempfile::tempdir().unwrap();
        let path = run_one(&format!("ftp://127.0.0.1:{port}/test.bin"), dir.path(), false).unwrap();
        assert_eq!(std::fs::read(path).unwrap(), payload);
    }

    #[test]
    fn explicit_ftps_download_and_rest_resume() {
        let payload: Vec<u8> = (0u8..=255).cycle().take(48 * 1024).collect();

        // Full download
        let port1 = spawn_mock_explicit_ftps(payload.clone());
        let dir1 = tempfile::tempdir().unwrap();
        let p1 = run_one(&format!("ftps://127.0.0.1:{port1}/test.bin"), dir1.path(), true).unwrap();
        assert_eq!(std::fs::read(p1).unwrap(), payload);

        // Resume download from halfway
        let port2 = spawn_mock_explicit_ftps(payload.clone());
        let dir2 = tempfile::tempdir().unwrap();
        let half = payload.len() / 2;
        std::fs::write(dir2.path().join("test.bin"), &payload[..half]).unwrap();
        let p2 = run_one(&format!("ftps://127.0.0.1:{port2}/test.bin"), dir2.path(), true).unwrap();
        assert_eq!(std::fs::read(p2).unwrap(), payload);
    }

    #[test]
    fn implicit_ftps_download_exact_bytes() {
        let payload = b"implicit ftps tls payload ".repeat(300);
        let port = spawn_mock_ftp(MockMode::ImplicitTls, payload.clone());
        let dir = tempfile::tempdir().unwrap();
        let path = run_one(&format!("ftps://127.0.0.1:{port}/test.bin"), dir.path(), true).unwrap();
        assert_eq!(std::fs::read(path).unwrap(), payload);
    }

    #[test]
    fn ftps_rejects_self_signed_when_ignore_ssl_false() {
        let payload = b"secret".to_vec();
        let port = spawn_mock_explicit_ftps(payload);
        let dir = tempfile::tempdir().unwrap();
        let err = run_one(&format!("ftps://127.0.0.1:{port}/test.bin"), dir.path(), false)
            .expect_err("self-signed cert must fail when ignore_ssl=false");
        assert!(
            err.contains("TLS") || err.contains("FTPS") || err.contains("cert"),
            "unexpected err: {err}"
        );
    }

    #[test]
    fn throttle_wait_skips_when_unlimited_or_under_limit() {
        // 未限速 / 窗口无字节 / 窗口均值未超限：不等待
        assert_eq!(throttle_wait(1_000_000, Duration::from_secs(1), 0), None);
        assert_eq!(throttle_wait(0, Duration::from_secs(1), 100), None);
        assert_eq!(throttle_wait(100, Duration::from_secs(1), 200), None);
        assert_eq!(throttle_wait(200, Duration::from_secs(1), 200), None);
    }

    #[test]
    fn throttle_wait_sleeps_deficit_ratio_and_caps_wait() {
        // 超出部分按限速折算补足时长
        let w = throttle_wait(400, Duration::from_secs(1), 200).unwrap();
        assert!((w.as_secs_f64() - 1.0).abs() < 1e-9);
        let w = throttle_wait(300, Duration::from_secs(1), 200).unwrap();
        assert!((w.as_secs_f64() - 0.5).abs() < 1e-9);
        // 窗口刚开始（elapsed=0）的突发同样按 bytes/limit 等待
        let w = throttle_wait(500, Duration::ZERO, 1000).unwrap();
        assert!((w.as_secs_f64() - 0.5).abs() < 1e-9);
        // 超长等待被截断为 1s，保证取消信号响应性
        let w = throttle_wait(10_000_000, Duration::from_millis(100), 100).unwrap();
        assert!((w.as_secs_f64() - 1.0).abs() < 1e-9);
    }
}
