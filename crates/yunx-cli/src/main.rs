use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;
use yunx_core::{CoreClient, register_headless_web_handler};
use yunx_downloadd::classify::{Kind, classify};
use yunx_downloadd::db::Db;
use yunx_pluginsys::{FetchResult, Manager as PluginManager};

pub const CRED_EXPORT_FORMAT: &str = "yunx-cred-v1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CredentialExportFile {
    pub format: String,
    pub platform: String,
    #[serde(default)]
    pub is_video: bool,
    #[serde(default)]
    pub new_account: bool,
    pub credential: String,
    #[serde(default)]
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RemoteLoginArgs {
    server: String,
    token: String,
    platform: String,
    is_video: bool,
    new_account: bool,
    browser: Option<PathBuf>,
    insecure: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LoginExportArgs {
    platform: String,
    is_video: bool,
    new_account: bool,
    out: Option<PathBuf>,
    browser: Option<PathBuf>,
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map(String::as_str).unwrap_or("--help");
    match cmd {
        "smoke" => run_smoke(),
        "platforms" => run_platforms(),
        "remote-login" => match parse_remote_login_args(&args[2..]) {
            Ok(cfg) => {
                if let Err(e) = run_remote_login(cfg) {
                    eprintln!("错误: {e}");
                    std::process::exit(1);
                }
            }
            Err(e) => {
                eprintln!("参数错误: {e}\n");
                print_usage();
                std::process::exit(2);
            }
        },
        "login-export" => match parse_login_export_args(&args[2..]) {
            Ok(cfg) => {
                if let Err(e) = run_login_export(cfg) {
                    eprintln!("错误: {e}");
                    std::process::exit(1);
                }
            }
            Err(e) => {
                eprintln!("参数错误: {e}\n");
                print_usage();
                std::process::exit(2);
            }
        },
        "-h" | "--help" | "help" => print_usage(),
        other => {
            eprintln!("未知子命令: {other}\n");
            print_usage();
            std::process::exit(2);
        }
    }
}

fn print_usage() {
    println!(
        "\
云析命令行工具 (yunx-cli)

用法:
  yunx-cli platforms
      列出支持本机浏览器 CDP 登录的网盘与视频平台 ID。

  yunx-cli remote-login --server <URL> --token <TOKEN> --platform <PLAT> [选项]
      在本机打开系统 Chromium/Chrome/Edge 完成登录，并把凭证（含 HttpOnly Cookie / 迅雷 localStorage）
      回传到远程 YunX WebUI。
      选项:
        --video            视频平台账号（如 BILIBILI、XHS、PIXIV）
        --new-account      作为新增多账号保存
        --browser <PATH>   手动指定 Chromium/Chrome/Edge 路径
        --insecure         忽略自签名 HTTPS 证书错误

  yunx-cli login-export --platform <PLAT> [选项]
      在本机完成登录并导出 JSON 凭证文件（yunx-cred-v1），随后可在 WebUI「账号与登录」页上传导入。
      选项:
        --video            视频平台账号
        --new-account      标记为新增多账号
        --out <FILE>       输出文件路径（默认 yunx-<platform>-cred.json）
        --browser <PATH>   手动指定浏览器路径

  yunx-cli smoke
      无界面冒烟自检（纯 Rust 内置核心，无需任何原生库，仅开发验证使用）。"
    );
}

fn run_platforms() {
    println!("网盘平台（CDP 登录）:");
    for p in ["quark", "uc", "baidu", "xunlei", "c139", "pan115", "lanzou"] {
        if let Some(spec) = yunx_cdp::find_cloud_login_spec(p) {
            println!("  {p:<10} {}", spec.display_name);
        }
    }
    println!("\n视频平台（CDP 登录，需加 --video）:");
    for p in ["BILIBILI", "XHS", "PIXIV"] {
        if let Some(spec) = yunx_cdp::find_video_login_spec(p) {
            println!("  {p:<10} {}", spec.display_name);
        }
    }
}

fn parse_remote_login_args(args: &[String]) -> Result<RemoteLoginArgs, String> {
    let mut server = None;
    let mut token = None;
    let mut platform = None;
    let mut is_video = false;
    let mut new_account = false;
    let mut browser = None;
    let mut insecure = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--server" => {
                i += 1;
                server = Some(args.get(i).ok_or("缺少 --server 值")?.clone());
            }
            "--token" => {
                i += 1;
                token = Some(args.get(i).ok_or("缺少 --token 值")?.clone());
            }
            "--platform" => {
                i += 1;
                platform = Some(args.get(i).ok_or("缺少 --platform 值")?.clone());
            }
            "--video" => is_video = true,
            "--new-account" => new_account = true,
            "--browser" => {
                i += 1;
                browser = Some(PathBuf::from(args.get(i).ok_or("缺少 --browser 值")?));
            }
            "--insecure" => insecure = true,
            other => return Err(format!("未知参数: {other}")),
        }
        i += 1;
    }

    Ok(RemoteLoginArgs {
        server: server.ok_or("必须指定 --server")?,
        token: token.ok_or("必须指定 --token")?,
        platform: platform.ok_or("必须指定 --platform")?,
        is_video,
        new_account,
        browser,
        insecure,
    })
}

fn parse_login_export_args(args: &[String]) -> Result<LoginExportArgs, String> {
    let mut platform = None;
    let mut is_video = false;
    let mut new_account = false;
    let mut out = None;
    let mut browser = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--platform" => {
                i += 1;
                platform = Some(args.get(i).ok_or("缺少 --platform 值")?.clone());
            }
            "--video" => is_video = true,
            "--new-account" => new_account = true,
            "--out" => {
                i += 1;
                out = Some(PathBuf::from(args.get(i).ok_or("缺少 --out 值")?));
            }
            "--browser" => {
                i += 1;
                browser = Some(PathBuf::from(args.get(i).ok_or("缺少 --browser 值")?));
            }
            other => return Err(format!("未知参数: {other}")),
        }
        i += 1;
    }

    Ok(LoginExportArgs {
        platform: platform.ok_or("必须指定 --platform")?,
        is_video,
        new_account,
        out,
        browser,
    })
}

fn capture_credential(
    platform: &str,
    is_video: bool,
    new_account: bool,
    browser: Option<PathBuf>,
) -> Result<CredentialExportFile, String> {
    let spec = if is_video {
        yunx_cdp::find_video_login_spec(platform)
    } else {
        yunx_cdp::find_cloud_login_spec(platform)
    }
    .ok_or_else(|| {
        format!(
            "平台 {platform} 不支持本机浏览器 CDP 登录（可运行 `yunx-cli platforms` 查看支持列表）"
        )
    })?;

    let cancel = Arc::new(AtomicBool::new(false));
    let cred = yunx_cdp::web_login(browser, spec, cancel, |status| {
        println!("[yunx-cli] {status}");
    })?;

    Ok(CredentialExportFile {
        format: CRED_EXPORT_FORMAT.to_string(),
        platform: if is_video {
            platform.to_ascii_uppercase()
        } else {
            platform.to_ascii_lowercase()
        },
        is_video,
        new_account,
        credential: cred,
        created_at: chrono::Utc::now().timestamp(),
    })
}

fn run_remote_login(cfg: RemoteLoginArgs) -> Result<(), String> {
    let payload = capture_credential(&cfg.platform, cfg.is_video, cfg.new_account, cfg.browser)?;
    let endpoint = format!(
        "{}/api/auth/callback/{}",
        cfg.server.trim_end_matches('/'),
        cfg.token.trim()
    );
    println!("[yunx-cli] 登录成功，正在回传凭证到 {endpoint} ...");

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .danger_accept_invalid_certs(cfg.insecure)
        .build()
        .map_err(|e| format!("初始化 HTTP 客户端失败: {e}"))?;

    let resp = client
        .post(&endpoint)
        .json(&payload)
        .send()
        .map_err(|e| format!("回传凭证失败: {e}"))?;

    let status = resp.status();
    let body = resp.text().unwrap_or_default();
    if !status.is_success() {
        return Err(format!("服务器返回 {status}: {body}"));
    }
    let parsed: serde_json::Value = serde_json::from_str(&body).unwrap_or_else(|_| json!({}));
    if parsed.get("ok").and_then(|v| v.as_bool()) == Some(true) {
        println!(
            "[yunx-cli] 完成！凭证已导入远程 YunX WebUI（{}）。",
            parsed
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("已保存")
        );
        Ok(())
    } else {
        Err(format!("远程导入失败: {body}"))
    }
}

fn run_login_export(cfg: LoginExportArgs) -> Result<(), String> {
    let payload = capture_credential(&cfg.platform, cfg.is_video, cfg.new_account, cfg.browser)?;
    let out_path = cfg.out.unwrap_or_else(|| {
        PathBuf::from(format!(
            "yunx-{}-cred.json",
            payload.platform.to_ascii_lowercase()
        ))
    });
    let text = serde_json::to_string_pretty(&payload)
        .map_err(|e| format!("序列化凭证文件失败: {e}"))?;
    std::fs::write(&out_path, text).map_err(|e| format!("写入 {} 失败: {e}", out_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&out_path, std::fs::Permissions::from_mode(0o600));
    }
    println!(
        "[yunx-cli] 凭证已导出到 {}（权限 0600）。\n请打开 YunX WebUI「账号与登录 → 导入凭证文件」上传此文件。",
        out_path.display()
    );
    Ok(())
}

fn run_smoke() {
    // Isolate all core/plugin/db writes in a temp dir so real ~/.yunx-wails is untouched.
    let tmp = tempfile::tempdir().expect("tempdir");
    unsafe {
        std::env::set_var("YUNX_DESKTOP_DATA_DIR", tmp.path().join("data"));
        std::env::set_var("YUNX_PREFS_USER_ROOT", tmp.path().join("prefs"));
        std::env::set_var("YUNX_PREFS_NODE", "yunx-cli-smoke");
    }

    register_headless_web_handler(Arc::new(|req_json| {
        Some(yunx_cdp::headless_extract_json(None, req_json))
    }));

    let core = CoreClient::default();
    let ping = core.ping().expect("ping failed");
    println!("PING {ping}");
    assert_eq!(ping, 42);
    println!("HAS_HEADLESS_CB {}", core.has_headless_web_cb());
    assert!(
        core.has_headless_web_cb(),
        "pure-rust core must honor register_headless_web_handler"
    );

    let ver = core.version().expect("version failed");
    println!("VERSION {} preview={}", ver.version, ver.preview);
    assert_eq!(ver.version, yunx_core::APP_VERSION);

    let share = core
        .parse_share("https://pan.quark.cn/s/abc123XYZ 提取码：a1b2")
        .expect("parse_share failed");
    println!("PARSE_SHARE {:?}", share);
    assert!(share.found);
    assert_eq!(share.platform.as_deref(), Some("QUARK"));

    core.kv_put("smoke.key", "hello").expect("kv_put failed");
    let kv = core.kv_get("smoke.key");
    println!("KV {:?}", kv);
    assert_eq!(kv.as_deref(), Some("hello"));

    let key_rt = core
        .key_roundtrip(Some(&tmp.path().join("keys").to_string_lossy()))
        .expect("key_roundtrip failed");
    println!("KEY_ROUNDTRIP {key_rt}");
    assert_eq!(key_rt["consistent"], json!(true));

    // Check unknown command
    let unk = core.call_json(json!({"cmd": "nope"})).expect("unknown cmd");
    println!("UNKNOWN {unk}");
    assert_eq!(unk["ok"], json!(false));

    // Check downloadd basics
    assert_eq!(classify("ftp://host/file.bin").kind, Kind::Ftp);
    let _db = Db::open(&tmp.path().join("dl")).expect("downloadd db");
    println!("DOWNLOADD OK");

    // Check pluginsys basics
    let mut pm = PluginManager::new(tmp.path().join("pm"));
    pm.set_fetcher(Arc::new(|_| {
        Ok(FetchResult {
            status: 200,
            headers: Default::default(),
            body: include_str!("../../yunx-pluginsys/testdata/dytt.html").to_string(),
        })
    }));
    let parsed = pm
        .parse("dytt8899", "https://www.dytt8899.com/i/119283.html")
        .expect("plugin parse");
    println!("PLUGIN OK title={} links={}", parsed.title, parsed.links.len());
    assert!(parsed.ok && !parsed.links.is_empty());

    // Check CDP browser discovery
    let browser = yunx_cdp::find_chromium(None);
    println!("BROWSER {:?}", browser);

    println!("SMOKE_ALL_OK");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_remote_login_and_export_flags() {
        let rl = parse_remote_login_args(&[
            "--server".into(),
            "http://127.0.0.1:8787".into(),
            "--token".into(),
            "abc123".into(),
            "--platform".into(),
            "quark".into(),
            "--new-account".into(),
            "--insecure".into(),
        ])
        .unwrap();
        assert_eq!(rl.server, "http://127.0.0.1:8787");
        assert_eq!(rl.token, "abc123");
        assert_eq!(rl.platform, "quark");
        assert!(rl.new_account);
        assert!(rl.insecure);
        assert!(!rl.is_video);

        let ex = parse_login_export_args(&[
            "--platform".into(),
            "BILIBILI".into(),
            "--video".into(),
            "--out".into(),
            "/tmp/bili.json".into(),
        ])
        .unwrap();
        assert!(ex.is_video);
        assert_eq!(ex.out, Some(PathBuf::from("/tmp/bili.json")));
    }

    #[test]
    fn credential_export_json_roundtrip() {
        let orig = CredentialExportFile {
            format: CRED_EXPORT_FORMAT.to_string(),
            platform: "quark".to_string(),
            is_video: false,
            new_account: true,
            credential: "__pus=abc; __puus=def".to_string(),
            created_at: 1_800_000_000,
        };
        let raw = serde_json::to_string(&orig).unwrap();
        let parsed: CredentialExportFile = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed, orig);
    }
}
