use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use serde::Serialize;

#[derive(Debug, Clone)]
pub struct WebConfig {
    pub bind: String,
    pub password: Option<String>,
    pub no_auth: bool,
    pub download_root: Option<PathBuf>,
    pub cli_bin: Option<PathBuf>,
    pub cli_dir: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:8787".to_string(),
            password: None,
            no_auth: false,
            download_root: None,
            cli_bin: None,
            cli_dir: None,
            data_dir: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CliDownloadEntry {
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
    pub size_text: String,
}

impl WebConfig {
    pub fn from_env_and_args(args: &[String]) -> Result<Self, String> {
        let mut cfg = Self::default();
        if let Ok(v) = std::env::var("YUNX_WEB_BIND")
            && !v.trim().is_empty()
        {
            cfg.bind = v.trim().to_string();
        }
        if let Ok(v) = std::env::var("YUNX_WEB_PASSWORD")
            && !v.is_empty()
        {
            cfg.password = Some(v);
        } else if let Ok(v) = std::env::var("YUNX_WEB_TOKEN")
            && !v.is_empty()
        {
            cfg.password = Some(v);
        }
        if let Ok(v) = std::env::var("YUNX_WEB_NO_AUTH")
            && matches!(v.trim(), "1" | "true" | "yes")
        {
            cfg.no_auth = true;
        }
        if let Ok(v) = std::env::var("YUNX_WEB_DOWNLOAD_ROOT")
            && !v.trim().is_empty()
        {
            cfg.download_root = Some(PathBuf::from(v.trim()));
        }
        if let Ok(v) = std::env::var("YUNX_CLI_BIN")
            && !v.trim().is_empty()
        {
            cfg.cli_bin = Some(PathBuf::from(v.trim()));
        }
        if let Ok(v) = std::env::var("YUNX_CLI_DIR")
            && !v.trim().is_empty()
        {
            cfg.cli_dir = Some(PathBuf::from(v.trim()));
        }
        if let Ok(v) = std::env::var("YUNX_DESKTOP_DATA_DIR")
            && !v.trim().is_empty()
        {
            cfg.data_dir = Some(PathBuf::from(v.trim()));
        }

        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--bind" => {
                    i += 1;
                    cfg.bind = args.get(i).ok_or("缺少 --bind 参数")?.clone();
                }
                "--password" | "--token" => {
                    i += 1;
                    cfg.password = Some(args.get(i).ok_or("缺少 --password 参数")?.clone());
                }
                "--no-auth" => cfg.no_auth = true,
                "--download-root" => {
                    i += 1;
                    cfg.download_root =
                        Some(PathBuf::from(args.get(i).ok_or("缺少 --download-root 参数")?));
                }
                "--cli-bin" => {
                    i += 1;
                    cfg.cli_bin = Some(PathBuf::from(args.get(i).ok_or("缺少 --cli-bin 参数")?));
                }
                "--cli-dir" => {
                    i += 1;
                    cfg.cli_dir = Some(PathBuf::from(args.get(i).ok_or("缺少 --cli-dir 参数")?));
                }
                "--data-dir" => {
                    i += 1;
                    cfg.data_dir = Some(PathBuf::from(args.get(i).ok_or("缺少 --data-dir 参数")?));
                }
                "-h" | "--help" | "help" => {
                    return Err("HELP".to_string());
                }
                other => return Err(format!("未知参数: {other}")),
            }
            i += 1;
        }
        Ok(cfg)
    }

    pub fn print_usage(bin: &str) {
        println!(
            "\
云析 YunX 远程 WebUI 服务

用法:
  {bin} [选项]

选项:
  --bind <ADDR:PORT>       监听地址（默认 127.0.0.1:8787；局域网/公网用 0.0.0.0:8787）
  --password <PWD>         访问密码 / API Token（也可通过 YUNX_WEB_PASSWORD / YUNX_WEB_TOKEN）
  --no-auth                关闭登录鉴权（仅建议在受信内网或本地调试时使用）
  --download-root <DIR>    限制服务端保存目录必须在 DIR 内（防越权）
  --cli-bin <PATH>         指定供用户下载的 yunx-cli 可执行文件路径
  --cli-dir <DIR>          指定存放多平台 yunx-cli-* 二进制的目录
  --data-dir <DIR>         覆盖默认数据目录（默认 ~/.yunx-wails）"
        );
    }

    pub fn is_loopback(&self) -> bool {
        is_loopback_bind(&self.bind)
    }

    pub fn resolve_cli_downloads(&self) -> Vec<CliDownloadEntry> {
        let mut entries: Vec<CliDownloadEntry> = Vec::new();
        let mut push_file = |p: PathBuf| {
            if !p.is_file() {
                return;
            }
            let Ok(meta) = p.metadata() else { return };
            let name = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("yunx-cli")
                .to_string();
            if entries.iter().any(|e| e.name == name) {
                return;
            }
            entries.push(CliDownloadEntry {
                name,
                path: p,
                size: meta.len(),
                size_text: fmt_bytes(meta.len() as i64),
            });
        };

        if let Some(ref bin) = self.cli_bin {
            push_file(bin.clone());
        }
        if let Some(ref dir) = self.cli_dir
            && let Ok(rd) = std::fs::read_dir(dir)
        {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.is_file()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .map(|n| n.starts_with("yunx-cli"))
                        .unwrap_or(false)
                {
                    push_file(p);
                }
            }
        }
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            push_file(dir.join(cli_exe_name()));
        }
        push_file(Path::new("target").join("release").join(cli_exe_name()));
        push_file(Path::new("target").join("debug").join(cli_exe_name()));
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        entries
    }
}

fn cli_exe_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "yunx-cli.exe"
    } else {
        "yunx-cli"
    }
}

pub fn is_loopback_bind(bind: &str) -> bool {
    if let Ok(addr) = bind.parse::<SocketAddr>() {
        return addr.ip().is_loopback();
    }
    let host = bind
        .rsplit_once(':')
        .map(|(h, _)| h)
        .unwrap_or(bind)
        .trim_matches(['[', ']']);
    matches!(host, "127.0.0.1" | "::1" | "localhost")
}

pub fn fmt_bytes(n: i64) -> String {
    if n <= 0 {
        return "0 B".to_string();
    }
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut idx = 0;
    while v >= 1024.0 && idx + 1 < UNITS.len() {
        v /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[idx])
    }
}
