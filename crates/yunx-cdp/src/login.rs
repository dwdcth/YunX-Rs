use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::browser::{CdpBrowser, LaunchOptions};
use crate::cdp::CdpClient;
use crate::cookies::{filter_cookies_for_domains, format_cookie_header, merge_cookies_by_name};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMode {
    Cookie,
    XunleiLocalStorage,
}

#[derive(Debug, Clone, Copy)]
pub struct LoginSpec {
    pub platform: &'static str,
    pub display_name: &'static str,
    pub url: &'static str,
    pub domains: &'static [&'static str],
    pub required_keys: &'static [&'static str],
    pub any_of_keys: &'static [&'static str],
    pub mode: AuthMode,
}

/// Extracted from core `XunleiWebCredential.READ_SCRIPT` (`credentials_Xqp0kJBXWhwaTpB6`).
pub const XUNLEI_READ_SCRIPT: &str = r#"(function(){try{
  var prefix='credentials_Xqp0kJBXWhwaTpB6';
  var sub=localStorage.getItem('current_sub');
  var raw=sub?localStorage.getItem(prefix+'@'+sub):localStorage.getItem(prefix);
  if(!raw)return '';
  var data=JSON.parse(raw);
  if(!data||typeof data!=='object'||Array.isArray(data))return '';
  if(sub&&data.sub&&String(data.sub)!==sub)return '';
  try{
    var c=JSON.parse(localStorage.getItem('captcha_Xqp0kJBXWhwaTpB6')||'{}');
    if(c&&c.token&&Date.parse(c.expires_at)>Date.now())data.captcha_token=c.token;
  }catch(e){}
  try{
    var all=document.cookie.split(';');
    for(var i=0;i<all.length;i++){
      var s=all[i].trim();
      if(s.indexOf('deviceid=')!==0)continue;
      var d=decodeURIComponent(s.slice(9));
      data.device_id=(d.indexOf('.')>-1&&d.length>32)?d.split('.')[1].slice(0,32):d;
      break;
    }
  }catch(e){}
  return JSON.stringify(data);
}catch(e){return ''}})()"#;

pub const CLOUD_LOGIN_SPECS: &[LoginSpec] = &[
    LoginSpec {
        platform: "quark",
        display_name: "夸克网盘",
        url: "https://pan.quark.cn/?fr=pc&platform=pc",
        domains: &[".quark.cn"],
        required_keys: &["__pus", "__puus"],
        any_of_keys: &[],
        mode: AuthMode::Cookie,
    },
    LoginSpec {
        platform: "uc",
        display_name: "UC网盘",
        url: "https://drive.uc.cn/",
        domains: &[".uc.cn"],
        required_keys: &["__pus", "__puus"],
        any_of_keys: &[],
        mode: AuthMode::Cookie,
    },
    LoginSpec {
        platform: "baidu",
        display_name: "百度网盘",
        url: "https://pan.baidu.com/",
        domains: &[".baidu.com"],
        required_keys: &["BDUSS"],
        any_of_keys: &[],
        mode: AuthMode::Cookie,
    },
    LoginSpec {
        platform: "c139",
        display_name: "移动云盘",
        url: "https://yun.139.com/m/#/login",
        domains: &["mail.10086.cn", "yun.139.com", ".10086.cn"],
        required_keys: &["Os_SSo_Sid", "RMKEY"],
        any_of_keys: &["authorization"],
        mode: AuthMode::Cookie,
    },
    LoginSpec {
        platform: "pan115",
        display_name: "115网盘",
        url: "https://115.com/",
        domains: &[".115.com", "115.com"],
        required_keys: &["UID", "SEID"],
        any_of_keys: &[],
        mode: AuthMode::Cookie,
    },
    LoginSpec {
        platform: "lanzou",
        display_name: "蓝奏云",
        url: "https://pc.woozooo.com/mydisk.php",
        domains: &["pc.woozooo.com", ".woozooo.com"],
        required_keys: &["ylogin", "phpdisk_info"],
        any_of_keys: &[],
        mode: AuthMode::Cookie,
    },
    LoginSpec {
        platform: "xunlei",
        display_name: "迅雷云盘",
        url: "https://pan.xunlei.com/",
        domains: &[".xunlei.com"],
        required_keys: &[],
        any_of_keys: &[],
        mode: AuthMode::XunleiLocalStorage,
    },
];

pub const VIDEO_LOGIN_SPECS: &[LoginSpec] = &[
    LoginSpec {
        platform: "BILIBILI",
        display_name: "哔哩哔哩",
        url: "https://passport.bilibili.com/login",
        domains: &[".bilibili.com", "bilibili.com"],
        required_keys: &["SESSDATA"],
        any_of_keys: &[],
        mode: AuthMode::Cookie,
    },
    LoginSpec {
        platform: "XHS",
        display_name: "小红书",
        url: "https://www.xiaohongshu.com/login",
        domains: &[".xiaohongshu.com", "xiaohongshu.com"],
        required_keys: &["web_session"],
        any_of_keys: &[],
        mode: AuthMode::Cookie,
    },
    LoginSpec {
        platform: "PIXIV",
        display_name: "Pixiv",
        url: "https://accounts.pixiv.net/login.php",
        domains: &[".pixiv.net", "pixiv.net"],
        required_keys: &["PHPSESSID"],
        any_of_keys: &[],
        mode: AuthMode::Cookie,
    },
];

pub fn find_cloud_login_spec(platform: &str) -> Option<&'static LoginSpec> {
    let p = platform.to_ascii_lowercase();
    CLOUD_LOGIN_SPECS.iter().find(|s| s.platform == p)
}

pub fn find_video_login_spec(platform: &str) -> Option<&'static LoginSpec> {
    let p = platform.to_ascii_uppercase();
    VIDEO_LOGIN_SPECS.iter().find(|s| s.platform == p)
}

pub fn supports_web_login(platform: &str) -> bool {
    find_cloud_login_spec(platform).is_some() || find_video_login_spec(platform).is_some()
}

/// Launch system Chromium in `--app` mode and poll CDP until login credentials are captured.
pub fn web_login(
    browser_path: Option<PathBuf>,
    spec: &LoginSpec,
    cancel: Arc<AtomicBool>,
    mut on_status: impl FnMut(String),
) -> Result<String, String> {
    on_status(format!("正在启动浏览器打开 {} 登录页…", spec.display_name));
    let mut browser = CdpBrowser::launch(&LaunchOptions {
        browser_path,
        initial_url: spec.url.to_string(),
        headless: false,
        app_mode: true,
        window_size: (1100, 820),
        ..LaunchOptions::default()
    })?;

    let mut client = CdpClient::connect_first_page(browser.debug_port(), Duration::from_secs(12))?;
    let _ = client.send("Network.enable", serde_json::json!({}));
    let _ = client.send("Runtime.enable", serde_json::json!({}));

    on_status(format!(
        "请在弹出的浏览器窗口中完成 {} 登录（完成后自动关闭并保存）",
        spec.display_name
    ));

    let deadline = Instant::now() + Duration::from_secs(5 * 60);
    let mut last_log = Instant::now();
    while Instant::now() < deadline {
        if cancel.load(Ordering::Relaxed) {
            client.close();
            browser.close();
            return Err("已取消登录".to_string());
        }
        if !browser.is_alive() {
            return Err("登录窗口已关闭（未检测到登录凭据）".to_string());
        }

        match spec.mode {
            AuthMode::Cookie => {
                if let Ok(cookies) = client.get_all_cookies() {
                    let matched = filter_cookies_for_domains(&cookies, spec.domains);
                    let deduped = merge_cookies_by_name(&matched);
                    let names: std::collections::HashSet<&str> =
                        deduped.iter().map(|(k, _)| k.as_str()).collect();
                    let req_ok = !spec.required_keys.is_empty()
                        && spec.required_keys.iter().all(|k| names.contains(k));
                    let any_ok = !spec.any_of_keys.is_empty()
                        && spec.any_of_keys.iter().any(|k| names.contains(k));
                    if req_ok || any_ok {
                        let header = format_cookie_header(&deduped);
                        client.close();
                        browser.close();
                        return Ok(header);
                    }
                    if last_log.elapsed() >= Duration::from_secs(10) {
                        last_log = Instant::now();
                        on_status(format!(
                            "等待登录中… 已捕获 {} 个 Cookie",
                            deduped.len()
                        ));
                    }
                }
            }
            AuthMode::XunleiLocalStorage => {
                if let Ok(val) = client.evaluate(XUNLEI_READ_SCRIPT)
                    && let Some(raw) = val.as_str()
                    && !raw.is_empty()
                    && raw.contains("access_token")
                {
                    client.close();
                    browser.close();
                    return Ok(raw.to_string());
                }
            }
        }

        std::thread::sleep(Duration::from_millis(1000));
    }

    client.close();
    browser.close();
    Err("登录超时（5 分钟）".to_string())
}
