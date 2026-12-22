pub mod auth;
pub mod config;
pub mod path_guard;
pub mod routes;
pub mod runtime;
pub mod templates;

use std::net::SocketAddr;
use std::sync::Arc;

pub use config::{CliDownloadEntry, WebConfig, is_loopback_bind};
pub use runtime::{AppState, CRED_EXPORT_FORMAT, CredentialExportFile, WebRuntime};

pub struct WebServerHandle {
    pub bind_addr: String,
    pub password: Option<String>,
    pub auto_generated_password: bool,
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl WebServerHandle {
    pub fn start(runtime: WebRuntime, config: WebConfig) -> Result<Self, String> {
        let addr: SocketAddr = config
            .bind
            .parse()
            .map_err(|e| format!("无效监听地址 {}: {e}", config.bind))?;
        let tera = templates::build_tera()?;
        let state = Arc::new(AppState::new(runtime, config.clone(), tera));
        let pw_out = if state.auth.is_required() {
            Some(state.auth.effective_password().to_string())
        } else {
            None
        };
        let auto_gen = state.auth.auto_generated();
        let router = routes::build_router(state);

        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<SocketAddr, String>>();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

        let join = std::thread::Builder::new()
            .name("yunx-web".to_string())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .worker_threads(2)
                    .build()
                {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("初始化 Tokio 运行时失败: {e}")));
                        return;
                    }
                };
                rt.block_on(async move {
                    let listener = match tokio::net::TcpListener::bind(addr).await {
                        Ok(l) => l,
                        Err(e) => {
                            let _ = ready_tx.send(Err(format!("绑定 {} 失败: {e}", addr)));
                            return;
                        }
                    };
                    let bound = listener.local_addr().unwrap_or(addr);
                    let _ = ready_tx.send(Ok(bound));
                    let _ = axum::serve(listener, router)
                        .with_graceful_shutdown(async move {
                            let _ = shutdown_rx.await;
                        })
                        .await;
                });
            })
            .map_err(|e| format!("创建 WebUI 线程失败: {e}"))?;

        let bound = ready_rx
            .recv()
            .map_err(|_| "WebUI 线程意外退出".to_string())??;

        Ok(Self {
            bind_addr: bound.to_string(),
            password: pw_out,
            auto_generated_password: auto_gen,
            shutdown_tx: Some(shutdown_tx),
            join: Some(join),
        })
    }

    pub fn url(&self) -> String {
        let host = if self.bind_addr.starts_with("0.0.0.0:") {
            format!("127.0.0.1:{}", &self.bind_addr["0.0.0.0:".len()..])
        } else {
            self.bind_addr.clone()
        };
        format!("http://{host}")
    }

    pub fn stop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for WebServerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Run WebUI server in the foreground until Ctrl+C (used by `yunx-web` and `yunx serve`).
pub fn run_blocking(runtime: WebRuntime, config: WebConfig) -> Result<(), String> {
    let addr: SocketAddr = config
        .bind
        .parse()
        .map_err(|e| format!("无效监听地址 {}: {e}", config.bind))?;
    let tera = templates::build_tera()?;
    let state = Arc::new(AppState::new(runtime.clone(), config, tera));
    if state.auth.is_required() {
        if state.auth.auto_generated() {
            println!(
                "[yunx-web] 非回环监听已自动启用鉴权，本次访问密码: {}",
                state.auth.effective_password()
            );
        } else {
            println!("[yunx-web] 鉴权已启用（使用配置的密码/Token 登录）");
        }
    } else {
        println!("[yunx-web] 警告：当前为免鉴权模式（仅建议用于本地/受信内网）");
    }
    let router = routes::build_router(state);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("初始化 Tokio 运行时失败: {e}"))?;

    let res = rt.block_on(async move {
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(|e| format!("绑定 {addr} 失败: {e}"))?;
        let bound = listener.local_addr().unwrap_or(addr);
        println!("[yunx-web] 已启动: http://{bound}");
        axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = tokio::signal::ctrl_c().await;
            })
            .await
            .map_err(|e| format!("WebUI 服务异常: {e}"))
    });
    runtime.normal_dl.close();
    res
}

pub fn run_cli_serve(args: &[String]) -> Result<(), String> {
    let config = match WebConfig::from_env_and_args(args) {
        Ok(c) => c,
        Err(e) if e == "HELP" => {
            WebConfig::print_usage("yunx serve");
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    let runtime = WebRuntime::init_standalone(config.data_dir.clone())?;
    run_blocking(runtime, config)
}
